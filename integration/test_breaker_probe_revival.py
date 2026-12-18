#!/usr/bin/env python3
"""Does a dead provider come back — and by WHICH mechanism?

`design.md` §8.4 has two separate recovery paths now. A background probe
(`breaker_wrap.rs::probe_task`, 10 s interval) issues a real
`GET {endpoint}/v1/models` and revives the **host** scope on any status `< 500` (401/404 prove
the host answers). Pair scopes are NOT probed: after a 30 s cool-down the first real request
for a dead `(provider, model)` pair is a single-flight canary at the front of the failover
order, and a 2xx clears only that pair.

The drill uses one provider behind a mock whose answers can be switched (so the symptom is not
masked by failover):

  P0  control: a healthy provider serves the tenant
  P1  pair recovery is real-traffic canary: a chat-503 provider trips the PAIR scope; the
      background probe does NOT clear it. After the 30 s cool-down the next real request is
      dialled as a canary, returns 200, and clears only that pair
  P2  a provider whose CHAT path is 100 % broken but whose `/v1/models` answers **404**:
      the host probe no longer wipes pair state, so waiting past the probe interval leaves the
      pair dead and the next request stays a bounded 503 (no trip -> probe-revive -> trip flap)
  P3  no false revival: a provider answering **5xx** on both paths stays dead after the probe
      interval (the host probe does not treat a 5xx as healthy, and pairs are never probed)

Run: python3 integration/test_breaker_probe_revival.py    # needs target/debug/hydra
Exit 0 pass · 1 an assertion failed · 2 could not verify.
"""
import json
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from _shared_db import env_db_url
from _tenant_fixture import seed_tenant_access
from _usage_env import usage_env

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIR = os.path.join(ROOT, ".acceptance", "breaker-probe-test")
BIN = os.environ.get("HYDRA_BIN", os.path.join(ROOT, "target", "debug", "hydra"))
ADMIN, DATA, UPSTREAM = 18830, 18831, 18839
TOKEN = "hydra-probe-admin-2026"
THRESHOLD = 5
PROBE_INTERVAL = 10          # design §8.4 / hydra_core::breaker::BreakerConfig::default
CANARY_COOLDOWN = 30         # pair canary cool-down (breaker_wrap.rs)

failures = []


def check(label, ok, detail=""):
    print(f"   {'PASS' if ok else 'FAIL'}  {label}{'  — ' + detail if detail else ''}")
    if not ok:
        failures.append(label)


def announce(label, detail):
    print(f"   ....  {label}{'  — ' + detail if detail else ''}")


MODE = {"value": "ok"}          # switchable: "ok" | "all503" | "models404_chat503" | "all500"


class Upstream(BaseHTTPRequestHandler):
    """One provider whose probe path and chat path can fail independently."""

    def _payload(self, mode, path):
        if mode == "ok":
            if path.startswith("/v1/models"):
                return 200, json.dumps({"object": "list", "data": []}).encode()
            if path.startswith("/auth"):
                return 200, json.dumps({"allowed": True, "expires_in": 300}).encode()
            return 200, json.dumps({"id": "chatcmpl-probe", "object": "chat.completion",
                                    "choices": [{"index": 0,
                                                 "message": {"role": "assistant", "content": "ok"},
                                                 "finish_reason": "stop"}],
                                    "usage": {"prompt_tokens": 5, "completion_tokens": 8,
                                              "total_tokens": 13}}).encode()
        if mode == "all503":
            return 503, b'{"error":"upstream unavailable"}'
        if mode == "models404_chat503":
            if path.startswith("/v1/models"):
                return 404, b'{"error":"no such route"}'
            if path.startswith("/auth"):
                return 200, json.dumps({"allowed": True, "expires_in": 300}).encode()
            return 503, b'{"error":"upstream unavailable"}'
        if mode == "all500":
            return 500, b'{"error":"boom"}'
        return 200, b"{}"

    def do_GET(self):
        status, payload = self._payload(MODE["value"], self.path)
        self.send_response(status)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        if length:
            self.rfile.read(length)
        status, payload = self._payload(MODE["value"], self.path)
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *a):
        pass


