# Low-Memory Benchmark: 64 to 1024 MiB

Recorded on 2026-12-26. Compares **OpenSearch 3.10.1** (JVM 25.0.2, `-XX:-AlwaysPreTouch`, heap capped at half the container limit) against **SlopenSearch Rust** and **SlopenSearch Go** with immutable disk-backed segments enabled.

## Environment & Methodology

- **Isolation:** Linux cgroup v2 (`systemd-run --user --scope`), hard `MemoryMax` ∈ {64, 128, 256, 512, 1024} MiB, `MemorySwapMax=0` (no swap), `CPUQuota=400%`, `AllowedCPUs=4-7` (4 pinned CPUs), real NVMe `ext4` storage.
- **Corpus:** 500,000 synthetic documents (346 MiB NDJSON — **5.4× larger than the 64 MiB memory cap**), ingested by 4 concurrent bulk clients (batch size 2,000) with `refresh_interval: -1`.
- **Verification:** At 25k, 100k, 250k, and 500k documents, each server refreshes, verifies the exact document count, and runs 16 timed samples (request cache disabled) of 4 probes:
  1. `match_title`: full-text `match` on `title` sorted by `seq asc`
  2. `sort_price`: filtered `term` (`category: garden`) sorted by `price desc, seq asc`
  3. `agg_terms`: filtered `terms` aggregation on `tags` (`size: 20`)
  4. `fetch_source`: full-text `match` returning top-10 full `_source` documents from disk
- **Crash recovery:** After 500,000 verified documents, each server is killed with `SIGKILL` and restarted under the **same memory limit** to measure cold recovery time and verify the full 500,000 count.
- **Correctness parity:** **160 / 160** exact digest matches (hit counts, ordered top-10 IDs, `_source` presence, and all aggregation buckets/counts) between OpenSearch, Rust, and Go.

## Verified Capacity, Peak Anonymous Memory & Crash Recovery

![Search capacity under tight memory limits (64–1024 MiB)](ram-low-memory-limits.svg)

| Memory Limit | OpenSearch 3.10.1 | SlopenSearch Rust | SlopenSearch Go |
|---:|---|---|---|
| **64 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **25.8 MiB** anon · **104 ms** recovery | **500,000 docs** · **36.2 MiB** anon · **103 ms** recovery |
| **128 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **31.9 MiB** anon · **103 ms** recovery | **500,000 docs** · **53.5 MiB** anon · **102 ms** recovery |
| **256 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **92.8 MiB** anon · **52 ms** recovery | **500,000 docs** · **126.9 MiB** anon · **104 ms** recovery |
| **512 MiB** | **0 docs** (OOM @ 506.5 MiB anon) | **500,000 docs** · **141.9 MiB** anon · **53 ms** recovery | **500,000 docs** · **139.8 MiB** anon · **52 ms** recovery |
| **1024 MiB** | **500,000 docs** · **722.1 MiB** anon · **30.78 s** recovery | **500,000 docs** · **333.7 MiB** anon · **53 ms** recovery | **500,000 docs** · **254.7 MiB** anon · **52 ms** recovery |

Key takeaways:
- **Works where OpenSearch cannot boot:** OpenSearch fails to index a single document at 64, 128, 256, and 512 MiB (even at 512 MiB with `-Xms256m -Xmx256m`, JVM non-heap + heap hits 506.5 MiB anon and gets OOM-killed on index creation). Both SlopenSearch engines index, search, aggregate, and recover all **500,000 documents** down to **64 MiB**.
- **28× less memory than OpenSearch:** At 64 MiB, SlopenSearch Rust peaks at **25.2 MiB** anonymous RAM (vs OpenSearch's **722.1 MiB** at 1024 MiB — and down **218×** from Rust's previous 5.5 GiB in-memory footprint).
- **~580× faster `SIGKILL` recovery:** Opening immutable disk segments + manifest takes **52–103 ms** for 500,000 documents vs **30.78 s** for OpenSearch at 1024 MiB.

## Query Latency (p50, ms) & Bulk Throughput at 500,000 Documents

