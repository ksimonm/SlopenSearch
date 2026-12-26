"""Security RBAC API, OpenSearch Dashboards handshake, and Alerting tests."""

from __future__ import annotations

import http.server
import json
import threading
import uuid

import pytest

pytestmark = pytest.mark.ops


def _uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:8]}"


class TestSecurityRBACAndDashboards:
    def test_dashboards_handshake_and_saved_objects(self, client):
        # 1. Core endpoints OpenSearch Dashboards calls on startup
        root = client.get("/")
        assert root.status_code == 200
        assert root.json()["version"]["distribution"] == "opensearch"

        health = client.get("/_plugins/_security/health")
        assert health.status_code == 200
        assert health.json()["status"] == "UP"

        authinfo = client.get("/_plugins/_security/authinfo")
        assert authinfo.status_code == 200
        assert authinfo.json()["user_name"]

        account = client.get("/_plugins/_security/api/account")
        assert account.status_code == 200
        assert "user_name" in account.json()

        tenantinfo = client.get("/_plugins/_security/tenantinfo")
        assert tenantinfo.status_code == 200

        # 2. System index (.opensearch_dashboards) saved object lifecycle
        sys_idx = f".opensearch_dashboards_{uuid.uuid4().hex[:6]}"
        try:
            assert client.put(f"/{sys_idx}", json={"settings": {"number_of_shards": 1, "number_of_replicas": 0}}).status_code == 200
            r = client.put(
                f"/{sys_idx}/_doc/index-pattern:logs",
                params={"refresh": "true"},
                json={"type": "index-pattern", "index-pattern": {"title": "logs-*", "timeFieldName": "@timestamp"}},
            )
            assert r.status_code in (200, 201)
            res = client.post(
                f"/{sys_idx}/_search",
                json={"query": {"term": {"type.keyword": "index-pattern"}}},
            )
            assert res.status_code == 200
            assert res.json()["hits"]["total"]["value"] == 1
        finally:
            client.delete(f"/{sys_idx}")

    def test_rbac_roles_rolesmapping_and_internalusers_crud(self, client):
        role = _uid("analyst-role")
        user = _uid("analyst-user")

        try:
            # Create & get role
            r = client.put(
                f"/_plugins/_security/api/roles/{role}",
                json={
                    "description": "Read-only logs analyst",
                    "cluster_permissions": ["cluster_composite_ops_ro"],
                    "index_permissions": [{"index_patterns": ["logs-*"], "allowed_actions": ["read"]}],
                },
            )
            assert r.status_code == 201, r.text
            assert r.json()["status"] == "CREATED"

            got = client.get(f"/_plugins/_security/api/roles/{role}")
            assert got.status_code == 200
            assert got.json()[role]["description"] == "Read-only logs analyst"

            # Update role -> 200 OK
            upd = client.put(
                f"/_plugins/_security/api/roles/{role}",
                json={"description": "Updated analyst"},
            )
            assert upd.status_code == 200
            assert upd.json()["status"] == "OK"

            # Role mapping CRUD
            rm = client.put(
                f"/_plugins/_security/api/rolesmapping/{role}",
                json={"backend_roles": ["analysts"], "users": [user]},
            )
            assert rm.status_code == 201
            assert client.get(f"/_plugins/_security/api/rolesmapping/{role}").json()[role]["users"] == [user]

            # Internal user CRUD (password hashed, never leaked)
            u = client.put(
                f"/_plugins/_security/api/internalusers/{user}",
                json={"password": "SuperSecretPassword123!", "backend_roles": ["analysts"]},
            )
            assert u.status_code == 201
            u_body = client.get(f"/_plugins/_security/api/internalusers/{user}").json()[user]
            assert "password" not in u_body
            assert u_body["hash"].startswith("$slop$")
            assert u_body["backend_roles"] == ["analysts"]

            # List endpoints include created entries
            assert role in client.get("/_plugins/_security/api/roles").json()
            assert role in client.get("/_plugins/_security/api/rolesmapping").json()
            assert user in client.get("/_plugins/_security/api/internalusers").json()
        finally:
            client.delete(f"/_plugins/_security/api/internalusers/{user}")
            client.delete(f"/_plugins/_security/api/rolesmapping/{role}")
            client.delete(f"/_plugins/_security/api/roles/{role}")

        assert client.get(f"/_plugins/_security/api/roles/{role}").status_code == 404


