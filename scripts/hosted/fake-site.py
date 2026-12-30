#!/usr/bin/env python3
"""A stand-in for what omacloud.computer does for an account with storage
there (server/src/paid.ts: /api/storage, /api/recovery), for
scripts/hosted-storage.sh. The bucket and key it hands out are the ones it
is started with, on scripts/fake-s3.py.

  fake-site.py <port file> <log folder> <s3 endpoint> <bucket> <key id> <key secret>

Storage is free up to 1 GB. A subscription with storage counts as paid for
while the file `paid` is in the log folder, and then holds 100 GB. With
`too-many` there, the network has set up as many free accounts as it may
today. What a computer leaves for its recovery code is written to
`recovery.json` there, and the key it leaves for the others to `record`.
With `taken` there the key was taken back: the storage is over its plan,
and gets no new key until it's paid for. A new key is the one in `next-key`
(its id and secret), once there's one, and stays the key handed out.
"""
import json, re, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

log = Path(sys.argv[2])
log.mkdir(parents=True, exist_ok=True)
endpoint, bucket, key_id, key_secret = sys.argv[3:7]
QUOTA, FREE = 100_000_000_000, 1_000_000_000


class Handler(BaseHTTPRequestHandler):
    disable_nagle_algorithm = True

    def log_message(self, *args):
        pass

    def answer(self, status, body):
        body = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def handle_any(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        path, method = self.path, self.command
        kept = log / "recovery.json"
        # asked for with no key: by the account the recovery code names
        lost = re.fullmatch(r"/api/recovery/([0-9a-f]{64})", path)
        if lost and method == "GET":
            left = json.loads(kept.read_text()) if kept.exists() else {}
            if left.get("account") == lost[1]:
                return self.answer(200, {"sealed": left["sealed"]})
            return self.answer(404, {"error": {"code": "not_found", "message": "no storage here is that account's"}})
        given = re.fullmatch(r"Bearer ([0-9a-f]{64})", self.headers.get("Authorization") or "")
        if not given:
            return self.answer(401, {"error": {"code": "no_key", "message": "this needs the account's key"}})
        paid = (log / "paid").exists()
        plan, quota = ("100gb", QUOTA) if paid else ("free", FREE)
        if method == "GET" and path == "/api/subscription":
            return self.answer(200, {
                "active": paid,
                "status": "active" if paid else "none",
                "until": 0,
                "plan": "100gb" if paid else "none",
                "storage": QUOTA if paid else 0,
            })
        if method == "POST" and path == "/api/plan":
            (log / "plan").write_text(json.loads(body)["plan"])
            return self.answer(200, {"plan": json.loads(body)["plan"], "changed": True})
        if method == "POST" and path == "/api/portal":
            if not paid:
                return self.answer(402, {"error": {"code": "not_subscribed", "message": "there's no subscription to manage"}})
            return self.answer(200, {"url": "https://billing.stripe.com/p/test"})
        record, current = log / "record", log / "current"
        in_use = current.read_text().split() if current.exists() else [key_id, key_secret]
        if method == "GET" and path == "/api/storage":
            # as full as the file `used` says, in bytes
            used = int((log / "used").read_text()) if (log / "used").exists() else 0
            left = record.read_text() if record.exists() else None
            return self.answer(200, {"bucket": bucket, "endpoint": endpoint, "plan": plan, "quota": quota, "used": used, "requests": 0, "record": left})
        if method == "PUT" and path == "/api/storage/key":
            asked = json.loads(body)
            if (log / "taken").exists() or asked["access_key_id"] != in_use[0]:
                return self.answer(409, {"error": {"code": "not_in_use", "message": "that isn't the storage's key now"}})
            record.write_text(asked["record"])
            return self.answer(200, {"kept": True})
        if method == "POST" and path == "/api/storage":
            if (log / "taken").exists():
                if not paid:
                    return self.answer(402, {"error": {"code": "over_quota", "message": "the storage holds 3.5 GB, more than the free 1 GB: `omacloud subscription plan 100gb` gets 100 GB for $3.99 a month"}})
                (log / "taken").unlink()
            if (log / "next-key").exists():
                (log / "next-key").replace(current)
                in_use = current.read_text().split()
                record.unlink(missing_ok=True)
            asked = log / "keys-asked"
            new = not asked.exists() or given[1] not in asked.read_text().split()
            if not paid and new and (log / "too-many").exists():
                return self.answer(429, {"error": {"code": "too_many", "message": "this network has set up 3 free accounts today: try again tomorrow, or `omacloud subscription plan 100gb` gets 100 GB for $3.99 a month"}})
            with asked.open("a") as f:
                f.write(given[1] + "\n")
            return self.answer(200, {
                "bucket": bucket,
                "endpoint": endpoint,
                "region": "us-east-1",
                "access_key_id": in_use[0],
                "secret_access_key": in_use[1],
                "plan": plan,
                "quota": quota,
            })
        if method == "PUT" and path == "/api/recovery":
            kept.write_bytes(body)
            return self.answer(200, {"kept": True})
        self.answer(404, {"error": {"code": "not_found", "message": "nothing is here"}})

    do_GET = do_PUT = do_POST = do_DELETE = handle_any


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
Path(sys.argv[1]).write_text(str(server.server_address[1]))
server.serve_forever()
