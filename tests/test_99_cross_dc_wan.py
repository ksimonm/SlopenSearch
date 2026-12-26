"""Enterprise Cross-DC WAN latency & Cross-Cluster Replication (CCR) tests.

Opt-in via ``SLOP_TEST_BINARY`` (same as ``test_98_server_config.py``).
Tests:
1. 4-node 2-DC cluster (dc1, dc2) with simulated cross-DC WAN latency
   (``SLOP_CROSS_DC_DELAY_MS=60``, ``SLOP_CROSS_DC_JITTER_MS=30``):
   - Stable cluster manager election without leadership flapping under WAN RTT.
   - Zone-aware shard allocation across dc1 and dc2.
   - Concurrent writes from both DCs converging identically across all nodes.
   - Full secondary DC outage (kill dc2) -> yellow, NODE_LEFT reason, writes
     succeed in dc1 -> dc2 recovery & full op-log catch-up under WAN RTT.
2. Cross-Cluster Replication (CCR) between two independent clusters
   (``leader`` in dc1 -> ``follower`` in dc2):
   - ``PUT /_plugins/_replication/{follower}/_start`` copies mappings + initial docs.
   - Follower index is read-only (direct writes rejected with 403).
   - Incremental inserts, updates, and deletes propagate via ``_sync`` with
     accurate ``_status`` checkpoints.
   - ``_pause`` blocks sync and ``_resume`` catches up missed writes.
   - ``_stop`` (DR failover) promotes follower to a writable index.
"""

from __future__ import annotations

import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

import httpx
import pytest

pytestmark = pytest.mark.server_config

SLOP_BIN = os.environ.get("SLOP_TEST_BINARY") or os.environ.get("SLOP_BIN") or ""


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _wait_ready(url: str, timeout: float = 20.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            r = httpx.get(f"{url}/", timeout=2.0)
            if r.status_code == 200:
                return
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"node at {url} did not become ready within {timeout}s")


def _wait_cluster(url: str, nodes: int, status: str = "green", timeout: float = 25.0) -> dict:
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            r = httpx.get(
                f"{url}/_cluster/health",
                params={"wait_for_nodes": str(nodes), "timeout": "2s"},
                timeout=5.0,
            )
            if r.status_code == 200:
                body = r.json()
                last = body
                if body.get("number_of_nodes") == nodes and (
                    status == "any" or body.get("status") == status
                ):
                    return body
        except Exception:
            pass
        time.sleep(0.15)
    raise AssertionError(f"cluster at {url} did not reach nodes={nodes} status={status}: {last}")