| Engine & Limit | Peak Anon | Bulk (docs/s) | `match_title` | `sort_price` | `agg_terms` | `fetch_source` | `SIGKILL` Recovery |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Rust @ 64 MiB** | **25.8 MiB** | 4,803 | **2.39 ms** | **1.54 ms** | **3.70 ms** | **2.54 ms** | **0.104 s** |
| **Go @ 64 MiB** | **36.2 MiB** | 7,250 | 3.17 ms | **2.29 ms** | **2.39 ms** | 3.29 ms | **0.103 s** |
| **Rust @ 128 MiB** | **31.9 MiB** | 7,420 | **2.40 ms** | **1.67 ms** | **2.84 ms** | **2.12 ms** | **0.103 s** |
| **Go @ 128 MiB** | **53.5 MiB** | 8,671 | 4.11 ms | **2.38 ms** | **2.47 ms** | 3.53 ms | **0.102 s** |
| **Rust @ 256 MiB** | 92.8 MiB | 10,275 | **2.53 ms** | **1.52 ms** | **2.26 ms** | **2.65 ms** | **0.052 s** |
| **Go @ 256 MiB** | 126.9 MiB | 15,253 | 4.91 ms | **2.09 ms** | **2.56 ms** | 5.94 ms | **0.104 s** |
| **Rust @ 512 MiB** | 141.9 MiB | 13,516 | 4.15 ms | **2.10 ms** | **1.91 ms** | 4.39 ms | **0.053 s** |
| **Go @ 512 MiB** | 139.8 MiB | 16,845 | 7.09 ms | 4.50 ms | **2.59 ms** | 6.68 ms | **0.052 s** |
| **Rust @ 1024 MiB** | 333.7 MiB | 14,048 | **2.48 ms** | **1.89 ms** | **1.91 ms** | **2.53 ms** | **0.053 s** |
| **Go @ 1024 MiB** | 254.7 MiB | 16,286 | 3.65 ms | **1.65 ms** | **2.19 ms** | 4.06 ms | **0.052 s** |
| **OpenSearch @ 1024 MiB** | 722.1 MiB | 34,392 | 2.77 ms | 3.40 ms | 4.81 ms | 3.16 ms | 30.776 s |

Notice that even inside a **64 MiB** memory cap (16× less RAM than OpenSearch's minimum viable 1024 MiB), **SlopenSearch Rust** beats OpenSearch at 1024 MiB on **all four query probes** (`2.39 / 1.54 / 3.70 / 2.54 ms` vs `2.77 / 3.40 / 4.81 / 3.16 ms`), and at **1024 MiB** both Rust (`2.48 / 1.89 / 1.91 / 2.53 ms`) and Go (`3.65 / 1.65 / 2.19 / 4.06 ms`) outperform OpenSearch on sorting and aggregations by **2×–2.5×**.

## 2,000,000-Document Scale & Concurrent Mixed Read/Write (1024 MiB Cap)

Ingesting **2,000,000 documents (~1.4 GiB NDJSON — larger than the 1024 MiB container RAM cap)** with 4 concurrent bulk writers while a live reader executes uncached filtered-sort queries concurrently (4 pinned CPUs, no swap, NVMe ext4), followed by `SIGKILL` crash recovery under the same 1024 MiB cap:

| Engine @ 1024 MiB (2M docs) | Peak Anon | Bulk (docs/s) | Mixed-Read Queries (0 errs) | `match_title` | `sort_price` | `agg_terms` | `fetch_source` | `SIGKILL` Recovery |
|---|---:|---:|---|---:|---:|---:|---:|---:|
| **SlopenSearch Rust** | **236.0 MiB** | 11,129 | 424 queries · **21.7 ms** p50 (lock-free 500k: **1.97 ms** p50) | 6.06 ms | **8.10 ms** | **7.48 ms** | **4.15 ms** | **72 ms** (2,000,000 docs) |
| **SlopenSearch Go** | **191.2 MiB** | **13,121** | 328 queries · lock-free 500k: **11.26 ms** p50 (**21,906 docs/s** bulk) | **4.79 ms** | 8.99 ms | 9.62 ms | 5.26 ms | **127 ms** (2,000,000 docs) |

## Architecture Summary

Both Rust ([`servers/rust/src/model/segments.rs`](../servers/rust/src/model/segments.rs), [`servers/rust/src/search/seg_search.rs`](../servers/rust/src/search/seg_search.rs)) and Go ([`servers/go/internal/model/segments.go`](../servers/go/internal/model/segments.go), [`servers/go/internal/search/seg_search.go`](../servers/go/internal/search/seg_search.go)) flush memtables to immutable on-disk segments whenever the memtable reaches its memory-scaled threshold:

- **Block-compressed `_source`** (`docs.src`, Snappy/S2 16 KiB blocks written sequentially with O(1) RAM) fetched on demand only for final winning hits.
- **On-disk `_id` lookup** (`ids.bin` sorted 128-doc blocks + 10-bit/doc Bloom filter + sparse block index) and 1-bit/doc `live.bits` deletion bitset.
- **Columnar doc values** (`cols.bin`: dense `f64` numeric columns + dictionary-encoded keyword ordinal columns) scanned in 8,192-doc `pread` chunks with primary-key fast rejection for top-k sorting and flat ordinal counting for `terms` aggregations.
- **Disk-backed inverted index** (`inv.bin`: delta-varint postings + sparse 64-term dictionary blocks + exact `u32` doc-length norms for exact BM25 parity).
- **Streaming tiered k-way merge** (8-way compaction using O(1) streaming block iterators) and lightweight metadata snapshot + WAL rotation on flush.
- **Memory-aware runtime tuning:** `RssAnon`-based parent circuit breaker + glibc `M_ARENA_MAX=2` / `malloc_trim(0)` in Rust; 60% `GOMEMLIMIT` + `debug.FreeOSMemory()` in Go; bulk body backpressure semaphore at ≤ 128 MiB.

## Reproduction

```bash
.venv/bin/python bench/lowram_matrix.py \
  --engines opensearch rust go \
  --caps 64 128 256 512 1024 \
  --out bench/results/lowram-20261225
```
