#!/usr/bin/env python3
"""End-to-end check of managed apps (docs/apps.md) with real processes against each other.

    scripts/apps-e2e.py [--keep] [--skip-build] [--only s1,s2,...]

What runs:
- PostgreSQL 16 in the container adb-apps-e2e-pg (127.0.0.1, a free port, --memory 512m).
- The real agent-devbox-server: --role all --dev-auth --runtime memory --source local, the real
  templates/, deployer token files and a gateway secret file. --memory-runtime-dir makes the memory
  runtime write each workspace token where a pod's Secret mount would put it.
- The real workspace-ctl helper on a scratch project directory per workspace.
- The real agent-devbox CLI (verbs with --json) and `agent-devbox mcp` over stdio. AGENT_DEVBOX_SSH
  points at bin/ssh-shim, which stands in for ssh + tunnel + sshd: it asks the API for a tunnel
  ticket with the chat's writer session exactly as `agent-devbox ssh-proxy` does (refusing like ssh
  when the API refuses), then execs the local workspace-ctl tool-server with the pod's environment.
- A stand-in deployer (StandInDeployer below) that calls the real /deployer/v1/{target} routes with
  each target's token, sending what agent-devbox-deployer sends. The real agent-devbox-deployer runs
  in s9 with --dry-run --dry-run-empty-cluster --once --artifact-source dir for both targets.
- Builds: by default the server's build command is the real pipeline/local-build.sh (behind a
  recorder that writes the names of the variables the build received) on one bounded buildx builder,
  adb-apps-e2e-builder (4 GiB, 2 CPUs; it pulls base images and packages from public registries).
  Its buildx state lives in a scratch DOCKER_CONFIG. --skip-build uses bin/stand-in-build instead,
  which writes status.json, an OCI-layout image.tar and evidence.json the way local-build.sh does.

Scratch lives in target-scratch/apps-e2e/ (removed at the end unless --keep). The containers
adb-apps-e2e-pg and adb-apps-e2e-backup, the builder adb-apps-e2e-builder (its container and state
volume) and the BuildKit image when this run pulled it are removed by exact name at the end, and at
the start if an earlier run left them. Binaries come from $CARGO_TARGET_DIR/debug (or target/debug)
after `cargo build --locked --workspace --bins` and are copied into scratch.

The module also serves scripts/apps-cluster-e2e.py, which imports Lab and the helpers from here.

Exit status 1 when any scenario failed. BLOCKED rows name a prerequisite this host lacks.
"""

import argparse
import base64
import hashlib
import json
import os
import queue
import re
import secrets
import shutil
import signal
import socket
import subprocess as sp
import sys
import tarfile
import threading
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRATCH = ROOT / "target-scratch" / "apps-e2e"
PG = "adb-apps-e2e-pg"
BACKUP = "adb-apps-e2e-backup"
BUILDER = "adb-apps-e2e-builder"
BUILDKIT_CONTAINER = f"buildx_buildkit_{BUILDER}0"
BUILDKIT_VOLUME = f"{BUILDKIT_CONTAINER}_state"
# Named in s10 so that the real build stops at its first docker step without the network.
NO_BUILDER = "adb-apps-e2e-offline"
VENDOR_TGZ = ROOT / "target-scratch/vendor/basis-ui-0.1.0.tgz"
BUILDKIT_DIGEST = "sha256:b059f8d7226d0b326bc871af489a5dddf65e36af4d20d14251b072974d9ee87c"
BUILDKIT_IMAGE = f"moby/buildkit:v0.34.0@{BUILDKIT_DIGEST}"
BUILDKIT_REF = f"moby/buildkit@{BUILDKIT_DIGEST}"
PORTAL = "https://devbox.contoso.test"
PROD_DOMAIN = "apps.contoso-apps.test"
DEV_DOMAIN = "review.contoso-review.test"
BOB, CAROL, DANA = "bob@contoso.com", "carol@contoso.com", "dana@contoso.com"
ADMIN_GROUP = "33333333-3333-3333-3333-333333333333"
ENV_ID = "fi/python-data"
FAILPOINT_EXIT = 86
SAVE_IGNORED_DIRS = {
    ".git", "node_modules", "dist", "build", ".venv", "venv", "__pycache__", ".pytest_cache",
    ".ruff_cache", ".mypy_cache", ".adb", "test-results", "playwright-report", "coverage",
}
# What a browser sends with a form post it navigates to from a page of the same origin.
BROWSER_POST = {"Origin": PORTAL, "Sec-Fetch-Site": "same-origin", "Sec-Fetch-Mode": "navigate",
                "Sec-Fetch-User": "?1", "Sec-Fetch-Dest": "document"}
# crates/source/src/local.rs BUILD_ENV and BUILD_ENV_PREFIX.
BUILD_ENV_ALLOWED = {
    "PATH", "HOME", "TMPDIR", "LANG", "DOCKER_HOST", "DOCKER_CONFIG", "XDG_RUNTIME_DIR", "ADB_BASIS_UI_TGZ",
    "ADB_BUILDX_BUILDER", "ADB_BUILDKIT_IMAGE", "ADB_NPM_REGISTRY", "ADB_UV_INDEX_URL", "HTTP_PROXY",
    "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
}
NO_REDIRECT = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    type("NoRedirect", (urllib.request.HTTPRedirectHandler,), {"redirect_request": lambda *a, **k: None}),
)


class Failure(Exception):
    pass


class Blocked(Exception):
    pass


def expect(cond, message):
    if not cond:
        raise Failure(message)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_until(check, timeout, what, interval=0.5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        last = check()
        if last:
            return last
        time.sleep(interval)
    raise Failure(f"timed out after {timeout}s waiting for {what}")


def run(args, timeout=120, check=True, **kwargs):
    proc = sp.run([str(a) for a in args], capture_output=True, text=True, timeout=timeout, **kwargs)
    if check and proc.returncode != 0:
        raise Failure(f"{' '.join(map(str, args[:4]))} exited {proc.returncode}: {proc.stderr.strip()[-800:]}")
    return proc


def http(method, url, headers=None, body=None, timeout=60):
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
        headers = {"Content-Type": "application/json", **(headers or {})}
    req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with NO_REDIRECT.open(req, timeout=timeout) as resp:
            return resp.status, resp.headers, resp.read()
    except urllib.error.HTTPError as err:
        return err.code, err.headers, err.read()


def unwrap(raw):
    """The API's envelope (`{ok, data}` or `{ok, error}`) or a bare body."""
    try:
        value = json.loads(raw)
    except (ValueError, TypeError):
        return None
    if isinstance(value, dict) and "ok" in value and ("data" in value or "error" in value):
        return value.get("data") if value["ok"] else value
    return value


def reason_of(body):
    return (((body or {}).get("error") or {}).get("details") or {}).get("reason")


def set_cookies(hdrs):
    return hdrs.get_all("Set-Cookie") or []


def cookie_named(hdrs, name):
    return next((c for c in set_cookies(hdrs) if c.startswith(name + "=")), None)


def json_stream(text):
    """Every JSON value in `text`, one after another (the deployer prints them pretty)."""
    decoder, out, i = json.JSONDecoder(), [], 0
    while True:
        while i < len(text) and text[i] not in "{[":
            i += 1
        if i >= len(text):
            return out
        value, i = decoder.raw_decode(text, i)
        out.append(value)


def git_blob_sha(data):
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def project_tree(root):
    """{path: (mode, blob sha)} of a project directory, skipping what a save never holds."""
    tree = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in SAVE_IGNORED_DIRS)
        for name in filenames:
            path = Path(dirpath) / name
            rel = path.relative_to(root).as_posix()
            mode = "100755" if os.access(path, os.X_OK) else "100644"
            tree[rel] = (mode, git_blob_sha(path.read_bytes()))
    return tree


def credential_line():
    # Built from parts so this file never holds a credential-shaped string.
    return "token = '" + "gh" + "p_" + "a" * 36 + "'\n"


def now_utc():
    return datetime.now(timezone.utc)


def parse_time(raw):
    return datetime.fromisoformat(raw.replace("Z", "+00:00")) if raw else None


# ---------------------------------------------------------------------------------------------
# Files written into scratch
# ---------------------------------------------------------------------------------------------

SSH_SHIM = r'''#!/usr/bin/env python3
# apps-e2e stand-in for ssh + tunnel + sshd. Takes the arguments the adapter gives ssh
# (-T -F CONFIG -o ... -L ... adb-<workspace> workspace-ctl tool-server), asks the API for a
# tunnel ticket with the chat's writer session as `agent-devbox ssh-proxy` does, and on success
# execs the local workspace-ctl with the pod's environment. Refuses with exit 255 like ssh.
import json, os, sys, urllib.request, urllib.error
SCRATCH = __SCRATCH__
args = sys.argv[1:]
i, rest = 0, []
while i < len(args):
    a = args[i]
    if a in ("-F", "-o", "-L", "-p", "-i", "-l"):
        i += 2
        continue
    if a.startswith("-"):
        i += 1
        continue
    rest = args[i:]
    break
with open(os.path.join(SCRATCH, "logs", "shim.log"), "a") as log:
    log.write(json.dumps({"pid": os.getpid(), "argv": args}) + "\n")
if len(rest) < 2 or not rest[0].startswith("adb-") or rest[1:] != ["workspace-ctl", "tool-server"]:
    sys.stderr.write("ssh-shim: unexpected arguments %r\n" % (args,))
    sys.exit(255)
ws = rest[0][len("adb-"):]
api = os.environ["AGENT_DEVBOX_URL"].rstrip("/")
headers = {"X-Dev-User": os.environ.get("AGENT_DEVBOX_DEV_USER", "")}
if os.environ.get("AGENT_DEVBOX_DEV_GROUPS"):
    headers["X-Dev-Groups"] = os.environ["AGENT_DEVBOX_DEV_GROUPS"]
if os.environ.get("AGENT_DEVBOX_EDITOR_SESSION"):
    headers["x-adb-editor-session"] = os.environ["AGENT_DEVBOX_EDITOR_SESSION"]
req = urllib.request.Request(api + "/api/v1/workspaces/" + ws + "/tunnel-ticket", data=b"", method="POST", headers=headers)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
try:
    opener.open(req, timeout=30).read()
except urllib.error.HTTPError as err:
    sys.stderr.write("ssh-shim: tunnel ticket refused (%d): %s\n" % (err.code, err.read().decode(errors="replace")[:600]))
    sys.exit(255)
except OSError as err:
    sys.stderr.write("ssh-shim: cannot reach the API: %s\n" % err)
    sys.exit(255)
with open(os.path.join(SCRATCH, "logs", "shim-pids"), "a") as pids:
    pids.write("%d\n" % os.getpid())
home = os.path.join(SCRATCH, "ws", ws)
os.makedirs(os.path.join(home, "repo"), exist_ok=True)
os.makedirs(os.path.join(home, "state"), exist_ok=True)
env = {
    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
    "HOME": home,
    "LANG": "C.UTF-8",
    "AGENT_DEVBOX_POD_API_URL": api,
    "AGENT_DEVBOX_POD_TOKEN_FILE": os.path.join(SCRATCH, "runtime", ws, "workspace_token"),
    "AGENT_DEVBOX_PROJECT_ROOT": os.path.join(home, "repo"),
    "AGENT_DEVBOX_STATE_DIR": os.path.join(home, "state"),
}
helper = os.path.join(SCRATCH, "bin", "workspace-ctl")
os.execve(helper, [helper, "tool-server"], env)
'''

# The server runs the build command with a cleared environment; this records which variable
# names reached it (never their values) beside the request, then execs the real build.
ENV_RECORDER = r'''#!/usr/bin/env python3
import json, os, sys
request = os.path.abspath(sys.argv[1])
with open(os.path.join(os.path.dirname(request), "env-names.json"), "w", encoding="utf-8") as f:
    json.dump(sorted(os.environ), f)
os.execv(__TARGET__, [__TARGET__, request])
'''

STAND_IN_BUILD = r'''#!/usr/bin/env python3
# apps-e2e stand-in for pipeline/local-build.sh, used with --skip-build. Same contract:
# `stand-in-build BUILDS_DIR/<release_id>/request.json` writes status.json (running, then
# succeeded), image.tar (an OCI layout) and evidence.json beside the request. No recipe runs:
# its single check says so, and recipe_version is "stand-in".
import hashlib, io, json, os, subprocess, sys, tarfile, time
request = os.path.abspath(sys.argv[1])
req = json.load(open(request, encoding="utf-8"))
build_dir = req.get("build_dir") or os.path.dirname(request)
run_id = int(req.get("run_id") or time.time())
attempt = int(req.get("run_attempt") or 1)

def status(state, message=None):
    body = {"state": state, "run_id": run_id, "run_attempt": attempt, "pipeline_commit": "local"}
    if message:
        body["message"] = message
    tmp = os.path.join(build_dir, "status.json.tmp")
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(body, f)
    os.replace(tmp, os.path.join(build_dir, "status.json"))

status("running")
try:
    commit = req["source_commit"]
    subprocess.run(["git", "--git-dir", req["repo_path"], "cat-file", "-e", commit + "^{commit}"], check=True)
    tree = subprocess.run(["git", "--git-dir", req["repo_path"], "ls-tree", "-r", commit], check=True, capture_output=True).stdout

    def blob(data):
        return "sha256:" + hashlib.sha256(data).hexdigest(), data

    layer_buf = io.BytesIO()
    with tarfile.open(fileobj=layer_buf, mode="w") as t:
        info = tarfile.TarInfo("srv/app/source-tree.txt")
        info.size, info.mtime = len(tree), 0
        t.addfile(info, io.BytesIO(tree))
    layer = blob(layer_buf.getvalue())
    config = blob(json.dumps({"architecture": "amd64", "os": "linux", "config": {"Labels": {
        "org.opencontainers.image.revision": commit}}, "rootfs": {"type": "layers", "diff_ids": [layer[0]]}}).encode())
    manifest = blob(json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config[0], "size": len(config[1])},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer[0], "size": len(layer[1])}]}).encode())
    index = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest[0], "size": len(manifest[1])}]}).encode()
    image = os.path.join(build_dir, "image.tar")
    with tarfile.open(image + ".tmp", mode="w") as t:
        for name, data in [("oci-layout", b'{"imageLayoutVersion":"1.0.0"}'), ("index.json", index)] + [
                ("blobs/sha256/" + d.split(":", 1)[1], b) for d, b in (layer, config, manifest)]:
            info = tarfile.TarInfo(name)
            info.size, info.mtime = len(data), 0
            t.addfile(info, io.BytesIO(data))
    os.replace(image + ".tmp", image)
    evidence = {
        "app_id": req["app_id"], "release_id": req["release_id"], "repo_id": req["repo_id"],
        "source_commit": commit, "recipe_version": "stand-in", "pipeline_commit": "local",
        "run_id": run_id, "run_attempt": attempt,
        "image_tar_sha256": hashlib.sha256(open(image, "rb").read()).hexdigest(),
        "checks": [{"name": "stand_in", "passed": True, "detail": "apps-e2e --skip-build: no recipe ran"}],
    }
    with open(os.path.join(build_dir, "evidence.json"), "w", encoding="utf-8") as f:
        json.dump(evidence, f)
    status("succeeded")
except Exception as err:
    status("failed", str(err)[:300])
    raise
'''