def call(method, url, token=None, body=None, timeout=30, host=None):
    data = None if body is None else json.dumps(body).encode()
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if host:
        headers["Host"] = host
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode(errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(errors="replace")
    except Exception as e:
        return 0, str(e)


def admin(method, path, body=None):
    return call(method, f"http://127.0.0.1:{ADMIN}/api/v1{path}", token=TOKEN, body=body)


def proxied():
    return call("POST", f"http://127.0.0.1:{DATA}/v1/chat/completions", token=CLIENT_KEY,
                host="probe.local",
                body={"model": "echo", "messages": [{"role": "user", "content": "hi"}]})


def dead_set():
    st, out = admin("GET", "/breaker")
    try:
        return json.loads(out).get("dead", [])
    except Exception:
        return [f"<unparseable HTTP {st}: {out[:60]}>"]


def wait_for(fn, budget, step=0.5):
    deadline = time.time() + budget
    while time.time() < deadline:
        if fn():
            return True
        time.sleep(step)
    return False


def start_node():
    env = dict(os.environ)
    env.update(usage_env())
    env.update({
        "HYDRA_ADMIN_TOKEN": TOKEN, "HYDRA_ADMIN_ADDR": f"127.0.0.1:{ADMIN}",
        "HYDRA_LISTEN": f"127.0.0.1:{DATA}",
        "HYDRA_DB_URL": env_db_url("probe"),
        "HYDRA_ENCRYPTION_KEY": "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=",
        "RUST_LOG": "info",
    })
    log = open(os.path.join(DIR, "probe.log"), "w")
    return subprocess.Popen([BIN], env=env, stdout=log, stderr=subprocess.STDOUT)


def stop(proc):
    if proc is not None and proc.poll() is None:
        proc.send_signal(signal.SIGKILL)
        proc.wait(timeout=10)


CLIENT_KEY = None


def seed():
    global CLIENT_KEY
    rows = [
        ("providers", {"id": "p-trap", "key": "p-trap", "name": "TRAP",
                       "endpoint": f"http://127.0.0.1:{UPSTREAM}", "weight": 1,
                       "created_at": "", "updated_at": ""}),
        ("provider-models", {"id": "pm1", "key": "echo", "name": "E", "provider_id": "p-trap",
                             "status": 1, "created_at": "", "updated_at": ""}),
        ("provider-keys", {"id": "pk1", "provider_id": "p-trap", "api_key": "sk-up",
                           "created_at": ""}),
        ("tenants", {"id": "t1", "name": "T", "domain": "probe.local",
                     "enabled": True, "cert_key": None, "cert_file": None,
                     "created_at": "", "updated_at": ""}),
        ("tenant-providers", {"id": "tp1", "tenant_id": "t1", "provider_id": "p-trap",
                              "created_at": "", "updated_at": ""}),
        ("tenant-models", {"id": "tm1", "tenant_id": "t1", "model_key": "echo",
                           "created_at": "", "updated_at": ""}),
    ]
    for path, body in rows:
        st, out = admin("POST", f"/{path}", body)
        if st not in (200, 201):
            raise SystemExit(f"[breaker-probe] CANNOT VERIFY: seeding {path} -> {st} {out[:140]}")
    CLIENT_KEY = seed_tenant_access(admin, call, data_url=DATA, tenant_id="t1",
                                    domain="probe.local")["client_key"]
    admin("POST", "/reload", {})
    time.sleep(0.3)


def trip():
    """Drive the provider into the dead-set; returns the statuses seen."""
    codes = [proxied()[0] for _ in range(THRESHOLD)]
    return codes


def main():
    if not os.path.exists(BIN):
        print(f"[breaker-probe] CANNOT VERIFY: {BIN} is not built", file=sys.stderr)
        return 2
    shutil.rmtree(DIR, ignore_errors=True)
    os.makedirs(DIR, exist_ok=True)
    upstream = ThreadingHTTPServer(("127.0.0.1", UPSTREAM), Upstream)
    upstream.daemon_threads = True
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    node = start_node()
    try:
        if not wait_for(lambda: admin("GET", "/health")[0] == 200, budget=25):
            print("[breaker-probe] CANNOT VERIFY: the node never became healthy", file=sys.stderr)
            print(open(os.path.join(DIR, "probe.log"), errors="replace").read()[-700:],
                  file=sys.stderr)
            return 2
        seed()

        # ---- P0 control ---------------------------------------------------------
        st0, body0 = proxied()
        check("P0: the healthy provider serves the tenant (control)",
              st0 == 200 and "chatcmpl-probe" in body0, f"HTTP {st0} {body0[:60]}")

        # ---- P1: pair recovery via real-traffic canary -----------------------
        MODE["value"] = "all503"
        codes = trip()
        announce("P1 the tripping requests", f"codes={codes}")
        check("P1: a provider failing on both paths is taken out after 5 failures",
              "p-trap" in dead_set(), f"codes={codes} dead={dead_set()}")
        MODE["value"] = "ok"
        t0 = time.time()
        time.sleep(PROBE_INTERVAL + 1.5)
        announce("P1 after one probe interval with no traffic", f"dead={dead_set()}")
        check("P1: the background probe does NOT clear a pair-dead provider",
              "p-trap" in dead_set(), f"dead={dead_set()}")
        remaining = CANARY_COOLDOWN + 1.5 - (time.time() - t0)
        if remaining > 0:
            time.sleep(remaining)
        st1, body1 = proxied()
        took = time.time() - t0
        announce("P1 canary recovery", f"after {took:.1f}s next HTTP {st1}, dead={dead_set()}")
        check("P1: after the 30 s cool-down a real request is a canary and succeeds",
              st1 == 200 and "chatcmpl-probe" in body1, f"HTTP {st1} {body1[:60]}")
        check("P1: ...and a successful canary revives the pair",
              dead_set() == [], f"dead={dead_set()}")

        # ---- P2: 404 probe does not wipe pair state (no flap) ------------------
        MODE["value"] = "models404_chat503"
        codes2 = trip()
        check("P2: a provider whose CHAT path always fails is taken out",
              "p-trap" in dead_set(), f"codes={codes2} dead={dead_set()}")
        time.sleep(PROBE_INTERVAL + 1.5)
        dead_after = dead_set()
        st2, _ = proxied()
        announce("P2 after a probe interval (its /v1/models answers 404, chat 503)",
                 f"dead={dead_after}; next HTTP {st2}")
        check("P2: the host probe's 404 does NOT revive the pair",
              "p-trap" in dead_after, f"dead={dead_after}")
        check("P2: ...so the next request stays a bounded failure (no trip/revive flap)",
              st2 != 200 and "p-trap" in dead_set(), f"HTTP {st2} dead={dead_set()}")

        # ---- P3: 5xx on the probe path must NOT revive --------------------------
        MODE["value"] = "all500"
        trip()
        check("P3: a provider answering 500 on BOTH paths is in the dead-set",
              "p-trap" in dead_set(), f"dead={dead_set()}")
        time.sleep(PROBE_INTERVAL + 1.5)
        announce("P3 after waiting a probe interval with no traffic", f"dead={dead_set()}")
        check("P3: ...and it STAYS dead: a 5xx is not a revival and pairs are not probed",
              "p-trap" in dead_set(), f"dead={dead_set()}")
    finally:
        stop(node)
        upstream.shutdown()

    print()
    if failures:
        print(f"BREAKER PROBE REVIVAL: FAILED ({len(failures)}): " + "; ".join(failures))
        return 1
    print("BREAKER PROBE REVIVAL: PASSED (pair canary recovery, probe does not wipe pairs, "
          "and no revival on 5xx)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
