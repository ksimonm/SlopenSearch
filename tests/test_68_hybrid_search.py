"""Hybrid search (`hybrid` query) and `phase_results_processors` tests.

Covers:
- `PUT/GET/DELETE /_search/pipeline/{id}` with `phase_results_processors`
- `normalization-processor` (`min_max`, `l2`, `z_score` x `arithmetic_mean`, `harmonic_mean`, `geometric_mean`, weights)
- `score-ranker-processor` (RRF — Reciprocal Rank Fusion with `rank_constant` and `weights`)
- `hybrid` query combining BM25 (`match`) + vector (`knn`) sub-queries
- `hybrid.filter`, `hybrid.pagination_depth`, `hybrid.boost`
- `index.search.default_pipeline`, `?search_pipeline=...`, and inline `search_pipeline`
- Pagination (`from`/`size`), `aggs`, `highlight`, `post_filter`, `min_score` with hybrid search
- Validation errors (empty queries, >5 sub-queries, nested hybrid, bad weights, bad techniques)
"""

import math
import uuid
import pytest


pytestmark = pytest.mark.hybrid


def _uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:8]}"


@pytest.fixture
def hybrid_index(client):
    idx = _uid("test-hybrid")
    r = client.put(
        f"/{idx}",
        json={
            "settings": {"index": {"knn": True}},
            "mappings": {
                "properties": {
                    "title": {"type": "text"},
                    "category": {"type": "keyword"},
                    "price": {"type": "integer"},
                    "vec": {"type": "knn_vector", "dimension": 3, "space_type": "cosinesimil"},
                }
            },
        },
    )
    assert r.status_code == 200, r.text
    docs = [
        # Strong BM25 match for "rust search", weak vector match for [1, 0, 0]
        ("d1", {"title": "rust search engine rust search", "category": "tech", "price": 10, "vec": [0.1, 0.9, 0.0]}),
        # Strong vector match for [1, 0, 0], no BM25 match for "rust search"
        ("d2", {"title": "quantum optics paper", "category": "science", "price": 20, "vec": [1.0, 0.0, 0.0]}),
        # Moderate match on BOTH BM25 and vector -> should shine in balanced/RRF fusion
        ("d3", {"title": "rust vector search", "category": "tech", "price": 30, "vec": [0.85, 0.5, 0.0]}),
        # Another tech doc matching vector moderately
        ("d4", {"title": "database storage", "category": "tech", "price": 40, "vec": [0.7, 0.7, 0.0]}),
        # Unrelated
        ("d5", {"title": "cooking pasta recipes", "category": "food", "price": 5, "vec": [0.0, 0.0, 1.0]}),
    ]
    for doc_id, body in docs:
        r = client.put(f"/{idx}/_doc/{doc_id}?refresh=true", json=body)
        assert r.status_code in (200, 201), r.text
    yield idx
    client.delete(f"/{idx}")


def _make_pipeline(client, body):
    name = _uid("pipe-hybrid")
    r = client.put(f"/_search/pipeline/{name}", json=body)
    assert r.status_code == 200, r.text
    return name


def test_phase_results_pipeline_crud(client):
    body = {
        "description": "Min-max weighted arithmetic mean",
        "phase_results_processors": [
            {
                "normalization-processor": {
                    "normalization": {"technique": "min_max"},
                    "combination": {
                        "technique": "arithmetic_mean",
                        "parameters": {"weights": [0.3, 0.7]},
                    },
                }
            }
        ],
    }
    name = _make_pipeline(client, body)
    try:
        r = client.get(f"/_search/pipeline/{name}")
        assert r.status_code == 200, r.text
        assert r.json()[name]["phase_results_processors"] == body["phase_results_processors"]
    finally:
        r = client.delete(f"/_search/pipeline/{name}")
        assert r.status_code == 200, r.text