# ---------------------------------------------------------------------------------------------
# The lab
# ---------------------------------------------------------------------------------------------


class Mcp:
    """`agent-devbox mcp` over stdio: one JSON-RPC message per line."""

    def __init__(self, lab, user, term):
        self.lab = lab
        log = open(lab.logs / f"mcp-{term}.log", "ab")
        self.proc = sp.Popen(
            [str(lab.bin / "agent-devbox"), "mcp"],
            stdin=sp.PIPE, stdout=sp.PIPE, stderr=log, env=lab.cli_env(user, term), cwd=SCRATCH,
        )
        lab.children.append(self.proc)
        self.replies = queue.Queue()
        self.next_id = 1
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.proc.stdout:
            try:
                self.replies.put(json.loads(line))
            except ValueError:
                self.replies.put({"unparsed": line.decode(errors="replace")})
        self.replies.put(None)

    def send(self, message):
        self.proc.stdin.write((json.dumps(message) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params=None, timeout=240):
        rid = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}})
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise Failure(f"MCP {method} got no reply in {timeout}s")
            try:
                msg = self.replies.get(timeout=left)
            except queue.Empty:
                continue
            if msg is None:
                raise Failure(f"MCP server exited during {method} (exit {self.proc.poll()})")
            if msg.get("id") == rid:
                if "error" in msg:
                    raise Failure(f"MCP {method} JSON-RPC error: {msg['error']}")
                return msg["result"]

    def call(self, tool, /, **arguments):
        """(error reason or None, parsed JSON or text)."""
        result = self.request("tools/call", {"name": tool, "arguments": arguments})
        text = result["content"][0]["text"] if result.get("content") else ""
        if result.get("isError"):
            m = re.match(r"error \(([^)]*)\): (.*)", text, re.S)
            return (m.group(1) if m else "unknown"), text
        try:
            return None, json.loads(text)
        except ValueError:
            return None, text

    def ok(self, tool, /, **arguments):
        reason, value = self.call(tool, **arguments)
        expect(reason is None, f"MCP {tool} failed: {value}")
        return value

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.close()
                self.proc.wait(timeout=15)
            except (sp.TimeoutExpired, BrokenPipeError):
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=5)
                except sp.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait()


def one_label_under(host, domain):
    label = host[: -len(domain) - 1] if host.endswith("." + domain) else ""
    return bool(label) and "." not in label


