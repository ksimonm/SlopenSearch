"""Real-world ecosystem compatibility tests: Fluent Bit, Vector/Filebeat,
Grafana OpenSearch datasource, OpenTelemetry Collector, and official SDK
vendor media types.
"""

import gzip
import json
import uuid

import pytest


def _pfx():
    return f"eco-{uuid.uuid4().hex[:8]}"


def test_sdk_vendor_content_type_and_accept_headers(client):
    """Official opensearch-py / opensearch-js / opensearch-go vendor headers."""
    for ct in (
        "application/vnd.opensearch+json",
        "application/vnd.opensearch+json;compatible-with=2",
    ):
        r = client.post(
            "/_search",
            content=json.dumps({"size": 0, "query": {"match_all": {}}}),
            headers={"Content-Type": ct, "Accept": ct},
        )
        assert r.status_code == 200, (ct, r.text)

    r = client.post(
        "/_search",
        content=json.dumps({"size": 0, "query": {"match_all": {}}}),
        headers={
            "Content-Type": "application/vnd.elasticsearch+json; compatible-with=8",
            "Accept": "application/vnd.elasticsearch+json; compatible-with=8",
        },
    )
    assert r.status_code == 406, r.text


def test_fluent_bit_gzip_bulk_and_filter_path(client):
    """Fluent Bit out_opensearch: gzip-compressed NDJSON bulk + filter_path."""
    idx = f"{_pfx()}-fb"
    try:
        ndjson = (
            json.dumps({"index": {"_index": idx}}) + "\n"
            + json.dumps({"@timestamp": "2026-12-26T10:00:00Z", "level": "info", "msg": "started"}) + "\n"
            + json.dumps({"index": {"_index": idx}}) + "\n"
            + json.dumps({"@timestamp": "2026-12-26T10:01:00Z", "level": "error", "msg": "timeout"}) + "\n"
        ).encode()
        r = client.post(
            "/_bulk",
            params={"refresh": "true", "filter_path": "took,errors,items.*.error"},
            content=gzip.compress(ndjson),
            headers={
                "Content-Type": "application/x-ndjson; charset=utf-8",
                "Content-Encoding": "gzip",
            },
        )
        assert r.status_code == 200, r.text
        body = r.json()
        assert body["errors"] is False
        assert "took" in body

        c = client.get(f"/{idx}/_count")
        assert c.status_code == 200, c.text
        assert c.json()["count"] == 2
    finally:
        client.delete(f"/{idx}")


