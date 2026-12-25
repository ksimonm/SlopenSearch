"""Measure OpenSearch, SlopenSearch Rust, and SlopenSearch Go under tight cgroup v2 memory limits (64..1024 MiB)."""

from __future__ import annotations

import argparse
from copy import deepcopy
from datetime import datetime
import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

BENCH_DIR = Path(__file__).resolve().parent
REPO = BENCH_DIR.parent
sys.path.insert(0, str(BENCH_DIR))

import loadgen
from native import build_native
from targets import Sampler, _read_kv, git_rev
from workloads import TEXT, TEXT_MAPPING, digest

CAPS_MIB = (64, 128, 256, 512, 1024)
CHECKPOINTS = (25_000, 100_000, 250_000, 500_000)
DEFAULT_CORPUS_PARTS = BENCH_DIR / "results" / "ram-matrix-20261219" / "corpus-parts"
OPENSEARCH_HOME = Path(os.environ.get("OPENSEARCH_HOME", "/home/simon/Apps/opensearch"))
PORT = 20795


def request(conn, method: str, path: str, body=None):
    payload = json.dumps(body).encode() if body is not None else None
    status, raw = conn.req(method, path, payload)
    if not 200 <= status < 300:
        raise RuntimeError(f"{method} {path} -> {status}: {raw[:600].decode(errors='replace')}")
    return json.loads(raw)


def queries():
    return {
        "match_title": {"query": {"match": {"title": "ba"}}, "sort": [{"seq": "asc"}]},
        "sort_price": {
            "query": {"term": {"category": "garden"}},
            "sort": [{"price": "desc"}, {"seq": "asc"}],
        },
        "agg_terms": {
            "size": 0,
            "query": {"term": {"category": "garden"}},
            "aggs": {"tags": {"terms": {"field": "tags", "size": 20}}},
        },
        "fetch_source": {
            "query": {"match": {"title": "ba"}},
            "sort": [{"seq": "asc"}],
            "size": 10,
            "_source": True,
        },
    }


def measure_search(conn, samples: int):
    search = f"/{TEXT}/_search?request_cache=false"
    result = {}
    for name, query in queries().items():
        if name != "fetch_source":
            query["_source"] = False
        query["track_total_hits"] = True
        start = time.perf_counter()
        resp0 = request(conn, "POST", search, query)
        expected = digest(resp0)
        if name == "fetch_source":
            expected["has_source"] = all("_source" in h and h["_source"] for h in resp0.get("hits", {}).get("hits", []))
        first_ms = (time.perf_counter() - start) * 1000
        latencies = []
        for _ in range(samples):
            start = time.perf_counter()
            response = request(conn, "POST", search, query)
            latencies.append((time.perf_counter() - start) * 1000)
            got = digest(response)
            if name == "fetch_source":
                got["has_source"] = all("_source" in h and h["_source"] for h in response.get("hits", {}).get("hits", []))
            if got != expected:
                raise RuntimeError(f"{name} gave inconsistent results at the same checkpoint")
        result[name] = {
            "digest": expected,
            "first_ms": round(first_ms, 2),
            "samples": samples,
            "p50_ms": loadgen.pct(latencies, 50),
            "p95_ms": loadgen.pct(latencies, 95),
        }
    return result