class TestAlertingMonitors:
    def test_monitor_crud_execute_webhook_and_acknowledge(self, client):
        idx = _uid("alert-logs")
        received_webhooks: list[dict] = []

        class _WebhookHandler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n)
                received_webhooks.append(json.loads(raw.decode("utf-8")))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, format, *args):
                pass

        srv = http.server.HTTPServer(("127.0.0.1", 0), _WebhookHandler)
        wh_port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()

        mon_id = None
        try:
            assert client.put(f"/{idx}", json={"settings": {"number_of_shards": 1, "number_of_replicas": 0}}).status_code == 200
            for i in range(3):
                assert client.put(
                    f"/{idx}/_doc/err-{i}",
                    params={"refresh": "true"},
                    json={"level": "ERROR", "service": "checkout", "code": 500},
                ).status_code in (200, 201)

            # Create monitor
            monitor_def = {
                "name": "checkout-500-spike",
                "type": "monitor",
                "monitor_type": "query_level_monitor",
                "enabled": True,
                "schedule": {"period": {"interval": 1, "unit": "MINUTES"}},
                "inputs": [
                    {
                        "search": {
                            "indices": [idx],
                            "query": {"size": 0, "query": {"term": {"level.keyword": "ERROR"}}},
                        }
                    }
                ],
                "triggers": [
                    {
                        "id": "trig-1",
                        "name": "high-error-count",
                        "severity": "1",
                        "condition": {"script": {"source": "ctx.results[0].hits.total.value >= 3", "lang": "painless"}},
                        "actions": [
                            {
                                "id": "act-1",
                                "name": "notify-webhook",
                                "webhook": {"url": f"http://127.0.0.1:{wh_port}/hook"},
                            }
                        ],
                    }
                ],
            }
            cr = client.post("/_plugins/_alerting/monitors", json=monitor_def)
            assert cr.status_code == 201, cr.text
            mon_id = cr.json()["_id"]
            assert cr.json()["_version"] == 1

            # Get & search monitors
            assert client.get(f"/_plugins/_alerting/monitors/{mon_id}").json()["monitor"]["name"] == "checkout-500-spike"
            sr = client.post("/_plugins/_alerting/monitors/_search", json={"query": {"match_all": {}}})
            assert sr.status_code == 200
            assert any(h["_id"] == mon_id for h in sr.json()["hits"]["hits"])

            # Dry-run execute: triggers but does NOT create alert or fire webhook
            dry = client.post(f"/_plugins/_alerting/monitors/{mon_id}/_execute", params={"dryrun": "true"})
            assert dry.status_code == 200, dry.text
            assert dry.json()["trigger_results"]["trig-1"]["triggered"] is True
            assert len(received_webhooks) == 0
            assert len(client.get("/_plugins/_alerting/monitors/alerts", params={"monitor_id": mon_id}).json()["alerts"]) == 0

            # Live execute: triggers, creates ACTIVE alert, fires webhook
            live = client.post(f"/_plugins/_alerting/monitors/{mon_id}/_execute")
            assert live.status_code == 200, live.text
            assert live.json()["trigger_results"]["trig-1"]["triggered"] is True
            assert len(received_webhooks) == 1
            assert received_webhooks[0]["monitor_name"] == "checkout-500-spike"
            assert received_webhooks[0]["total_hits"] == 3

            alerts = client.get("/_plugins/_alerting/monitors/alerts", params={"monitor_id": mon_id}).json()["alerts"]
            assert len(alerts) == 1
            alert_id = alerts[0]["id"]
            assert alerts[0]["state"] == "ACTIVE"

            # Acknowledge alert
            ack = client.post(
                f"/_plugins/_alerting/monitors/{mon_id}/_acknowledge/alerts",
                json={"alerts": [alert_id]},
            )
            assert ack.status_code == 200, ack.text
            assert len(ack.json()["acknowledged"]) == 1
            assert ack.json()["acknowledged"][0]["state"] == "ACKNOWLEDGED"

            # Verify alert state updated
            acked = client.get(
                "/_plugins/_alerting/monitors/alerts",
                params={"monitor_id": mon_id, "state": "ACKNOWLEDGED"},
            ).json()["alerts"]
            assert len(acked) == 1 and acked[0]["id"] == alert_id

            # Update monitor -> version 2
            monitor_def["name"] = "checkout-500-spike-v2"
            up = client.put(f"/_plugins/_alerting/monitors/{mon_id}", json=monitor_def)
            assert up.status_code == 200
            assert up.json()["_version"] == 2
        finally:
            srv.shutdown()
            if mon_id:
                assert client.delete(f"/_plugins/_alerting/monitors/{mon_id}").status_code == 200
                assert client.get(f"/_plugins/_alerting/monitors/{mon_id}").status_code == 404
            client.delete(f"/{idx}")