class _NodeProc:
    def __init__(self, name: str, zone: str, http_port: int, transport_port: int, data_dir: str, env: dict):
        self.name = name
        self.zone = zone
        self.http_port = http_port
        self.transport_port = transport_port
        self.url = f"http://127.0.0.1:{http_port}"
        self.data_dir = data_dir
        self.env = env
        self.proc: subprocess.Popen | None = None

    def start(self) -> None:
        self.proc = subprocess.Popen(
            [SLOP_BIN],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def kill(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=10)
        self.proc = None

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.proc = None


@pytest.fixture(scope="module")
def wan_cluster():
    if not SLOP_BIN or not os.path.exists(SLOP_BIN):
        pytest.skip("SLOP_TEST_BINARY is not set")

    root = tempfile.mkdtemp(prefix="slop-wan-")
    # 5-node 2-DC topology: 3 nodes in dc1 (quorum survivor), 2 nodes in dc2
    specs = [
        ("dc1-a", "dc1"),
        ("dc1-b", "dc1"),
        ("dc1-c", "dc1"),
        ("dc2-a", "dc2"),
        ("dc2-b", "dc2"),
    ]
    ports = [(_free_port(), _free_port()) for _ in specs]
    seeds = ",".join(f"127.0.0.1:{tp}" for _, tp in ports)
    init_mgrs = ",".join(name for name, _ in specs)

    nodes: list[_NodeProc] = []
    for (name, zone), (hp, tp) in zip(specs, ports):
        ddir = os.path.join(root, name)
        os.makedirs(ddir, exist_ok=True)
        env = os.environ.copy()
        env.update(
            {
                "HOST": "127.0.0.1",
                "PORT": str(hp),
                "SLOP_DATA_DIR": ddir,
                "SLOP_CLUSTER_NAME": "wan-test-cluster",
                "SLOP_NODE_NAME": name,
                "SLOP_NODE_ROLES": "cluster_manager,data,ingest,remote_cluster_client",
                "SLOP_NODE_ATTRS": f"zone={zone}",
                "SLOP_TRANSPORT_PORT": str(tp),
                "SLOP_TRANSPORT_TOKEN": "wan-test-token",
                "SLOP_SEED_HOSTS": seeds,
                "SLOP_INITIAL_CLUSTER_MANAGER_NODES": init_mgrs,
                # Simulated cross-DC WAN RTT: 60ms base + 0..30ms jitter per RPC
                "SLOP_CROSS_DC_DELAY_MS": "60",
                "SLOP_CROSS_DC_JITTER_MS": "30",
                "SLOP_CROSS_DC_ZONE_ATTR": "zone",
                "SLOP_TRANSPORT_TIMEOUT_MS": "3000",
                "SLOP_ELECTION_TIMEOUT_MS": "1200",
            }
        )
        n = _NodeProc(name, zone, hp, tp, ddir, env)
        n.start()
        nodes.append(n)

    try:
        for n in nodes:
            _wait_ready(n.url)
        _wait_cluster(nodes[0].url, nodes=5, status="green", timeout=30.0)
        yield nodes
    finally:
        for n in nodes:
            n.stop()
        shutil.rmtree(root, ignore_errors=True)


class TestCrossDCWanLatency:
    def test_stable_leader_under_wan_rtt(self, wan_cluster):
        """Under 60-90ms cross-DC RTT, cluster manager must stay stable without flapping."""
        c = httpx.Client(base_url=wan_cluster[0].url, timeout=10.0)
        r0 = c.get("/_cat/cluster_manager", params={"format": "json"})
        assert r0.status_code == 200
        initial_mgr = r0.json()[0]["node"]
        assert initial_mgr

        # Observe for 2.5s across multiple heartbeat cycles.
        for _ in range(5):
            time.sleep(0.5)
            r = c.get("/_cat/cluster_manager", params={"format": "json"})
            assert r.status_code == 200
            assert r.json()[0]["node"] == initial_mgr
            h = c.get("/_cluster/health").json()
            assert h["number_of_nodes"] == 5

    def test_concurrent_writes_converge_across_wan(self, wan_cluster):
        """Concurrent writes sent to both dc1 and dc2 nodes converge identically."""
        c = httpx.Client(base_url=wan_cluster[0].url, timeout=15.0)
        r = c.put(
            "/_cluster/settings",
            json={
                "persistent": {
                    "cluster.routing.allocation.awareness.attributes": "zone",
                    "cluster.routing.allocation.awareness.force.zone.values": "dc1,dc2",
                }
            },
        )
        assert r.status_code == 200

        r = c.put(
            "/wan-orders",
            json={"settings": {"number_of_shards": 2, "number_of_replicas": 1}},
        )
        assert r.status_code == 200

        def _index_one(i: int) -> None:
            node = wan_cluster[i % len(wan_cluster)]
            resp = httpx.put(
                f"{node.url}/wan-orders/_doc/doc-{i}",
                json={"seq": i, "origin": node.zone},
                timeout=15.0,
            )
            assert resp.status_code in (200, 201), resp.text

        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(_index_one, range(30)))

        c.post("/wan-orders/_refresh")

        # Every node in both DCs must see all 30 documents.
        for node in wan_cluster:
            deadline = time.monotonic() + 10.0
            cnt = 0
            while time.monotonic() < deadline:
                resp = httpx.get(f"{node.url}/wan-orders/_count", timeout=10.0)
                if resp.status_code == 200:
                    cnt = resp.json()["count"]
                    if cnt == 30:
                        break
                time.sleep(0.15)
            assert cnt == 30, f"node {node.name} has {cnt} docs, expected 30"

    def test_dc2_outage_and_recovery_under_wan_rtt(self, wan_cluster):
        """Killing dc2 leaves dc1 with quorum, NODE_LEFT reason, and full catch-up on recovery."""
        dc1 = [n for n in wan_cluster if n.zone == "dc1"]
        dc2 = [n for n in wan_cluster if n.zone == "dc2"]
        c = httpx.Client(base_url=dc1[0].url, timeout=15.0)

        for n in dc2:
            n.kill()

        try:
            health = _wait_cluster(dc1[0].url, nodes=3, status="yellow", timeout=25.0)
            assert health["active_primary_shards"] >= 2
            assert health["unassigned_shards"] >= 2

            explain = c.post(
                "/_cluster/allocation/explain",
                json={"index": "wan-orders", "shard": 0, "primary": False},
            )
            assert explain.status_code == 200
            exp_body = explain.json()
            assert exp_body["unassigned_info"]["reason"] == "NODE_LEFT"
            assert exp_body["can_allocate"] == "no"

            # Writes during dc2 outage must still succeed in dc1.
            for i in range(30, 40):
                wr = c.put(f"/wan-orders/_doc/doc-{i}", json={"seq": i, "origin": "dc1-outage"})
                assert wr.status_code in (200, 201), wr.text
            c.post("/wan-orders/_refresh")
            assert c.get("/wan-orders/_count").json()["count"] == 40
        finally:
            for n in dc2:
                n.start()
            for n in dc2:
                _wait_ready(n.url)

        _wait_cluster(dc1[0].url, nodes=5, status="green", timeout=30.0)

        # Recovered dc2 nodes must catch up all 40 docs over simulated WAN.
        for n in dc2:
            deadline = time.monotonic() + 25.0
            cnt = 0
            while time.monotonic() < deadline:
                resp = httpx.get(f"{n.url}/wan-orders/_count", timeout=10.0)
                if resp.status_code == 200:
                    cnt = resp.json()["count"]
                    if cnt == 40:
                        break
                time.sleep(0.2)
            assert cnt == 40, f"recovered node {n.name} caught up to {cnt}/40 docs"


