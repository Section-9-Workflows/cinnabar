#!/usr/bin/env python3
"""Cluster supervisor for the headless Poulygon Realm client.

Owns, in order: the single-client Kubernetes Lease, first-start credential
seeding from the mounted Secret, one-time carrier setup, the reconnect loop
(mirroring the Windows survival supervisor contract), and a health endpoint.
No credential or token material is ever printed.
"""
import calendar
import json
import os
import shutil
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.request
import urllib.error
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import urlsplit, parse_qs

ROOT = Path("/opt/poulygon")
STATE_HOME = Path(os.environ.get("XDG_STATE_HOME", "/data/state"))
STATE_DIR = STATE_HOME / "poulygon" / "realms"
AUTH_MOUNT = Path(os.environ.get("POULYGON_AUTH_MOUNT", "/mnt/realm-auth"))
LEASE_NAME = os.environ.get("POULYGON_LEASE_NAME", "poulygon-realm-client")
NAMESPACE = os.environ.get("POD_NAMESPACE", "orca-workloads")
HOLDER = os.environ.get("POD_NAME", "poulygon-realm-client")
LEASE_SECONDS = 30
RENEW_EVERY = 5
RENEW_TIMEOUT = 3
# Without a confirmed renewal for this long the client is stopped. The rest of
# the lease is left for the client to exit, so it is gone before expiry.
STOP_AFTER = 22
STOP_GRACE = 4
HOLD_EXIT_CODE = 75

os.environ.setdefault("POULYGON_OBSERVER_WORLD_PATH", "/tmp/observer-world.json")
os.environ.setdefault("POULYGON_OBSERVER_AUDIO_PATH", "/tmp/observer-effects")

heartbeat = {"at": 0.0, "phase": "starting", "client_running": False}


def log(message):
    print(f"[supervisor] {message}", flush=True)


# --- Kubernetes Lease (fail-closed: no lease, no sign-in) -------------------

def api(path, method="GET", body=None, timeout=10):
    token = Path("/var/run/secrets/kubernetes.io/serviceaccount/token").read_text().strip()
    ca = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"
    ctx = ssl.create_default_context(cafile=ca)
    req = urllib.request.Request(
        f"https://kubernetes.default.svc{path}",
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, context=ctx, timeout=timeout) as resp:
            return resp.status, json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as err:
        return err.code, {}


def lease_body(holder, renew):
    now = time.strftime("%Y-%m-%dT%H:%M:%S.000000Z", time.gmtime())
    return {"spec": {"holderIdentity": holder, "leaseDurationSeconds": LEASE_SECONDS,
                     "renewTime": now, "acquireTime": now}}


def acquire_lease():
    path = f"/apis/coordination.k8s.io/v1/namespaces/{NAMESPACE}/leases/{LEASE_NAME}"
    status, body = api(path)
    if status == 404:
        status, _ = api(f"/apis/coordination.k8s.io/v1/namespaces/{NAMESPACE}/leases",
                        "POST", {"apiVersion": "coordination.k8s.io/v1", "kind": "Lease",
                                 "metadata": {"name": LEASE_NAME}, **lease_body(HOLDER, False)})
        if status in (200, 201):
            log(f"lease {LEASE_NAME} acquired (created)")
            return True
        status, body = api(path)
    if status != 200:
        log(f"lease read failed ({status}); refusing to start a client")
        return False
    holder = body.get("spec", {}).get("holderIdentity", "")
    renew = body.get("spec", {}).get("renewTime", "")
    if holder == HOLDER:
        return renew_lease(body)
    # Take over only when the recorded lease has expired.
    try:
        expiry = calendar.timegm(time.strptime(renew.split(".")[0].rstrip("Z"), "%Y-%m-%dT%H:%M:%S")) + \
            int(body.get("spec", {}).get("leaseDurationSeconds", LEASE_SECONDS))
    except Exception:
        expiry = 0
    if time.time() < expiry:
        log(f"lease held by {holder or 'unknown'} until expiry; refusing to start")
        return False
    return renew_lease(body, takeover=True)


def renew_lease(lease, takeover=False):
    """Write our claim onto the lease just read; a change since then is refused."""
    path = f"/apis/coordination.k8s.io/v1/namespaces/{NAMESPACE}/leases/{LEASE_NAME}"
    lease.update(lease_body(HOLDER, True))
    status, _ = api(path, "PUT", lease)
    if status == 200:
        if takeover:
            log(f"lease {LEASE_NAME} acquired (expired holder replaced)")
        return True
    log(f"lease renew failed ({status})")
    return False