class ScopedServer:
    """Runs OpenSearch, Rust, or Go inside a systemd user scope with MemoryMax and MemorySwapMax=0."""

    def __init__(self, engine: str, cap_mib: int, port: int, bin_path: Path | None, cpus: str = "4-7"):
        self.engine = engine
        self.cap_mib = cap_mib
        self.port = port
        self.bin_path = bin_path
        self.cpus = cpus
        self.unit = f"slop-lowram-{engine}-{cap_mib}m-{os.getpid()}-{int(time.time())}"
        disk_base = Path.home() / ".cache" / "slopbench" / "lowram-runs"
        disk_base.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix=f"{engine}-{cap_mib}m-", dir=disk_base))
        self.data = self.root / "data"
        self.data.mkdir()
        self.logf = self.root / "server.log"
        self.proc: subprocess.Popen | None = None
        self.env_used: dict[str, str] = {}

    def _prepare_opensearch_conf(self) -> Path:
        conf = self.root / "conf"
        conf.mkdir(exist_ok=True)
        for name in ("log4j2.properties", "jvm.options"):
            src = OPENSEARCH_HOME / "config" / name
            if src.exists():
                shutil.copy2(src, conf / name)
        # Filter out -Xms / -Xmx from jvm.options so OPENSEARCH_JAVA_OPTS controls heap cleanly
        jvm_opts_file = conf / "jvm.options"
        if jvm_opts_file.exists():
            lines = [
                ln for ln in jvm_opts_file.read_text().splitlines()
                if not ln.startswith(("-Xms", "-Xmx"))
            ]
            jvm_opts_file.write_text("\n".join(lines) + "\n")
        (conf / "opensearch.yml").write_text(
            f"cluster.name: lowram-bench\n"
            f"node.name: lowram-node\n"
            f"discovery.type: single-node\n"
            f"network.host: 127.0.0.1\n"
            f"http.port: {self.port}\n"
            f"transport.port: {self.port + 100}\n"
            f"path.data: {self.data}\n"
            f"path.logs: {self.root / 'logs'}\n"
            f"cluster.routing.allocation.disk.threshold_enabled: false\n"
        )
        (self.root / "logs").mkdir(exist_ok=True)
        return conf

    def _build_cmd_and_env(self) -> tuple[list[str], dict[str, str]]:
        env = dict(os.environ)
        if self.engine == "opensearch":
            conf = self._prepare_opensearch_conf()
            # Best-effort JVM heap cap = half of container RAM (min 32m)
            heap_mib = max(32, self.cap_mib // 2)
            xms_mib = min(heap_mib, 256)
            java_opts = f"-Xms{xms_mib}m -Xmx{heap_mib}m -XX:-AlwaysPreTouch"
            extra = {
                "OPENSEARCH_PATH_CONF": str(conf),
                "OPENSEARCH_JAVA_OPTS": java_opts,
            }
            env.update(extra)
            self.env_used = extra
            target_cmd = [str(OPENSEARCH_HOME / "bin" / "opensearch")]
        else:
            extra = {
                "HOST": "127.0.0.1",
                "PORT": str(self.port),
                "SLOP_DATA_DIR": str(self.data),
                "SLOP_MEMORY_LIMIT": f"{self.cap_mib}m",
            }
            if self.engine == "rust":
                extra["MALLOC_ARENA_MAX"] = "2"
            env.update(extra)
            self.env_used = extra
            target_cmd = [str(self.bin_path)]
        cmd = [
            "systemd-run", "--user", "--scope", "--quiet",
            f"--unit={self.unit}",
            "-p", "CPUQuota=400%",
            "-p", f"AllowedCPUs={self.cpus}",
            "-p", f"MemoryMax={self.cap_mib}M",
            "-p", "MemorySwapMax=0",
            "--", *target_cmd,
        ]
        return cmd, env

    def start(self, ready_timeout: float = 90.0) -> float:
        subprocess.run(["systemctl", "--user", "stop", f"{self.unit}.scope"], capture_output=True)
        cmd, env = self._build_cmd_and_env()
        t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            cmd, env=env, stdout=self.logf.open("ab"), stderr=subprocess.STDOUT, start_new_session=True
        )
        return self._wait_ready(t0, ready_timeout)

    def _wait_ready(self, t0: float, timeout: float) -> float:
        path = "/_cluster/health?wait_for_status=yellow&timeout=1s" if self.engine == "opensearch" else "/"
        while time.perf_counter() - t0 < timeout:
            try:
                c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=3)
                c.request("GET", path)
                r = c.getresponse()
                r.read()
                if r.status == 200:
                    return time.perf_counter() - t0
            except OSError:
                pass
            if self.proc is not None and self.proc.poll() is not None:
                raise RuntimeError(f"{self.unit} exited ({self.proc.returncode}):\n{self.logs(30)}")
            time.sleep(0.05)
        raise RuntimeError(f"{self.unit} not ready after {timeout}s:\n{self.logs(30)}")

    def kill_sigkill(self) -> None:
        if self.proc and self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.proc.wait()
        subprocess.run(["systemctl", "--user", "stop", f"{self.unit}.scope"], capture_output=True)

    def cgroup_dir(self) -> Path | None:
        uid = os.getuid()
        p = Path(f"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{self.unit}.scope")
        if p.exists():
            return p
        return None

    def memory_events(self) -> dict[str, int]:
        cg = self.cgroup_dir()
        if cg is None:
            return {}
        try:
            return _read_kv(cg / "memory.events")
        except OSError:
            return {}

    def memory_peak(self) -> int | None:
        cg = self.cgroup_dir()
        if cg is None:
            return None
        try:
            return int((cg / "memory.peak").read_text().strip())
        except OSError:
            return None

    def disk_bytes(self) -> int:
        return sum(f.stat().st_size for f in self.data.rglob("*") if f.is_file())

    def logs(self, n: int = 40) -> str:
        try:
            return "\n".join(self.logf.read_text(errors="replace").splitlines()[-n:])[-4000:]
        except OSError:
            return ""

    def cleanup(self) -> None:
        self.kill_sigkill()
        shutil.rmtree(self.root, ignore_errors=True)