class StandInDeployer:
    """Calls /deployer/v1/{target}/desired|built|observed as agent-devbox-deployer does
    (crates/deployer/src/runner.rs run_pass): fetch desired; on dev, import pending builds from the
    LocalHost builds directory with the checks of artifacts.rs (DirArtifacts status.json, then
    verify_evidence: bound fields, a non-empty passing check list, image.tar SHA-256) and report the
    pushed manifest digest; converge an in-memory set of Deployments with the rules of converge.rs
    plan() (removal only for an explicit `absent`, an expired review or a prod release replaced by
    the app's winner; a request below the app's highest stamp is refused; an app or release the
    answer does not name is left as it is; more than five running removals delete nothing); then
    report every Deployment it holds, a paused one (replicas 0) as `stopped`. Its Deployments are
    ready at once, so a prod switch completes in one pass."""

    def __init__(self, lab, target):
        self.lab = lab
        self.target = target
        self.domain = DEV_DOMAIN if target == "dev" else PROD_DOMAIN
        self.objects = {}  # (app_id, release_number) -> stamped Deployment
        self.imports = {}  # (release_id, run_id, run_attempt) -> outcome, kept like runner.rs
        self.token = (lab.secrets / f"deployer-{target}.token").read_text().strip()

    def call(self, method, kind, body=None):
        status, _, raw = http(
            method, f"{self.lab.url}/deployer/v1/{self.target}/{kind}",
            headers={"Authorization": f"Bearer {self.token}"}, body=body,
        )
        return status, unwrap(raw)

    def desired(self):
        status, body = self.call("GET", "desired")
        expect(status == 200, f"{self.target} desired answered {status}: {body}")
        return body["deployments"]

    def effective(self, d):
        expires = parse_time(d.get("expires_at"))
        if self.target == "dev" and expires and expires <= now_utc():
            return "absent"
        return d["state"]

    @staticmethod
    def failed(d, message):
        return {"outcome": "failed", "app_id": d["app_id"], "release_id": d["release_id"], "message": message}

    def import_build(self, d):
        """artifacts.rs import_build with DirArtifacts; None while the build is not ready."""
        build = d["build"]
        if build["release_id"] != d["release_id"]:
            return self.failed(d, "build release_id differs from the release")
        base = self.lab.source / "builds" / build["release_id"]
        try:
            state = json.loads((base / "status.json").read_text())
        except FileNotFoundError:
            return None
        if state["state"] == "failed":
            return self.failed(d, f"local build failed: {(state.get('message') or 'no message')[-200:]}")
        if state["state"] != "succeeded":
            return None
        for name in ("image.tar", "evidence.json"):
            if not (base / name).is_file():
                return self.failed(d, f"the build succeeded but {name} is missing")
        evidence = json.loads((base / "evidence.json").read_text())
        for field, want in [("app_id", d["app_id"]), ("release_id", d["release_id"]), ("repo_id", d["repo_id"]),
                            ("source_commit", d["source_commit"]), ("run_id", build["run_id"]),
                            ("run_attempt", build["run_attempt"])]:
            if evidence.get(field) != want:
                return self.failed(d, f"evidence {field} is {evidence.get(field)} but the release expects {want}")
        if not evidence.get("checks"):
            return self.failed(d, "evidence lists no build checks")
        bad = next((c for c in evidence["checks"] if not c.get("passed")), None)
        if bad:
            return self.failed(d, f"build check {bad['name']} failed")
        sha = hashlib.sha256()
        with open(base / "image.tar", "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                sha.update(chunk)
        expected = evidence["image_tar_sha256"].removeprefix("sha256:").lower()
        if sha.hexdigest() != expected:
            return self.failed(d, f"image.tar SHA-256 is {sha.hexdigest()} but evidence image_tar_sha256 is {expected}")
        with tarfile.open(base / "image.tar") as t:
            index = json.load(t.extractfile("index.json"))
        return {"outcome": "imported", "app_id": d["app_id"], "release_id": d["release_id"],
                "image_digest": index["manifests"][0]["digest"], "evidence": evidence}

    def floor_refusal(self, e, mine):
        """converge.rs check_floor."""
        floor = max((o["revision"] for o in mine.values()), default=0)
        r = e["revision"]
        if r > floor:
            return None
        if r < floor and self.target == "prod":
            return f"revision {r} is below stamped revision {floor}"
        own = mine.get(e["release_number"])
        if own and own["revision"] == r:
            same = (own["release_id"] == e["release_id"] and e.get("image_digest")
                    and own["image_digest"] == e["image_digest"] and own["desired"] == e["state"])
            return None if same else f"revision {r} is already stamped with other content"
        if r < floor:
            return f"revision {r} is below stamped revision {floor}"
        return None if self.target == "dev" else f"revision {r} is already stamped"

    def stamp(self, app, e):
        self.objects[(app, e["release_number"])] = {
            "app_id": app, "release_number": e["release_number"], "release_id": e["release_id"],
            "source_commit": e["source_commit"], "revision": e["revision"], "desired": e["state"],
            "image_digest": e["image_digest"],
        }

    def converge(self, desired):
        refused, deletes, replaced = [], [], set()
        by_app = {}
        for d in desired:
            if d["state"] != "absent" and not one_label_under(d["host"], self.domain):
                refused.append(f"{d['app_id']}: host {d['host']} is not one label under {self.domain}")
                continue
            by_app.setdefault(d["app_id"], []).append(d)
        for app, entries in sorted(by_app.items()):
            mine = {n: o for (a, n), o in self.objects.items() if a == app}
            if self.target == "dev":
                for e in entries:
                    n = e["release_number"]
                    if self.effective(e) == "absent":
                        if n in mine and e["revision"] < mine[n]["revision"]:
                            refused.append(f"app-{app}-r{n}: removal below stamped revision")
                        elif n in mine:
                            deletes.append((app, n))
                        continue
                    why = self.floor_refusal(e, mine)
                    if why:
                        refused.append(f"app-{app}-r{n}: {why}")
                    elif e.get("image_digest"):
                        self.stamp(app, e)
                continue
            candidates = [e for e in entries if e["state"] != "absent"]
            if not candidates:
                for e in entries:
                    n = e["release_number"]
                    if n in mine and e["revision"] < mine[n]["revision"]:
                        refused.append(f"app-{app}-r{n}: removal below stamped revision")
                    elif n in mine:
                        deletes.append((app, n))
                continue
            winner = max(candidates, key=lambda e: (e["revision"], e["release_number"]))
            why = self.floor_refusal(winner, mine)
            if why:
                refused.append(f"app-{app}-r{winner['release_number']}: {why}; what runs is left as is")
                continue
            if not winner.get("image_digest"):
                refused.append(f"app-{app}-r{winner['release_number']}: no image digest; prod never builds")
                continue
            self.stamp(app, winner)
            for n in mine:
                if n != winner["release_number"]:
                    deletes.append((app, n))
                    replaced.add((app, n))
        running = [k for k in deletes if k not in replaced and self.objects[k]["desired"] == "serve"]
        if len(running) > 5:
            refused.append(f"this pass would remove {len(running)} running Deployments; nothing was deleted")
            deletes = []
        for key in deletes:
            self.objects.pop(key, None)
        return refused

    def observed(self):
        return [{"app_id": o["app_id"], "release_number": o["release_number"], "release_id": o["release_id"],
                 "source_commit": o["source_commit"], "revision": o["revision"],
                 "state": "serving" if o["desired"] == "serve" else "stopped", "image_digest": o["image_digest"]}
                for o in self.objects.values()]

    def report(self, deployments=None):
        body = {"deployments": self.observed() if deployments is None else deployments}
        status, ack = self.call("POST", "observed", body)
        expect(status == 200, f"{self.target} observed answered {status}: {ack}")
        return ack

    def run_pass(self):
        desired = self.desired()
        built = []
        if self.target == "dev":
            for d in desired:
                if d.get("image_digest") or not d.get("build") or self.effective(d) == "absent":
                    continue
                key = (d["release_id"], d["build"]["run_id"], d["build"]["run_attempt"])
                outcome = self.imports.get(key) or self.import_build(d)
                if not outcome:
                    continue
                self.imports[key] = outcome
                status, body = self.call("POST", "built", outcome)
                expect(status == 200, f"dev built answered {status}: {body}")
                built.append(outcome)
        refused = self.converge(desired)
        ack = self.report()
        return {"desired": desired, "built": built, "refused": refused, "ack": ack}


class Lab:
    def __init__(self, opts):
        self.opts = opts
        self.real_build = not opts.skip_build
        self.build_mode = "real" if self.real_build else "stand-in"
        self.gateway_mode = None
        self.bin = SCRATCH / "bin"
        self.logs = SCRATCH / "logs"
        self.secrets = SCRATCH / "secrets"
        self.source = SCRATCH / "source"
        self.runtime = SCRATCH / "runtime"
        self.home = SCRATCH / "home"
        self.backups = SCRATCH / "backups"
        self.docker_config = SCRATCH / "docker"
        self.children = []
        self.server = None
        self.port = None
        self.pg_port = None
        self.pg_password = secrets.token_hex(16)
        self.jwt_secret = secrets.token_hex(32)
        self.internal_secret = secrets.token_hex(32)
        self.gateway_secret = secrets.token_hex(32)
        self.created_builder = False
        self.pulled_buildkit = False
        self.deployers = {}
        self.server_starts = 0
        self.authz_calls = 0
        self.extra_server_args = []

    @property
    def url(self):
        return f"http://127.0.0.1:{self.port}"

    # -- setup ---------------------------------------------------------------------------------

    def setup(self):
        target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug"
        print(f"building binaries into {target}", flush=True)
        env = dict(os.environ, CARGO_BUILD_JOBS=os.environ.get("CARGO_BUILD_JOBS", "2"))
        sp.run(["cargo", "build", "--locked", "--workspace", "--bins"], cwd=ROOT, env=env, check=True)
        for d in [self.bin, self.logs, self.secrets, self.source, self.runtime, self.home / ".ssh",
                  self.backups, self.docker_config, SCRATCH / "ws", SCRATCH / "cli", SCRATCH / "deployer-work",
                  SCRATCH / "tmp"]:
            d.mkdir(parents=True, exist_ok=True)
        for name in ["agent-devbox", "agent-devbox-server", "agent-devbox-pod", "agent-devbox-deployer"]:
            shutil.copy2(target / name, self.bin / name)
        (self.bin / "workspace-ctl").symlink_to("agent-devbox-pod")
        shim = self.bin / "ssh-shim"
        shim.write_text(SSH_SHIM.replace("__SCRATCH__", repr(str(SCRATCH))))
        shim.chmod(0o755)
        build = self.bin / "stand-in-build"
        build.write_text(STAND_IN_BUILD)
        build.chmod(0o755)
        for name, real in [("record-env-stand-in", build), ("record-env-real", ROOT / "pipeline" / "local-build.sh")]:
            path = self.bin / name
            path.write_text(ENV_RECORDER.replace("__TARGET__", repr(str(real))))
            path.chmod(0o755)
        for name, value in [("deployer-dev.token", secrets.token_hex(32)),
                            ("deployer-prod.token", secrets.token_hex(32)),
                            ("gateway.secret", self.gateway_secret)]:
            path = self.secrets / name
            path.write_text(value + "\n")
            path.chmod(0o600)
        self.deployers = {t: StandInDeployer(self, t) for t in ("dev", "prod")}
        self.start_postgres()
        if self.real_build:
            if not VENDOR_TGZ.exists():
                raise Blocked(f"the real build needs {VENDOR_TGZ.relative_to(ROOT)}")
            self.create_builder()
        self.port = free_port()
        self.start_server()

    def start_postgres(self):
        remove_container(PG)
        run(["docker", "run", "-d", "--name", PG, "--memory", "512m", "-p", "127.0.0.1::5432",
             "-e", "POSTGRES_USER=adb", "-e", f"POSTGRES_PASSWORD={self.pg_password}",
             "-e", "POSTGRES_DB=adb", "postgres:16"])
        out = run(["docker", "port", PG, "5432/tcp"]).stdout.strip().splitlines()[0]
        self.pg_port = int(out.rsplit(":", 1)[1])
        wait_until(lambda: run(["docker", "exec", PG, "pg_isready", "-h", "127.0.0.1", "-U", "adb", "-d", "adb"],
                               check=False).returncode == 0, 60, "PostgreSQL")
        print(f"PostgreSQL 16 in {PG} on 127.0.0.1:{self.pg_port}")

    def docker_env(self):
        return {**os.environ, "DOCKER_CONFIG": str(self.docker_config)}

    def create_builder(self):
        avail = int(open("/proc/meminfo").read().split("MemAvailable:")[1].split()[0]) // (1024 * 1024)
        print(f"MemAvailable {avail} GiB before creating {BUILDER}", flush=True)
        if avail < 5:
            raise Blocked(f"only {avail} GiB available; the build needs 5")
        had_image = run(["docker", "image", "inspect", BUILDKIT_REF], check=False).returncode == 0
        run(["docker", "buildx", "create", "--name", BUILDER, "--driver", "docker-container",
             "--driver-opt", f"image={BUILDKIT_IMAGE}", "--driver-opt", "memory=4g",
             "--driver-opt", "cpu-period=100000", "--driver-opt", "cpu-quota=200000", "--bootstrap"],
            timeout=600, env=self.docker_env())
        self.created_builder = True
        self.pulled_buildkit = not had_image
        (SCRATCH / "created.json").write_text(json.dumps({"builder": BUILDER, "pulled_buildkit": self.pulled_buildkit}))

    def database_url(self, inside=False):
        host, port = ("127.0.0.1", 5432) if inside else ("127.0.0.1", self.pg_port)
        return f"postgres://adb:{self.pg_password}@{host}:{port}/adb"

    def start_server(self, failpoint=None):
        expect(self.server is None or self.server.poll() is not None, "a server is already running")
        env = self.base_env()
        env.update(ADB_JWT_SECRET=self.jwt_secret, ADB_INTERNAL_SECRET=self.internal_secret,
                   RUST_LOG="info", TMPDIR=str(SCRATCH / "tmp"),
                   # Decoys: the first must reach the build, the second must not.
                   ADB_BUILD_E2E_MARK="1", ADB_E2E_NOT_FOR_BUILDS="1")
        if failpoint:
            env["ADB_FAILPOINT"] = failpoint
        if self.build_mode == "stand-in":
            build_command = self.bin / "record-env-stand-in"
        else:
            env.update(ADB_BASIS_UI_TGZ=str(VENDOR_TGZ), DOCKER_CONFIG=str(self.docker_config),
                       ADB_BUILDX_BUILDER=BUILDER if self.build_mode == "real" else NO_BUILDER)
            build_command = self.bin / "record-env-real"
        args = [
            self.bin / "agent-devbox-server", "--role", "all", "--dev-auth", "--runtime", "memory",
            "--memory-runtime-dir", self.runtime, "--listen", f"127.0.0.1:{self.port}",
            "--database-url", self.database_url(), "--catalog", ROOT / "catalog/envs.toml",
            "--templates-dir", ROOT / "templates", "--source", "local",
            "--source-local-dir", self.source, "--source-local-build-command", build_command,
            "--portal-url", PORTAL, "--apps-prod-domain", PROD_DOMAIN, "--apps-dev-domain", DEV_DOMAIN,
            "--admin-group", ADMIN_GROUP, "--approver-group", ADMIN_GROUP,
            "--deployer-token-dev-file", self.secrets / "deployer-dev.token",
            "--deployer-token-prod-file", self.secrets / "deployer-prod.token",
            "--gateway-secret-file", self.secrets / "gateway.secret",
            "--reconcile-interval-secs", "1", "--max-running-per-user", "10", "--max-total-per-user", "20",
            "--tunnel-public-ws-url", f"ws://127.0.0.1:{self.port}/api/v1/tunnel/ws",
            "--api-internal-url", self.url, "--tunnel-internal-url", self.url, *self.extra_server_args,
        ]
        if self.gateway_mode:
            args += ["--gateway-unauthenticated", self.gateway_mode]
        self.server_starts += 1
        log = open(self.logs / "server.log", "ab")
        log.write(f"\n=== start {self.server_starts} failpoint={failpoint} build={self.build_mode} "
                  f"gateway={self.gateway_mode} ===\n".encode())
        log.flush()
        self.server = sp.Popen([str(a) for a in args], stdout=log, stderr=sp.STDOUT, env=env, cwd=SCRATCH)
        self.save_pids()

        def healthy():
            if self.server.poll() is not None:
                raise Failure(f"server exited {self.server.returncode} at start; see {self.logs / 'server.log'}")
            try:
                return http("GET", f"{self.url}/healthz", timeout=2)[0] == 200
            except OSError:
                return False

        wait_until(healthy, 60, "the server's /healthz", interval=0.2)

    def stop_server(self):
        if self.server and self.server.poll() is None:
            self.server.send_signal(signal.SIGTERM)
            try:
                self.server.wait(timeout=15)
            except sp.TimeoutExpired:
                self.server.kill()
                self.server.wait()
        return self.server.returncode if self.server else None

    def restart_server(self, failpoint=None):
        self.stop_server()
        self.start_server(failpoint)

    def save_pids(self):
        pids = [p.pid for p in self.children + [self.server] if p and p.poll() is None]
        (SCRATCH / "pids.json").write_text(json.dumps(pids))

    def base_env(self):
        keep = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "LC_ALL", "TERM", "USER", "LOGNAME")}
        return {**keep, "HOME": str(self.home), "NO_PROXY": "127.0.0.1,localhost", "KUBECONFIG": str(SCRATCH / "no-kubeconfig")}

    def cli_env(self, user, term):
        env = self.base_env()
        env.update(
            AGENT_DEVBOX_URL=self.url, AGENT_DEVBOX_DEV_USER=user,
            AGENT_DEVBOX_STATE_DIR=str(SCRATCH / "cli" / term), AGENT_DEVBOX_SSH=str(self.bin / "ssh-shim"),
            AGENT_DEVBOX_USER_SSH_CONFIG=str(self.home / ".ssh" / "config"),
        )
        return env

    def pod_env(self, ws):
        home = SCRATCH / "ws" / ws
        (home / "repo").mkdir(parents=True, exist_ok=True)
        (home / "state").mkdir(parents=True, exist_ok=True)
        env = self.base_env()
        env.update(HOME=str(home), AGENT_DEVBOX_POD_API_URL=self.url,
                   AGENT_DEVBOX_POD_TOKEN_FILE=str(self.runtime / ws / "workspace_token"),
                   AGENT_DEVBOX_PROJECT_ROOT=str(home / "repo"), AGENT_DEVBOX_STATE_DIR=str(home / "state"))
        return env

    def project(self, ws):
        return SCRATCH / "ws" / ws / "repo"

    # -- actors --------------------------------------------------------------------------------

    def cli(self, user, term, *args, timeout=300):
        """(exit code, envelope) of `agent-devbox --json ARGS`."""
        proc = run([self.bin / "agent-devbox", "--json", *args], timeout=timeout, check=False,
                   env=self.cli_env(user, term), cwd=SCRATCH)
        with open(self.logs / "cli.log", "a") as log:
            log.write(json.dumps({"user": user, "term": term, "args": list(map(str, args)), "exit": proc.returncode,
                                  "stdout": proc.stdout[-4000:], "stderr": proc.stderr[-2000:]}) + "\n")
        try:
            out = json.loads(proc.stdout) if proc.stdout.strip() else None
        except ValueError:
            out = {"unparsed": proc.stdout}
        return proc.returncode, out

    def cli_ok(self, user, term, *args, timeout=300):
        code, out = self.cli(user, term, *args, timeout=timeout)
        expect(code == 0 and out and out.get("ok"), f"agent-devbox {' '.join(map(str, args))} exited {code}: {out}")
        return out["data"]

    def helper(self, ws, *args, timeout=300):
        proc = run([self.bin / "workspace-ctl", *args], timeout=timeout, check=False, env=self.pod_env(ws), cwd=SCRATCH)
        with open(self.logs / "helper.log", "a") as log:
            log.write(json.dumps({"ws": ws, "args": list(map(str, args)), "exit": proc.returncode,
                                  "stdout": proc.stdout[-4000:], "stderr": proc.stderr[-2000:]}) + "\n")
        out = unwrap(proc.stdout) if proc.stdout.strip() else None
        return proc.returncode, out, proc.stderr

    def api(self, user, method, path, body=None, headers=None):
        status, hdrs, raw = http(method, self.url + path, headers={"X-Dev-User": user, **(headers or {})}, body=body)
        return status, unwrap(raw), hdrs

    def psql(self, sql):
        return run(["docker", "exec", PG, "psql", "-U", "adb", "-d", "adb", "-tAc", sql]).stdout.strip()

    def git(self, repo_id, *args, check=True):
        return run(["git", "--git-dir", self.source / "repos" / f"{repo_id}.git", *args], check=check)

    def repo_id(self, app):
        rows = self.cli_ok(DANA, "dana", "admin", "apps")["apps"]
        row = next((r for r in rows if r["app"]["slug"] == app or r["app"]["id"] == app), None)
        expect(row, f"admin apps does not list {app}")
        return row["repo_id"]

    def portal_page(self, user, url):
        """GET of the confirmation page as a browser: (local URL, CSRF cookie, form token, headers)."""
        expect(url.startswith(PORTAL + "/portal/confirm/"), f"confirmation URL {url} is not on the portal")
        local = self.url + url[len(PORTAL):]
        status, hdrs, raw = http("GET", local, headers={"X-Dev-User": user})
        expect(status == 200, f"portal GET as {user} answered {status}: {raw[:300]!r}")
        expect(hdrs.get("Referrer-Policy") == "same-origin", f"portal Referrer-Policy is {hdrs.get('Referrer-Policy')!r}")
        cid = url.rsplit("/", 1)[1]
        name = "__Host-adb-csrf-" + "".join(ch for ch in cid if ch.isascii() and ch.isalnum())[:64]
        cookie = cookie_named(hdrs, name)
        m = re.search(rb'name="csrf" value="([^"]+)"', raw)
        expect(cookie and m, f"portal page for {user} offers no decision form (cookies {set_cookies(hdrs)})")
        return local, cookie.split(";")[0], m.group(1).decode(), hdrs

    def portal_post(self, user, local, cookie, token, decision="confirm", headers=None):
        form = urllib.parse.urlencode({"decision": decision, "csrf": token}).encode()
        base = {"X-Dev-User": user, "Cookie": cookie, "Content-Type": "application/x-www-form-urlencoded"}
        return http("POST", local, body=form, headers={**base, **(BROWSER_POST if headers is None else headers)})

    def portal(self, user, url, decision="confirm"):
        """Decides a confirmation as a person on the portal page: GET, then POST the form."""
        local, cookie, token, _ = self.portal_page(user, url)
        status, _, raw = self.portal_post(user, local, cookie, token, decision)
        expect(status in (200, 303), f"portal POST as {user} answered {status}: {raw[:300]!r}")
        return status

    def decide_all(self, pending, owner=BOB, approver=DANA):
        confirmations = [pending["confirmation"]] + pending.get("also_required", [])
        for c in confirmations:
            who = owner if c["required_role"] == "owner" else approver
            self.portal(who, c["url"])
        return [c["id"] for c in confirmations]

    def deploy_until(self, target, check, what, timeout=None):
        timeout = timeout or (1800 if self.real_build else 90)
        result = {}

        def step():
            result["pass"] = self.deployers[target].run_pass()
            return check()

        wait_until(step, timeout, what, interval=1.0)
        return result["pass"]

    def gateway(self, host, cookie=None, secret="right", method="GET", uri="/", extra=None):
        """The proxy's authz call. Asserts that no answer, whatever its status, sets a cookie."""
        headers = {"X-Forwarded-Host": host, "X-Forwarded-Uri": uri, "X-Forwarded-Method": method,
                   "X-Forwarded-Proto": "https", **(extra or {})}
        if secret == "right":
            headers["X-Adb-Gateway-Secret"] = self.gateway_secret
        elif secret:
            headers["X-Adb-Gateway-Secret"] = secret
        if cookie:
            headers["Cookie"] = cookie
        status, hdrs, raw = http("GET", self.url + "/gateway/v1/authz", headers=headers)
        self.authz_calls += 1
        expect(not set_cookies(hdrs), f"authz answered {status} with Set-Cookie {set_cookies(hdrs)}")
        return status, hdrs, raw

    def app_login(self, host, rd="/"):
        """`/_adb/login` on the app origin: (pre-login cookie, management login query)."""
        status, hdrs, raw = http("GET", f"{self.url}/_adb/login?rd={urllib.parse.quote(rd, safe='')}",
                                 headers={"X-Forwarded-Host": host, "X-Forwarded-Proto": "https"})
        expect(status == 302, f"/_adb/login for {host} answered {status}: {raw[:200]!r}")
        location = hdrs["Location"]
        expect(location.startswith(f"{PORTAL}/gateway/v1/login?"), f"/_adb/login sent the browser to {location}")
        prelogin = cookie_named(hdrs, "__Host-adb-prelogin")
        expect(prelogin, f"/_adb/login set no pre-login cookie: {set_cookies(hdrs)}")
        return prelogin, location.split("?", 1)[1]

    def portal_login(self, user, query):
        """The management site's sign-in hop: (status, callback query or None, body)."""
        status, hdrs, raw = http("GET", f"{self.url}/gateway/v1/login?{query}", headers={"X-Dev-User": user})
        location = hdrs.get("Location") or ""
        return status, (location.split("?", 1)[1] if "/_adb/callback?" in location else None), raw

    def callback(self, host, query, prelogin=None):
        headers = {"X-Forwarded-Host": host, "X-Forwarded-Proto": "https"}
        if prelogin:
            headers["Cookie"] = prelogin.split(";")[0]
        return http("GET", f"{self.url}/_adb/callback?{query}", headers=headers)

    def sign_in(self, user, host, rd="/"):
        """Gateway sign-in as a browser does it: /_adb/login on the app origin, sign-in on the
        management site, /_adb/callback on the app origin with the pre-login cookie."""
        prelogin, login_query = self.app_login(host, rd)
        status, callback_query, raw = self.portal_login(user, login_query)
        expect(status == 302 and callback_query, f"management login as {user} answered {status}: {raw[:200]!r}")
        status, hdrs, raw = self.callback(host, callback_query, prelogin)
        expect(status == 302, f"callback for {user} answered {status}: {raw[:200]!r}")
        session = cookie_named(hdrs, "__Host-adb-session")
        expect(session, f"callback set no session cookie: {set_cookies(hdrs)}")
        return {"set_cookie": session, "cookie": session.split(";")[0], "callback": callback_query,
                "prelogin": prelogin, "login": login_query, "location": hdrs.get("Location")}

    def cleanup(self, keep):
        for proc in self.children:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except sp.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        self.stop_server()
        kill_listed_pids(SCRATCH / "logs" / "shim-pids")
        remove_container(BACKUP)
        remove_container(PG)
        if self.created_builder:
            remove_builder(self.docker_config, self.pulled_buildkit)
        if not keep:
            remove_scratch()