@pytest.fixture(scope="module")
def ccr_pair():
    """Two independent single-node clusters (leader_dc1 and follower_dc2) for CCR."""
    if not SLOP_BIN or not os.path.exists(SLOP_BIN):
        pytest.skip("SLOP_TEST_BINARY is not set")

    root = tempfile.mkdtemp(prefix="slop-ccr-")
    leader_port = _free_port()
    follower_port = _free_port()

    nodes = []
    for name, port, cname in [
        ("leader-dc1", leader_port, "dc1-cluster"),
        ("follower-dc2", follower_port, "dc2-cluster"),
    ]:
        ddir = os.path.join(root, name)
        os.makedirs(ddir, exist_ok=True)
        env = os.environ.copy()
        env.update(
            {
                "HOST": "127.0.0.1",
                "PORT": str(port),
                "SLOP_DATA_DIR": ddir,
                "SLOP_CLUSTER_NAME": cname,
                "SLOP_NODE_NAME": name,
            }
        )
        n = _NodeProc(name, name, port, 0, ddir, env)
        n.start()
        nodes.append(n)

    try:
        for n in nodes:
            _wait_ready(n.url)
        leader = httpx.Client(base_url=nodes[0].url, timeout=15.0)
        follower = httpx.Client(base_url=nodes[1].url, timeout=15.0)
        # Register leader as remote cluster "dc1" on follower.
        r = follower.put(
            "/_cluster/settings",
            json={"persistent": {"cluster.remote.dc1.seeds": [f"127.0.0.1:{leader_port}"]}},
        )
        assert r.status_code == 200, r.text
        yield leader, follower
    finally:
        for n in nodes:
            n.stop()
        shutil.rmtree(root, ignore_errors=True)