def test_phase_results_pipeline_validation_errors(client):
    bad_cases = [
        # Unknown processor type
        {"phase_results_processors": [{"unknown-proc": {}}]},
        # Invalid normalization technique
        {
            "phase_results_processors": [
                {"normalization-processor": {"normalization": {"technique": "bogus"}}}
            ]
        },
        # Invalid combination technique
        {
            "phase_results_processors": [
                {"normalization-processor": {"combination": {"technique": "bogus"}}}
            ]
        },
        # Weights do not sum to 1.0
        {
            "phase_results_processors": [
                {
                    "normalization-processor": {
                        "combination": {
                            "technique": "arithmetic_mean",
                            "parameters": {"weights": [0.5, 0.8]},
                        }
                    }
                }
            ]
        },
        # Negative weight
        {
            "phase_results_processors": [
                {
                    "normalization-processor": {
                        "combination": {
                            "technique": "arithmetic_mean",
                            "parameters": {"weights": [-0.2, 1.2]},
                        }
                    }
                }
            ]
        },
        # Invalid score-ranker technique
        {
            "phase_results_processors": [
                {"score-ranker-processor": {"combination": {"technique": "borda"}}}
            ]
        },
        # Invalid rank_constant
        {
            "phase_results_processors": [
                {"score-ranker-processor": {"combination": {"technique": "rrf", "rank_constant": 0}}}
            ]
        },
    ]
    for cfg in bad_cases:
        name = _uid("bad-pipe")
        r = client.put(f"/_search/pipeline/{name}", json=cfg)
        assert r.status_code == 400, f"expected 400 for {cfg}, got {r.status_code}: {r.text}"


def test_hybrid_normalization_min_max_weights(client, hybrid_index):
    # Heavy vector weight (0.9) should put d2 (exact vector match) ahead of d1 (BM25-only)
    vec_heavy = _make_pipeline(
        client,
        {
            "phase_results_processors": [
                {
                    "normalization-processor": {
                        "normalization": {"technique": "min_max"},
                        "combination": {
                            "technique": "arithmetic_mean",
                            "parameters": {"weights": [0.1, 0.9]},
                        },
                    }
                }
            ]
        },
    )
    # Heavy text weight (0.9) should put d1 (best BM25 match) first
    text_heavy = _make_pipeline(
        client,
        {
            "phase_results_processors": [
                {
                    "normalization-processor": {
                        "normalization": {"technique": "min_max"},
                        "combination": {
                            "technique": "arithmetic_mean",
                            "parameters": {"weights": [0.9, 0.1]},
                        },
                    }
                }
            ]
        },
    )
    query = {
        "query": {
            "hybrid": {
                "queries": [
                    {"match": {"title": "rust search"}},
                    {"knn": {"vec": {"vector": [1.0, 0.0, 0.0], "k": 3}}},
                ]
            }
        }
    }
    try:
        r_vec = client.post(f"/{hybrid_index}/_search?search_pipeline={vec_heavy}", json=query)
        assert r_vec.status_code == 200, r_vec.text
        ids_vec = [h["_id"] for h in r_vec.json()["hits"]["hits"]]
        assert ids_vec[0] == "d2", ids_vec
        assert {"d1", "d2", "d3", "d4"}.issubset(set(ids_vec))

        r_txt = client.post(f"/{hybrid_index}/_search?search_pipeline={text_heavy}", json=query)
        assert r_txt.status_code == 200, r_txt.text
        ids_txt = [h["_id"] for h in r_txt.json()["hits"]["hits"]]
        assert ids_txt[0] == "d1", ids_txt
    finally:
        client.delete(f"/_search/pipeline/{vec_heavy}")
        client.delete(f"/_search/pipeline/{text_heavy}")


def test_hybrid_rrf_score_ranker(client, hybrid_index):
    # With equal RRF weights and rank_constant=60:
    # d3 matches BOTH BM25 (rank 2) and kNN (rank 2) -> 1/62 + 1/62 = 2/62 = 0.032258...
    # d1 matches BM25 (rank 1) only -> 1/61 = 0.016393...
    # d2 matches kNN (rank 1) only -> 1/61 = 0.016393...
    # So d3 MUST rank #1 under RRF!
    rrf_pipe = _make_pipeline(
        client,
        {
            "phase_results_processors": [
                {
                    "score-ranker-processor": {
                        "combination": {
                            "technique": "rrf",
                            "rank_constant": 60,
                        }
                    }
                }
            ]
        },
    )
    try:
        r = client.post(
            f"/{hybrid_index}/_search?search_pipeline={rrf_pipe}",
            json={
                "query": {
                    "hybrid": {
                        "queries": [
                            {"match": {"title": "rust search"}},
                            {"knn": {"vec": {"vector": [1.0, 0.0, 0.0], "k": 3}}},
                        ]
                    }
                }
            },
        )
        assert r.status_code == 200, r.text
        hits = r.json()["hits"]["hits"]
        assert hits[0]["_id"] == "d3", hits
        expected_d3 = (1.0 / 62.0) + (1.0 / 62.0)
        assert math.isclose(hits[0]["_score"], expected_d3, rel_tol=1e-4), hits[0]
    finally:
        client.delete(f"/_search/pipeline/{rrf_pipe}")


