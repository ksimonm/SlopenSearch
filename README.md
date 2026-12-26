<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo/logo-dark.svg">
    <img src="docs/logo/logo-light.svg" alt="SlopenSearch" width="480">
  </picture>
</p>

<p align="center"><b>An experimental, OpenSearch 3.10–compatible search server.</b><br>
Same REST API, same responses, same errors — faster and leaner, in a single small binary with no JVM.</p>

---

> [!NOTE]
> SlopenSearch is under active development and not production-ready yet. See the
> [single-node deployment guide](docs/single-node.md) for HTTPS, authentication and crash recovery,
> and [ROADMAP.md](ROADMAP.md) for remaining work.

SlopenSearch speaks the **OpenSearch 3.10 REST API** closely enough that existing clients do not
notice the difference. It ships two independent implementations — **Go** and **Rust** — verified
against the same black-box compatibility suite and benchmarked against OpenSearch 3.10.1.

- **Compatibility first.** ~8,300 black-box REST tests verified against OpenSearch 3.10.1 (Lucene
  10.6.0) pin down status codes, error types, response shapes, Painless/expression semantics,
  Hybrid Search (BM25 + k-NN with RRF & normalization pipelines), `/_snapshot` (`fs` and S3-compatible
  AWS SigV4 backup/restore), ISM lifecycle policies (`/_plugins/_ism`), SQL & PPL (`/_plugins/_sql`,
  `/_plugins/_ppl`), and Prometheus `/_metrics`.
- **Faster than OpenSearch.** Both binaries run without a JVM, start in ~100 ms, use a fraction of
  the memory, and outperform OpenSearch 3.10.1 across indexing, search, aggregations, sorting,
  scripting, and k-NN.
- **Ready to deploy.** Includes a multi-node [Helm chart](charts/slopensearch/Chart.yaml) with
  Prometheus `ServiceMonitor`, a 1-command [Fluent Bit → SlopenSearch → Grafana stack](examples/logging-stack/docker-compose.yaml),
  and a [Hybrid Search RAG demo](examples/rag-hybrid-search/demo.py).

## Status

Verified on 2026-12-26 against OpenSearch 3.10.1 (Lucene 10.6.0):

| Test suite | Go | Rust |
|---|---:|---:|
| Single-node REST, 4 parallel workers | 8,300 passed | 8,300 passed |
| Crash recovery with `SIGKILL` (`test_95`) | 31 passed | 31 passed |
| Multi-node cluster & shard routing (`test_96`) | 148 passed | 148 passed |
| Cross-DC & Cross-Cluster Search (`test_97`) | 147 passed | 147 passed |
| Server config, TLS, auth & storage faults (`test_98`) | 10 passed | 10 passed |
| OpenSearch Dashboards 3.9.0 UI & API E2E ([spec](docs/dashboards-compatibility.md)) | 100 / 100 passed | 100 / 100 passed |

### Disk-backed aggregations at 1,000,000 docs (256 MiB limit, NVMe)

Streaming `terms`, `cardinality` (50k unique keywords), `histogram`, and `stats` directly over
immutable disk segments without decompressing `_source`:

| Metric | SlopenSearch Go | SlopenSearch Rust |
|---|---:|---:|
| Bulk index 1,000,000 docs | 27.35 s (36,558 docs/s) | 29.61 s (33,777 docs/s) |
| Steady-state RSS | **29.1 MiB** | **38.3 MiB** |
| `terms` (`region`) | 1.16 ms | **0.95 ms** |
| `cardinality` (50k unique `user_id`) | 1.44 ms | **0.90 ms** |
| `histogram` (`amount`, interval 100) | **0.71 ms** | 1.03 ms |
| `stats` (`amount`) | **0.73 ms** | 1.04 ms |

Both servers persist state to disk by default (`SLOP_DATA_DIR`, default `./data`) with crash-safe
WAL + snapshots and survive `SIGKILL`; pass `SLOP_IN_MEMORY=true` for ephemeral in-memory runs.

