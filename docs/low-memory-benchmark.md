# Low-Memory Benchmark: 64 to 1024 MiB

Recorded on 2026-12-25. Compares **OpenSearch 3.5.0** (JVM 25.0.2, `-XX:-AlwaysPreTouch`, heap capped at half the container limit) against **SlopenSearch Rust** and **SlopenSearch Go** with immutable disk-backed segments enabled.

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

| Memory Limit | OpenSearch 3.5.0 | SlopenSearch Rust | SlopenSearch Go |
|---:|---|---|---|
| **64 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **25.2 MiB** anon · **52 ms** recovery | **500,000 docs** · **35.8 MiB** anon · **103 ms** recovery |
| **128 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **31.8 MiB** anon · **103 ms** recovery | **500,000 docs** · **53.3 MiB** anon · **102 ms** recovery |
| **256 MiB** | **0 docs** (OOM on startup) | **500,000 docs** · **100.0 MiB** anon · **52 ms** recovery | **500,000 docs** · **118.8 MiB** anon · **103 ms** recovery |
| **512 MiB** | **0 docs** (OOM @ 506.5 MiB anon) | **500,000 docs** · **127.2 MiB** anon · **53 ms** recovery | **500,000 docs** · **126.6 MiB** anon · **103 ms** recovery |
| **1024 MiB** | **500,000 docs** · **722.1 MiB** anon · **30.78 s** recovery | **500,000 docs** · **151.4 MiB** anon · **53 ms** recovery | **500,000 docs** · **134.8 MiB** anon · **52 ms** recovery |

Key takeaways:
- **Works where OpenSearch cannot boot:** OpenSearch fails to index a single document at 64, 128, 256, and 512 MiB (even at 512 MiB with `-Xms256m -Xmx256m`, JVM non-heap + heap hits 506.5 MiB anon and gets OOM-killed on index creation). Both SlopenSearch engines index, search, aggregate, and recover all **500,000 documents** down to **64 MiB**.
- **28× less memory than OpenSearch:** At 64 MiB, SlopenSearch Rust peaks at **25.2 MiB** anonymous RAM (vs OpenSearch's **722.1 MiB** at 1024 MiB — and down **218×** from Rust's previous 5.5 GiB in-memory footprint).
- **~580× faster `SIGKILL` recovery:** Opening immutable disk segments + manifest takes **52–103 ms** for 500,000 documents vs **30.78 s** for OpenSearch at 1024 MiB.

## Query Latency (p50, ms) & Bulk Throughput at 500,000 Documents

| Engine & Limit | Peak Anon | Bulk (docs/s) | `match_title` | `sort_price` | `agg_terms` | `fetch_source` | `SIGKILL` Recovery |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Rust @ 64 MiB** | **25.2 MiB** | 4,811 | **3.59 ms** | **2.25 ms** | **2.32 ms** | 3.78 ms | **0.052 s** |
| **Go @ 64 MiB** | **35.8 MiB** | 5,197 | 6.82 ms | **2.84 ms** | **3.00 ms** | 6.12 ms | **0.103 s** |
| **Rust @ 128 MiB** | **31.8 MiB** | 7,157 | **3.58 ms** | **1.88 ms** | **2.00 ms** | 3.58 ms | **0.103 s** |
| **Go @ 128 MiB** | **53.3 MiB** | 6,990 | 6.66 ms | 5.37 ms | **3.05 ms** | 6.58 ms | **0.102 s** |
| **Rust @ 256 MiB** | 100.0 MiB | 9,737 | 9.16 ms | **2.88 ms** | **4.73 ms** | 7.49 ms | **0.052 s** |
| **Go @ 256 MiB** | 118.8 MiB | 11,799 | 7.77 ms | 3.49 ms | **3.57 ms** | 7.20 ms | **0.103 s** |
| **Rust @ 512 MiB** | 127.2 MiB | 9,468 | 4.54 ms | **1.99 ms** | **2.07 ms** | 3.96 ms | **0.053 s** |
| **Go @ 512 MiB** | 126.6 MiB | 13,451 | 6.34 ms | 4.07 ms | **4.72 ms** | 8.42 ms | **0.103 s** |
| **Rust @ 1024 MiB** | 151.4 MiB | 11,524 | 8.12 ms | 4.50 ms | **4.08 ms** | 5.33 ms | **0.053 s** |
| **Go @ 1024 MiB** | 134.8 MiB | 13,465 | 6.94 ms | 3.52 ms | 5.61 ms | 11.16 ms | **0.052 s** |
| **OpenSearch @ 1024 MiB** | 722.1 MiB | 34,392 | 2.77 ms | 3.40 ms | 4.81 ms | 3.16 ms | 30.776 s |

Notice that even inside a **64 MiB** memory cap (16× less RAM than OpenSearch's minimum viable 1024 MiB), both **Rust** (`2.25 ms` sort, `2.32 ms` agg) and **Go** (`2.84 ms` sort, `3.00 ms` agg) beat OpenSearch at 1024 MiB (`3.40 ms` sort, `4.81 ms` agg).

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