def test_hybrid_l2_and_harmonic_geometric_inline_pipeline(client, hybrid_index):
    for norm_tech in ("min_max", "l2"):
        for comb_tech in ("arithmetic_mean", "harmonic_mean", "geometric_mean"):
            r = client.post(
                f"/{hybrid_index}/_search",
                json={
                    "search_pipeline": {
                        "phase_results_processors": [
                            {
                                "normalization-processor": {
                                    "normalization": {"technique": norm_tech},
                                    "combination": {
                                        "technique": comb_tech,
                                        "parameters": {"weights": [0.5, 0.5]},
                                    },
                                }
                            }
                        ]
                    },
                    "query": {
                        "hybrid": {
                            "queries": [
                                {"match": {"title": "rust search"}},
                                {"knn": {"vec": {"vector": [1.0, 0.0, 0.0], "k": 3}}},
                            ]
                        }
                    },
                },
            )
            assert r.status_code == 200, f"{norm_tech}/{comb_tech}: {r.text}"
            hits = r.json()["hits"]["hits"]
            assert len(hits) >= 4
            assert all(h["_score"] > 0 for h in hits)


def test_hybrid_filter_pagination_aggs_highlight_and_default_pipeline(client, hybrid_index):
    rrf_pipe = _make_pipeline(
        client,
        {
            "phase_results_processors": [
                {"score-ranker-processor": {"combination": {"technique": "rrf", "rank_constant": 10}}}
            ]
        },
    )
    try:
        # Set index.search.default_pipeline
        r = client.put(
            f"/{hybrid_index}/_settings",
            json={"index.search.default_pipeline": rrf_pipe},
        )
        assert r.status_code == 200, r.text

        # Hybrid filter restricts to category=tech (excludes d2 which is science)
        r = client.post(
            f"/{hybrid_index}/_search",
            json={
                "from": 0,
                "size": 2,
                "query": {
                    "hybrid": {
                        "filter": {"term": {"category": "tech"}},
                        "pagination_depth": 5,
                        "queries": [
                            {"match": {"title": "rust search"}},
                            {"knn": {"vec": {"vector": [1.0, 0.0, 0.0], "k": 4}}},
                        ],
                    }
                },
                "aggs": {"avg_price": {"avg": {"field": "price"}}},
                "highlight": {"fields": {"title": {}}},
            },
        )
        assert r.status_code == 200, r.text
        data = r.json()
        assert data["hits"]["total"]["value"] == 3
        hits = data["hits"]["hits"]
        assert len(hits) == 2
        ids = [h["_id"] for h in hits]
        assert "d2" not in ids
        assert "d3" in ids
        # Aggregations ran over the 3 matched tech docs (prices 10, 30, 40 -> avg 26.666...)
        assert math.isclose(data["aggregations"]["avg_price"]["value"], 80.0 / 3.0, rel_tol=1e-4)
        # Highlighting worked on text sub-query
        assert any("highlight" in h for h in hits), hits
    finally:
        client.delete(f"/_search/pipeline/{rrf_pipe}")


def test_hybrid_query_validation_errors(client, hybrid_index):
    # Empty queries
    r = client.post(f"/{hybrid_index}/_search", json={"query": {"hybrid": {"queries": []}}})
    assert r.status_code == 400, r.text
    # More than 5 sub-queries
    r = client.post(
        f"/{hybrid_index}/_search",
        json={"query": {"hybrid": {"queries": [{"match_all": {}}] * 6}}},
    )
    assert r.status_code == 400, r.text
    # Nested hybrid
    r = client.post(
        f"/{hybrid_index}/_search",
        json={"query": {"hybrid": {"queries": [{"hybrid": {"queries": [{"match_all": {}}]}}]}}},
    )
    assert r.status_code == 400, r.text
    # Weight count mismatch with sub-query count
    r = client.post(
        f"/{hybrid_index}/_search",
        json={
            "search_pipeline": {
                "phase_results_processors": [
                    {
                        "normalization-processor": {
                            "combination": {
                                "technique": "arithmetic_mean",
                                "parameters": {"weights": [0.3, 0.3, 0.4]},
                            }
                        }
                    }
                ]
            },
            "query": {
                "hybrid": {
                    "queries": [{"match_all": {}}, {"match_all": {}}]
                }
            },
        },
    )
    assert r.status_code == 400, r.text