### Recent compatibility improvements

Andy Wick (`@awick`) contributed these fixes to both servers.

- Legacy index templates keep their mappings isolated from changes to individual indices. They
  preserve list-valued settings, and `GET /_template` returns nested settings. [PR #6](https://github.com/ksimonm/SlopenSearch/pull/6)
- Mappings accept string booleans and handle root `enabled`, dotted field names and `copy_to`
  targets, and dynamic templates without an explicit type. [PR #7](https://github.com/ksimonm/SlopenSearch/pull/7)
- Cross-index aggregations use each document's own index and mapping. Histogram buckets count each
  document once, IP ties sort by address, and text fields without fielddata fail only the affected
  shards when partial results are allowed. [PR #8](https://github.com/ksimonm/SlopenSearch/pull/8)

## Performance

### Memory around 32 GiB & 34 GiB payload

![Two charts showing Java reference storage growing from 4 MB to 8 MB per million references between 31 and 32 GiB of heap, and anonymous memory during a 34 GiB document load reaching 2.47 GiB in OpenSearch, 0.31 GiB in Go, and 0.044 GiB in Rust with disk-backed segments.](docs/ram-32-gib.svg)

OpenSearch 3.10.1's bundled HotSpot switched off compressed object references at a 32 GiB heap
with its default 8-byte alignment. The node also started with a 36 GiB heap and used 37.1 GiB
of anonymous memory with heap pre-touch enabled under a 48 GiB container limit. With the same
JVM settings and a 32 GiB container limit, Docker recorded an OOM kill during startup.

The load test fed each server **34 GiB** of compressible, unindexed `_source` payload
(34,816 × 1 MiB documents) under a 48 GiB limit, using four CPUs, disk persistence enabled, and no
swap. With disk-backed segments and byte-bounded memtable flushing, anonymous memory stayed flat
instead of growing with corpus size: **0.044 GiB (44.7 MiB) peak in Rust** (**56× lower** than
OpenSearch's **2.47 GiB**), **0.31 GiB (315 MiB) peak in Go** (**8× lower** than OpenSearch, and
3.5 MiB compressed on disk). All three acknowledged 34,816 writes and returned the exact full count
after refresh (**0.48 ms** in Rust, **0.55 ms** in Go).

### Search capacity under tight memory limits (64–1024 MiB)

![Search capacity under tight memory limits from 64 to 1024 MiB. OpenSearch 3.10.1 fails with OOM at 64, 128, 256, and 512 MiB, while both SlopenSearch Go and Rust verify all 500,000 documents at every limit starting at 64 MiB.](docs/ram-low-memory-limits.svg)

With immutable disk-backed segments (block-compressed `_source`, columnar doc values, delta-varint
disk postings, Bloom-filtered `_id` lookup, and streaming k-way merge), both **SlopenSearch Rust**
and **SlopenSearch Go** index, search, aggregate, and survive `SIGKILL` crash recovery on a
**500,000-document corpus (346 MiB NDJSON — 5.4× larger than RAM)** inside a hard **64 MiB**
cgroup v2 limit (4 pinned CPUs, no swap, real NVMe disk) — where OpenSearch cannot even boot until
1024 MiB:

| Memory Limit | OpenSearch 3.10.1 | SlopenSearch Rust | SlopenSearch Go |
|---:|---|---|---|
| **64 MiB** | ❌ **0 docs** (OOM) | ✅ **500,000 docs** · **25.8 MiB** anon · `2.39 / 1.54 / 3.70 ms` · **104 ms** recovery | ✅ **500,000 docs** · **36.2 MiB** anon · `3.17 / 2.29 / 2.39 ms` · **103 ms** recovery |
| **128 MiB** | ❌ **0 docs** (OOM) | ✅ **500,000 docs** · **31.9 MiB** anon · `2.40 / 1.67 / 2.84 ms` · **103 ms** recovery | ✅ **500,000 docs** · **53.5 MiB** anon · `4.11 / 2.38 / 2.47 ms` · **102 ms** recovery |
| **256 MiB** | ❌ **0 docs** (OOM) | ✅ **500,000 docs** · **92.8 MiB** anon · `2.53 / 1.52 / 2.26 ms` · **52 ms** recovery | ✅ **500,000 docs** · **126.9 MiB** anon · `4.91 / 2.09 / 2.56 ms` · **104 ms** recovery |
| **512 MiB** | ❌ **0 docs** (OOM @ 507 MiB) | ✅ **500,000 docs** · **141.9 MiB** anon · `4.15 / 2.10 / 1.91 ms` · **53 ms** recovery | ✅ **500,000 docs** · **139.8 MiB** anon · `7.09 / 4.50 / 2.59 ms` · **52 ms** recovery |
| **1024 MiB** | ✅ **500,000 docs** · **722.1 MiB** anon · `2.77 / 3.40 / 4.81 ms` · **30.8 s** recovery | ✅ **500,000 docs** · **333.7 MiB** anon · `2.48 / 1.89 / 1.91 ms` · **53 ms** recovery | ✅ **500,000 docs** · **254.7 MiB** anon · `3.65 / 1.65 / 2.19 ms` · **52 ms** recovery |

Latencies are p50 (`match_title` / `sort_price` / `agg_terms`) at 500,000 documents; **160 / 160**
query and aggregation digests matched OpenSearch identically. Even at **64 MiB**, SlopenSearch Rust
beats OpenSearch at 1024 MiB across all four query probes (`2.39 / 1.54 / 3.70 / 2.54 ms` vs
`2.77 / 3.40 / 4.81 / 3.16 ms`), with **28× lower** anonymous memory and **~300–580× faster**
`SIGKILL` crash recovery. At **2,000,000 documents (~1.4 GiB NDJSON)** inside a **1024 MiB** cap
with concurrent mixed reads during bulk writes, Rust peaks at **236.0 MiB** anon (`6.06 / 8.10 / 7.48 ms` p50, **72 ms** `SIGKILL` recovery) and Go peaks at **191.2 MiB** anon (`4.79 / 8.99 / 9.62 ms` p50, **127 ms** `SIGKILL` recovery). Full report and reproduction script:
[docs/low-memory-benchmark.md](docs/low-memory-benchmark.md) (`bench/lowram_matrix.py`). Previous
in-memory 1–64 GiB baseline: [docs/disk-backed-search.md](docs/disk-backed-search.md#hard-limits-from-1-to-64-gib).

### GeoNames 120k vs OpenSearch 3.10.1

Reference OpenSearch 3.10.1 (OSB `geonames` `sample`, 120,000 docs, 4 pinned CPUs, 12 GiB JVM heap)
compared with current native release builds of Go and Rust (2026-12-17, 4 pinned CPUs, durable WAL,
8 bulk clients × 5,000 docs). Values are median latency in **ms** (`> 1×` means faster than
OpenSearch; `Rust vs Go < 1×` favors Go).

| Operation | OpenSearch 3.10.1 | Rust | Go | Rust vs OS | Go vs OS |
|---|---:|---:|---:|---:|---:|
| `index-append` (5k batch) | 2,825 | 1,263 | 958 | **2.24×** | **2.95×** |
| `index-stats` | 10.73 | 1.34 | 0.74 | **8.02×** | **14.56×** |
| `node-stats` | 13.06 | 1.74 | 1.62 | **7.50×** | **8.08×** |
| `match-all` | 21.56 | 0.72 | 0.60 | **29.86×** | **36.23×** |
| `term` | 13.42 | 0.43 | 0.42 | **30.93×** | **31.83×** |
| `phrase` | 28.29 | 0.62 | 0.50 | **45.85×** | **56.87×** |
| `country_agg_uncached` | 11.82 | 10.61 | 1.79 | **1.11×** | **6.60×** |
| `country_agg_cached` | 5.64 | 0.56 | 0.43 | **10.02×** | **12.98×** |
| `scroll` (25 × 1,000 hits) | 281 | 385 | 239 | 0.73× | **1.17×** |
| `expression` | 10.48 | 6.36 | 4.11 | **1.65×** | **2.55×** |
| `painless_static` | 12.19 | 4.92 | 3.48 | **2.48×** | **3.50×** |
| `painless_dynamic` | 9.28 | 4.79 | 3.16 | **1.94×** | **2.94×** |
| `decay_geo_gauss_function_score` | 11.95 | 6.30 | 5.44 | **1.90×** | **2.20×** |
| `decay_geo_gauss_script_score` | 10.81 | 7.52 | 7.16 | **1.44×** | **1.51×** |
| `field_value_function_score` | 6.61 | 3.71 | 2.51 | **1.78×** | **2.63×** |
| `field_value_script_score` | 9.30 | 4.95 | 2.95 | **1.88×** | **3.15×** |
| `large_terms` (45,587 terms) | 95.36 | 24.09 | 20.71 | **3.96×** | **4.60×** |
| `large_filtered_terms` | 69.01 | 19.07 | 18.06 | **3.62×** | **3.82×** |
| `large_prohibited_terms` | 57.92 | 25.36 | 29.82 | **2.28×** | **1.94×** |
| `desc_sort_population` | 7.92 | 2.52 | 2.24 | **3.15×** | **3.53×** |
| `asc_sort_population` | 4.37 | 1.98 | 2.76 | **2.20×** | **1.58×** |
| `asc_sort_with_after_population` | 4.88 | 2.62 | 1.85 | **1.86×** | **2.64×** |
| `desc_sort_geonameid` | 8.18 | 2.74 | 3.40 | **2.99×** | **2.41×** |
| `desc_sort_with_after_geonameid` | 8.44 | 3.71 | 3.88 | **2.28×** | **2.18×** |
| `asc_sort_geonameid` | 7.21 | 2.21 | 2.22 | **3.26×** | **3.25×** |
| `asc_sort_with_after_geonameid` | 6.09 | 2.42 | 2.45 | **2.52×** | **2.49×** |
| `numeric-term-cardinality-agg-high` | 112 | 82.75 | 65.44 | **1.35×** | **1.71×** |

- **Indexing throughput (120k GeoNames):** Go **39,510 docs/s**, Rust **24,677 docs/s**, OpenSearch **8,274 docs/s** (4 GiB heap OpenSearch: 36,135 docs/s). Go beats OpenSearch on **27 / 27** operations; Rust beats OpenSearch on **26 / 27**.
- **Idle memory:** at 120k docs — Go **1.03 GiB**, Rust **1.64 GiB**, OpenSearch **12.71 GiB** (4.61 GiB with 4 GiB heap); at 1M docs — Go **7.48 GiB**, OpenSearch **12.75 GiB**, Rust **13.03 GiB**.

### Synthetic 100k + k-NN 20k × 128d (Go vs Rust)

`bench/run.py --size small` (100,000 text docs + 20,000 × 128d vectors, 4 search / 8 write clients,
durable WAL, 10/10 totals & aggs parity, `recall@10 = 1.000` for both servers):

| Workload | Go | Go p50 / p99 (ms) | Rust | Rust p50 / p99 (ms) |
|---|---:|---:|---:|---:|
| `index_text` (100k) | 27,183 docs/s | 186.5 / 1,528.5 | 26,101 docs/s | 261.3 / 695.4 |
| `index_vectors` (20k × 128d) | 28,595 docs/s | 97.8 / 212.7 | 29,984 docs/s | 124.5 / 163.9 |
| `match` | 12,550/s | 0.29 / 0.74 | 7,364/s | 0.49 / 1.15 |
| `match_frequent` | 8,127/s | 0.45 / 1.14 | 1,243/s | 3.03 / 6.51 |
| `multi_match` | 6,325/s | 0.55 / 1.78 | 4,423/s | 0.77 / 2.39 |
| `bool` | 3,937/s | 0.82 / 3.94 | 1,257/s | 2.97 / 5.31 |
| `filter_term_range` | 10,115/s | 0.37 / 0.75 | 3,127/s | 1.05 / 3.78 |
| `geo_distance` | 7,972/s | 0.45 / 1.14 | 4,120/s | 0.91 / 1.84 |
| `sort_date` | 6,820/s | 0.53 / 1.27 | 4,255/s | 0.84 / 2.09 |
| `agg_terms` | 23,761/s | 0.15 / 0.35 | 19,633/s | 0.19 / 0.41 |
| `agg_metrics` | 22,492/s | 0.16 / 0.41 | 14,060/s | 0.19 / 0.51 |
| `highlight` | 4,879/s | 0.72 / 1.84 | 2,224/s | 1.52 / 5.85 |
| `deep_from` (`from=5000`) | 960/s | 3.76 / 9.49 | 706/s | 5.42 / 11.06 |
| `knn` (`recall@10 = 1.000`) | 1,860/s | 2.06 / 3.63 | 2,754/s | 1.38 / 2.33 |
| `knn_filter` (`recall@10 = 1.000`) | 2,977/s | 1.27 / 2.45 | 4,661/s | 0.77 / 1.66 |
| `update_single` | 1,949/s | 4.00 / 5.42 | 744/s | 4.69 / 12.82 |
| `delete_single` | 1,963/s | 4.01 / 5.55 | 1,600/s | 4.93 / 9.69 |
| `delete_by_query` | 33.7/s | 7.69 / 122.7 | 39.4/s | 17.94 / 57.14 |
| First query after restart | — | 1.3 ms | — | 8.4 ms |
| Idle memory after index | — | 705 MiB | — | 1,586 MiB |

Full benchmark methodology, reproduction commands and historical runs live in
[bench/README.md](bench/README.md) and [`bench/history.jsonl`](bench/history.jsonl).
Architecture notes: [docs/engine-design.md](docs/engine-design.md).

### Rust indexed queries and sorted pagination

On 2026-12-18, a single HTTP client alternated requests between Rust release builds `ce3f84a`
and `2ce5dfe` on an Intel Core i7-11850H with four pinned CPUs per server. Both builds indexed
the same 50,000 synthetic documents. Each query requested 10 hits and exact totals with source
retrieval and request caching disabled. Both builds returned identical `hits` objects across all
72 query variants.

| Workload | Baseline p50 (ms) | Optimized p50 (ms) | Latency reduction |
|---|---:|---:|---:|
| `match` on a frequent term | 1.319 | 1.039 | 21.2% |
| `multi_match` across title and body | 0.626 | 0.509 | 18.8% |
| Tag `term` and date `range` filters | 0.852 | 0.546 | 36.0% |
| Standalone date `range` | 6.093 | 0.763 | 87.5% |
| Ascending `seq` sort with `from: 5000` and `track_scores: true` | 19.176 | 1.456 | 92.4% |
| Ascending `seq` sort with `search_after: [7000]` and `track_scores: true` | 45.186 | 1.305 | 97.1% |

The optimized build passed all 17 Rust unit tests. Both builds passed 7,226 single-node REST
tests and reproduced the same five failures in numeric `term` queries and required bulk routing.

## Quick start

With Docker:

```bash
make go-up                 # Go server on http://localhost:9291
curl localhost:9291
make go-test               # run the compatibility suite against Go
make down
```

Or run natively without Docker:

```bash
make go-dev                # Go server on http://127.0.0.1:9200
make rust-dev              # Rust server on http://127.0.0.1:9200
```

Same targets exist for Rust (`make rust-up`, `make rust-test`) and the reference OpenSearch
(`make ref-up`, `:9290`). Run `make help` for the full list.

## Try It on Your Workload (Help Us Find Gaps)

The fastest way to help this project is to point your existing OpenSearch/Elasticsearch test suite,
client, or Dashboards at SlopenSearch and see what breaks:

```bash
# Build & run a ~26 MB container on port 9200 (no JVM, starts in ~100 ms)
docker build -t slopensearch .
docker run --rm -p 9200:9200 -e SLOP_IN_MEMORY=true slopensearch

# Or build the Rust server image:
docker build --target rust -t slopensearch:rust .
```

If any query, mapping, aggregation, or client call behaves differently from OpenSearch 3.10:
[open a Compatibility Gap issue](https://github.com/ksimonm/SlopenSearch/issues/new?template=compatibility.yml)
with the failing `curl` (or query JSON). Every confirmed mismatch gets added to the black-box
regression suite and fixed in both Go and Rust.

## Developing & Testing

Go and Rust share nothing except the test suite — you only need the toolchain for the server you
work on (or Docker).

| Task | Go | Rust |
|---|---|---|
| Implementation docs | [`servers/go`](servers/go/README.md) | [`servers/rust`](servers/rust/README.md) |
| Full suite (4 workers) | `make go-test` | `make rust-test` |
| One area / file | `make go-test ARGS="-m aggs"` | `make rust-test ARGS=tests/test_72_knn.py` |
| Pass rate by area | `make go-score` | `make rust-score` |
| Inspect OpenSearch reference | `make ref-show T=<test_name>` | `make ref-show T=<test_name>` |

Every test's exact HTTP exchange against OpenSearch 3.10.1 is recorded in `tests/reference/*.jsonl`,
so you can develop and debug without running OpenSearch locally. To add a test, verify it against
`make ref-test` and record it with `make ref-record`.

### Test coverage

- **Core APIs:** cluster & `_cat/*` (`test_01`), index admin / aliases / templates / rollover / data streams / reindex (`test_11`), documents / `_bulk` / `_update` / by-query (`test_21`, `test_23`, `test_63`), ingest & search pipelines (`test_22`).
- **Search & Analytics:** full-text (`test_31`), term/bool/geo/nested/join/function_score (`test_32`), sort/scroll/PIT/highlight/collapse/rescore/msearch (`test_33`), aggregations (`test_41`, `test_42`), Painless/expressions/mustache (`test_43`), suggesters (`test_50`), analysis & i18n (`test_51`, `test_80`), field types & k-NN (`test_71`, `test_72`).
- **Parity & Reliability:** error/number/regex/timezone/CBOR/YAML parity (`test_34`–`test_39`), concurrency (`test_61`), async tasks & HTTP (`test_62`), `SIGKILL` persistence (`test_95`), multi-node (`test_96`), cross-DC & CCS (`test_97`), TLS/auth/config (`test_98`).

## Layout

```text
servers/go/            Go server implementation
servers/rust/          Rust server implementation
tests/                 OpenSearch 3.10 compatibility test suite + recorded references
bench/                 OSB & synthetic benchmarks, scorecard, history.jsonl
docs/                  Engine design, single-node deployment guide, logo
scripts/               Scorecard and reference-recording helpers
compose.yaml           Docker Compose setup (ref OpenSearch, Go, Rust, test runner)
Makefile               Developer entrypoints (`make help`)
```

## Ports

| Port | Service | Override in `.env` |
|---|---|---|
| 9290 | Reference OpenSearch | `OPENSEARCH_PORT` |
| 9291 | SlopenSearch (Go) | `GO_PORT` |
| 9292 | SlopenSearch (Rust) | `RUST_PORT` |

Native binaries listen on `127.0.0.1:9200` by default (`HOST` and `PORT` env vars override).

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

Licensed under [Apache License 2.0](LICENSE). SlopenSearch is an independent project and is not
affiliated with, endorsed by, or sponsored by the OpenSearch Project or the Linux Foundation.