def remove_container(name):
    if run(["docker", "container", "inspect", name], check=False).returncode == 0:
        run(["docker", "rm", "-f", "-v", name])


def remove_volume(name):
    if run(["docker", "volume", "inspect", name], check=False).returncode == 0:
        run(["docker", "volume", "rm", name])


def remove_builder(docker_config, pulled_buildkit):
    """The builder by name (with its buildx record), then its container and state volume by
    exact name if buildx left them, then the BuildKit image if this run pulled it."""
    env = {**os.environ, "DOCKER_CONFIG": str(docker_config)}
    run(["docker", "buildx", "rm", BUILDER], check=False, timeout=120, env=env)
    remove_container(BUILDKIT_CONTAINER)
    remove_volume(BUILDKIT_VOLUME)
    if pulled_buildkit and run(["docker", "image", "inspect", BUILDKIT_REF], check=False).returncode == 0:
        run(["docker", "image", "rm", BUILDKIT_REF], check=False)


def pid_is_ours(pid):
    try:
        return str(SCRATCH).encode() in Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return False


def kill_listed_pids(path):
    if not path.exists():
        return
    for line in path.read_text().split():
        try:
            pid = int(line)
        except ValueError:
            continue
        if pid_is_ours(pid):
            os.kill(pid, signal.SIGTERM)


def remove_scratch():
    target = SCRATCH.resolve()
    if target.exists():
        if target.parent != (ROOT / "target-scratch").resolve() or target.name != "apps-e2e":
            raise SystemExit(f"refusing to remove {target}")
        shutil.rmtree(target)


def leftovers():
    """A previous run that died: stop its exact processes, then start from a clean scratch."""
    pids = SCRATCH / "pids.json"
    if pids.exists():
        for pid in json.loads(pids.read_text() or "[]"):
            if pid_is_ours(pid):
                os.kill(pid, signal.SIGTERM)
    kill_listed_pids(SCRATCH / "logs" / "shim-pids")
    remove_container(BACKUP)
    remove_container(PG)
    created = SCRATCH / "created.json"
    if created.exists():
        remove_builder(SCRATCH / "docker", json.loads(created.read_text()).get("pulled_buildkit", False))
    remove_scratch()


# ---------------------------------------------------------------------------------------------
# Scenarios
# ---------------------------------------------------------------------------------------------


class Ctx:
    def __init__(self, name):
        self.name = name
        self.notes = []

    def note(self, text):
        self.notes.append(text)
        print(f"    {text}")


STATE = {}


def create_app(lab, term, name, slug):
    data = lab.cli_ok(BOB, term, "app", "create", "--name", name, "--purpose", f"End-to-end check: {name}.",
                      "--env", ENV_ID, "--slug", slug, "--template", "dashboard")
    expect(data["created"] and data["app"]["slug"] == slug, f"app create returned {data}")
    return data


def open_cli(lab, term, slug, *extra):
    data = lab.cli_ok(BOB, term, "app", "open", slug, *extra)
    return data["workspace"]["id"], data


def hydrate(lab, ws):
    code, out, err = lab.helper(ws, "app", "hydrate", "--json")
    expect(code == 0, f"workspace-ctl app hydrate exited {code}: {out} {err[-300:]}")
    return out


def helper_status(lab, ws):
    code, out, err = lab.helper(ws, "app", "status", "--json")
    expect(code == 0 and out, f"workspace-ctl app status exited {code}: {out} {err[-300:]}")
    return out


def tree_matches(lab, repo_id, ref, ws):
    listed = lab.git(repo_id, "ls-tree", "-r", "--full-tree", ref).stdout
    git_tree = {}
    for line in listed.splitlines():
        meta, path = line.split("\t", 1)
        mode, _, sha = meta.split()
        git_tree[path] = (mode, sha)
    local = project_tree(lab.project(ws))
    only_git = sorted(set(git_tree) - set(local))
    only_disk = sorted(set(local) - set(git_tree))
    differ = sorted(p for p in set(git_tree) & set(local) if git_tree[p] != local[p])
    return git_tree == local, (only_git, only_disk, differ)


def unique_line(text):
    lines = [line for line in text.splitlines() if line.strip()]
    return next(line for line in lines if text.count(line) == 1)


def s1_create_open_edit_save(lab, c):
    mcp = Mcp(lab, BOB, "chat-1")
    STATE["mcp1"] = mcp
    init = mcp.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                      "clientInfo": {"name": "apps-e2e", "version": "1"}})
    mcp.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    tools = {t["name"] for t in mcp.request("tools/list")["tools"]}
    c.note(f"initialize: protocol {init['protocolVersion']}; tools/list: {len(tools)} tools")
    expect(len(tools) == 32, f"tools/list has {len(tools)} tools, docs say 32: {sorted(tools)}")
    expect({"env_list", "env_check", "app_create", "app_open", "read_file", "edit_file", "save"} <= tools,
           f"tools/list lacks core tools: {tools}")
    envs = mcp.ok("env_list")
    ids = [e.get("id") for e in (envs.get("envs") if isinstance(envs, dict) else envs) or []]
    checked = mcp.ok("env_check", env=ENV_ID)
    c.note(f"env_list: {ids}; env_check {ENV_ID}: allowed {checked.get('allowed')}, next {checked.get('next', '')[:60]!r}")
    expect(ENV_ID in ids and checked.get("allowed") is True, f"env_list/env_check: {envs} {checked}")

    created = mcp.ok("app_create", name="Bond desk", purpose="End-to-end check of editing.", env=ENV_ID,
                     slug="e2e-edit", template="dashboard", request_id=f"create-{uuid.uuid4()}")
    app = created["app"]
    first = created["draft_commit"]
    c.note(f"app_create: {app['id']} slug {app['slug']} template {app['template']}@{app['template_version']} draft {first[:12]}")
    opened = mcp.ok("app_open", app="e2e-edit")
    ws = opened["workspace"]["id"] if "workspace" in opened else opened.get("workspace_id")
    expect(ws, f"app_open returned no workspace: {opened}")
    expect((lab.runtime / ws / "workspace_token").exists(), "the memory runtime wrote no workspace token")
    repo = lab.repo_id("e2e-edit")
    STATE.update(s1_app=app, s1_ws=ws, s1_repo=repo)
    c.note(f"app_open: workspace {ws}; repo {repo}")
    path = "backend/app/data.py"
    read = mcp.ok("read_file", app="e2e-edit", path=path)
    expect((lab.project(ws) / path).exists(), "the helper did not fill the project from the saved draft")
    old = unique_line(read["content"])
    edit = mcp.ok("edit_file", app="e2e-edit", path=path, expected_revision=read["revision"],
                  edits=[{"old": old, "new": old + "  # e2e edit"}])
    c.note(f"read_file {path} rev {read['revision'][:19]}; edit_file -> rev {edit.get('revision', '?')[:19]}")
    before = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    saved = mcp.ok("save", app="e2e-edit", message="e2e: first edit", request_id=f"save-{uuid.uuid4()}")
    expect(saved["status"] == "saved", f"save returned {saved}")
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    after = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    author = lab.git(repo, "log", "-1", "--format=%an <%ae>", "draft").stdout.strip()
    parent = lab.git(repo, "rev-parse", "draft^").stdout.strip()
    main = lab.git(repo, "rev-parse", "--verify", "--quiet", "refs/heads/main", check=False)
    same, diff = tree_matches(lab, repo, "draft", ws)
    c.note(f"save: {saved['status']} commit {saved['commit'][:12]}; draft {before} -> {after} commits; author {author}")
    expect(head == saved["commit"], f"draft is {head}, save said {saved['commit']}")
    expect(after == before + 1 and parent == first, f"draft {before}->{after}, parent {parent} (first {first})")
    expect(author.endswith(f"<{BOB}>"), f"commit author is {author}")
    expect(main.returncode != 0, f"main exists: {main.stdout.strip()}")
    expect(same, f"draft tree differs from the project directory: {diff}")
    db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    expect(db == head, f"database draft pointer {db} != branch head {head}")
    c.note(f"main absent; tree == project dir ({len(project_tree(lab.project(ws)))} files); DB draft pointer == {head[:12]}")


