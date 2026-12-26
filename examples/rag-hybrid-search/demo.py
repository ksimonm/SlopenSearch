#!/usr/bin/env python3
"""Minimal Hybrid Search (BM25 + k-NN + RRF) demo against SlopenSearch."""

import os
import httpx

BASE = os.getenv("SLOP_URL", "http://127.0.0.1:9200")
IDX = "demo-rag"


def main():
    with httpx.Client(base_url=BASE, timeout=10) as c:
        c.delete(f"/{IDX}")
        c.put(
            "/_search/pipeline/rrf-demo",
            json={
                "description": "Reciprocal Rank Fusion for BM25 + k-NN",
                "phase_results_processors": [
                    {"score-ranker-processor": {"combination": {"technique": "rrf", "rank_constant": 60}}}
                ],
            },
        ).raise_for_status()
        c.put(
            f"/{IDX}",
            json={
                "settings": {"index": {"knn": True, "search.default_pipeline": "rrf-demo"}},
                "mappings": {
                    "properties": {
                        "title": {"type": "text"},
                        "vec": {"type": "knn_vector", "dimension": 3, "space_type": "cosinesimil"},
                    }
                },
            },
        ).raise_for_status()
        docs = [
            ("1", {"title": "Rust systems programming guide", "vec": [0.2, 0.9, 0.1]}),
            ("2", {"title": "Vector similarity search with HNSW", "vec": [0.95, 0.1, 0.0]}),
            ("3", {"title": "Hybrid Rust vector search engine", "vec": [0.85, 0.45, 0.0]}),
        ]
        for doc_id, body in docs:
            c.put(f"/{IDX}/_doc/{doc_id}?refresh=true", json=body).raise_for_status()

        r = c.post(
            f"/{IDX}/_search",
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
        r.raise_for_status()
        for hit in r.json()["hits"]["hits"]:
            print(f"{hit['_id']}  score={hit['_score']:.5f}  title={hit['_source']['title']}")


if __name__ == "__main__":
    main()
