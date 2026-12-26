"""ISM (/_plugins/_ism) and S3-compatible snapshot repository tests."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
import urllib.parse
import uuid
import pytest


pytestmark = pytest.mark.ops


def _uid(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:8]}"


class _MockS3State:
    def __init__(self):
        self.objects: dict[str, bytes] = {}
        self.auth_headers: list[str] = []
        self.lock = threading.Lock()


@pytest.fixture
def mock_s3():
    state = _MockS3State()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def _record_auth(self):
            auth = self.headers.get("Authorization", "")
            with state.lock:
                state.auth_headers.append(auth)

        def do_PUT(self):
            self._record_auth()
            parsed = urllib.parse.urlsplit(self.path)
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            with state.lock:
                state.objects[parsed.path] = body
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self):
            self._record_auth()
            parsed = urllib.parse.urlsplit(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            if qs.get("list-type") == ["2"]:
                prefix = qs.get("prefix", [""])[0]
                bucket_prefix = parsed.path.rstrip("/") + "/"
                with state.lock:
                    keys = [
                        p[len(bucket_prefix):]
                        for p in sorted(state.objects.keys())
                        if p.startswith(bucket_prefix + prefix)
                    ]
                items = "".join(f"<Contents><Key>{k}</Key></Contents>" for k in keys)
                xml = f'<?xml version="1.0" encoding="UTF-8"?><ListBucketResult>{items}</ListBucketResult>'.encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/xml")
                self.send_header("Content-Length", str(len(xml)))
                self.end_headers()
                self.wfile.write(xml)
                return
            with state.lock:
                data = state.objects.get(parsed.path)
            if data is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_DELETE(self):
            self._record_auth()
            parsed = urllib.parse.urlsplit(self.path)
            with state.lock:
                state.objects.pop(parsed.path, None)
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.end_headers()

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    yield f"http://127.0.0.1:{port}", state
    srv.shutdown()
    srv.server_close()


def test_ism_policy_crud_and_lifecycle_execution(client):
    pid = _uid("ism-pol")
    idx_prefix = _uid("ism-logs")
    idx = f"{idx_prefix}-001"
    policy = {
        "policy": {
            "description": "Hot -> Warm (read_only) -> Delete lifecycle",
            "default_state": "hot",
            "states": [
                {
                    "name": "hot",
                    "actions": [],
                    "transitions": [
                        {"state_name": "warm", "conditions": {"min_doc_count": 2}}
                    ],
                },
                {
                    "name": "warm",
                    "actions": [{"read_only": {}}],
                    "transitions": [
                        {"state_name": "delete", "conditions": {"min_doc_count": 2}}
                    ],
                },
                {
                    "name": "delete",
                    "actions": [{"delete": {}}],
                    "transitions": [],
                },
            ],
            "ism_template": [
                {"index_patterns": [f"{idx_prefix}-*"], "priority": 100}
            ],
        }
    }

    r = client.put(f"/_plugins/_ism/policies/{pid}", json=policy)
    assert r.status_code == 201 and r.json()["_id"] == pid, r.text

    try:
        # GET single and list
        r = client.get(f"/_plugins/_ism/policies/{pid}")
        assert r.status_code == 200 and r.json()["policy"]["default_state"] == "hot"
        r = client.get("/_plugins/_ism/policies")
        assert r.status_code == 200 and r.json()["total_policies"] >= 1

        # Create matching index with 2 docs -> ism_template auto-attaches on explain/execute
        assert client.put(f"/{idx}/_doc/1?refresh=true", json={"m": 1}).status_code == 201
        assert client.put(f"/{idx}/_doc/2?refresh=true", json={"m": 2}).status_code == 201

        r = client.get(f"/_plugins/_ism/explain/{idx}")
        assert r.status_code == 200, r.text
        assert r.json()[idx]["policy_id"] == pid
        assert r.json()[idx]["state"]["name"] == "hot"

        # Cycle 1: hot -> warm (min_doc_count=2 met)
        r = client.post("/_plugins/_ism/execute")
        assert r.status_code == 200, r.text
        r = client.get(f"/_plugins/_ism/explain/{idx}")
        assert r.json()[idx]["state"]["name"] == "warm"

        # Cycle 2: warm runs read_only action and transitions -> delete
        r = client.post("/_plugins/_ism/execute")
        assert r.status_code == 200, r.text
        r = client.get(f"/_plugins/_ism/explain/{idx}")
        assert r.json()[idx]["state"]["name"] == "delete"

        # Cycle 3: delete state removes the index
        r = client.post("/_plugins/_ism/execute")
        assert r.status_code == 200, r.text
        assert client.head(f"/{idx}").status_code == 404
    finally:
        client.delete(f"/{idx}")
        r = client.delete(f"/_plugins/_ism/policies/{pid}")
        assert r.status_code == 200 and r.json()["result"] == "deleted"


def test_s3_snapshot_repo_sigv4_backup_and_restore(client, mock_s3):
    endpoint, state = mock_s3
    repo = _uid("s3-repo")
    idx = _uid("s3-idx")
    snap = _uid("s3-snap")

    r = client.put(
        f"/_snapshot/{repo}",
        json={
            "type": "s3",
            "settings": {
                "bucket": "backups",
                "base_path": "cluster1",
                "endpoint": endpoint,
                "region": "us-east-1",
                "access_key": "AKIAEXAMPLE",
                "secret_key": "SECRETEXAMPLE",
                "path_style_access": True,
                "compress": True,
            },
        },
    )
    assert r.status_code == 200 and r.json()["acknowledged"] is True, r.text

    try:
        # Verify S3 repo (signs request with AWS4-HMAC-SHA256)
        r = client.post(f"/_snapshot/{repo}/_verify")
        assert r.status_code == 200 and len(r.json()["nodes"]) >= 1, r.text
        assert any("AWS4-HMAC-SHA256" in h for h in state.auth_headers), state.auth_headers

        # Index data & take S3 snapshot
        assert client.put(f"/{idx}/_doc/1?refresh=true", json={"msg": "stored in s3"}).status_code == 201
        r = client.put(
            f"/_snapshot/{repo}/{snap}?wait_for_completion=true",
            json={"indices": idx},
        )
        assert r.status_code == 200 and r.json()["snapshot"]["state"] == "SUCCESS", r.text

        # List snapshots via S3 ListObjectsV2 XML
        r = client.get(f"/_snapshot/{repo}/_all")
        assert r.status_code == 200, r.text
        assert any(s["snapshot"] == snap for s in r.json()["snapshots"])

        # Delete index & restore from S3
        assert client.delete(f"/{idx}").status_code == 200
        r = client.post(f"/_snapshot/{repo}/{snap}/_restore?wait_for_completion=true", json={"indices": idx})
        assert r.status_code == 200 and r.json()["snapshot"]["indices"] == [idx], r.text

        # Verify restored doc
        r = client.get(f"/{idx}/_doc/1")
        assert r.status_code == 200 and r.json()["_source"]["msg"] == "stored in s3", r.text

        # Delete snapshot from S3
        r = client.delete(f"/_snapshot/{repo}/{snap}")
        assert r.status_code == 200 and r.json()["acknowledged"] is True, r.text
        assert client.get(f"/_snapshot/{repo}/{snap}").status_code == 404
    finally:
        client.delete(f"/{idx}")
        client.delete(f"/_snapshot/{repo}")