def run_one(engine: str, cap_mib: int, parts: list[tuple[int, int, Path]], out_dir: Path,
            bin_path: Path | None, samples: int, bulk_clients: int, batch: int):
    srv = ScopedServer(engine, cap_mib, PORT, bin_path)
    row = {
        "engine": engine,
        "limit_mib": cap_mib,
        "checkpoints": [],
        "started": datetime.now().isoformat(timespec="seconds"),
        "verified_docs": 0,
    }
    sampler = None
    path = out_dir / f"{engine}-{cap_mib}m.json"
    print(f"==> {engine} @ {cap_mib} MiB", flush=True)
    try:
        row["startup_seconds"] = round(srv.start(ready_timeout=90.0), 3)
        row["env"] = srv.env_used
        cg = srv.cgroup_dir()
        if cg is not None:
            sampler = Sampler(cg, interval=0.1)
            sampler.start()
        conn = loadgen.Conn(PORT, timeout=30)
        mapping = deepcopy(TEXT_MAPPING)
        mapping["settings"]["refresh_interval"] = "-1"
        request(conn, "PUT", f"/{TEXT}", mapping)
        for first, last, part_file in parts:
            phase = {"target_docs": last, "started": time.time()}
            row["checkpoints"].append(phase)
            spec = {
                "type": "bulk", "file": str(part_file), "index": TEXT,
                "batch": batch, "max_docs": last - first, "id_offset": first, "timeout": 30,
            }
            bulk = loadgen.run(PORT, spec, bulk_clients, deadline=time.time() + 180)
            phase["bulk"] = bulk
            request(conn, "POST", f"/{TEXT}/_refresh")
            count = request(conn, "POST", f"/{TEXT}/_search", {"size": 0, "track_total_hits": True})
            phase["count"] = count["hits"]["total"]["value"]
            if phase["count"] != last or bulk["docs"] != last - first:
                row["stop"] = "partial_indexing"
                break
            phase["queries"] = measure_search(conn, samples)
            if sampler is not None:
                phase["resources"] = sampler.window(phase["started"], time.time())
            row["verified_docs"] = last
            path.write_text(json.dumps(row, indent=1))
            q = phase["queries"]
            print(
                f"    {last:>7,} docs | bulk {bulk.get('docs_per_s', 0):>7,.0f}/s | "
                f"match {q['match_title']['p50_ms']:>5.2f}ms | sort {q['sort_price']['p50_ms']:>5.2f}ms | "
                f"agg {q['agg_terms']['p50_ms']:>5.2f}ms | src {q['fetch_source']['p50_ms']:>5.2f}ms",
                flush=True,
            )
        else:
            row["stop"] = "completed"
            row["disk_bytes"] = srv.disk_bytes()
            # Crash recovery test under the exact same memory limit
            if sampler is not None:
                row["pre_crash_memory_events"] = srv.memory_events()
                row["pre_crash_memory_peak_bytes"] = srv.memory_peak()
                sampler.stop()
                row["sampled_resources"] = sampler.window(time.time() - 3600, time.time())
                sampler = None
            srv.kill_sigkill()
            rec_s = srv.start(ready_timeout=90.0)
            conn2 = loadgen.Conn(PORT, timeout=30)
            rec_count = request(conn2, "POST", f"/{TEXT}/_search", {"size": 0, "track_total_hits": True})
            row["recovery"] = {
                "startup_seconds": round(rec_s, 3),
                "count": rec_count["hits"]["total"]["value"],
                "ok": rec_count["hits"]["total"]["value"] == row["verified_docs"],
            }
            print(f"    SIGKILL recovery: {rec_s:.3f}s, count={row['recovery']['count']:,}", flush=True)
    except Exception as exc:
        row["error"] = str(exc)
        row["stop"] = "error"
        row["env"] = srv.env_used
    finally:
        ev = srv.memory_events()
        if ev:
            row["memory_events"] = ev
        pk = srv.memory_peak()
        if pk is not None:
            row["memory_peak_bytes"] = pk
        if sampler is not None:
            sampler.stop()
            row["sampled_resources"] = sampler.window(time.time() - 3600, time.time())
        if row.get("memory_events", {}).get("oom_kill", 0) > 0:
            row["stop"] = "oom_killed"
        if "error" in row:
            row["log_tail"] = srv.logs(25)
        row["finished"] = datetime.now().isoformat(timespec="seconds")
        path.write_text(json.dumps(row, indent=1))
        srv.cleanup()
        anon_mib = (row.get("sampled_resources", {}).get("anon_peak", 0) or 0) / (1 << 20)
        peak_mib = (row.get("pre_crash_memory_peak_bytes") or row.get("memory_peak_bytes") or row.get("sampled_resources", {}).get("mem_peak", 0) or 0) / (1 << 20)
        print(
            f"  -> {row['stop']} | verified={row['verified_docs']:,} | anon_peak={anon_mib:.1f} MiB | cgroup_peak={peak_mib:.1f} MiB",
            flush=True,
        )


