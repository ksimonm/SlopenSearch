# Tech Debt & Follow-up Tracker

Tracked fixes, hardening items, and performance optimizations across the Go and Rust engines.

All P0 and P1 items from the `v0.5.0` dual-engine audit have been resolved across **both Rust and Go** in **`v0.6.0`**, with CI enforcing `go test -race ./...` and `cargo clippy --all-targets --locked -- -D clippy::correctness`.

## Completed in `v0.6.0` (Go & Rust Parity)

- **Crashes, Deadlocks, Races & Cross-Platform:**
  - Fixed Rust UTF-8 byte-slice panic in SQL/PPL (`sql_ppl.rs`) and `exec_local` `.unwrap()` panic (`cluster/mod.rs`).
  - Fixed Go `handleClusterStats` double-RLock deadlock and `EnsureFieldTypes` read-lock race (`cluster.go`), `handleHealth` wait-loop lock hold & `isLocalNodeWeighedAway` race, `SetCluster`/`Start` startup race (`main.go`), `TrySearchSegments` validation ordering & `from < 0` panic (`search.go`), and unformatted single-node `allocation/explain` string in both engines.
  - Made `syncDir` Unix-only in both Go and Rust (eliminating fatal `ERROR_ACCESS_DENIED` on Windows) and implemented real Windows `LockFileEx` in Go (`flock_windows.go`).
- **Disk Segments CRUD, Crash Safety & Leaks:**
  - Fixed CRUD (`GET`, `_mget`, `_update`, `DELETE`, overwrite, `_delete_by_query`, `_update_by_query`, filtered `_count`), hydration fallback on unsupported queries/mixed state, orphan `seg_*.tmp` cleanup, batched `kill_ids` / `KillIDs`, `CommitMerge` concurrent delete replay & stale-merge abort, and `DELETE /{index}` disk/FD cleanup.
  - Added Lucene `MAX_TERM_LENGTH` (32,766 bytes) guard in Rust segment keyword indexing and fixed `_stats`/`_segments`/`_cluster/stats`/`/_cat/*`/`/_metrics` to report live segment docs and disk bytes.
- **Security, RBAC, SSRF, S3 & CORS:**
  - Connected `/_plugins/_security/api/{roles,rolesmapping,internalusers}` to live auth/RBAC with 600,000-round PBKDF2-HMAC-SHA256, `"$slop$<redacted>"` hash redaction, reserved `all_access` protection, and real authenticated `GET /_plugins/_security/api/account`.
  - Stripped external `X-Slop-Internal` / `X-Slop-Forwarded` headers, enforced `IndexAccess` before multi-node forwarding and after alias resolution, enforced `SLOP_TRANSPORT_TOKEN` when auth + transport are enabled, added 16-slot PBKDF2 semaphore in Go, strict numeric JWT `exp`/`nbf`, and `SLOP_JWT_REQUIRE_TLS` option.
  - Cached CORS headers, moved `OPTIONS` preflight before auth, and omitted `Access-Control-Allow-Credentials: true` on `*`.
  - Added `path.repo` allowlist & traversal checks, S3 `secret_key` redaction, HTTPS/virtual-host/CRLF/RFC 3986 SigV4 + `ListObjectsV2` pagination in S3 client, and SSRF protection (blocking cloud metadata/link-local IPs) for Alerting webhooks.
- **Performance & Lock Contention:**
  - Pure-Rust `lz4x` block codec (105× smaller disk usage on repetitive 512 KiB payloads vs Snappy), chunked `read_doc_lens_chunk`, zero-alloc `direct_single_term_topk`, zero-copy scroll passthrough, parallel `rayon` `simple_terms`, and WAL compaction threshold tuning (`journal_bytes > snap_bytes * 2`).
  - Go `jsonv.Unmarshal` fast path in `bulk.go`, 1-syscall `randomID20`, `CompactDocs` in `encodeDocPut`, 64 KiB journal pre-alloc chunks, per-index `MemtableBytes`, and L2 `cutoffDist` short-circuit in k-NN.
  - Released global `store.write()` in Rust during blocking network I/O (Alerting webhooks, S3 snapshots, CCS, CCR) and health waits.
- **Cluster, Helm, Dockerfiles & CI:**
  - Added DNS resolution in transport RPCs, `SLOP_TRANSPORT_PUBLISH_HOST` (bind `0.0.0.0`, publish pod FQDN), pre-forwarding `Content-Encoding` decompression, Raft `VoteReq.op_seq` log-completeness + parallel election votes, `410 Gone` `opLog` gap detection, and O(1) contiguous watermark `applied_seqs` pruning.
  - Switched Go `opensearch.yml` parser to `github.com/goccy/go-yaml` and mapped `path.repo`, `transport.host`, `transport.publish_host`, `slop.transport_token`.
  - Hardened Helm chart (`SLOP_INITIAL_CLUSTER_MANAGER_NODES`, `SLOP_TRANSPORT_PUBLISH_HOST`, `existingSecret`, non-root `securityContext`), Dockerfiles (`ca-certificates`, `EXPOSE 9200 9300`, `HEALTHCHECK`), and example Compose stacks (pinned Dashboards `3.10.0`, `127.0.0.1` bindings, Grafana `Viewer` role).

## Future Follow-ups (Low Priority)

- Full snapshot-based follower catch-up when `/_transport/oplog` returns `410 Gone` after prolonged node outage.
- Deterministic manager-assigned auto-IDs for multi-node `POST /{index}/_doc` (without explicit `_id`).
- Reduce pre-existing non-correctness `cargo clippy` style warnings (e.g. `result_large_err` by boxing `ApiError`) in `servers/rust`.