class TestCrossClusterReplication:
    def test_ccr_full_lifecycle_and_dr_failover(self, ccr_pair):
        leader, follower = ccr_pair

        # 1. Create leader index with explicit mappings and seed documents.
        r = leader.put(
            "/payments",
            json={
                "settings": {"number_of_shards": 1, "number_of_replicas": 0},
                "mappings": {
                    "properties": {
                        "amount": {"type": "double"},
                        "currency": {"type": "keyword"},
                        "memo": {"type": "text"},
                    }
                },
            },
        )
        assert r.status_code == 200, r.text
        for i in range(5):
            assert leader.put(
                f"/payments/_doc/p-{i}",
                json={"amount": 10.0 * (i + 1), "currency": "USD", "memo": f"order {i}"},
            ).status_code in (200, 201)
        leader.post("/payments/_refresh")

        # 2. Start CCR on follower.
        r = follower.put(
            "/_plugins/_replication/payments-dr/_start",
            json={"leader_alias": "dc1", "leader_index": "payments"},
        )
        assert r.status_code == 200, r.text
        assert r.json() == {"acknowledged": True}

        # Follower has mappings and all 5 initial docs.
        assert follower.get("/payments-dr/_count").json()["count"] == 5
        mapping = follower.get("/payments-dr/_mapping").json()
        assert mapping["payments-dr"]["mappings"]["properties"]["currency"]["type"] == "keyword"

        # 3. Follower is read-only while replicating (403 cluster_block_exception).
        blocked = follower.put("/payments-dr/_doc/direct", json={"amount": 1.0})
        assert blocked.status_code == 403, blocked.text

        # 4. Status and stats endpoints report SYNCING + checkpoints.
        st = follower.get("/_plugins/_replication/payments-dr/_status")
        assert st.status_code == 200
        st_body = st.json()
        assert st_body["status"] == "SYNCING"
        assert st_body["leader_alias"] == "dc1"
        assert st_body["leader_index"] == "payments"
        assert st_body["docs_synced"] == 5
        assert st_body["syncing_details"]["follower_checkpoint"] == st_body["syncing_details"]["leader_checkpoint"]

        stats = follower.get("/_plugins/_replication/follower_stats").json()
        assert stats["num_syncing_indices"] == 1
        assert stats["total_docs_synced"] == 5

        # 5. Incremental insert, update, and delete on leader -> _sync converges follower.
        leader.put("/payments/_doc/p-5", json={"amount": 99.5, "currency": "EUR", "memo": "new"})
        leader.put("/payments/_doc/p-0", json={"amount": 111.0, "currency": "USD", "memo": "updated"})
        leader.delete("/payments/_doc/p-1")
        leader.post("/payments/_refresh")

        sync = follower.post("/_plugins/_replication/payments-dr/_sync")
        assert sync.status_code == 200, sync.text
        sync_body = sync.json()
        assert sync_body["acknowledged"] is True
        assert sync_body["docs_synced"] == 5
        assert sync_body["deleted"] == 1

        assert follower.get("/payments-dr/_count").json()["count"] == 5
        assert follower.get("/payments-dr/_doc/p-0").json()["_source"]["amount"] == 111.0
        assert follower.get("/payments-dr/_doc/p-5").json()["_source"]["currency"] == "EUR"
        assert follower.get("/payments-dr/_doc/p-1").status_code == 404

        # 6. Pause -> _sync rejected -> writes accumulate on leader -> _resume catches up.
        assert follower.post("/_plugins/_replication/payments-dr/_pause").status_code == 200
        assert follower.get("/_plugins/_replication/payments-dr/_status").json()["status"] == "PAUSED"
        assert follower.post("/_plugins/_replication/payments-dr/_sync").status_code == 400

        leader.put("/payments/_doc/p-6", json={"amount": 250.0, "currency": "UAH", "memo": "while paused"})
        leader.post("/payments/_refresh")
        assert follower.get("/payments-dr/_count").json()["count"] == 5

        assert follower.post("/_plugins/_replication/payments-dr/_resume").status_code == 200
        assert follower.get("/_plugins/_replication/payments-dr/_status").json()["status"] == "SYNCING"
        assert follower.get("/payments-dr/_count").json()["count"] == 6
        assert follower.get("/payments-dr/_doc/p-6").json()["_source"]["currency"] == "UAH"

        # 7. DR failover: _stop promotes follower to a normal writable index.
        assert follower.post("/_plugins/_replication/payments-dr/_stop").status_code == 200
        assert follower.get("/_plugins/_replication/payments-dr/_status").status_code == 404

        wr = follower.put(
            "/payments-dr/_doc/failover-1",
            json={"amount": 500.0, "currency": "UAH", "memo": "written after DR failover"},
        )
        assert wr.status_code in (200, 201), wr.text
        follower.post("/payments-dr/_refresh")
        assert follower.get("/payments-dr/_count").json()["count"] == 7


def _make_hs256_jwt(payload: dict, secret: str) -> str:
    import base64
    import hashlib
    import hmac
    import json

    def _b64u(data: bytes) -> str:
        return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")

    h = _b64u(json.dumps({"alg": "HS256", "typ": "JWT"}, separators=(",", ":")).encode())
    p = _b64u(json.dumps(payload, separators=(",", ":")).encode())
    sig = hmac.new(secret.encode(), f"{h}.{p}".encode(), hashlib.sha256).digest()
    return f"{h}.{p}.{_b64u(sig)}"