class LeaseKeeper:
    """Renews the lease in the background and says whether the client may run.

    The main loop reads `lost`, which depends only on the clock and the last
    confirmed renewal, so a request that hangs cannot delay the stop.
    """

    def __init__(self, confirmed):
        self.confirmed = confirmed
        self.taken_by = None
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def lost(self):
        """The reason the client must stop, or None while the lease is safe."""
        if self.taken_by is not None:
            return f"lease is held by {self.taken_by}"
        age = time.monotonic() - self.confirmed
        if age >= STOP_AFTER:
            return f"no confirmed lease renewal for {int(age)}s"
        return None

    def renew_once(self):
        """One attempt. Returns None on success, else why it failed."""
        path = f"/apis/coordination.k8s.io/v1/namespaces/{NAMESPACE}/leases/{LEASE_NAME}"
        # Counted from before the request, so it never outlives the real lease.
        started = time.monotonic()
        try:
            status, lease = api(path, timeout=RENEW_TIMEOUT)
            if status != 200:
                return f"read status {status}"
            holder = lease.get("spec", {}).get("holderIdentity", "")
            if holder != HOLDER:
                self.taken_by = holder or "nobody"
                return f"held by {self.taken_by}"
            lease.update(lease_body(HOLDER, True))
            status, _ = api(path, "PUT", lease, timeout=RENEW_TIMEOUT)
        except Exception as err:
            return type(err).__name__
        if status != 200:
            return f"write status {status}"
        self.confirmed = started
        return None

    def run(self):
        failures = 0
        while not self.stopping.wait(1 if failures else RENEW_EVERY):
            if self.lost():
                return
            reason = self.renew_once()
            if reason is None:
                if failures:
                    log(f"lease renewed after {failures} failed attempts")
                failures = 0
                continue
            failures += 1
            age = time.monotonic() - self.confirmed
            log(f"lease renewal attempt {failures} failed ({reason}); "
                f"last confirmed {age:.1f}s ago")

    def close(self):
        self.stopping.set()
        self.thread.join(timeout=2 * RENEW_TIMEOUT + 1)


def release_lease():
    path = f"/apis/coordination.k8s.io/v1/namespaces/{NAMESPACE}/leases/{LEASE_NAME}"
    status, body = api(path)
    if status == 200 and body.get("spec", {}).get("holderIdentity") == HOLDER:
        body["spec"]["leaseDurationSeconds"] = 1
        body["spec"]["renewTime"] = time.strftime("%Y-%m-%dT%H:%M:%S.000000Z", time.gmtime())
        api(path, "PUT", body)
        log("lease released")


# --- Credential seeding (first start only; PVC copy is authoritative) -------

def seed_auth():
    STATE_DIR.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(STATE_DIR, 0o700)
    names = ("auth.json", "device.json", "auth.json.join-auth-v1",
             "clientId.txt", "selected-realm.json")
    target = STATE_DIR / "auth.json"
    if target.exists():
        log("using existing PVC credential copy (never overwritten from Secret)")
        for name in names:
            dst = STATE_DIR / name
            if dst.exists():
                os.chmod(dst, 0o600)
        return True
    source = AUTH_MOUNT / "auth.json"
    if not source.exists():
        log("no credential on PVC and none in Secret; cannot sign in yet")
        return False
    for name in names:
        src = AUTH_MOUNT / name
        if src.exists():
            dst = STATE_DIR / name
            shutil.copyfile(src, dst)
            os.chmod(dst, 0o600)
    log("credential seeded from Secret into PVC state dir (0600, first start only)")
    return True


# --- Carrier setup (once, persisted on the PVC) -----------------------------

def run_setup(env):
    layout_minecraft = STATE_HOME / "poulygon" / "minecraft"
    # Prepared carriers live under the per-user tree; presence of the compiled
    # assets directory with a delivery manifest marks setup as done.
    prepared = list(layout_minecraft.rglob("assets/compiled")) if layout_minecraft.exists() else []
    if prepared:
        log("carriers already prepared on PVC")
        return True
    log("running one-time carrier setup (downloads the Mojang pack once)")
    proc = subprocess.run([str(ROOT / "poulygon-realms"), "setup"],
                          env={**env, "CINNABAR_ACCEPT_MOJANG_EULA": "1"})
    return proc.returncode == 0


# --- Health endpoint ----------------------------------------------------------

