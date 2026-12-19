# Disk-backed search for Go and Rust

Recorded on 2026-12-19. The goal is to index, recover, and search a corpus larger than RAM, from a 1 GiB container to a 64 GiB container. A node with 4 GiB of RAM and a 100 TB disk is the motivating scenario. Single-node capacity and query latency at that scale still need measurement.

## What we learned

Both SlopenSearch engines keep the working corpus in RAM, including document sources, indexed values, and search structures. WAL and snapshots persist data on disk and restore it into RAM on restart. With `SLOP_IN_MEMORY=true`, the engines run without persistence. OpenSearch stores Lucene segments on disk and can use the operating system’s reclaimable file cache when reading them. This layout supports corpora that exceed RAM.

The 2026-12-19 benchmark used OpenSearch 3.9.0, SlopenSearch base revision `cd55aee`, four CPUs, and separate containers with a 48 GiB limit and swap disabled.

- In the separate source-loading test, all three servers accepted 34,816 writes carrying 34 GiB of highly compressible, unindexed `_source` data. Peak sampled anonymous memory during bulk was **2.47 GiB for OpenSearch**, **39.89 GiB for Go**, and **34.12 GiB for Rust**. OpenSearch stored sources on disk and reached **3.67 GiB** of sampled total container memory. Go and Rust ran in memory. Rust and OpenSearch confirmed the full count after refresh. Go refreshed successfully and stayed up, while `_count` exceeded the 45-second client timeout. The Go count path decodes stored sources even for `match_all`.
- On the 500,000-document synthetic corpus with persistence enabled, idle working set was **2.32 GiB** for OpenSearch with a 31 GiB maximum heap, **2.39 GiB** for the original Go build, and **5.28 GiB** for Rust. Container peaks were **3.35**, **4.43**, and **5.79 GiB**, respectively. The corrected Go build peaked at **8.69 GiB** on a separate repeat. The memory matrix below uses the same corpus under hard container limits.
- In the bundled HotSpot JVM at standard 8-byte alignment, increasing the heap from 31 to 32 GiB disabled compressed object references and doubled the measured size of a million-reference array from about 4 to 8 MB. At 16-byte alignment, compression still worked at 60 GiB and was disabled at 64 GiB in the tested JVM. OpenSearch with a 36 GiB pre-touched heap used **37.07 GiB** of anonymous memory under a 48 GiB limit. The same startup under a 32 GiB limit was OOM-killed. The familiar 64 GiB node size follows from allocating about half the node’s memory to the Java heap. This is a JVM configuration effect distinct from SlopenSearch’s resident working set. [OpenSearch heap guidance](https://docs.opensearch.org/latest/install-and-configure/install-opensearch/index/#java-heap-size) · [README chart](../README.md#memory-around-32-gib)

### Go text search follow-up

The 500,000-document corpus exceeded Go’s cache limit of 33,554,432 document/term postings. `PrepareDirectMatch` interpreted unavailable statistics as zero matches. The fix sends these queries to the standard evaluator and adds a regression test. On the same corpus, the first query went from **0 to 10,565 hits**. All 30 exact counts and all 10 aggregation results matched OpenSearch. The scan fallback had a **35.6-second** median for `match` across four concurrent requests. The fixed Go build passed 7,316 single-node REST tests.

The detailed report, raw results, and reproduction scripts are in `bench/results/ram-20261219/` on the measurement checkout. Git ignores that directory. This note records the findings needed to resume in a fresh checkout.

### Hard limits from 1 to 64 GiB

The 2026-12-19 matrix uses OpenSearch 3.9.0 and the SlopenSearch builds described above,
including the Go text-search fix. Each run starts with an empty data volume, with
persistence enabled, four pinned CPUs, four bulk clients, and no swap. The synthetic
corpus is 500,000 documents (346 MiB of NDJSON, generator seed `20261115`). At 25,000,
100,000, 250,000, and 500,000 documents the test refreshes the index, checks the exact
document count, and times a title match, filtered numeric sort, and filtered terms
aggregation. The probes disable the request cache and compare hit counts, ordered top
hit IDs, and returned aggregation buckets and counts. Each query has 32 latency samples
after its first request. OpenSearch starts with a 256 MiB heap, pre-touch disabled, and
heap caps of 512 MiB, 1, 2, 4, 8, 16, and 30 GiB across the seven container limits.

| RAM cap, GiB | OpenSearch | Go | Rust |
|---:|---:|---:|---:|
| 1 | 500,000 | 250,000 · OOM | 25,000 · HTTP 429 |
| 2 | 500,000 | 500,000 | 100,000 · HTTP 429 |
| 4 | 500,000 | 500,000 | 250,000 · HTTP 429 |
| 8 | 500,000 | 500,000 | 500,000 |
| 16 | 500,000 | 500,000 | 500,000 |
| 32 | 500,000 | 500,000 | 500,000 |
| 64 | 500,000 | 500,000 | 500,000 |

The table shows the last fully verified checkpoint. Go matched OpenSearch on all 81
shared query and checkpoint comparisons, and Rust matched on all 66.

At the first three limits, Rust's memory breaker blocked search after it acknowledged
89,000, 180,000, and 360,000 total bulk items, respectively. Its breaker checks resident
process memory against 95% of the configured budget. Go was OOM-killed under 1 GiB
after clients received success for 284,000 bulk items.
At 4 GiB, OpenSearch and Go both verified 500,000 documents and peaked at 2.51 and
3.36 GiB of cgroup memory, respectively. Rust reached a 4.00 GiB peak during its
interrupted run. These peaks include filesystem cache.

At 8 GiB, all three reached 500,000 documents. OpenSearch, Go, and Rust peaked at 2.72,
3.29, and 5.89 GiB of container memory, respectively. The same filtered terms aggregation
took 5.87, 82.79, and 7.18 ms at p50. The filtered sort took 5.94, 25.46, and 15.48 ms.
OpenSearch had the lowest median for all three probes at 500,000 documents under
every limit from 8 to 64 GiB. At 25,000 documents under 1 GiB, Go and Rust had lower
medians on all three probes.

The matrix measures a single run per configuration with indexing and queries in separate
phases. It gives a lower bound for runs that reach 500,000 and a last verified checkpoint
for interrupted runs. The high-memory tiers need larger corpora to expose their capacity
limits. The host showed CPU contention during the last Rust run, so the 64 GiB timing
needs a repeat before attributing its slowdown to settings. Crash recovery and search
under sustained writes need their own measurements. The [full benchmark report](memory-limits-benchmark.md)
includes throughput, latency, and memory measurements for all seven limits. Build IDs,
raw measurements, and the runner are in `bench/results/ram-matrix-20261219/` on the
measurement checkout.

## Work to do

The first capacity milestone is 500,000 verified documents for both engines under
1 GiB with durability enabled. Once both can reach that checkpoint, compare their p95
against OpenSearch on the same requests, then grow the corpus until the next capacity
gap is measurable. Keep the 4 GiB deployment in the matrix as the disk-backed rollout
target.

1. **Extend the memory baseline.** Repeat at **1, 2, 4, 8, 16, 32, and 64 GiB** with higher document counts, the large-source workload, cold starts, mixed writes, and sustained growth. Use the same CPU and storage configuration, persistence, dataset, and query probes for all engines. Record the JVM heap cap by tier, bulk throughput, query latency, recovery time, anonymous and total cgroup memory, breaker rejections, and OOM events. Use finer checkpoints around the first rejected search.
2. **Specify disk segments and recovery.** Define how stored sources, document IDs, postings, doc values and deletions map to immutable segments. Define how refresh publishes a consistent view and how the WAL and segment manifest recover acknowledged writes after interruption. Decide how existing indexes migrate and how to roll back. Use the same externally visible contract for Go and Rust.
3. **Implement bounded reads and writes in both engines.** Start with stored sources fetched from disk on demand. Move postings and doc values to disk-backed readers so startup and search avoid loading the whole corpus. Budget caches, indexing buffers, concurrent queries, and compaction working memory together. Reuse the current query evaluator for compatibility and retain snapshot semantics for scroll and PIT while merging segments. Cover disk-full behavior and controlled backpressure.
4. **Close the measured query performance gaps.** Profile filtered terms aggregation and sorting in Go, and filtered sorting in Rust, at 500,000 documents. Build a bounded large-field `match` path in Go with postings and exact scoring so exhausting the in-memory cache does not require scanning the entire corpus on each query. Finish the Go `_count` path for `match_all` using live, refreshed document metadata when routing, aliases, and visibility permit it. Benchmark each path using its original request.
5. **Verify compatibility and scale before enabling by default.** Compare search, sort, aggregations, and pagination against OpenSearch 3.9.0. Exercise updates, deletes, refresh, crash recovery, and restart under load. At each memory tier, aim for Go and Rust to serve more data at a given latency, or to serve the same data with lower latency and memory use. Correct counts, search results, and durability are required for any performance comparison. Report every regression separately by workload and limit. Increase corpus and shard sizes separately before making single-node capacity claims.

Existing engine structures and search contracts are documented in [the engine design](engine-design.md) and [the benchmark harness](../bench/README.md).