def s2_frozen_and_rejected(lab, c):
    mcp, ws, repo = STATE["mcp1"], STATE["s1_ws"], STATE["s1_repo"]
    head0 = lab.git(repo, "rev-parse", "draft").stdout.strip()
    pkg = "frontend/package.json"
    read = mcp.ok("read_file", app="e2e-edit", path=pkg)
    original = (lab.project(ws) / pkg).read_text()
    expect('"scripts": {' in original, "package.json has no scripts block")
    edit = mcp.ok("edit_file", app="e2e-edit", path=pkg, expected_revision=read["revision"],
                  edits=[{"old": '"scripts": {', "new": '"scripts": {\n    "postinstall": "node -e 1",'}])
    reason, text = mcp.call("save", app="e2e-edit", message="e2e: postinstall", request_id=f"save-{uuid.uuid4()}")
    c.note(f"helper save with a postinstall: error reason {reason}")
    expect(reason == "dependencies_frozen", f"save with a changed package.json: {reason} {text}")
    # The server refuses on its own, too: the same tree straight to the pod save route.
    files = []
    root = lab.project(ws)
    for rel, (mode, _) in sorted(project_tree(root).items()):
        files.append({"path": rel, "executable": mode == "100755",
                      "content_b64": base64.b64encode((root / rel).read_bytes()).decode()})
    token = (lab.runtime / ws / "workspace_token").read_text().strip()
    status, _, raw = http("POST", lab.url + "/api/v1/pod/app/save", headers={"Authorization": f"Bearer {token}"},
                          body={"request_id": f"direct-{uuid.uuid4()}", "message": "direct", "expected_parent": head0, "files": files})
    body = unwrap(raw)
    c.note(f"pod save route with the same tree: HTTP {status}, reason {reason_of(body)}")
    expect(status == 409 and reason_of(body) == "dependencies_frozen", f"server answered {status}: {body}")
    expect(lab.git(repo, "rev-parse", "draft").stdout.strip() == head0, "a frozen-file save moved draft")
    mcp.ok("write_file", app="e2e-edit", path=pkg, content=original, expected_revision=edit["revision"])

    # One save with a suspected credential, a file over 512 KiB and a normal edit.
    secret_path, normal_path, big_path = "backend/app/main.py", "PROJECT.md", "backend/app/e2e_big.py"
    saved_before = lab.git(repo, "rev-parse", f"draft:{secret_path}").stdout.strip()
    r1 = mcp.ok("read_file", app="e2e-edit", path=secret_path)
    old = unique_line(r1["content"])
    mcp.ok("edit_file", app="e2e-edit", path=secret_path, expected_revision=r1["revision"],
           edits=[{"old": old, "new": old + "\n" + credential_line().rstrip("\n")}])
    r2 = mcp.ok("read_file", app="e2e-edit", path=normal_path)
    mcp.ok("write_file", app="e2e-edit", path=normal_path, content=r2["content"] + "\nEdited by apps-e2e.\n",
           expected_revision=r2["revision"])
    big = lab.project(ws) / big_path
    big.write_text("# apps-e2e oversize file\n" + ("# " + "x" * 98 + "\n") * 5400)
    size = big.stat().st_size
    saved = mcp.ok("save", app="e2e-edit", message="e2e: partial", request_id=f"save-{uuid.uuid4()}")
    rejected = sorted((r["path"], r["reason"]) for r in saved.get("rejected", []))
    c.note(f"save with a credential, a {size // 1024} KiB file and a normal edit: {saved['status']} rejected {rejected} "
           f"commit {saved['commit'][:12]}")
    expect(saved["status"] == "saved_partial"
           and rejected == sorted([(secret_path, "secret_detected"), (big_path, "file_too_large")]), f"save returned {saved}")
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    expect(head == saved["commit"] and lab.git(repo, "rev-parse", "draft^").stdout.strip() == head0,
           "saved_partial did not add exactly one commit on draft")
    kept = lab.git(repo, "rev-parse", f"draft:{secret_path}").stdout.strip()
    expect(kept == saved_before, f"{secret_path} changed in the commit: {saved_before} -> {kept}")
    expect(lab.git(repo, "cat-file", "-e", f"draft:{big_path}", check=False).returncode != 0, "the oversize file was committed")
    committed = lab.git(repo, "show", f"draft:{normal_path}").stdout
    expect(committed.endswith("Edited by apps-e2e.\n"), "the normal edit is not in the commit")
    status = helper_status(lab, ws)
    c.note(f"{secret_path} kept at blob {kept[:12]}; {big_path} not committed; {normal_path} committed; "
           f"helper status dirty {status.get('dirty')} changed {status.get('changed')}")
    expect(status.get("dirty") is True and any(big_path in ch for ch in status.get("changed") or []),
           f"the disk with refused files is not dirty: {status}")
    big.unlink()
    mcp.close()


def s3_crash_between_ref_and_db(lab, c):
    term = "crash"
    app = create_app(lab, term, "Crash check", "e2e-crash")["app"]
    ws, _ = open_cli(lab, term, "e2e-crash")
    repo = lab.repo_id("e2e-crash")
    hydrate(lab, ws)
    target = lab.project(ws) / "PROJECT.md"

    def crash_save(text, request_id):
        target.write_text(target.read_text() + text)
        head = lab.git(repo, "rev-parse", "draft").stdout.strip()
        count = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
        lab.restart_server(failpoint="save_after_ref_advance")
        code, out, err = lab.helper(ws, "app", "save", "--request-id", request_id, "--json")
        lab.server.wait(timeout=30)
        moved = lab.git(repo, "rev-parse", "draft").stdout.strip()
        db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
        c.note(f"failpoint save {request_id[:13]}: server exit {lab.server.returncode}; helper exit {code}; "
               f"draft {head[:12]} -> {moved[:12]}; DB pointer {db[:12]}")
        expect(lab.server.returncode == FAILPOINT_EXIT, f"server exit {lab.server.returncode}, wanted {FAILPOINT_EXIT}")
        expect(moved != head, "the branch did not move before the crash")
        expect(db == head, f"the DB pointer moved before the crash: {db}")
        lab.start_server()
        return head, count, moved

    rid = f"crash-retry-{uuid.uuid4()}"
    head, count, moved = crash_save("\nCrash check one.\n", rid)
    stored = sorted(p.name for p in (SCRATCH / "ws" / ws / "state").rglob("*") if p.is_file())
    # Edit the disk between the crash and the retry: the retry must resend the stored request.
    target.write_text(target.read_text() + "\nLater edit, after the crash.\n")
    code, out, err = lab.helper(ws, "app", "save", "--request-id", rid, "--json")
    expect(code == 0 and out, f"retry exited {code}: {out} {err[-300:]}")
    after = lab.git(repo, "rev-parse", "draft").stdout.strip()
    n = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    committed = lab.git(repo, "show", f"{after}:PROJECT.md").stdout
    c.note(f"helper state files before the retry: {stored}")
    c.note(f"retry with the same request ID after a later edit: {out.get('status')} {out.get('commit', '')[:12]}; "
           f"commits {count} -> {n}; DB {db[:12]}; commit has the later edit: {'Later edit' in committed}")
    expect(out.get("commit") == moved == after and n == count + 1 and db == after,
           f"retry: commit {out.get('commit')}, branch {after}, commits {count}->{n}, db {db}")
    expect("Crash check one." in committed and "Later edit" not in committed,
           "the retried commit is not the request stored before the crash")
    status = helper_status(lab, ws)
    expect(status.get("dirty") is True, f"the later edit does not count as unsaved: {status}")

    rid = f"crash-status-{uuid.uuid4()}"
    head, count, moved = crash_save("\nCrash check two.\n", rid)
    status = lab.cli_ok(BOB, term, "app", "status", "e2e-crash")
    after = lab.git(repo, "rev-parse", "draft").stdout.strip()
    n = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    c.note(f"status alone: draft {status['draft']['commit'][:12]}; commits {count} -> {n}; DB {db[:12]}")
    expect(status["draft"]["commit"] == moved == after == db and n == count + 1,
           f"status: {status['draft']['commit']} branch {after} db {db} commits {count}->{n}")
    ops = lab.psql(f"select count(*) from operations where app_id = '{app['id']}' and state = 'pending'")
    expect(ops == "0", f"{ops} operations still pending")
    # The helper still holds the pre-crash base; one more save from it must be a no-op or a
    # clean parent check, never a second commit of the same tree.
    code, out, err = lab.helper(ws, "app", "save", "--request-id", f"after-{uuid.uuid4()}", "--json")
    n2 = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    c.note(f"next helper save after recovery: exit {code} {((out or {}).get('kind'), (out or {}).get('status')) if code == 0 else (out or {}).get('error')}; "
           f"commits {n} -> {n2}")
    expect(n2 == n, "a save after recovery added a commit for an unchanged tree")


def session_ids(value, key=""):
    """String values stored under a key that names a session ID, at any depth."""
    if isinstance(value, dict):
        for k, v in value.items():
            yield from session_ids(v, k)
    elif isinstance(value, list):
        for v in value:
            yield from session_ids(v, key)
    elif isinstance(value, str) and ("session" in key.lower() or key.lower() == "id") and len(value) >= 8:
        yield value


def s4_one_writer(lab, c):
    create_app(lab, "writer-a", "Writer check", "e2e-writer")
    ws, _ = open_cli(lab, "writer-a", "e2e-writer")
    repo = lab.repo_id("e2e-writer")
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    code, out = lab.cli(BOB, "writer-b", "app", "open", "e2e-writer")
    reason = reason_of(out)
    c.note(f"second terminal app open: exit {code} reason {reason}")
    expect(code == 5 and reason == "writer_session_active", f"second open: exit {code} {out}")
    lab.cli_ok(BOB, "writer-b", "app", "open", "e2e-writer", "--take-over")
    sessions = json.loads((SCRATCH / "cli" / "writer-b" / "apps" / "sessions.json").read_text())
    ids = list(session_ids(sessions))
    status = lab.cli_ok(BOB, "writer-b", "app", "status", "e2e-writer")
    _, raw_status, _ = lab.api(DANA, "GET", "/api/v1/apps/e2e-writer")
    shown = json.dumps(status) + json.dumps(raw_status)
    holder = status.get("editor_session") or {}
    c.note(f"second terminal app open --take-over: ok; status editor_session {holder}; "
           f"stored session values found in status: {[i[:6] for i in ids if i in shown]}")
    expect(ids and not any(i in shown for i in ids) and holder.get("holder_upn") == BOB and "id" not in holder,
           f"status shows the writer session ID: {holder}")
    target = lab.project(ws) / "PROJECT.md"
    hydrate(lab, ws)
    target.write_text(target.read_text() + "\nWriter check.\n")
    code, out = lab.cli(BOB, "writer-a", "app", "save", "e2e-writer", "--message", "stale writer")
    reason = reason_of(out)
    c.note(f"first terminal app save after the take-over: exit {code} reason {reason}")
    expect(code != 0 and reason == "writer_session_replaced", f"stale save: exit {code} {out}")
    expect(lab.git(repo, "rev-parse", "draft").stdout.strip() == head, "the refused writer moved draft")
    saved = lab.cli_ok(BOB, "writer-b", "app", "save", "e2e-writer", "--message", "new writer")
    c.note(f"new writer app save: {saved['status']} {saved['commit'][:12]}")
    expect(saved["status"] == "saved", f"new writer save: {saved}")


def save_change(lab, term, slug, ws, text, message):
    target = lab.project(ws) / "PROJECT.md"
    target.write_text(target.read_text() + text)
    return lab.cli_ok(BOB, term, "app", "save", slug, "--message", message)


def release_view(lab, slug, number, term="rel"):
    return lab.cli_ok(BOB, term, "deploy", "status", slug, "--release", str(number))


def forged_builds(lab, c, slug, number, term):
    """Refused `built` reports for a build the API lists but the deployer has not imported."""
    dev = lab.deployers["dev"]
    entry = {}

    def listed():
        for d in dev.desired():
            if d["slug"] == slug and d["release_number"] == number and d.get("build"):
                entry.update(d)
                return True
        return False

    wait_until(listed, 1800 if lab.real_build else 90, f"release {number} listed for import", interval=1.0)
    real = dev.import_build(entry)
    expect(real and real["outcome"] == "imported", f"the build is not importable: {real}")
    evidence = real["evidence"]
    cases = [
        ("a run the API did not list", dict(evidence, run_id=evidence["run_id"] + 1000)),
        ("an empty check list", dict(evidence, checks=[])),
        ("a failed check", dict(evidence, checks=evidence["checks"] + [{"name": "forged", "passed": False}])),
    ]
    for label, forged in cases:
        status, body = dev.call("POST", "built", dict(real, evidence=forged))
        mismatched = (((body or {}).get("error") or {}).get("details") or {}).get("mismatched")
        view = release_view(lab, slug, number, term)
        c.note(f"built report with {label}: HTTP {status} mismatched {mismatched}; release build {view['build']}")
        expect(status == 400 and view["build"] != "built", f"{label} was accepted: {status} {body}")
    return entry


def build_and_review(lab, c, slug, ws, text, number, term="rel", forge=False):
    saved = save_change(lab, term, slug, ws, text, f"release {number}")
    started = time.monotonic()
    dev = lab.cli_ok(BOB, term, "deploy", "dev", slug)
    expect(dev.get("number") == number, f"deploy dev returned {dev}")
    requested_rev = dev["dev"]["revision"]
    if forge:
        forged_builds(lab, c, slug, number, term)
    view = {}

    def serving():
        view.update(release_view(lab, slug, number, term))
        return view["build"] == "built" and view["dev"]["observed"] == "serving"

    lab.deploy_until("dev", serving, f"release {number} built and serving for review")
    build_dir = lab.source / "builds" / view["release_id"]
    evidence = json.loads((build_dir / "evidence.json").read_text())
    c.note(f"release {number}: commit {saved['commit'][:12]} built in {time.monotonic() - started:.0f}s "
           f"(run {evidence['run_id']}.{evidence['run_attempt']}, recipe {evidence['recipe_version']}, "
           f"checks {[x['name'] for x in evidence['checks']]}); digest {view['image_digest'][:19]}; "
           f"dev revision {requested_rev} at request -> {view['dev']['revision']} after the build was recorded; "
           f"serving at {view['dev'].get('url')}")
    expect(view["source_commit"] == saved["commit"], "the release is not the saved commit")
    expect(view["dev"]["revision"] > requested_rev, "recording the build did not take a new dev revision")
    return view


def check_build_env(lab, c, release_id):
    names = json.loads((lab.source / "builds" / release_id / "env-names.json").read_text())
    extra = [n for n in names if n not in BUILD_ENV_ALLOWED and not n.startswith("ADB_BUILD_")]
    c.note(f"variables the build received: {names}")
    expect(not extra, f"the build received variables outside the allowed list: {extra}")
    expect("ADB_BUILD_E2E_MARK" in names and "ADB_E2E_NOT_FOR_BUILDS" not in names
           and not {"ADB_JWT_SECRET", "ADB_INTERNAL_SECRET"} & set(names), "the build environment is not the allowed list")


def prod_entries(lab, app_id):
    return [d for d in lab.deployers["prod"].desired() if d["app_id"] == app_id]