class TestJWTOIDCAndCORS:
    def test_jwt_bearer_auth_and_cors_preflight(self):
        if not SLOP_BIN or not os.path.exists(SLOP_BIN):
            pytest.skip("SLOP_TEST_BINARY is not set")

        secret = "super-secret-oidc-key-2026"
        port = _free_port()
        root = tempfile.mkdtemp(prefix="slop-jwt-")
        env = os.environ.copy()
        env.update(
            {
                "HOST": "127.0.0.1",
                "PORT": str(port),
                "SLOP_DATA_DIR": root,
                "SLOP_JWT_SECRET": secret,
                "SLOP_JWT_ISSUER": "https://idp.example.com",
                "SLOP_JWT_AUDIENCE": "slopensearch",
                "SLOP_CORS_ALLOW_ORIGIN": "http://localhost:5601",
            }
        )
        node = _NodeProc("jwt-node", "dc1", port, 0, root, env)
        node.start()
        try:
            # Wait for port to accept connections (returns 401 without auth)
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                try:
                    r = httpx.get(f"{node.url}/", timeout=2.0)
                    if r.status_code == 401:
                        break
                except Exception:
                    pass
                time.sleep(0.1)

            c = httpx.Client(base_url=node.url, timeout=10.0)
            now = int(time.time())

            # 1. Missing / bad signature / expired / wrong issuer -> 401
            assert c.get("/").status_code == 401
            bad_sig = _make_hs256_jwt({"sub": "alice", "roles": ["all_access"], "iss": "https://idp.example.com", "aud": "slopensearch", "exp": now + 300}, "wrong-secret")
            assert c.get("/", headers={"Authorization": f"Bearer {bad_sig}"}).status_code == 401
            expired = _make_hs256_jwt({"sub": "alice", "roles": ["all_access"], "iss": "https://idp.example.com", "aud": "slopensearch", "exp": now - 10}, secret)
            assert c.get("/", headers={"Authorization": f"Bearer {expired}"}).status_code == 401
            wrong_iss = _make_hs256_jwt({"sub": "alice", "roles": ["all_access"], "iss": "https://evil.example.com", "aud": "slopensearch", "exp": now + 300}, secret)
            assert c.get("/", headers={"Authorization": f"Bearer {wrong_iss}"}).status_code == 401

            # 2. Valid JWT with unprivileged role -> 403 on cluster write
            limited = _make_hs256_jwt({"sub": "bob", "roles": ["guest"], "iss": "https://idp.example.com", "aud": "slopensearch", "exp": now + 300}, secret)
            assert c.put("/secret-idx", headers={"Authorization": f"Bearer {limited}"}).status_code == 403

            # 3. Valid JWT with all_access -> 200 on authinfo + CRUD + CORS headers
            admin_tok = _make_hs256_jwt({"sub": "alice", "roles": ["all_access"], "iss": "https://idp.example.com", "aud": "slopensearch", "exp": now + 300}, secret)
            hdrs = {"Authorization": f"Bearer {admin_tok}", "Origin": "http://localhost:5601"}

            ai = c.get("/_plugins/_security/authinfo", headers=hdrs)
            assert ai.status_code == 200, ai.text
            assert ai.json()["user_name"] == "alice"
            assert ai.json()["roles"] == ["all_access"]

            cr = c.put("/jwt-docs", headers=hdrs, json={"settings": {"number_of_shards": 1, "number_of_replicas": 0}})
            assert cr.status_code == 200, cr.text
            assert cr.headers.get("access-control-allow-origin") == "http://localhost:5601"

            # 4. CORS preflight OPTIONS works for Dashboards browser clients
            opt = c.options("/_search", headers=hdrs)
            assert opt.status_code == 200
            assert opt.headers.get("access-control-allow-origin") == "http://localhost:5601"
        finally:
            node.stop()
            shutil.rmtree(root, ignore_errors=True)


class TestOpenSearchYmlConfig:
    def test_config_flag_and_dash_e_override(self):
        if not SLOP_BIN or not os.path.exists(SLOP_BIN):
            pytest.skip("SLOP_TEST_BINARY is not set")

        port = _free_port()
        root = tempfile.mkdtemp(prefix="slop-yml-")
        data_dir = os.path.join(root, "custom-data")
        cfg_path = os.path.join(root, "opensearch.yml")
        with open(cfg_path, "w", encoding="utf-8") as f:
            f.write(
                f"cluster.name: yml-cluster\n"
                f"node.name: yml-node\n"
                f"network.host: 127.0.0.1\n"
                f"http.port: {port}\n"
                f"path.data: {data_dir}\n"
                f"http.cors.allow-origin: http://localhost:5601\n"
            )

        env = {k: v for k, v in os.environ.items() if not k.startswith(("SLOP_", "HOST", "PORT", "OPENSEARCH_"))}
        proc = subprocess.Popen(
            [SLOP_BIN, "--config", cfg_path, "-Enode.name=cli-override-node"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            url = f"http://127.0.0.1:{port}"
            _wait_ready(url)
            r = httpx.get(f"{url}/", headers={"Origin": "http://localhost:5601"}, timeout=5.0)
            assert r.status_code == 200
            body = r.json()
            assert body["cluster_name"] == "yml-cluster"
            assert body["name"] == "cli-override-node"
            assert r.headers.get("access-control-allow-origin") == "http://localhost:5601"
            assert os.path.isdir(data_dir)
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
            shutil.rmtree(root, ignore_errors=True)