def test_data_stream_wildcard_and_grafana_msearch(client):
    """Vector/Filebeat data stream auto-creation + Grafana _msearch date_histogram."""
    pfx = _pfx()
    tpl_name = f"{pfx}-tpl"
    ds_name = f"{pfx}-logs-app"
    pattern = f"{pfx}-logs-*"
    try:
        r = client.head(f"/_index_template/{tpl_name}")
        assert r.status_code == 404, r.text

        tpl = {
            "index_patterns": [pattern],
            "data_stream": {},
            "priority": 200,
            "template": {
                "mappings": {
                    "properties": {
                        "@timestamp": {"type": "date"},
                        "service": {"type": "keyword"},
                        "message": {"type": "text"},
                        "latency_ms": {"type": "double"},
                    }
                }
            },
        }
        r = client.put(f"/_index_template/{tpl_name}", json=tpl)
        assert r.status_code == 200, r.text
        assert client.head(f"/_index_template/{tpl_name}").status_code == 200

        ds_bulk = (
            json.dumps({"create": {"_index": ds_name}}) + "\n"
            + json.dumps({"@timestamp": "2026-12-26T10:00:00Z", "service": "api", "message": "ok", "latency_ms": 12.5}) + "\n"
            + json.dumps({"create": {"_index": ds_name}}) + "\n"
            + json.dumps({"@timestamp": "2026-12-26T10:05:00Z", "service": "api", "message": "slow", "latency_ms": 250.0}) + "\n"
        )
        r = client.post(
            "/_bulk",
            params={"refresh": "true"},
            content=ds_bulk,
            headers={"Content-Type": "application/x-ndjson"},
        )
        assert r.status_code == 200, r.text
        assert r.json()["errors"] is False

        # Wildcard pattern expands non-hidden data streams across search, count, mapping, field_caps, and _all
        r = client.get(f"/{pattern}/_count")
        assert r.status_code == 200 and r.json()["count"] == 2, r.text

        r = client.post(
            "/_search",
            json={"query": {"term": {"service": "api"}}},
        )
        assert r.status_code == 200 and r.json()["hits"]["total"]["value"] >= 2, r.text

        r = client.get(f"/{pattern}/_mapping")
        assert r.status_code == 200 and len(r.json()) == 1, r.text

        r = client.get(f"/{pattern}/_field_caps", params={"fields": "*"})
        assert r.status_code == 200 and "@timestamp" in r.json()["fields"], r.text

        # Grafana OpenSearch datasource _msearch query with date_histogram + extended_bounds
        msearch_body = (
            json.dumps({"index": pattern, "ignore_unavailable": True, "search_type": "query_then_fetch"}) + "\n"
            + json.dumps({
                "size": 0,
                "query": {
                    "bool": {
                        "filter": [
                            {"range": {"@timestamp": {"gte": 1798279200000, "lte": 1798282800000, "format": "epoch_millis"}}},
                            {"query_string": {"analyze_wildcard": True, "query": "*"}},
                        ]
                    }
                },
                "aggs": {
                    "hist": {
                        "date_histogram": {
                            "field": "@timestamp",
                            "fixed_interval": "5m",
                            "min_doc_count": 0,
                            "extended_bounds": {"min": 1798279200000, "max": 1798280400000},
                            "time_zone": "UTC",
                        },
                        "aggs": {
                            "avg_lat": {"avg": {"field": "latency_ms"}},
                            "p95": {"percentiles": {"field": "latency_ms", "percents": [95]}},
                        },
                    }
                },
            }) + "\n"
        )
        r = client.post(
            "/_msearch",
            content=msearch_body,
            headers={"Content-Type": "application/x-ndjson"},
        )
        assert r.status_code == 200, r.text
        resp0 = r.json()["responses"][0]
        buckets = resp0["aggregations"]["hist"]["buckets"]
        assert len(buckets) == 5
        assert buckets[0]["doc_count"] == 1
        assert buckets[0]["avg_lat"]["value"] == 12.5
        assert buckets[1]["doc_count"] == 1
        assert buckets[1]["avg_lat"]["value"] == 250.0
    finally:
        client.delete(f"/_data_stream/{ds_name}")
        client.delete(f"/_index_template/{tpl_name}")


def test_otel_collector_traces_date_nanos_and_flat_object(client):
    """OpenTelemetry Collector opensearch exporter: date_nanos + flat_object attributes."""
    idx = f"{_pfx()}-otel"
    try:
        r = client.put(
            f"/{idx}",
            json={
                "mappings": {
                    "properties": {
                        "startTime": {"type": "date_nanos"},
                        "traceId": {"type": "keyword"},
                        "resource": {"properties": {"attributes": {"type": "flat_object"}}},
                    }
                }
            },
        )
        assert r.status_code == 200, r.text

        ndjson = (
            json.dumps({"index": {"_index": idx}}) + "\n"
            + json.dumps({
                "startTime": "2026-12-26T10:00:00.123456789Z",
                "traceId": "abc123",
                "resource": {"attributes": {"service.name": "checkout", "k8s.pod": "pod-1"}},
            }) + "\n"
        )
        r = client.post(
            "/_bulk",
            params={"refresh": "true"},
            content=ndjson,
            headers={"Content-Type": "application/x-ndjson"},
        )
        assert r.status_code == 200 and r.json()["errors"] is False, r.text

        r = client.post(
            f"/{idx}/_search",
            json={"query": {"term": {"resource.attributes.service.name": "checkout"}}},
        )
        assert r.status_code == 200, r.text
        assert r.json()["hits"]["total"]["value"] == 1
    finally:
        client.delete(f"/{idx}")