def portal_refusals(lab, c, url):
    """Posts that are not a browser navigation from the portal itself are refused."""
    local, cookie, token, hdrs = lab.portal_page(BOB, url)
    cid = url.rsplit("/", 1)[1]
    cases = [
        ("no Sec-Fetch-* headers", {"Origin": PORTAL}),
        ("Origin: null", {**BROWSER_POST, "Origin": "null"}),
        ("a bearer token", {**BROWSER_POST, "Authorization": "Bearer " + secrets.token_urlsafe(24)}),
    ]
    for label, headers in cases:
        status, _, raw = lab.portal_post(BOB, local, cookie, token, headers=headers)
        state = lab.cli_ok(BOB, "rel", "confirm", "status", cid)["state"]
        c.note(f"portal POST with {label}: HTTP {status}; confirmation {state}")
        expect(status == 403 and state == "pending", f"portal POST with {label}: {status} {raw[:200]!r}")
    status, _, _ = http("GET", local, headers={"X-Dev-User": BOB, "Authorization": "Bearer x"})
    c.note(f"portal GET with a bearer token: HTTP {status}; GET Referrer-Policy {hdrs.get('Referrer-Policy')}")
    expect(status == 403, f"portal GET with a bearer token answered {status}")


def observed_refusals(lab, c, app_id, live, other, serve_rev):
    """Reports the API did not ask for are refused and change nothing."""
    deployer = lab.deployers["prod"]
    honest = deployer.observed()
    mine = next(o for o in honest if o["app_id"] == app_id and o["release_number"] == live["number"])
    others = [o for o in honest if o is not mine]
    before = release_view(lab, "e2e-release", live["number"])["prod"]
    cases = [
        ("a different image digest", [dict(mine, state="failed", image_digest=other["image_digest"])]),
        ("a different commit", [dict(mine, state="failed", source_commit=other["source_commit"])]),
        ("a revision above the requested one", [dict(mine, state="failed", revision=serve_rev + 1)]),
        ("Serving for a release not requested on prod",
         [mine, {"app_id": app_id, "release_number": other["number"], "release_id": other["release_id"],
                 "source_commit": other["source_commit"], "revision": other["prod"]["revision"],
                 "state": "serving", "image_digest": other["image_digest"]}]),
    ]
    for label, entries in cases:
        audit_before = int(lab.psql("select count(*) from audit_events where action = 'app.deployer.refused'"))
        ack = deployer.report(others + entries)
        view = release_view(lab, "e2e-release", live["number"])["prod"]
        second = release_view(lab, "e2e-release", other["number"])["prod"]
        reasons = lab.psql("select detail_json->'deployments' from audit_events where action = 'app.deployer.refused' "
                           "order by created_at desc limit 1") if int(lab.psql(
                               "select count(*) from audit_events where action = 'app.deployer.refused'")) > audit_before else "none"
        c.note(f"observed report with {label}: ack {ack}; release {live['number']} {view['observed']} rev {view['revision']}; "
               f"release {other['number']} {second['observed']}; audit {reasons[:160]}")
        expect(ack["stale"] >= 1 and view["observed"] == before["observed"] and view["revision"] == before["revision"]
               and second["observed"] != "serving", f"report with {label} was believed")
    deployer.report()


def s5_release(lab, c):
    app = create_app(lab, "rel", "Release check", "e2e-release")["app"]
    ws, _ = open_cli(lab, "rel", "e2e-release")
    repo = lab.repo_id("e2e-release")
    hydrate(lab, ws)
    STATE.update(s5_app=app, s5_ws=ws, s5_repo=repo)
    r1 = build_and_review(lab, c, "e2e-release", ws, "\nRelease one.\n", 1, forge=True)
    check_build_env(lab, c, r1["release_id"])

    asked = lab.cli_ok(BOB, "rel", "release", "request", "e2e-release", "1")
    conf = asked["confirmation"]
    pending = lab.cli_ok(BOB, "rel", "confirm", "status", conf["id"])
    c.note(f"release request 1: confirmation {conf['id']} ({conf['kind']}, {conf['required_role']}) state {pending['state']}; "
           f"also required {[a['required_role'] for a in asked.get('also_required', [])]}")
    expect(pending["state"] == "pending", f"confirm status: {pending}")
    s_api, _, _ = lab.api(BOB, "POST", f"/api/v1/confirmations/{conf['id']}", body={"decision": "confirm"})
    s_json, _, _ = lab.api(BOB, "POST", f"/portal/confirm/{conf['id']}", body={"decision": "confirm"}, headers=BROWSER_POST)
    still = lab.cli_ok(BOB, "rel", "confirm", "status", conf["id"])["state"]
    c.note(f"JSON POST to the confirmation API: {s_api}; JSON POST to the portal page: {s_json}; state {still}")
    expect(s_api >= 400 and s_json >= 400 and still == "pending", "a JSON route changed the confirmation")
    portal_refusals(lab, c, conf["url"])
    lab.decide_all(asked)
    done = lab.cli_ok(BOB, "rel", "confirm", "status", conf["id"])
    expect(done["state"] == "confirmed" and done.get("decided_by_upn") == BOB, f"after the portal: {done}")
    entries = prod_entries(lab, app["id"])
    c.note(f"portal confirm by owner: {done['state']}; prod desired {[(d['release_number'], d['state'], d['revision']) for d in entries]}")
    expect(any(d["release_number"] == 1 and d["state"] == "serve" and d.get("image_digest") == r1["image_digest"] for d in entries),
           "prod desired does not serve release 1 by its digest")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "serving", "release 1 serving in prod")
    p1 = release_view(lab, "e2e-release", 1)["prod"]["revision"]
    main = lab.git(repo, "rev-parse", "main").stdout.strip()
    meta = json.loads((lab.source / "repos" / f"{repo}.json").read_text())
    stamps = {k: v[:12] for k, v in meta.get("properties", {}).items() if "live" in k}
    c.note(f"prod serving release 1 at revision {p1}; main {main[:12]}; repository live stamps {stamps}")
    expect(stamps.get("adb-live-release") == "1", f"repository stamps {meta.get('properties')}")
    expect(main == r1["source_commit"], f"main {main} != release 1 commit {r1['source_commit']}")

    r2 = build_and_review(lab, c, "e2e-release", ws, "\nRelease two.\n", 2)
    code, out = lab.cli(BOB, "rel", "release", "rollback", "e2e-release", "--to", "2")
    main_now = lab.git(repo, "rev-parse", "main").stdout.strip()
    message = ((out or {}).get("error") or {}).get("message", "")
    c.note(f"rollback to release 2 (built, reviewed, never promoted): exit {code} {message[:100]!r}; main {main_now[:12]}")
    expect(code == 5 and "never served production" in message and main_now == r1["source_commit"],
           f"a rollback to a never-promoted release: exit {code} {out}")
    expect(not any(d["release_number"] == 2 for d in prod_entries(lab, app["id"])), "the refused rollback reached prod desired")

    asked = lab.cli_ok(BOB, "rel", "release", "request", "e2e-release", "2")
    lab.decide_all(asked)
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 2)["prod"]["observed"] == "serving", "release 2 serving in prod")
    p2 = release_view(lab, "e2e-release", 2)["prod"]["revision"]
    main = lab.git(repo, "rev-parse", "main").stdout.strip()
    c.note(f"release 2 promoted: prod revision {p1} -> {p2}; main {main[:12]}")
    expect(main == r2["source_commit"] and p2 > p1, "main did not fast-forward to release 2 at a new revision")

    asked = lab.cli_ok(BOB, "rel", "release", "rollback", "e2e-release", "--to", "1")
    expect(asked["confirmation"]["kind"] == "rollback", f"rollback returned {asked}")
    lab.decide_all(asked)
    entries = prod_entries(lab, app["id"])
    serve = [d for d in entries if d["state"] == "serve"]
    c.note(f"rollback to 1 confirmed: prod desired {[(d['release_number'], d['state'], d['revision']) for d in entries]}")
    expect(len(serve) == 1 and serve[0]["release_number"] == 1 and serve[0]["revision"] > p2,
           f"rollback desired is not release 1 above revision {p2}")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "serving"
                     and release_view(lab, "e2e-release", 1)["prod"]["revision"] == serve[0]["revision"], "release 1 serving again")
    main_after = lab.git(repo, "rev-parse", "main").stdout.strip()
    c.note(f"release 1 serving at revision {serve[0]['revision']}; main still {main_after[:12]}")
    expect(main_after == r2["source_commit"], f"a rollback moved main to {main_after}")
    subject = lab.git(repo, "log", "-1", "--format=%s", "draft").stdout.strip()
    same_tree = (lab.git(repo, "rev-parse", "draft^{tree}").stdout.strip()
                 == lab.git(repo, "rev-parse", r1["source_commit"] + "^{tree}").stdout.strip())
    parent = lab.git(repo, "rev-parse", "draft^").stdout.strip()
    c.note(f"draft after the rollback: {subject!r}, tree == release 1: {same_tree}, parent == release 2: {parent == r2['source_commit']}")
    expect(same_tree and parent == r2["source_commit"], "the rollback did not append release 1's tree to the draft")

    # The open workspace has no edits of its own and is behind the checkpoint.
    status = helper_status(lab, ws)
    code, synced, err = lab.helper(ws, "app", "save", "--request-id", f"behind-{uuid.uuid4()}", "--json")
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    same, diff = tree_matches(lab, repo, "draft", ws)
    c.note(f"helper status after the rollback: behind {status.get('behind')} dirty {status.get('dirty')}; "
           f"save with no edits: exit {code} kind {(synced or {}).get('kind')} commit {(synced or {}).get('commit', '')[:12]}; disk == draft {same}")
    expect(status.get("behind") is True and status.get("dirty") is False, f"status: {status}")
    expect(code == 0 and synced and synced.get("kind") == "synced" and synced.get("commit") == head and same,
           f"save with no local edits behind the draft: {synced} {err[-300:]} {diff}")

    live, other = release_view(lab, "e2e-release", 1), release_view(lab, "e2e-release", 2)
    observed_refusals(lab, c, app["id"], live, other, serve[0]["revision"])
    deployer = lab.deployers["prod"]
    stale = [dict(o, revision=o["revision"] - 1) if o["release_number"] == 1 and o["app_id"] == app["id"] else o
             for o in deployer.observed()]
    ack = deployer.report(stale)
    after = release_view(lab, "e2e-release", 1)["prod"]
    c.note(f"observed report at revision {serve[0]['revision'] - 1}: ack {ack}; recorded revision {after['revision']} {after['observed']}")
    expect(ack["stale"] >= 1 and after["revision"] == serve[0]["revision"] and after["observed"] == "serving",
           "a lower-revision report was accepted")
    deployer.report()
    STATE.update(s5_r1=r1, s5_r2=r2)


