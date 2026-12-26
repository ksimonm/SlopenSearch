"""Snapshot & Restore (`/_snapshot`) and Prometheus `/_metrics` tests."""

import uuid
import pytest


pytestmark = pytest.mark.ops


def _uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:8]}"


def test_snapshot_repo_crud_and_verify(client, tmp_path):
    repo = _uid("repo")
    loc = str(tmp_path / "snap-repo")

    # Reject unsupported repo type
    r = client.put(f"/_snapshot/{repo}", json={"type": "gcs", "settings": {"bucket": "b"}})
    assert r.status_code == 400, r.text

    # Reject missing location
    r = client.put(f"/_snapshot/{repo}", json={"type": "fs", "settings": {}})
    assert r.status_code == 400, r.text

    # Register fs repo
    r = client.put(f"/_snapshot/{repo}", json={"type": "fs", "settings": {"location": loc, "compress": True}})
    assert r.status_code == 200 and r.json()["acknowledged"] is True, r.text

    try:
        # GET single & _all
        r = client.get(f"/_snapshot/{repo}")
        assert r.status_code == 200 and r.json()[repo]["type"] == "fs", r.text
        assert r.json()[repo]["settings"]["location"] == loc

        r = client.get("/_snapshot")
        assert r.status_code == 200 and repo in r.json(), r.text

        # Verify writable
        r = client.post(f"/_snapshot/{repo}/_verify")
        assert r.status_code == 200 and len(r.json()["nodes"]) >= 1, r.text
    finally:
        r = client.delete(f"/_snapshot/{repo}")
        assert r.status_code == 200 and r.json()["acknowledged"] is True, r.text

    # Missing repo -> 404
    r = client.get(f"/_snapshot/{repo}")
    assert r.status_code == 404, r.text


def test_snapshot_create_list_delete_and_restore(client, tmp_path):
    repo = _uid("repo")
    loc = str(tmp_path / "snap-backup")
    idx1 = _uid("snap-a")
    idx2 = _uid("snap-b")
    alias_name = _uid("snap-alias")
    snap = _uid("snap1")

    r = client.put(f"/_snapshot/{repo}", json={"type": "fs", "settings": {"location": loc, "compress": True}})
    assert r.status_code == 200, r.text

    try:
        # Create 2 indices with mappings, aliases, and docs
        r = client.put(
            f"/{idx1}",
            json={
                "mappings": {"properties": {"title": {"type": "text"}, "n": {"type": "integer"}}},
                "aliases": {alias_name: {}},
            },
        )
        assert r.status_code == 200, r.text
        r = client.put(f"/{idx1}/_doc/1?refresh=true", json={"title": "hello snapshot", "n": 42})
        assert r.status_code == 201, r.text
        r = client.put(f"/{idx1}/_doc/2?refresh=true", json={"title": "second doc", "n": 99})
        assert r.status_code == 201, r.text

        r = client.put(f"/{idx2}/_doc/1?refresh=true", json={"msg": "other index"})
        assert r.status_code == 201, r.text

        # Take snapshot with wait_for_completion=true and metadata
        r = client.put(
            f"/_snapshot/{repo}/{snap}?wait_for_completion=true",
            json={"indices": f"{idx1},{idx2}", "metadata": {"taken_by": "pytest"}},
        )
        assert r.status_code == 200, r.text
        info = r.json()["snapshot"]
        assert info["snapshot"] == snap
        assert info["state"] == "SUCCESS"
        assert set(info["indices"]) == {idx1, idx2}
        assert info["metadata"] == {"taken_by": "pytest"}

        # Duplicate snapshot name rejected
        r = client.put(f"/_snapshot/{repo}/{snap}?wait_for_completion=true", json={})
        assert r.status_code == 400, r.text

        # GET snapshot & _all & _status
        r = client.get(f"/_snapshot/{repo}/{snap}")
        assert r.status_code == 200 and len(r.json()["snapshots"]) == 1, r.text
        r = client.get(f"/_snapshot/{repo}/_all")
        assert r.status_code == 200 and any(s["snapshot"] == snap for s in r.json()["snapshots"]), r.text
        r = client.get(f"/_snapshot/{repo}/_status")
        assert r.status_code == 200 and r.json()["snapshots"] == [], r.text

        # Restoring over open index fails with 400
        r = client.post(f"/_snapshot/{repo}/{snap}/_restore?wait_for_completion=true", json={"indices": idx1})
        assert r.status_code == 400, r.text

        # Restore with rename_pattern / rename_replacement works while original is open!
        restored = f"restored-{idx1}"
        r = client.post(
            f"/_snapshot/{repo}/{snap}/_restore?wait_for_completion=true",
            json={
                "indices": idx1,
                "rename_pattern": f"^{idx1}$",
                "rename_replacement": restored,
                "include_aliases": False,
            },
        )
        assert r.status_code == 200, r.text
        assert r.json()["snapshot"]["indices"] == [restored]

        # Verify restored index is immediately searchable with intact docs!
        r = client.post(f"/{restored}/_search", json={"query": {"match": {"title": "snapshot"}}})
        assert r.status_code == 200, r.text
        hits = r.json()["hits"]["hits"]
        assert len(hits) == 1 and hits[0]["_id"] == "1" and hits[0]["_source"]["n"] == 42

        # Delete original idx1, then restore it in-place with aliases!
        assert client.delete(f"/{idx1}").status_code == 200
        r = client.post(
            f"/_snapshot/{repo}/{snap}/_restore?wait_for_completion=true",
            json={"indices": idx1, "include_aliases": True},
        )
        assert r.status_code == 200, r.text
        r = client.get(f"/{alias_name}/_doc/2")
        assert r.status_code == 200 and r.json()["_source"]["n"] == 99, r.text

        # Delete snapshot
        r = client.delete(f"/_snapshot/{repo}/{snap}")
        assert r.status_code == 200 and r.json()["acknowledged"] is True, r.text
        assert client.get(f"/_snapshot/{repo}/{snap}").status_code == 404
    finally:
        client.delete(f"/{idx1}")
        client.delete(f"/{idx2}")
        client.delete(f"/restored-{idx1}")
        client.delete(f"/_snapshot/{repo}")


def test_prometheus_metrics_endpoint(client):
    idx = _uid("metrics-idx")
    try:
        r = client.put(f"/{idx}/_doc/1?refresh=true", json={"hello": "prometheus"})
        assert r.status_code == 201, r.text
        r = client.post(f"/{idx}/_search", json={"query": {"match_all": {}}})
        assert r.status_code == 200, r.text

        r = client.get("/_metrics")
        assert r.status_code == 200, r.text
        assert "text/plain" in r.headers.get("content-type", "")
        text = r.text
        for expected in (
            "slopensearch_up 1",
            'slopensearch_info{version="3.10.1"',
            "slopensearch_uptime_seconds ",
            "slopensearch_cluster_status{status=",
            "slopensearch_indices_total ",
            "slopensearch_docs_total ",
            f'slopensearch_index_docs{{index="{idx}"}} 1',
            "slopensearch_memory_used_bytes ",
            "slopensearch_memory_limit_bytes ",
            "slopensearch_http_requests_total ",
            "slopensearch_search_requests_total ",
            "slopensearch_index_requests_total ",
            "slopensearch_snapshot_repositories_total ",
        ):
            assert expected in text, f"missing {expected!r} in /_metrics:\n{text}"
    finally:
        client.delete(f"/{idx}")
