"""SQL (/_plugins/_sql) and PPL (/_plugins/_ppl) endpoint tests."""

import math
import uuid
import pytest


pytestmark = pytest.mark.sql_ppl


def _uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:8]}"


@pytest.fixture
def sales_index(client):
    idx = _uid("sales")
    r = client.put(
        f"/{idx}",
        json={
            "mappings": {
                "properties": {
                    "region": {"type": "keyword"},
                    "product": {"type": "keyword"},
                    "amount": {"type": "double"},
                    "qty": {"type": "integer"},
                }
            }
        },
    )
    assert r.status_code == 200, r.text
    docs = [
        ("1", {"region": "eu", "product": "alpha", "amount": 100.0, "qty": 2}),
        ("2", {"region": "eu", "product": "beta", "amount": 200.0, "qty": 4}),
        ("3", {"region": "us", "product": "alpha", "amount": 150.0, "qty": 3}),
        ("4", {"region": "us", "product": "gamma", "amount": 50.0, "qty": 1}),
        ("5", {"region": "apac", "product": "beta", "amount": 300.0, "qty": 5}),
    ]
    for doc_id, body in docs:
        r = client.put(f"/{idx}/_doc/{doc_id}?refresh=true", json=body)
        assert r.status_code == 201, r.text
    yield idx
    client.delete(f"/{idx}")


def test_sql_show_describe_select_where_order_limit(client, sales_index):
    # SHOW TABLES
    r = client.post("/_plugins/_sql", json={"query": f"SHOW TABLES LIKE '{sales_index}'"})
    assert r.status_code == 200, r.text
    schema_names = [c["name"] for c in r.json()["schema"]]
    tn_idx = schema_names.index("TABLE_NAME")
    assert [row[tn_idx] for row in r.json()["datarows"]] == [sales_index]

    # DESCRIBE
    r = client.post("/_plugins/_sql", json={"query": f"DESCRIBE TABLES LIKE '{sales_index}'"})
    assert r.status_code == 200, r.text
    d_schema = [c["name"] for c in r.json()["schema"]]
    cn_idx, tn_idx = d_schema.index("COLUMN_NAME"), d_schema.index("TYPE_NAME")
    cols = {row[cn_idx]: row[tn_idx] for row in r.json()["datarows"]}
    assert cols["region"] == "keyword" and cols["amount"] == "double"

    # SELECT + WHERE + ORDER BY + LIMIT
    r = client.post(
        "/_plugins/_sql",
        json={
            "query": f"SELECT product, amount FROM {sales_index} WHERE region IN ('eu', 'us') AND amount >= 100 ORDER BY amount DESC LIMIT 2"
        },
    )
    assert r.status_code == 200, r.text
    data = r.json()
    assert [c["name"] for c in data["schema"]] == ["product", "amount"]
    assert data["datarows"] == [["beta", 200.0], ["alpha", 150.0]]
    assert data["total"] == 2 and data["status"] == 200

    # CSV format
    r = client.post(
        "/_plugins/_sql?format=csv",
        json={"query": f"SELECT region, qty FROM {sales_index} WHERE product = 'gamma'"},
    )
    assert r.status_code == 200, r.text
    assert "text/csv" in r.headers.get("content-type", "")
    lines = r.text.strip().splitlines()
    assert lines[0] == "region,qty" and lines[1] == "us,1"


def test_sql_group_by_and_aggregates(client, sales_index):
    r = client.post(
        "/_plugins/_sql",
        json={
            "query": (
                f"SELECT region, COUNT(*) AS cnt, SUM(amount) AS total_amt, AVG(qty) AS avg_qty "
                f"FROM {sales_index} GROUP BY region ORDER BY total_amt DESC"
            )
        },
    )
    assert r.status_code == 200, r.text
    rows = r.json()["datarows"]
    assert len(rows) == 3
    by_region = {row[0]: row[1:] for row in rows}
    assert by_region["eu"] == [2, 300.0, 3.0]
    assert by_region["us"] == [2, 200.0, 2.0]
    assert by_region["apac"] == [1, 300.0, 5.0]

    # Global aggregate without GROUP BY
    r = client.post(
        "/_plugins/_sql",
        json={"query": f"SELECT COUNT(*) AS n, MIN(amount) AS lo, MAX(amount) AS hi FROM {sales_index}"},
    )
    assert r.status_code == 200, r.text
    assert r.json()["datarows"] == [[5, 50.0, 300.0]]


def test_ppl_pipeline_where_stats_sort_head_rename_dedup(client, sales_index):
    # where + fields + sort + head
    r = client.post(
        "/_plugins/_ppl",
        json={"query": f"source={sales_index} | where amount > 50 | fields product, amount | sort -amount | head 2"},
    )
    assert r.status_code == 200, r.text
    data = r.json()
    assert [c["name"] for c in data["schema"]] == ["product", "amount"]
    assert data["datarows"] == [["beta", 300.0], ["beta", 200.0]]

    # stats + by + sort + rename
    r = client.post(
        "/_plugins/_ppl",
        json={
            "query": (
                f"source={sales_index} | stats count() as cnt, sum(amount) as total by region "
                f"| sort -total, +region | rename total as revenue"
            )
        },
    )
    assert r.status_code == 200, r.text
    data = r.json()
    assert [c["name"] for c in data["schema"]] == ["cnt", "revenue", "region"]
    assert data["datarows"][0][1] == 300.0
    assert math.isclose(sum(row[1] for row in data["datarows"]), 800.0)

    # dedup
    r = client.post(
        "/_plugins/_ppl",
        json={"query": f"source={sales_index} | sort +product | dedup product | fields product"},
    )
    assert r.status_code == 200, r.text
    assert [row[0] for row in r.json()["datarows"]] == ["alpha", "beta", "gamma"]

    # _explain
    r = client.post("/_plugins/_ppl/_explain", json={"query": f"source={sales_index} | head 5"})
    assert r.status_code == 200 and "calcite" in r.json(), r.text