def s6_viewing(lab, c):
    app = STATE["s5_app"]
    host = f"{app['slug']}.{PROD_DOMAIN}"
    change = lab.cli_ok(BOB, "rel", "access", "grant", "e2e-release", CAROL)
    pending = change["pending"]
    roles = [pending["confirmation"]["required_role"]] + [a["required_role"] for a in pending.get("also_required", [])]
    lab.decide_all(pending)
    grants = lab.cli_ok(BOB, "rel", "access", "list", "e2e-release")["grants"]
    c.note(f"access grant {CAROL}: confirmations by {roles}; grants now {[g['display_name'] for g in grants]}")
    expect(any(g["principal_id"].endswith("c0c1") for g in grants), "the grant is not listed after both confirmations")

    for label, secret in [("no secret", None), ("wrong secret", "not-the-secret")]:
        status = lab.gateway(host, secret=secret)[0]
        c.note(f"authz with {label}: {status}")
        expect(status == 403, f"authz with {label} answered {status}")
    status, hdrs, _ = lab.gateway(host, uri="/reports?x=1")
    c.note(f"authz without a session: {status} -> {hdrs.get('Location')}")
    expect(status == 302 and hdrs["Location"] == f"https://{host}/_adb/login?rd=%2Freports%3Fx%3D1",
           "no sign-in redirect to the app origin's /_adb/login")
    status = lab.gateway(host, method="POST")[0]
    c.note(f"authz without a session for a POST: {status}")
    expect(status == 401, f"a POST without a session got {status}")

    # The sign-in hops one at a time, with the refusals each one owes.
    prelogin, login_query = lab.app_login(host, "/reports")
    attrs = [a.strip() for a in prelogin.split(";")]
    c.note(f"/_adb/login: pre-login cookie attributes {attrs[1:]}")
    expect({"Secure", "HttpOnly", "Path=/"} <= set(attrs) and not any(a.lower().startswith("domain") for a in attrs),
           f"pre-login cookie {prelogin}")
    query = dict(urllib.parse.parse_qsl(login_query))
    for label, bad in [("no state", {k: v for k, v in query.items() if k != "state"}),
                       ("a tampered state", dict(query, state=query["state"][:-4] + "0000")),
                       ("another host's state", dict(query, host=f"other.{PROD_DOMAIN}"))]:
        status, code_query, _ = lab.portal_login(CAROL, urllib.parse.urlencode(bad))
        c.note(f"management login with {label}: {status}")
        expect(status == 400 and code_query is None, f"login with {label} answered {status}")
    status, code_query, _ = lab.portal_login(CAROL, login_query)
    expect(status == 302 and code_query, f"management login answered {status}")
    status = lab.callback(host, code_query)[0]
    c.note(f"callback without the pre-login cookie: {status}")
    expect(status == 401, f"a callback without the pre-login cookie answered {status}")
    status, hdrs, _ = lab.callback(host, code_query, prelogin)
    session = cookie_named(hdrs, "__Host-adb-session")
    expect(status == 302 and session and hdrs.get("Location") == "/reports", f"callback answered {status} {hdrs.get('Location')}")
    attrs = [a.strip() for a in session.split(";")]
    c.note(f"callback: {status} -> {hdrs.get('Location')}; session cookie attributes {attrs[1:]}")
    expect({"Secure", "HttpOnly", "Path=/", "SameSite=Lax"} <= set(attrs)
           and not any(a.lower().startswith("domain") for a in attrs), f"session cookie is {session}")
    replay = lab.callback(host, code_query, prelogin)[0]
    c.note(f"the same code again, with the cookie: {replay}")
    expect(replay == 401, "a sign-in code worked twice")

    carol = session.split(";")[0]
    status, hdrs, _ = lab.gateway(host, cookie=f"{carol}; theme=dark")
    c.note(f"authz as viewer: {status} X-Adb-User {hdrs.get('X-Adb-User')} Cookie {hdrs.get('Cookie')!r}")
    expect(status == 200 and hdrs.get("X-Adb-User") == CAROL and "Cookie" in hdrs and hdrs.get("Cookie") == "",
           "viewer not allowed with an empty upstream Cookie")
    status = lab.gateway(host, cookie=carol, extra={"Service-Worker": "script"})[0]
    c.note(f"authz for a service worker script: {status}")
    expect(status == 403, f"a service worker registration got {status}")
    other = lab.gateway(f"other.{PROD_DOMAIN}", cookie=carol)[0]
    c.note(f"Carol's session on another app host: {other}")
    expect(other == 302, f"a session for one host worked on another ({other})")

    bodies = {}
    stranger = lab.sign_in(DANA, f"no-such-app.{PROD_DOMAIN}")["cookie"]
    status, _, bodies["unknown host"] = lab.gateway(f"no-such-app.{PROD_DOMAIN}", cookie=stranger)
    expect(status == 403, f"unknown host got {status}")
    dana = lab.sign_in(DANA, host)["cookie"]
    status, _, bodies["no access"] = lab.gateway(host, cookie=dana)
    c.note(f"authz as a non-viewer (admin, approver): {status}")
    expect(status == 403, f"non-viewer got {status}")

    lab.cli_ok(BOB, "rel", "access", "revoke", "e2e-release", CAROL)
    status = lab.gateway(host, cookie=carol)[0]
    c.note(f"authz after access revoke: {status}")
    expect(status == 403, f"revoked viewer got {status}")

    bob = lab.sign_in(BOB, host)["cookie"]
    before = lab.gateway(host, cookie=bob)[0]
    r0 = release_view(lab, "e2e-release", 1)["prod"]["revision"]
    lab.cli_ok(DANA, "dana", "admin", "pause", "e2e-release", "--reason", "apps-e2e pause check")
    status, _, bodies["paused"] = lab.gateway(host, cookie=bob)
    entries = prod_entries(lab, app["id"])
    r1 = next(d["revision"] for d in entries if d["release_number"] == 1)
    c.note(f"owner authz {before}; after admin pause {status}; prod desired {[(d['release_number'], d['state'], d['revision']) for d in entries]}")
    expect(before == 200 and status == 403 and r1 > r0, "pause did not deny the owner at a new revision")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "stopped", "paused release stopped")
    distinct = {k: hashlib.sha256(v).hexdigest()[:12] for k, v in bodies.items()}
    named = [k for k, v in bodies.items() if any(n.encode() in v for n in ("Bob", BOB, "bob", "Builder"))]
    c.note(f"403 bodies (sha256): {distinct}; bodies naming the owner: {named}")
    expect(len(set(distinct.values())) == 1 and not named, "the refusals differ or name the owner")
    lab.cli_ok(DANA, "dana", "admin", "resume", "e2e-release")
    r2 = next(d["revision"] for d in prod_entries(lab, app["id"]) if d["release_number"] == 1)
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "serving", "serving after resume")
    c.note(f"prod revisions: before pause {r0}, paused {r1}, resumed {r2}; authz calls so far {lab.authz_calls}, none set a cookie")
    expect(r2 > r1 and lab.gateway(host, cookie=bob)[0] == 200, "resume did not take a new revision or did not allow the owner")


def s7_held_disk(lab, c):
    create_app(lab, "held", "Held check", "e2e-held")
    ws, _ = open_cli(lab, "held", "e2e-held")
    hydrate(lab, ws)
    target = lab.project(ws) / "PROJECT.md"
    target.write_text(target.read_text() + "\nNot saved.\n")
    quota = lab.cli_ok(BOB, "held", "ws", "list")["quota"]
    code, out, err = lab.helper(ws, "stop", "--json")
    c.note(f"workspace-ctl stop with unsaved edits: exit {code}")
    expect(code == 0, f"stop: {out} {err[-300:]}")
    disk = lab.psql(f"select disk_state from workspaces where id = '{ws}'")
    expect(disk == "dirty", f"disk_state after the stop is {disk!r}")
    gone = lab.cli_ok(BOB, "held", "ws", "rm", ws, "--yes")
    after = lab.cli_ok(BOB, "held", "ws", "list")["quota"]
    c.note(f"ws rm: deleted {gone['deleted']} held_until {gone.get('held_until')}; total {quota['total_workspaces']} -> {after['total_workspaces']}")
    expect(not gone["deleted"] and gone.get("held_until"), f"ws rm returned {gone}")
    expect(after["total_workspaces"] == quota["total_workspaces"] - 1, "the held disk still counts against quota")
    held = lab.cli_ok(DANA, "dana", "admin", "held")["held"]
    row = next((h for h in held if h["workspace_id"] == ws), None)
    c.note(f"admin held: {row and (row['disk_state'], row['reason'], row['held_until'])}")
    expect(row and row["disk_state"] == "dirty", f"admin held lists {held}")
    status = lab.cli_ok(BOB, "held", "app", "status", "e2e-held")
    expect(any(h["workspace_id"] == ws for h in status.get("held", [])), "app status does not show the held disk")
    lab.cli_ok(DANA, "dana", "admin", "held-release", ws, "--action", "discard", "--reason", "apps-e2e discard")
    held = lab.cli_ok(DANA, "dana", "admin", "held")["held"]
    left = lab.psql(f"select desired_state || ' ' || coalesce(held_until::text, '-') from workspaces where id = '{ws}'")
    c.note(f"after held-release discard: listed {any(h['workspace_id'] == ws for h in held)}; workspace row {left!r}")
    expect(not any(h["workspace_id"] == ws for h in held), "the discarded disk is still held")


def promote(lab, slug, number, term):
    lab.decide_all(lab.cli_ok(BOB, term, "release", "request", slug, str(number)))
    lab.deploy_until("prod", lambda: release_view(lab, slug, number, term)["prod"]["observed"] == "serving",
                     f"{slug} release {number} serving")


def admin_row(lab, slug):
    return next(r for r in lab.cli_ok(DANA, "dana", "admin", "apps")["apps"] if r["app"]["slug"] == slug)


def s8_restore_reconcile(lab, c):
    app, ws, repo = STATE["s5_app"], STATE["s5_ws"], STATE["s5_repo"]
    host = f"{app['slug']}.{PROD_DOMAIN}"
    # A second app, live in prod, to be paused after the dump.
    pause_app = create_app(lab, "pause", "Pause check", "e2e-pause")["app"]
    pause_ws, _ = open_cli(lab, "pause", "e2e-pause")
    hydrate(lab, pause_ws)
    build_and_review(lab, c, "e2e-pause", pause_ws, "\nPause check.\n", 1, term="pause")
    promote(lab, "e2e-pause", 1, "pause")
    pause_host = f"e2e-pause.{PROD_DOMAIN}"

    lab.decide_all(lab.cli_ok(BOB, "rel", "access", "grant", "e2e-release", CAROL)["pending"])
    carol = lab.sign_in(CAROL, host)["cookie"]
    expect(lab.gateway(host, cookie=carol)[0] == 200, "the viewer is not allowed before the dump")
    pending = lab.cli_ok(BOB, "rel", "release", "request", "e2e-release", "2")["confirmation"]
    c.note(f"before the dump: e2e-pause live; grant for {CAROL} active; release 2 request {pending['id']} pending")

    uid = f"{os.getuid()}:{os.getgid()}"
    docker = ["docker", "run", "--rm", "--name", BACKUP, "--memory", "512m", "--network", f"container:{PG}",
              "--user", uid, "-e", "HOME=/tmp", "-v", f"{lab.backups}:/backup",
              "-v", f"{ROOT / 'deploy/backup'}:/scripts:ro"]
    run(docker + ["-e", f"DATABASE_URL={lab.database_url(inside=True)}", "postgres:16", "bash", "/scripts/backup.sh", "/backup"],
        timeout=300)
    dump = sorted(lab.backups.glob("adb-*.dump"))[-1]
    c.note(f"backup.sh in {BACKUP}: {dump.name} ({dump.stat().st_size} bytes)")

    r3 = build_and_review(lab, c, "e2e-release", ws, "\nRelease three, after the dump.\n", 3)
    promote(lab, "e2e-release", 3, "rel")
    review = lab.cli_ok(BOB, "rel", "access", "grant", "e2e-release", CAROL, "--review", "3")
    lab.decide_all(review["pending"])
    lab.cli_ok(DANA, "dana", "admin", "pause", "e2e-pause", "--reason", "apps-e2e pause after the dump")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-pause", 1, "pause")["prod"]["observed"] == "stopped",
                     "e2e-pause stopped")
    paused_rev = release_view(lab, "e2e-pause", 1, "pause")["prod"]["revision"]
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    c.note(f"after the dump: e2e-release release 3 live (main {lab.git(repo, 'rev-parse', 'main').stdout.strip()[:12]}), "
           f"review grant on 3, draft {head[:12]}; e2e-pause paused, stopped at prod revision {paused_rev}")

    lab.stop_server()
    proc = run(docker + ["-e", f"TARGET_DATABASE_URL={lab.database_url(inside=True)}", "postgres:16", "bash",
                         "/scripts/restore.sh", "--replace", f"/backup/{dump.name}"], timeout=300)
    c.note("restore.sh --replace (TARGET_DATABASE_URL from the environment): "
           + " ".join(line for line in (proc.stdout + proc.stderr).splitlines() if line.startswith("restore.sh:"))[:200])
    flag = lab.psql("select name from adb_control_flags where name = 'restore_pending'")
    expect(flag == "restore_pending", f"restore.sh did not set the restore_pending mark ({flag!r})")
    # The restore runbook (docs/apps-operations.md): the deployers stay at zero until
    # `admin reconcile --after-restore` has run, then start, then a plain reconcile records
    # what they report.
    lab.start_server()
    db_draft = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    expect(db_draft != head, "the restore did not take the draft pointer back")

    owner = lab.sign_in(BOB, host)["cookie"]
    as_owner, as_viewer = lab.gateway(host, cookie=owner)[0], lab.gateway(host, cookie=carol)[0]
    code, out = lab.cli(BOB, "rel", "release", "request", "e2e-release", "2")
    local = lab.url + pending["url"][len(PORTAL):]
    page_status, page_hdrs, page = http("GET", local, headers={"X-Dev-User": BOB})
    form = re.search(rb'name="csrf" value="([^"]+)"', page)
    cookie = next((ck.split(";")[0] for ck in set_cookies(page_hdrs) if ck.startswith("__Host-adb-csrf-")), None)
    if form and cookie:
        portal_status = lab.portal_post(BOB, local, cookie, form.group(1).decode())[0]
    else:
        portal_status = f"page {page_status} without a decision form"
    state = lab.cli_ok(BOB, "rel", "confirm", "status", pending["id"])["state"]
    c.note(f"restore pending: owner authz {as_owner}, granted viewer authz {as_viewer}; release request: exit {code} "
           f"reason {reason_of(out)}; portal confirm of the dumped request: {portal_status}, state {state}")
    expect(as_owner == 200 and as_viewer == 403, "restore pending does not limit viewing to owners")
    expect(code != 0 and reason_of(out) == "restore_pending", f"a release request during restore pending: {out}")
    expect(portal_status != 200 and state == "pending", "a confirmation was decided while the restore is pending")

    report = lab.cli_ok(DANA, "dana", "admin", "reconcile", "--after-restore")
    flag = lab.psql("select count(*) from adb_control_flags where name = 'restore_pending'")
    c.note(f"admin reconcile --after-restore (deployers stopped): {json.dumps(report)[:500]}; restore_pending rows {flag}")
    expect(flag == "0", "admin reconcile --after-restore left the restore_pending mark")
    expect(any("Carol" in g or CAROL in g for g in report["grants_unproven"]), "the viewer grant was not suspended")
    expect(report["confirmations_invalidated"] >= 1, "no confirmation was invalidated")
    expect(any(app["id"] in r or "e2e-release" in r for r in report["drafts_advanced"]), "the draft was not advanced")
    for target in ("dev", "prod"):
        result = lab.deployers[target].run_pass()
        c.note(f"{target} deployer started: refused {result['refused']}; ack {result['ack']}")
    again = lab.cli_ok(DANA, "dana", "admin", "reconcile")
    c.note(f"admin reconcile after one deployer pass: {json.dumps(again)[:500]}")
    expect(any(app["id"] in r or "e2e-release" in r for r in report["releases_rediscovered"] + again["releases_rediscovered"]),
           "no report names the app whose live release is newer")
    row = admin_row(lab, "e2e-pause")
    c.note(f"e2e-pause after reconcile: state {row['app'].get('state')}")
    expect(row["app"].get("state") == "paused", f"the pause made after the dump did not survive: {row['app']}")
    expect(lab.gateway(pause_host, cookie=lab.sign_in(BOB, pause_host)["cookie"])[0] == 403, "the paused app still serves its owner")
    state = lab.cli_ok(BOB, "rel", "confirm", "status", pending["id"])["state"]
    after = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    carol = lab.sign_in(CAROL, host)["cookie"]
    denied = lab.gateway(host, cookie=carol)[0]
    c.note(f"pending confirmation now {state}; draft pointer {after[:12]} (host head {head[:12]}); suspended viewer authz {denied}")
    expect(state == "superseded", f"pending confirmation is {state}")
    expect(after == head, "reconcile did not advance the draft pointer to the host head")
    expect(denied == 403, f"a suspended grant still opens the app ({denied})")
    result = lab.deployers["prod"].run_pass()
    entries = [(d["app_id"], d["release_number"], d["state"], d["revision"]) for d in result["desired"]
               if d["app_id"] in (app["id"], pause_app["id"])]
    live = release_view(lab, "e2e-release", 3)["prod"]
    c.note(f"prod pass after reconcile: desired {entries}; refused {result['refused']}; release 3 prod {live['observed']} rev {live['revision']}")
    expect(not result["refused"], "the deployer still refuses the API's desired state after reconcile")
    expect(live["observed"] == "serving", "release 3 is not recorded as serving after reconcile")
    expect(lab.git(repo, "rev-parse", "main").stdout.strip() == r3["source_commit"], "main moved after reconcile")
    STATE.update(s8_pause_app=pause_app)


