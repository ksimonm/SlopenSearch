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

## Index options & `_msearch`: follow-ups from PR #13

- **Rust — `search_type` formatting in `_msearch` header errors:**
  - **Where:** `servers/rust/src/http/search_templates.rs` (`parse_msearch_header`)
  - **Issue:** Non-string `search_type` values (e.g. `["a", "b"]`) are formatted with `v.to_string()` (JSON with quotes) instead of `value_param_string` (`[a, b]`), diverging from Go's `javaString` and OpenSearch.
  - **Fix:** Expose/reuse `value_param_string` for `search_type` error formatting.

- **Go & Rust — leading `\r\n` in `_msearch` / `_msearch/template` body:**
  - **Where:** `servers/go/internal/httpapi/msearch.go` (`parseMsearchItems`), `servers/rust/src/http/search_templates.rs` (`parse_msearch_items`)
  - **Issue:** Only a leading `\n` is stripped (`TrimPrefix(..., "\n")` / `strip_prefix('\n')`); a body starting with `\r\n` turns line 0 into an empty header `{}` and shifts all subsequent header/body pairs.
  - **Fix:** Strip a leading `\r\n` before falling back to stripping `\n`.

- **Go & Rust — `_search` URL param validation:**
  - **Where:** `servers/go/internal/httpapi/search.go`, `servers/rust/src/http/search.rs`
  - **Issue:** Noted in PR #13: `_search` does not yet validate `rest_total_hits_as_int`, `ccs_minimize_roundtrips`, `ignore_throttled`, or `pre_filter_shard_size` with the new `paramAsInt` / `paramAsBoolean` / `flagValue` helpers.
  - **Fix:** Reuse the shared PR #13 helpers on `_search` (and check index options on `_cluster/health`, `_cat/*`, pathless `_alias`, and Go's `_rank_eval`).

- **Go & Rust — `_field_caps` closed indices & `allow_no_indices=false` edge cases:**
  - **Where:** `servers/go/internal/httpapi/field_caps.go`, `servers/go/internal/httpapi/admin.go`, `servers/rust/src/http/search.rs`, `servers/rust/src/http/shared.rs`
  - **Issue:** Noted in PR #13: `_field_caps` includes closed indices (OpenSearch excludes them even when named), and `allow_no_indices=false` returns empty instead of 404 when every named index is missing/closed or a wildcard matches only closed/hidden indices or an exclusion leaves nothing.
  - **Fix:** Filter closed indices out of `_field_caps` and align the remaining `allow_no_indices=false` empty-resolution cases with OpenSearch's 404 responses.

## Multi-valued doc values & `_source` filtering: follow-ups from PR #14

- **Go — `subtreePatterns` capacity:**
  - **Where:** `servers/go/internal/search/source.go` (`subtreePatterns`)
  - **Issue:** Allocates `make([]string, 0, len(patterns))` while appending two entries per pattern (`p`, `p+".*"`), causing an avoidable reallocation on every filtered hit.
  - **Fix:** Pre-allocate `make([]string, 0, 2*len(patterns))`.

- **Rust — precompute IP keys in `doc_value_order`:**
  - **Where:** `servers/rust/src/mapping/fields.rs` (`doc_value_order`)
  - **Issue:** Parses `IpAddr` inside the comparator on every comparison during `sort_by`, unlike Go which computes the 16-byte key once per element.
  - **Fix:** Precompute `[u8; 16]` keys once per element before sorting/deduplicating IP doc values.

- **Go & Rust — `nested` root visibility & `include_in_root` / `include_in_parent`:**
  - **Issue:** Noted in PR #14: a field under `nested` is still visible from the root in Go when the nested value is a single object, and in Rust when the `nested` mapping sits under a plain object (`obj.items`); neither server honours `include_in_root` or `include_in_parent`.

- **Go — field alias into object array & `ignore_above` on `.keyword` multi-field:**
  - **Issue:** Noted in PR #14: an alias pointing to a field inside an array of objects has no values in Go aggregations; `terms` on a `text` field's `.keyword` multi-field falls back to text fielddata terms when `ignore_above` drops a document's value (OpenSearch and Rust count it as missing).

- **Go & Rust — multi-valued field edge cases (`highlight`, `fields`, `collapse`, `diversified_sampler`, `docvalue_fields`):**
  - **Issue:** Noted in PR #14: `highlight` on multi-valued `text` fields (Go returns none, Rust joins them); `fields` API on dynamically mapped `text` inside an array of objects returns nothing; `collapse` error format and Rust allowing arrays of objects; `diversified_sampler` not refusing multi-valued fields; `docvalue_fields` refusing `text` fields with `fielddata: true`.