def load_parts(parts_dir: Path, max_checkpoint: int) -> list[tuple[int, int, Path]]:
    out = []
    prev = 0
    for stop in CHECKPOINTS:
        if stop > max_checkpoint:
            break
        p = parts_dir / f"{prev}-{stop}.ndjson"
        if not p.exists():
            raise FileNotFoundError(f"missing corpus part {p}")
        out.append((prev, stop, p))
        prev = stop
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engines", nargs="+", choices=("opensearch", "rust", "go"), default=("opensearch", "rust", "go"))
    ap.add_argument("--caps", nargs="+", type=int, choices=CAPS_MIB, default=CAPS_MIB)
    ap.add_argument("--parts-dir", type=Path, default=DEFAULT_CORPUS_PARTS)
    ap.add_argument("--out", type=Path, default=BENCH_DIR / "results" / "lowram-matrix")
    ap.add_argument("--samples", type=int, default=16)
    ap.add_argument("--max-docs", type=int, default=500_000)
    ap.add_argument("--bulk-clients", type=int, default=4)
    ap.add_argument("--batch", type=int, default=2000)
    ap.add_argument("--no-build", action="store_true")
    args = ap.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    parts = load_parts(args.parts_dir, args.max_docs)
    bins: dict[str, Path | None] = {"opensearch": None, "rust": None, "go": None}
    for eng in args.engines:
        if eng in ("rust", "go"):
            if args.no_build:
                bins[eng] = (
                    REPO / "servers" / "rust" / "target-bench" / "release" / "slopensearch"
                    if eng == "rust"
                    else Path.home() / ".cache" / "slopbench" / "native" / "bin" / "slopensearch-go"
                )
            else:
                bins[eng] = build_native(eng)
    (args.out / "run.json").write_text(json.dumps({
        "commit": git_rev(),
        "caps_mib": list(args.caps),
        "engines": list(args.engines),
        "checkpoints": [stop for _, stop, _ in parts],
        "samples": args.samples,
        "bulk_clients": args.bulk_clients,
        "batch": args.batch,
        "swap": False,
    }, indent=1))
    for cap in args.caps:
        for eng in args.engines:
            run_one(eng, cap, parts, args.out, bins[eng], args.samples, args.bulk_clients, args.batch)


if __name__ == "__main__":
    main()