def deployer_dry_run(lab, target, domain):
    work = SCRATCH / f"deployer-work-{target}"
    env = lab.base_env()
    env["KUBECONFIG"] = str(SCRATCH / "no-kubeconfig")
    args = [lab.bin / "agent-devbox-deployer", "--target", target, "--api-url", lab.url,
            "--token-file", lab.secrets / f"deployer-{target}.token", "--namespace", f"adb-apps-{target}",
            "--registry", f"registry.contoso.test/{target}", "--gateway-namespace", "kube-system",
            "--gateway-pod-label", "app.kubernetes.io/name=traefik", "--apps-domain", domain,
            "--auth-service-name", "adb-auth", "--work-dir", work, "--dry-run", "--dry-run-empty-cluster", "--once"]
    if target == "dev":
        args += ["--artifact-source", "dir", "--artifact-dir", lab.source / "builds"]
    else:
        args += ["--source-registry", "registry.contoso.test/dev"]
    proc = run(args, check=False, env=env, cwd=SCRATCH, timeout=120)
    (lab.logs / f"deployer-dry-run-{target}.log").write_text(proc.stdout + "\n--- stderr ---\n" + proc.stderr)
    return proc


def s9_deployer_dry_run(lab, c):
    unlisted = STATE["s1_app"]["id"] if "s1_app" in STATE else None
    for target, domain in (("dev", DEV_DOMAIN), ("prod", PROD_DOMAIN)):
        desired = lab.deployers[target].desired()
        proc = deployer_dry_run(lab, target, domain)
        expect(proc.returncode == 0, f"{target} dry run exited {proc.returncode}: {proc.stderr[-600:]}")
        actions = json_stream(proc.stdout)
        applies = [a for a in actions if a.get("action") == "apply"]
        kinds = {}
        for a in applies:
            kinds.setdefault(a["name"], []).append(a["kind"])
        served = [d for d in desired if d["state"] == "serve" and d.get("image_digest")]
        if target == "prod":
            winners = {}
            for d in served:
                if d["app_id"] not in winners or (d["revision"], d["release_number"]) > (
                        winners[d["app_id"]]["revision"], winners[d["app_id"]]["release_number"]):
                    winners[d["app_id"]] = d
            served = list(winners.values())
        c.note(f"{target}: exit 0; {len(actions)} planned actions {sorted({a.get('action') for a in actions})}; "
               f"{len(served)} served releases; applies {sum(len(v) for v in kinds.values())}")
        for d in served:
            name = f"app-{d['app_id']}-r{d['release_number']}"
            route = name if target == "dev" else f"app-{d['app_id']}"
            got = sorted(k for k in kinds.get(name, []) if k != "Ingress")
            ingresses = [k for k in kinds.get(route, []) + kinds.get(route + "-adb", []) if k == "Ingress"]
            expect(got == ["Deployment", "NetworkPolicy", "Service"] and ingresses == ["Ingress", "Ingress"],
                   f"{target} {name}: planned {kinds.get(name)} and ingresses {ingresses}")
            dep = next(a["manifest"] for a in applies if a["name"] == name and a["kind"] == "Deployment")
            pod = dep["spec"]["template"]["spec"]
            ctr = pod["containers"][0]
            expect(pod.get("automountServiceAccountToken") is False and "@sha256:" in ctr["image"]
                   and ctr["securityContext"].get("readOnlyRootFilesystem") is True
                   and (pod.get("securityContext", {}).get("runAsNonRoot") or ctr["securityContext"].get("runAsNonRoot")),
                   f"{name}: the Deployment is not contained: {json.dumps(pod)[:400]}")
        if served:
            d = served[0]
            c.note(f"{target} app-{d['app_id']}-r{d['release_number']}: Deployment, Service, NetworkPolicy and Ingresses "
                   f"{'app-' + d['app_id'] if target == 'prod' else 'app-' + d['app_id'] + '-r' + str(d['release_number'])}(-adb); "
                   f"no SA token, read-only root, non-root, image by digest")
        expect(served, f"{target}: nothing is served to check")
        if unlisted:
            expect(unlisted not in proc.stdout, f"{target}: the dry run plans something for unlisted app {unlisted}")
        deletes = [a for a in actions if a.get("action") == "delete"]
        expect(not deletes, f"{target}: an empty-cluster dry run plans deletes: {deletes}")
    c.note(f"nothing planned for {unlisted} (created, never deployed); no deletes")


def s10_real_build_script_offline(lab, c):
    """With --skip-build: the real pipeline/local-build.sh and recipe/build.sh, dispatched by the
    server, up to their first docker step, which names a builder that does not exist so nothing
    reaches the network. Checks the request.json contract and how a failed build is reported."""
    if not VENDOR_TGZ.exists():
        raise Blocked(f"{VENDOR_TGZ.relative_to(ROOT)} is missing")
    expect(run(["docker", "buildx", "inspect", NO_BUILDER], check=False).returncode != 0,
           f"a builder named {NO_BUILDER} exists")
    lab.build_mode = "offline"
    try:
        lab.restart_server()
        create_app(lab, "build", "Build check", "e2e-build")
        ws, _ = open_cli(lab, "build", "e2e-build")
        hydrate(lab, ws)
        saved = save_change(lab, "build", "e2e-build", ws, "\nBuild check.\n", "build check")
        dev = lab.cli_ok(BOB, "build", "deploy", "dev", "e2e-build")
        view = {}

        def finished():
            view.update(lab.cli_ok(BOB, "build", "deploy", "status", "e2e-build", "--release", "1"))
            lab.deployers["dev"].run_pass()
            return view["build"] in ("failed", "built")

        wait_until(finished, 120, "the real build script to finish", interval=1.0)
        build_dir = lab.source / "builds" / dev["release_id"]
        request = json.loads((build_dir / "request.json").read_text())
        status = json.loads((build_dir / "status.json").read_text())
        evidence = json.loads((build_dir / "evidence.json").read_text())
        log = (build_dir / "build.log").read_text() if (build_dir / "build.log").exists() else ""
        started = [line for line in log.splitlines() if line.startswith(("local-build:", "build.sh:"))]
        c.note(f"request.json keys {sorted(request)}")
        c.note(f"build log: {started[:3]}")
        c.note(f"status.json {status}; evidence checks {evidence['checks']}; deploy status build {view['build']}: {view.get('build_message')}")
        expect(request["source_commit"] == saved["commit"] and request["repo_path"].endswith(".git"), f"request.json {request}")
        expect(any(line.startswith("build.sh: app ") for line in started), "build.sh did not start")
        expect(status["state"] == "failed" and evidence["checks"][-1]["name"] == "frozen_files"
               and not evidence["checks"][-1]["passed"], "the build did not stop at its first docker step")
        expect(view["build"] == "failed", f"deploy status says the build is {view['build']}")
        if status.get("message") and status["message"] not in (view.get("build_message") or ""):
            c.note(f"MISMATCH: status.json says {status['message']!r}; deploy status says {view.get('build_message')!r}")
        expect(evidence["source_commit"] == saved["commit"] and evidence["run_id"] == status["run_id"],
               "the evidence of the failed build is not bound to the run")
        check_build_env(lab, c, dev["release_id"])
    finally:
        lab.build_mode = "stand-in"
        lab.restart_server()


def s11_authz_unauthorized_mode(lab, c):
    host = f"{STATE['s5_app']['slug']}.{PROD_DOMAIN}" if "s5_app" in STATE else f"anything.{PROD_DOMAIN}"
    lab.gateway_mode = "unauthorized"
    try:
        lab.restart_server()
        status, hdrs, raw = lab.gateway(host)
        c.note(f"--gateway-unauthenticated unauthorized: authz without a session {status}, Location {hdrs.get('Location')}")
        expect(status == 401 and not hdrs.get("Location"), f"authz in unauthorized mode answered {status}")
    finally:
        lab.gateway_mode = None
        lab.restart_server()
    status = lab.gateway(host)[0]
    c.note(f"back in redirect mode: {status}; authz calls in this run {lab.authz_calls}, none set a cookie")
    expect(status == 302, f"redirect mode answered {status}")


SCENARIOS = [
    ("s1", "create, open, edit, save (MCP)", s1_create_open_edit_save, []),
    ("s2", "frozen dependencies, rejected and oversize files", s2_frozen_and_rejected, ["s1"]),
    ("s3", "crash between ref and database", s3_crash_between_ref_and_db, []),
    ("s4", "one writer", s4_one_writer, []),
    ("s5", "release path and deployer contract", s5_release, []),
    ("s6", "viewing and sign-in", s6_viewing, ["s5"]),
    ("s7", "held disk", s7_held_disk, []),
    ("s8", "restore and reconcile", s8_restore_reconcile, ["s5"]),
    ("s9", "real deployer --dry-run (empty cluster)", s9_deployer_dry_run, ["s5"]),
    ("s10", "real local-build.sh to its first docker step", s10_real_build_script_offline, []),
    ("s11", "authz in --gateway-unauthenticated unauthorized mode", s11_authz_unauthorized_mode, []),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--keep", action="store_true", help="leave target-scratch/apps-e2e for inspection")
    parser.add_argument("--skip-build", action="store_true", help="use the stand-in build instead of docker")
    parser.add_argument("--only", help="comma-separated scenario IDs (s1..s11)")
    opts = parser.parse_args()
    only = set(opts.only.split(",")) if opts.only else None
    started = time.monotonic()
    leftovers()
    lab = Lab(opts)
    results = []
    try:
        try:
            lab.setup()
        except Blocked as err:
            print(f"BLOCKED at setup: {err}")
            return 1
        for sid, title, fn, needs in SCENARIOS:
            if only and sid not in only:
                continue
            if sid == "s10" and not opts.skip_build:
                continue
            missing = [n for n in needs if not any(r[0] == n and r[2] == "PASS" for r in results)]
            if missing:
                results.append((sid, title, "NOT RUN", 0.0, [f"needs {', '.join(missing)}"]))
                continue
            print(f"== {sid} {title}", flush=True)
            ctx = Ctx(sid)
            t0 = time.monotonic()
            try:
                fn(lab, ctx)
                status = "PASS"
            except Blocked as err:
                status = "BLOCKED"
                ctx.note(f"BLOCKED: {err}")
            except Exception as err:  # noqa: BLE001 - every failure is reported in the table
                status = "FAIL"
                ctx.note(f"FAIL: {err}")
                with open(lab.logs / "tracebacks.log", "a") as log:
                    log.write(f"--- {sid}\n{traceback.format_exc()}\n")
                if lab.server is None or lab.server.poll() is not None:
                    lab.start_server()
            results.append((sid, title, status, time.monotonic() - t0, ctx.notes))
            print(f"   {status} ({time.monotonic() - t0:.0f}s)")
    finally:
        if SCRATCH.exists():
            (SCRATCH / "results.json").write_text(json.dumps(results, indent=1))
        lab.cleanup(opts.keep)
    print("\n| ID | Scenario | Result | Time | Evidence |\n| --- | --- | --- | --- | --- |")
    for sid, title, status, secs, notes in results:
        shown = "; ".join(notes[-3:]).replace("|", "/")
        print(f"| {sid} | {title} | {status} | {secs:.0f}s | {shown[:400]} |")
    mismatches = [f"{sid}: {n[len('MISMATCH: '):]}" for sid, _, _, _, notes in results for n in notes if n.startswith("MISMATCH: ")]
    if mismatches:
        print("\nKnown mismatches left (not failures):")
        for m in mismatches:
            print(f"- {m}")
    build = "real pipeline/local-build.sh" if not opts.skip_build else "stand-in build (--skip-build)"
    removed = f"{PG}, {BACKUP}" + (f", builder {BUILDER} ({BUILDKIT_CONTAINER}, {BUILDKIT_VOLUME})" if lab.created_builder else "")
    print(f"\nbuild: {build}; total {time.monotonic() - started:.0f}s; scratch "
          f"{'kept at ' + str(SCRATCH) if opts.keep else 'removed'}; removed {removed}"
          + (f"; removed image {BUILDKIT_REF} (pulled by this run)" if lab.pulled_buildkit else ""))
    return 1 if any(r[2] == "FAIL" for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