class Health(BaseHTTPRequestHandler):
    def do_GET(self):
        if urlsplit(self.path).path == "/observer/audio":
            try:
                query = parse_qs(urlsplit(self.path).query)
                after = max(-1, int(query.get("after", ["-1"])[0]))
                epoch = query.get("epoch", [""])[0]
                directory = Path(os.environ["POULYGON_OBSERVER_AUDIO_PATH"])
                index = json.loads((directory / "index.json").read_text())
                if not heartbeat["client_running"]: raise OSError("client stopped")
                latest = int(index["seq"])
                if epoch != index["epoch"] or after > latest: after = latest - 2
                frames = []
                for seq in range(max(after+1, latest-2), latest+1):
                    frame = json.loads((directory / f"{seq % 10}.json").read_text())
                    if frame["seq"] != seq or frame["epoch"] != index["epoch"]: raise OSError("rollover")
                    if not -1 <= time.time()-frame["at"] <= 1: raise OSError("stale")
                    frames.append(frame)
                body = json.dumps({"frames":frames}).encode()
            except (OSError, ValueError, KeyError, TypeError):
                self.send_error(503)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if self.path == "/observer/world":
            try:
                path = Path(os.environ["POULYGON_OBSERVER_WORLD_PATH"])
                if not heartbeat["client_running"] or time.time() - path.stat().st_mtime > 20:
                    raise OSError("stale")
                with path.open("rb") as stream:
                    body = stream.read(262145)
                if len(body) > 262144: raise OSError("oversize")
            except OSError:
                self.send_error(503)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        fresh = time.time() - heartbeat["at"] < 20
        ok = fresh and heartbeat["phase"] not in ("lease-lost", "fatal")
        body = json.dumps({"phase": heartbeat["phase"],
                           "client_running": heartbeat["client_running"],
                           "heartbeat_age_seconds": round(time.time() - heartbeat["at"], 1)}).encode()
        self.send_response(200 if ok else 503)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def beat(phase, running):
    heartbeat.update(at=time.time(), phase=phase, client_running=running)


# --- Supervisor loop (mirrors Run-Survival.ps1) -------------------------------

stop = False


def on_signal(signum, _frame):
    global stop
    stop = True


def wait_seconds(seconds, child=None):
    end = time.time() + seconds
    while not stop and time.time() < end:
        if child is not None and child.poll() is not None:
            return
        beat("waiting", child is not None and child.poll() is None)
        time.sleep(1)


def stop_client(child, grace):
    """End the client and its network core; return only once both are gone.

    The core is a separate process and holds the Realm connection, so it must
    not outlive the client that started it.
    """
    if child is None:
        return
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            pass
    try:
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    child.wait()
    # The core is handed to this process when its parent ends; collect it.
    try:
        while True:
            os.waitpid(-child.pid, 0)
    except ChildProcessError:
        pass


def main():
    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    threading.Thread(target=lambda: HTTPServer(("0.0.0.0", 8080), Health).serve_forever(),
                     daemon=True).start()
    env = dict(os.environ)
    confirmed = time.monotonic()
    try:
        acquired = acquire_lease()
    except Exception as err:
        log(f"lease request failed ({type(err).__name__}); refusing to start a client")
        acquired = False
    if not acquired:
        beat("fatal", False)
        log("exiting without starting a client (single-active-client guarantee)")
        return 1
    keeper = LeaseKeeper(confirmed)
    child = None
    try:
        if not seed_auth():
            beat("fatal", False)
            return 1
        if not run_setup(env):
            beat("fatal", False)
            log("carrier setup failed; not starting a client")
            return 1
        delay = 15
        while not stop:
            reason = keeper.lost()
            if reason:
                beat("lease-lost", False)
                log(f"{reason}; not starting a client")
                return 1
            beat("running", True)
            started = time.time()
            child = subprocess.Popen([str(ROOT / "poulygon-realms"), "observe"], env=env,
                                     start_new_session=True)
            while child.poll() is None and not stop:
                reason = keeper.lost()
                if reason:
                    beat("lease-lost", True)
                    log(f"{reason}; stopping the client")
                    stop_client(child, STOP_GRACE)
                    # A restarted container must win the lease again first.
                    return 1
                beat("running", True)
                time.sleep(1)
            if stop and child.poll() is None:
                child.terminate()
                patience = time.monotonic() + 20
                while child.poll() is None and time.monotonic() < patience \
                        and not keeper.lost():
                    time.sleep(0.2)
                stop_client(child, STOP_GRACE)
            code = child.poll()
            stop_client(child, 0)
            ran = time.time() - started
            beat("exited", False)
            log(f"client exited code={code} after {int(ran)}s")
            if stop:
                break
            if code == HOLD_EXIT_CODE:
                # Storage hold: drain the spool, retrying every 60 s, min 15 s cooldown.
                hold_started = time.time()
                while not stop:
                    drain = subprocess.run([str(ROOT / "poulygon-realms"), "upload-spool"], env=env)
                    if drain.returncode == 0:
                        wait_seconds(max(0, 15 - (time.time() - hold_started)))
                        break
                    wait_seconds(60)
                delay = 15
                continue
            if code == 0:
                log("client exited cleanly; supervisor stopping")
                break
            if ran >= 120:
                delay = 15
            log(f"reconnecting in {delay}s (lease held across attempts)")
            wait_seconds(delay)
            delay = min(300, delay * 2)
    finally:
        # Never give the lease up while a client may still be connected.
        stop_client(child, STOP_GRACE)
        keeper.close()
        try:
            release_lease()
        except Exception as err:
            log(f"lease release failed ({type(err).__name__}); it will expire")
    return 0


if __name__ == "__main__":
    sys.exit(main())
