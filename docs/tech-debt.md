# Tech Debt

Tracked small fixes and cleanups deferred from PRs and reviews.

## CAT recovery byte units from PR #10

On an index with a completed empty-store recovery, `GET /_cat/recovery/<index>?format=json&h=bytes&bytes=tb`
returns `"0"` in OpenSearch 3.9.0. Both Go and Rust at the PR revision return `"0b"`.
The same mismatch affects `k`, `m`, `g`, `t`, `p`, and `pb`. The PR tests only the
explicit unit `b`. [PR #10](https://github.com/ksimonm/SlopenSearch/pull/10) · [OpenSearch CAT Recovery API](https://docs.opensearch.org/3.9/api-reference/cat/cat-recovery/)

- Extend `formatCatBytes` in `servers/go/internal/httpapi/cat.go` and `format_cat_bytes`
  in `servers/rust/src/http/cat.rs` to cover all documented units and aliases.
- Parameterize the recovery test in `tests/test_01_cluster.py` over `b`, `kb`, `k`,
  `mb`, `m`, `gb`, `g`, `tb`, `t`, `pb`, and `p`. Verify that `bytes`, `bytes_recovered`,
  and `bytes_total` all return `"0"` for empty-store recovery on OpenSearch 3.9.0, Go,
  and Rust.
