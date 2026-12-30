#!/usr/bin/env python3
"""End-to-end check of managed apps (docs/apps.md) with real processes against each other.

    scripts/apps-e2e.py [--keep] [--skip-build] [--only s1,s2,...]

What runs:
- PostgreSQL 16 in the container perch-apps-e2e-pg (127.0.0.1, a free port, --memory 512m).
- The real perch-server: --dev-auth --source local, the real templates/, deployer token files
  and a gateway secret file.
- The real perch CLI (verbs with --json).
- The builder's project folder, on this machine: open_app fills it from the source route, and save
  sends the whole folder to the save route, as the owner.
- A stand-in deployer (StandInDeployer below) that calls the real /deployer/v1/{target} routes with
  each target's token, sending what perch-deployer sends. The real one runs in
  scripts/apps-cluster-e2e.py.
- Builds: by default the server's build command is the real pipeline/local-build.sh (behind a
  recorder that writes the names of the variables the build received) on one bounded buildx builder,
  perch-apps-e2e-builder (4 GiB, 2 CPUs; it pulls base images and packages from public registries).
  Its buildx state lives in a scratch DOCKER_CONFIG. --skip-build uses bin/stand-in-build instead,
  which writes status.json, an OCI-layout image.tar and evidence.json the way local-build.sh does.

Scratch lives in target-scratch/apps-e2e/ (removed at the end unless --keep). The containers
perch-apps-e2e-pg and perch-apps-e2e-backup, the builder perch-apps-e2e-builder (its container and state
volume) and the BuildKit image when this run pulled it are removed by exact name at the end, and at
the start if an earlier run left them. Binaries come from $CARGO_TARGET_DIR/debug (or target/debug)
after `cargo build --locked --workspace --bins` and are copied into scratch.

The module also serves scripts/apps-cluster-e2e.py, which imports Lab and the helpers from here.

Exit status 1 when any scenario failed. BLOCKED rows name a prerequisite this host lacks.
"""

import argparse
import base64
import fcntl
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess as sp
import sys
import tarfile
import tempfile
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
PG = "perch-apps-e2e-pg"
BACKUP = "perch-apps-e2e-backup"
BUILDER = "perch-apps-e2e-builder"
BUILDKIT_CONTAINER = f"buildx_buildkit_{BUILDER}0"
BUILDKIT_VOLUME = f"{BUILDKIT_CONTAINER}_state"
# Named in s10 so that the real build stops at its first docker step without the network.
NO_BUILDER = "perch-apps-e2e-offline"
VENDOR_TGZ = ROOT / "target-scratch/vendor/basis-ui-0.1.0.tgz"
BUILDKIT_DIGEST = "sha256:b059f8d7226d0b326bc871af489a5dddf65e36af4d20d14251b072974d9ee87c"
BUILDKIT_IMAGE = f"moby/buildkit:v0.34.0@{BUILDKIT_DIGEST}"
BUILDKIT_REF = f"moby/buildkit@{BUILDKIT_DIGEST}"
PORTAL = "https://perch.contoso.test"
PROD_DOMAIN = "apps.contoso-apps.test"
DEV_DOMAIN = "review.contoso-review.test"
BOB, CAROL, DANA = "bob@contoso.com", "carol@contoso.com", "dana@contoso.com"
ADMIN_GROUP = "33333333-3333-3333-3333-333333333333"
ENV_ID = "fi/python-data"
FAILPOINT_EXIT = 86
SAVE_IGNORED_DIRS = {
    ".git", "node_modules", "dist", "build", ".venv", "venv", "__pycache__", ".pytest_cache",
    ".ruff_cache", ".mypy_cache", ".perch", "test-results", "playwright-report", "coverage",
}
# What a browser sends with a form post it navigates to from a page of the same origin.
BROWSER_POST = {"Origin": PORTAL, "Sec-Fetch-Site": "same-origin", "Sec-Fetch-Mode": "navigate",
                "Sec-Fetch-User": "?1", "Sec-Fetch-Dest": "document"}
# crates/source/src/local.rs BUILD_ENV and BUILD_ENV_PREFIX.
BUILD_ENV_ALLOWED = {
    "PATH", "HOME", "TMPDIR", "LANG", "DOCKER_HOST", "DOCKER_CONFIG", "XDG_RUNTIME_DIR", "PERCH_BASIS_UI_TGZ",
    "PERCH_BUILDX_BUILDER", "PERCH_BUILDKIT_IMAGE", "PERCH_NPM_REGISTRY", "PERCH_UV_INDEX_URL", "HTTP_PROXY",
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


def one_label_under(host, domain):
    label = host[: -len(domain) - 1] if host.endswith("." + domain) else ""
    return bool(label) and "." not in label


class StandInDeployer:
    """Calls /deployer/v1/{target}/desired|built|observed as perch-deployer does
    (crates/deployer/src/runner.rs): fetch desired; on dev, import pending builds from the
    LocalHost builds directory with the checks of artifacts.rs (DirArtifacts status.json, then
    verify_evidence: bound fields, a non-empty passing check list, image.tar SHA-256) and report the
    pushed manifest digest; converge an in-memory set of Deployments with the rules of converge.rs
    plan() (removal only for an explicit `absent`, an expired review or a prod release replaced by
    the app's winner; a request below the app's highest stamp is refused; an app or release the
    answer does not name is left as it is; at most five running removals in one pass); then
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
                    if not e.get("image_digest"):
                        continue
                    why = self.floor_refusal(e, mine)
                    if why:
                        refused.append(f"app-{app}-r{n}: {why}")
                    else:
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
            refused.append(f"{len(running) - 5} running Deployments wait for a later pass to be removed")
        for key in deletes:
            if key not in running[5:]:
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
        self.bin = SCRATCH / "bin"
        self.logs = SCRATCH / "logs"
        self.secrets = SCRATCH / "secrets"
        self.source = SCRATCH / "source"
        self.home = SCRATCH / "home"
        self.backups = SCRATCH / "backups"
        self.docker_config = SCRATCH / "docker"
        self.bases = {}  # slug -> the draft commit the project folder is based on
        self.server = None
        self.port = None
        self.pg_port = None
        self.pg_password = secrets.token_hex(16)
        self.jwt_secret = secrets.token_hex(32)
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
        for d in [self.bin, self.logs, self.secrets, self.source, self.home, self.backups,
                  self.docker_config, SCRATCH / "projects", SCRATCH / "cli", SCRATCH / "tmp"]:
            d.mkdir(parents=True, exist_ok=True)
        for name in ["perch", "perch-server", "perch-deployer"]:
            shutil.copy2(target / name, self.bin / name)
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
             "-e", "POSTGRES_USER=perch", "-e", f"POSTGRES_PASSWORD={self.pg_password}",
             "-e", "POSTGRES_DB=perch", "postgres:16"])
        out = run(["docker", "port", PG, "5432/tcp"]).stdout.strip().splitlines()[0]
        self.pg_port = int(out.rsplit(":", 1)[1])
        wait_until(lambda: run(["docker", "exec", PG, "pg_isready", "-h", "127.0.0.1", "-U", "perch", "-d", "perch"],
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
        return f"postgres://perch:{self.pg_password}@{host}:{port}/perch"

    def start_server(self, failpoint=None):
        expect(self.server is None or self.server.poll() is not None, "a server is already running")
        env = self.base_env()
        env.update(PERCH_JWT_SECRET=self.jwt_secret, RUST_LOG="info", TMPDIR=str(SCRATCH / "tmp"),
                   # Decoys: the first must reach the build, the second must not.
                   PERCH_BUILD_E2E_MARK="1", PERCH_E2E_NOT_FOR_BUILDS="1")
        if failpoint:
            env["PERCH_FAILPOINT"] = failpoint
        if self.build_mode == "stand-in":
            build_command = self.bin / "record-env-stand-in"
        else:
            env.update(PERCH_BASIS_UI_TGZ=str(VENDOR_TGZ), DOCKER_CONFIG=str(self.docker_config),
                       PERCH_BUILDX_BUILDER=BUILDER if self.build_mode == "real" else NO_BUILDER)
            build_command = self.bin / "record-env-real"
        args = [
            self.bin / "perch-server", "--dev-auth", "--listen", f"127.0.0.1:{self.port}",
            "--database-url", self.database_url(), "--catalog", ROOT / "catalog/envs.toml",
            "--templates-dir", ROOT / "templates", "--source", "local",
            "--source-local-dir", self.source, "--source-local-build-command", build_command,
            "--portal-url", PORTAL, "--apps-prod-domain", PROD_DOMAIN, "--apps-dev-domain", DEV_DOMAIN,
            "--admin-group", ADMIN_GROUP, "--approver-group", ADMIN_GROUP,
            "--deployer-token-dev-file", self.secrets / "deployer-dev.token",
            "--deployer-token-prod-file", self.secrets / "deployer-prod.token",
            "--gateway-secret-file", self.secrets / "gateway.secret",
            "--reconcile-interval-secs", "1", *self.extra_server_args,
        ]
        self.server_starts += 1
        log = open(self.logs / "server.log", "ab")
        log.write(f"\n=== start {self.server_starts} failpoint={failpoint} build={self.build_mode} ===\n".encode())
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
        pids = [self.server.pid] if self.server and self.server.poll() is None else []
        (SCRATCH / "pids.json").write_text(json.dumps(pids))

    def base_env(self):
        keep = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "LC_ALL", "TERM", "USER", "LOGNAME")}
        return {**keep, "HOME": str(self.home), "NO_PROXY": "127.0.0.1,localhost", "KUBECONFIG": str(SCRATCH / "no-kubeconfig")}

    def cli_env(self, user):
        env = self.base_env()
        env.update(PERCH_URL=self.url, PERCH_DEV_USER=user, PERCH_STATE_DIR=str(SCRATCH / "cli" / user))
        return env

    def project(self, slug):
        """The builder's folder for this app."""
        return SCRATCH / "projects" / slug

    # -- actors --------------------------------------------------------------------------------

    def cli(self, user, *args, timeout=300):
        """(exit code, envelope) of `perch --json ARGS`."""
        proc = run([self.bin / "perch", "--json", *args], timeout=timeout, check=False,
                   env=self.cli_env(user), cwd=SCRATCH)
        with open(self.logs / "cli.log", "a") as log:
            log.write(json.dumps({"user": user, "args": list(map(str, args)), "exit": proc.returncode,
                                  "stdout": proc.stdout[-4000:], "stderr": proc.stderr[-2000:]}) + "\n")
        try:
            out = json.loads(proc.stdout) if proc.stdout.strip() else None
        except ValueError:
            out = {"unparsed": proc.stdout}
        return proc.returncode, out

    def cli_ok(self, user, *args, timeout=300):
        code, out = self.cli(user, *args, timeout=timeout)
        expect(code == 0 and out and out.get("ok"), f"perch {' '.join(map(str, args))} exited {code}: {out}")
        return out["data"]

    def api(self, user, method, path, body=None, headers=None):
        status, hdrs, raw = http(method, self.url + path, headers={"X-Dev-User": user, **(headers or {})}, body=body)
        return status, unwrap(raw), hdrs

    def ask(self, user, method, path, body=None):
        """What the API answers at `/api/v1/PATH`. A change gets a request ID of its own."""
        if method == "POST":
            body = {"request_id": secrets.token_hex(16), **(body or {})}
        status, data, _ = self.api(user, method, f"/api/v1/{path}", body)
        expect(status < 300, f"{method} {path} as {user} answered {status}: {data}")
        return data

    def access(self, slug, add=(), remove=(), review=None):
        scope = {"target": "review", "release": review} if review else {"target": "prod"}
        return self.ask(BOB, "POST", f"apps/{slug}/access", {"scope": scope, "add": list(add), "remove": list(remove)})

    def confirmation(self, cid):
        return self.ask(BOB, "GET", f"confirmations/{cid}")

    def psql(self, sql):
        return run(["docker", "exec", PG, "psql", "-U", "perch", "-d", "perch", "-tAc", sql]).stdout.strip()

    def git(self, repo_id, *args, check=True):
        return run(["git", "--git-dir", self.source / "repos" / f"{repo_id}.git", *args], check=check)

    def repo_id(self, app):
        rows = self.cli_ok(DANA, "admin", "apps")["apps"]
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
        name = "__Host-perch-csrf-" + "".join(ch for ch in cid if ch.isascii() and ch.isalnum())[:64]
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
            headers["X-Perch-Gateway-Secret"] = self.gateway_secret
        elif secret:
            headers["X-Perch-Gateway-Secret"] = secret
        if cookie:
            headers["Cookie"] = cookie
        status, hdrs, raw = http("GET", self.url + "/gateway/v1/authz", headers=headers)
        self.authz_calls += 1
        expect(not set_cookies(hdrs), f"authz answered {status} with Set-Cookie {set_cookies(hdrs)}")
        return status, hdrs, raw

    def app_login(self, host, rd="/"):
        """`/_perch/login` on the app origin: (pre-login cookie, management login query)."""
        status, hdrs, raw = http("GET", f"{self.url}/_perch/login?rd={urllib.parse.quote(rd, safe='')}",
                                 headers={"X-Forwarded-Host": host, "X-Forwarded-Proto": "https"})
        expect(status == 302, f"/_perch/login for {host} answered {status}: {raw[:200]!r}")
        location = hdrs["Location"]
        expect(location.startswith(f"{PORTAL}/gateway/v1/login?"), f"/_perch/login sent the browser to {location}")
        prelogin = cookie_named(hdrs, "__Host-perch-prelogin")
        expect(prelogin, f"/_perch/login set no pre-login cookie: {set_cookies(hdrs)}")
        return prelogin, location.split("?", 1)[1]

    def portal_login(self, user, query):
        """The management site's sign-in hop: (status, callback query or None, body)."""
        status, hdrs, raw = http("GET", f"{self.url}/gateway/v1/login?{query}", headers={"X-Dev-User": user})
        location = hdrs.get("Location") or ""
        return status, (location.split("?", 1)[1] if "/_perch/callback?" in location else None), raw

    def callback(self, host, query, prelogin=None):
        headers = {"X-Forwarded-Host": host, "X-Forwarded-Proto": "https"}
        if prelogin:
            headers["Cookie"] = prelogin.split(";")[0]
        return http("GET", f"{self.url}/_perch/callback?{query}", headers=headers)

    def sign_in(self, user, host, rd="/"):
        """Gateway sign-in as a browser does it: /_perch/login on the app origin, sign-in on the
        management site, /_perch/callback on the app origin with the pre-login cookie."""
        prelogin, login_query = self.app_login(host, rd)
        status, callback_query, raw = self.portal_login(user, login_query)
        expect(status == 302 and callback_query, f"management login as {user} answered {status}: {raw[:200]!r}")
        status, hdrs, raw = self.callback(host, callback_query, prelogin)
        expect(status == 302, f"callback for {user} answered {status}: {raw[:200]!r}")
        session = cookie_named(hdrs, "__Host-perch-session")
        expect(session, f"callback set no session cookie: {set_cookies(hdrs)}")
        return {"set_cookie": session, "cookie": session.split(";")[0], "callback": callback_query,
                "prelogin": prelogin, "login": login_query, "location": hdrs.get("Location")}

    def cleanup(self, keep):
        self.stop_server()
        remove_container(BACKUP)
        remove_container(PG)
        if self.created_builder:
            remove_builder(self.docker_config, self.pulled_buildkit)
        if not keep:
            remove_scratch()


def remove_container(name):
    """Docker refuses a second removal while a first one is still going on, so this waits for the name to be gone."""
    for _ in range(20):
        if run(["docker", "container", "inspect", name], check=False).returncode != 0:
            return
        refused = run(["docker", "rm", "-f", "-v", name], check=False).stderr
        if refused:
            time.sleep(0.5)
    raise Failure(f"the container {name} could not be removed: {refused.strip()[-400:]}")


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


def create_app(lab, name, slug):
    data = lab.ask(BOB, "POST", "apps", {"name": name, "purpose": f"End-to-end check: {name}.", "env_id": ENV_ID,
                                         "slug": slug, "template": "dashboard"})
    expect(data["created"] and data["app"]["slug"] == slug, f"app create returned {data}")
    return data


def open_app(lab, slug):
    """Fills the project folder from the saved draft and returns it."""
    status, snapshot, _ = lab.api(BOB, "GET", f"/api/v1/apps/{slug}/source")
    expect(status == 200, f"source of {slug} answered {status}: {snapshot}")
    root = lab.project(slug)
    if root.exists():
        shutil.rmtree(root)
    for f in snapshot["files"]:
        path = root / f["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(base64.b64decode(f["content_b64"]))
        path.chmod(0o755 if f["executable"] else 0o644)
    lab.bases[slug] = snapshot["commit"]
    return root


def save_request(lab, slug, message="e2e", request_id=None):
    """The whole project folder as a save, based on the draft the folder came from."""
    root = lab.project(slug)
    files = [{"path": rel, "executable": mode == "100755",
              "content_b64": base64.b64encode((root / rel).read_bytes()).decode()}
             for rel, (mode, _) in sorted(project_tree(root).items())]
    return {"request_id": request_id or f"save-{uuid.uuid4()}", "message": message,
            "expected_parent": lab.bases[slug], "files": files}


def post_save(lab, slug, request):
    status, body, _ = lab.api(BOB, "POST", f"/api/v1/apps/{slug}/save", body=request)
    if status == 200:
        lab.bases[slug] = body["commit"]
    return status, body


def save(lab, slug, message="e2e"):
    status, body = post_save(lab, slug, save_request(lab, slug, message))
    expect(status == 200, f"save of {slug} answered {status}: {body}")
    return body


def append(path, text):
    path.write_text(path.read_text() + text)


def tree_matches(lab, repo_id, ref, slug):
    listed = lab.git(repo_id, "ls-tree", "-r", "--full-tree", ref).stdout
    git_tree = {}
    for line in listed.splitlines():
        meta, path = line.split("\t", 1)
        mode, _, sha = meta.split()
        git_tree[path] = (mode, sha)
    local = project_tree(lab.project(slug))
    only_git = sorted(set(git_tree) - set(local))
    only_disk = sorted(set(local) - set(git_tree))
    differ = sorted(p for p in set(git_tree) & set(local) if git_tree[p] != local[p])
    return git_tree == local, (only_git, only_disk, differ)


def unique_line(text):
    lines = [line for line in text.splitlines() if line.strip()]
    return next(line for line in lines if text.count(line) == 1)


def s1_create_edit_save(lab, c):
    slug = "e2e-edit"
    ids = [e["id"] for e in lab.ask(BOB, "GET", "envs")["envs"]]
    checked = lab.ask(BOB, "GET", f"envs/{ENV_ID}/check")
    c.note(f"env list: {ids}; env check {ENV_ID}: allowed {checked.get('allowed')}")
    expect(ENV_ID in ids and checked.get("allowed") is True, f"env list/check: {ids} {checked}")
    created = create_app(lab, "Bond desk", slug)
    app, first = created["app"], created["draft_commit"]
    c.note(f"app create: {app['id']} template {app['template']}@{app['template_version']} draft {first[:12]}")
    root = open_app(lab, slug)
    repo = lab.repo_id(slug)
    expect(lab.bases[slug] == first, f"the source is of {lab.bases[slug]}, not the first draft {first}")
    status, body, _ = lab.api(DANA, "GET", f"/api/v1/apps/{slug}/source")
    c.note(f"source for someone who is not the owner: HTTP {status}")
    expect(status == 404, f"another person read the source: {status} {body}")
    path = root / "backend/app/data.py"
    old = unique_line(path.read_text())
    path.write_text(path.read_text().replace(old, old + "  # e2e edit"))
    before = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    saved = save(lab, slug, "e2e: first edit")
    expect(saved["status"] == "saved", f"save returned {saved}")
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    after = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
    author = lab.git(repo, "log", "-1", "--format=%an <%ae>", "draft").stdout.strip()
    parent = lab.git(repo, "rev-parse", "draft^").stdout.strip()
    main = lab.git(repo, "rev-parse", "--verify", "--quiet", "refs/heads/main", check=False)
    same, diff = tree_matches(lab, repo, "draft", slug)
    c.note(f"save: {saved['status']} commit {saved['commit'][:12]}; draft {before} -> {after} commits; author {author}")
    expect(head == saved["commit"], f"draft is {head}, save said {saved['commit']}")
    expect(after == before + 1 and parent == first, f"draft {before}->{after}, parent {parent} (first {first})")
    expect(author.endswith(f"<{BOB}>"), f"commit author is {author}")
    expect(main.returncode != 0, f"main exists: {main.stdout.strip()}")
    expect(same, f"draft tree differs from the project folder: {diff}")
    db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    expect(db == head, f"database draft pointer {db} != branch head {head}")
    again = save(lab, slug)
    expect(again["status"] == "unchanged" and again["commit"] == head, f"a save without edits returned {again}")
    c.note(f"main absent; tree == project folder ({len(project_tree(root))} files); DB draft pointer == {head[:12]}; "
           f"a save without edits: {again['status']}")
    STATE.update(s1_repo=repo)


def s2_frozen_and_rejected(lab, c):
    slug, repo = "e2e-edit", STATE["s1_repo"]
    root = lab.project(slug)
    head0 = lab.git(repo, "rev-parse", "draft").stdout.strip()
    pkg = root / "frontend/package.json"
    original = pkg.read_text()
    expect('"scripts": {' in original, "package.json has no scripts block")
    pkg.write_text(original.replace('"scripts": {', '"scripts": {\n    "postinstall": "node -e 1",', 1))
    status, body = post_save(lab, slug, save_request(lab, slug))
    c.note(f"save with a postinstall: HTTP {status}, reason {reason_of(body)}")
    expect(status == 409 and reason_of(body) == "dependencies_frozen", f"save with a changed package.json: {status} {body}")
    expect(lab.git(repo, "rev-parse", "draft").stdout.strip() == head0, "a frozen-file save moved draft")
    pkg.write_text(original)

    # One save with a suspected credential, a file over 512 KiB and a normal edit.
    secret_path, normal_path, big_path = "backend/app/main.py", "PROJECT.md", "backend/app/e2e_big.py"
    saved_before = lab.git(repo, "rev-parse", f"draft:{secret_path}").stdout.strip()
    append(root / secret_path, credential_line())
    append(root / normal_path, "\nEdited by apps-e2e.\n")
    big = root / big_path
    big.write_text("# apps-e2e oversize file\n" + ("# " + "x" * 98 + "\n") * 5400)
    size = big.stat().st_size
    saved = save(lab, slug, "e2e: partial")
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
    c.note(f"{secret_path} kept at blob {kept[:12]}; {big_path} not committed; {normal_path} committed")


def s3_crash_between_ref_and_db(lab, c):
    slug = "e2e-crash"
    app = create_app(lab, "Crash check", slug)["app"]
    target = open_app(lab, slug) / "PROJECT.md"
    repo = lab.repo_id(slug)

    def crash_save(text):
        """A save whose server dies once the branch moved: (request, commits before, moved head)."""
        append(target, text)
        request = save_request(lab, slug)
        head = lab.git(repo, "rev-parse", "draft").stdout.strip()
        count = int(lab.git(repo, "rev-list", "--count", "draft").stdout)
        lab.restart_server(failpoint="save_after_ref_advance")
        try:
            answer = post_save(lab, slug, request)
        except OSError as err:  # the connection closes without an answer
            answer = type(err).__name__
        lab.server.wait(timeout=30)
        moved = lab.git(repo, "rev-parse", "draft").stdout.strip()
        db = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
        c.note(f"failpoint save: server exit {lab.server.returncode}; the client got {answer}; "
               f"draft {head[:12]} -> {moved[:12]}; DB pointer {db[:12]}")
        expect(lab.server.returncode == FAILPOINT_EXIT, f"server exit {lab.server.returncode}, wanted {FAILPOINT_EXIT}")
        expect(moved != head, "the branch did not move before the crash")
        expect(db == head, f"the DB pointer moved before the crash: {db}")
        lab.start_server()
        return request, count, moved

    def now():
        return (lab.git(repo, "rev-parse", "draft").stdout.strip(),
                int(lab.git(repo, "rev-list", "--count", "draft").stdout),
                lab.psql(f"select draft_commit from apps where id = '{app['id']}'"))

    request, count, moved = crash_save("\nCrash check one.\n")
    status, out = post_save(lab, slug, request)
    after, n, db = now()
    c.note(f"retry with the same request ID: HTTP {status} {out.get('status')} {out.get('commit', '')[:12]}; "
           f"commits {count} -> {n}; DB {db[:12]}")
    expect(status == 200 and out["commit"] == moved == after == db and n == count + 1,
           f"retry: {status} {out}, branch {after}, commits {count}->{n}, db {db}")

    request, count, moved = crash_save("\nCrash check two.\n")
    view = lab.ask(BOB, "GET", f"apps/{slug}")
    after, n, db = now()
    c.note(f"status alone: draft {view['draft']['commit'][:12]}; commits {count} -> {n}; DB {db[:12]}")
    expect(view["draft"]["commit"] == moved == after == db and n == count + 1,
           f"status: {view['draft']['commit']} branch {after} db {db} commits {count}->{n}")
    ops = lab.psql(f"select count(*) from operations where app_id = '{app['id']}' and state = 'pending'")
    expect(ops == "0", f"{ops} operations still pending")
    # The folder still names the draft from before the crash. A new save from it is refused
    # by the parent check and adds no second commit of the same tree.
    status, body = post_save(lab, slug, dict(request, request_id=f"after-{uuid.uuid4()}"))
    c.note(f"a new save from the old base after recovery: HTTP {status}, reason {reason_of(body)}; commits {n} -> {now()[1]}")
    expect(status == 409 and reason_of(body) == "save_parent_mismatch" and now()[1] == n,
           f"a save after recovery: {status} {body}, commits {n}->{now()[1]}")


def s4_stale_copy(lab, c):
    """Two copies of one project: the copy that is behind cannot overwrite the other's work."""
    slug = "e2e-stale"
    create_app(lab, "Stale copy check", slug)
    target = open_app(lab, slug) / "PROJECT.md"
    repo = lab.repo_id(slug)
    append(target, "\nThe second copy.\n")
    behind = save_request(lab, slug)
    open_app(lab, slug)
    append(target, "\nThe first copy.\n")
    saved = save(lab, slug)
    status, body = post_save(lab, slug, behind)
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    c.note(f"save from a copy that is behind: HTTP {status}, reason {reason_of(body)}; draft still {head[:12]}")
    expect(status == 409 and reason_of(body) == "save_parent_mismatch", f"a stale save answered {status}: {body}")
    expect(head == saved["commit"], "the refused save moved draft")


def save_change(lab, slug, text, message):
    append(lab.project(slug) / "PROJECT.md", text)
    return save(lab, slug, message)


def release_view(lab, slug, number):
    return lab.ask(BOB, "GET", f"apps/{slug}/releases/{number}")


def forged_builds(lab, c, slug, number):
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
        view = release_view(lab, slug, number)
        c.note(f"built report with {label}: HTTP {status} mismatched {mismatched}; release build {view['build']}")
        expect(status == 400 and view["build"] != "built", f"{label} was accepted: {status} {body}")
    return entry


def build_and_review(lab, c, slug, text, number, forge=False):
    saved = save_change(lab, slug, text, f"release {number}")
    started = time.monotonic()
    dev = lab.ask(BOB, "POST", f"apps/{slug}/releases")
    expect(dev.get("number") == number, f"deploy dev returned {dev}")
    requested_rev = dev["dev"]["revision"]
    if forge:
        forged_builds(lab, c, slug, number)
    view = {}

    def serving():
        view.update(release_view(lab, slug, number))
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
    extra = [n for n in names if n not in BUILD_ENV_ALLOWED and not n.startswith("PERCH_BUILD_")]
    c.note(f"variables the build received: {names}")
    expect(not extra, f"the build received variables outside the allowed list: {extra}")
    expect("PERCH_BUILD_E2E_MARK" in names and "PERCH_E2E_NOT_FOR_BUILDS" not in names
           and "PERCH_JWT_SECRET" not in names, "the build environment is not the allowed list")


def prod_entries(lab, app_id):
    return [d for d in lab.deployers["prod"].desired() if d["app_id"] == app_id]


def portal_refusals(lab, c, url):
    """Posts that are not a browser navigation from the portal itself are refused."""
    local, cookie, token, hdrs = lab.portal_page(BOB, url)
    cid = url.rsplit("/", 1)[1]
    bearer = {"Authorization": "Bearer " + secrets.token_urlsafe(24)}
    cases = [
        ("no Sec-Fetch-* headers", BOB, {"Origin": PORTAL}, 403),
        ("Origin: null", BOB, {**BROWSER_POST, "Origin": "null"}, 403),
        ("a bearer token for a sign-in", "", {**BROWSER_POST, **bearer}, 401),
    ]
    for label, user, headers, want in cases:
        status, _, raw = lab.portal_post(user, local, cookie, token, headers=headers)
        state = lab.confirmation(cid)["state"]
        c.note(f"portal POST with {label}: HTTP {status}; confirmation {state}")
        expect(status == want and state == "pending", f"portal POST with {label}: {status} {raw[:200]!r}")
    status, _, _ = http("GET", local, headers=bearer)
    c.note(f"portal GET with a bearer token for a sign-in: HTTP {status}; GET Referrer-Policy {hdrs.get('Referrer-Policy')}")
    expect(status == 401, f"portal GET with a bearer token answered {status}")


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
    app = create_app(lab, "Release check", "e2e-release")["app"]
    open_app(lab, "e2e-release")
    repo = lab.repo_id("e2e-release")
    STATE.update(s5_app=app, s5_repo=repo)
    r1 = build_and_review(lab, c, "e2e-release", "\nRelease one.\n", 1, forge=True)
    check_build_env(lab, c, r1["release_id"])

    asked = lab.ask(BOB, "POST", "apps/e2e-release/releases/1/promote")
    conf = asked["confirmation"]
    pending = lab.confirmation(conf["id"])
    c.note(f"release request 1: confirmation {conf['id']} ({conf['kind']}, {conf['required_role']}) state {pending['state']}; "
           f"also required {[a['required_role'] for a in asked.get('also_required', [])]}")
    expect(pending["state"] == "pending", f"confirm status: {pending}")
    s_api, _, _ = lab.api(BOB, "POST", f"/api/v1/confirmations/{conf['id']}", body={"decision": "confirm"})
    s_json, _, _ = lab.api(BOB, "POST", f"/portal/confirm/{conf['id']}", body={"decision": "confirm"}, headers=BROWSER_POST)
    still = lab.confirmation(conf["id"])["state"]
    c.note(f"JSON POST to the confirmation API: {s_api}; JSON POST to the portal page: {s_json}; state {still}")
    expect(s_api >= 400 and s_json >= 400 and still == "pending", "a JSON route changed the confirmation")
    portal_refusals(lab, c, conf["url"])
    lab.decide_all(asked)
    done = lab.confirmation(conf["id"])
    expect(done["state"] == "confirmed" and done.get("decided_by_upn") == BOB, f"after the portal: {done}")
    entries = prod_entries(lab, app["id"])
    c.note(f"portal confirm by owner: {done['state']}; prod desired {[(d['release_number'], d['state'], d['revision']) for d in entries]}")
    expect(any(d["release_number"] == 1 and d["state"] == "serve" and d.get("image_digest") == r1["image_digest"] for d in entries),
           "prod desired does not serve release 1 by its digest")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "serving", "release 1 serving in prod")
    p1 = release_view(lab, "e2e-release", 1)["prod"]["revision"]
    main = lab.git(repo, "rev-parse", "main").stdout.strip()
    stamps = json.loads((lab.source / "repos" / f"{repo}.json").read_text())["properties"]
    c.note(f"prod serving release 1 at revision {p1}; main {main[:12]}; repository stamps {stamps}")
    expect(stamps.get("perch-app-id") == app["id"] and stamps.get("perch-env-id") == app["env_id"], f"repository stamps {stamps}")
    expect(main == r1["source_commit"], f"main {main} != release 1 commit {r1['source_commit']}")

    r2 = build_and_review(lab, c, "e2e-release", "\nRelease two.\n", 2)
    code, out = lab.cli(BOB, "rollback", "e2e-release", "--to", "2")
    main_now = lab.git(repo, "rev-parse", "main").stdout.strip()
    message = ((out or {}).get("error") or {}).get("message", "")
    c.note(f"rollback to release 2 (built, reviewed, never promoted): exit {code} {message[:100]!r}; main {main_now[:12]}")
    expect(code == 5 and "never served production" in message and main_now == r1["source_commit"],
           f"a rollback to a never-promoted release: exit {code} {out}")
    expect(not any(d["release_number"] == 2 for d in prod_entries(lab, app["id"])), "the refused rollback reached prod desired")

    asked = lab.ask(BOB, "POST", "apps/e2e-release/releases/2/promote")
    lab.decide_all(asked)
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 2)["prod"]["observed"] == "serving", "release 2 serving in prod")
    p2 = release_view(lab, "e2e-release", 2)["prod"]["revision"]
    main = lab.git(repo, "rev-parse", "main").stdout.strip()
    c.note(f"release 2 promoted: prod revision {p1} -> {p2}; main {main[:12]}")
    expect(main == r2["source_commit"] and p2 > p1, "main did not fast-forward to release 2 at a new revision")

    asked = lab.ask(BOB, "POST", "apps/e2e-release/rollback", {"to": 1})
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

    # The folder is behind the rollback: it is refused until it takes the new draft.
    status, body = post_save(lab, "e2e-release", save_request(lab, "e2e-release"))
    open_app(lab, "e2e-release")
    same, diff = tree_matches(lab, repo, "draft", "e2e-release")
    c.note(f"save from the folder after the rollback: HTTP {status}, reason {reason_of(body)}; filled again, folder == draft {same}")
    expect(status == 409 and reason_of(body) == "save_parent_mismatch", f"a save behind the rollback: {status} {body}")
    expect(same, f"the folder differs from the draft it was filled from: {diff}")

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
    change = lab.access("e2e-release", add=[CAROL])
    pending = change["pending"]
    roles = [pending["confirmation"]["required_role"]] + [a["required_role"] for a in pending.get("also_required", [])]
    lab.decide_all(pending)
    grants = lab.ask(BOB, "GET", "apps/e2e-release/access")["grants"]
    c.note(f"access grant {CAROL}: confirmations by {roles}; grants now {[g['display_name'] for g in grants]}")
    expect(any(g["principal_id"].endswith("c0c1") for g in grants), "the grant is not listed after both confirmations")

    for label, secret in [("no secret", None), ("wrong secret", "not-the-secret")]:
        status = lab.gateway(host, secret=secret)[0]
        c.note(f"authz with {label}: {status}")
        expect(status == 403, f"authz with {label} answered {status}")
    status, hdrs, _ = lab.gateway(host, uri="/reports?x=1")
    c.note(f"authz without a session: {status} -> {hdrs.get('Location')}")
    expect(status == 302 and hdrs["Location"] == f"https://{host}/_perch/login?rd=%2Freports%3Fx%3D1",
           "no sign-in redirect to the app origin's /_perch/login")
    status = lab.gateway(host, method="POST")[0]
    c.note(f"authz without a session for a POST: {status}")
    expect(status == 401, f"a POST without a session got {status}")

    # The sign-in hops one at a time, with the refusals each one owes.
    prelogin, login_query = lab.app_login(host, "/reports")
    attrs = [a.strip() for a in prelogin.split(";")]
    c.note(f"/_perch/login: pre-login cookie attributes {attrs[1:]}")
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
    session = cookie_named(hdrs, "__Host-perch-session")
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
    c.note(f"authz as viewer: {status} X-Perch-User {hdrs.get('X-Perch-User')} Cookie {hdrs.get('Cookie')!r}")
    expect(status == 200 and hdrs.get("X-Perch-User") == CAROL and "Cookie" in hdrs and hdrs.get("Cookie") == "",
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

    lab.access("e2e-release", remove=[CAROL])
    status = lab.gateway(host, cookie=carol)[0]
    c.note(f"authz after access revoke: {status}")
    expect(status == 403, f"revoked viewer got {status}")

    bob = lab.sign_in(BOB, host)["cookie"]
    before = lab.gateway(host, cookie=bob)[0]
    r0 = release_view(lab, "e2e-release", 1)["prod"]["revision"]
    lab.cli_ok(DANA, "admin", "pause", "e2e-release", "--reason", "apps-e2e pause check")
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
    lab.cli_ok(DANA, "admin", "resume", "e2e-release")
    r2 = next(d["revision"] for d in prod_entries(lab, app["id"]) if d["release_number"] == 1)
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-release", 1)["prod"]["observed"] == "serving", "serving after resume")
    c.note(f"prod revisions: before pause {r0}, paused {r1}, resumed {r2}; authz calls so far {lab.authz_calls}, none set a cookie")
    expect(r2 > r1 and lab.gateway(host, cookie=bob)[0] == 200, "resume did not take a new revision or did not allow the owner")


def promote(lab, slug, number):
    lab.decide_all(lab.ask(BOB, "POST", f"apps/{slug}/releases/{number}/promote"))
    lab.deploy_until("prod", lambda: release_view(lab, slug, number)["prod"]["observed"] == "serving",
                     f"{slug} release {number} serving")


def admin_row(lab, slug):
    return next(r for r in lab.cli_ok(DANA, "admin", "apps")["apps"] if r["app"]["slug"] == slug)


def s8_restore_reconcile(lab, c):
    app, repo = STATE["s5_app"], STATE["s5_repo"]
    host = f"{app['slug']}.{PROD_DOMAIN}"
    # A second app, live in prod, to be paused after the dump.
    pause_app = create_app(lab, "Pause check", "e2e-pause")["app"]
    open_app(lab, "e2e-pause")
    build_and_review(lab, c, "e2e-pause", "\nPause check.\n", 1)
    promote(lab, "e2e-pause", 1)
    pause_host = f"e2e-pause.{PROD_DOMAIN}"

    lab.decide_all(lab.access("e2e-release", add=[CAROL])["pending"])
    carol = lab.sign_in(CAROL, host)["cookie"]
    expect(lab.gateway(host, cookie=carol)[0] == 200, "the viewer is not allowed before the dump")
    pending = lab.ask(BOB, "POST", "apps/e2e-release/releases/2/promote")["confirmation"]
    c.note(f"before the dump: e2e-pause live; grant for {CAROL} active; release 2 request {pending['id']} pending")

    uid = f"{os.getuid()}:{os.getgid()}"
    docker = ["docker", "run", "--rm", "--name", BACKUP, "--memory", "512m", "--network", f"container:{PG}",
              "--user", uid, "-e", "HOME=/tmp", "-v", f"{lab.backups}:/backup",
              "-v", f"{ROOT / 'deploy/helm/perch/files'}:/scripts:ro"]
    run(docker + ["-e", f"DATABASE_URL={lab.database_url(inside=True)}", "postgres:16", "bash", "/scripts/backup.sh", "/backup"],
        timeout=300)
    dump = sorted(lab.backups.glob("perch-*.dump"))[-1]
    c.note(f"backup.sh in {BACKUP}: {dump.name} ({dump.stat().st_size} bytes)")

    r3 = build_and_review(lab, c, "e2e-release", "\nRelease three, after the dump.\n", 3)
    promote(lab, "e2e-release", 3)
    review = lab.access("e2e-release", add=[CAROL], review=3)
    lab.decide_all(review["pending"])
    lab.cli_ok(DANA, "admin", "pause", "e2e-pause", "--reason", "apps-e2e pause after the dump")
    lab.deploy_until("prod", lambda: release_view(lab, "e2e-pause", 1)["prod"]["observed"] == "stopped",
                     "e2e-pause stopped")
    paused_rev = release_view(lab, "e2e-pause", 1)["prod"]["revision"]
    head = lab.git(repo, "rev-parse", "draft").stdout.strip()
    c.note(f"after the dump: e2e-release release 3 live (main {lab.git(repo, 'rev-parse', 'main').stdout.strip()[:12]}), "
           f"review grant on 3, draft {head[:12]}; e2e-pause paused, stopped at prod revision {paused_rev}")

    lab.stop_server()
    proc = run(docker + ["-e", f"TARGET_DATABASE_URL={lab.database_url(inside=True)}", "postgres:16", "bash",
                         "/scripts/restore.sh", "--replace", f"/backup/{dump.name}"], timeout=300)
    c.note("restore.sh --replace (TARGET_DATABASE_URL from the environment): "
           + " ".join(line for line in (proc.stdout + proc.stderr).splitlines() if line.startswith("restore.sh:"))[:200])
    flag = lab.psql("select name from perch_control_flags where name = 'restore_pending'")
    expect(flag == "restore_pending", f"restore.sh did not set the restore_pending mark ({flag!r})")
    # The restore runbook (docs/apps-operations.md): the deployers keep running, and reconcile
    # waits until each has reported what it runs.
    lab.start_server()
    db_draft = lab.psql(f"select draft_commit from apps where id = '{app['id']}'")
    expect(db_draft != head, "the restore did not take the draft pointer back")

    owner = lab.sign_in(BOB, host)["cookie"]
    as_owner, as_viewer = lab.gateway(host, cookie=owner)[0], lab.gateway(host, cookie=carol)[0]
    code, out = lab.cli(BOB, "rollback", "e2e-release", "--to", "1")
    local = lab.url + pending["url"][len(PORTAL):]
    page_status, page_hdrs, page = http("GET", local, headers={"X-Dev-User": BOB})
    form = re.search(rb'name="csrf" value="([^"]+)"', page)
    cookie = next((ck.split(";")[0] for ck in set_cookies(page_hdrs) if ck.startswith("__Host-perch-csrf-")), None)
    if form and cookie:
        portal_status = lab.portal_post(BOB, local, cookie, form.group(1).decode())[0]
    else:
        portal_status = f"page {page_status} without a decision form"
    state = lab.confirmation(pending["id"])["state"]
    c.note(f"restore pending: owner authz {as_owner}, granted viewer authz {as_viewer}; release request: exit {code} "
           f"reason {reason_of(out)}; portal confirm of the dumped request: {portal_status}, state {state}")
    expect(as_owner == 200 and as_viewer == 403, "restore pending does not limit viewing to owners")
    expect(code != 0 and reason_of(out) == "restore_pending", f"a release request during restore pending: {out}")
    expect(portal_status != 200 and state == "pending", "a confirmation was decided while the restore is pending")

    code, out = lab.cli(DANA, "admin", "reconcile")
    expect(code != 0 and reason_of(out) == "deployer_not_reported", f"reconcile before the deployers reported: {out}")
    for target in ("dev", "prod"):
        result = lab.deployers[target].run_pass()
        c.note(f"{target} deployer on the restored database: refused {result['refused']}; ack {result['ack']}")
    report = lab.cli_ok(DANA, "admin", "reconcile")
    flag = lab.psql("select count(*) from perch_control_flags where name = 'restore_pending'")
    c.note(f"admin reconcile once both reported: {json.dumps(report)[:700]}; restore_pending rows {flag}")
    expect(flag == "0", "admin reconcile left the restore_pending mark")
    expect(any("Carol" in g or CAROL in g for g in report["grants_unproven"]), "the viewer grant was not suspended")
    expect(report["confirmations_invalidated"] >= 1, "no confirmation was invalidated")
    expect(any(app["id"] in r or "e2e-release" in r for r in report["drafts_advanced"]), "the draft was not advanced")
    expect(any("release 3 live on prod" in r for r in report["releases_rediscovered"]),
           "the report does not name the release that went live after the dump")
    row = admin_row(lab, "e2e-pause")
    c.note(f"e2e-pause after reconcile: state {row['app'].get('state')}")
    expect(row["app"].get("state") == "paused", f"the pause made after the dump did not survive: {row['app']}")
    expect(lab.gateway(pause_host, cookie=lab.sign_in(BOB, pause_host)["cookie"])[0] == 403, "the paused app still serves its owner")
    state = lab.confirmation(pending["id"])["state"]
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
        create_app(lab, "Build check", "e2e-build")
        open_app(lab, "e2e-build")
        saved = save_change(lab, "e2e-build", "\nBuild check.\n", "build check")
        dev = lab.ask(BOB, "POST", "apps/e2e-build/releases")
        view = {}

        def finished():
            view.update(lab.ask(BOB, "GET", "apps/e2e-build/releases/1"))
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


SCENARIOS = [
    ("s1", "create, edit, save", s1_create_edit_save, []),
    ("s2", "frozen dependencies, rejected and oversize files", s2_frozen_and_rejected, ["s1"]),
    ("s3", "crash between ref and database", s3_crash_between_ref_and_db, []),
    ("s4", "a copy that is behind", s4_stale_copy, []),
    ("s5", "release path and deployer contract", s5_release, []),
    ("s6", "viewing and sign-in", s6_viewing, ["s5"]),
    ("s8", "restore and reconcile", s8_restore_reconcile, ["s5"]),
    ("s10", "real local-build.sh to its first docker step", s10_real_build_script_offline, []),
]


def only_one():
    """This test and apps-cluster-e2e.py use containers of the same names, so a second run would remove the first one's
    database. Holds a lock until the process ends."""
    lock = open(Path(tempfile.gettempdir()) / f"perch-apps-e2e-{os.getuid()}.lock", "w")  # noqa: SIM115
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit("apps-e2e.py or apps-cluster-e2e.py is already running on this computer. Wait until it ends.")
    return lock


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--keep", action="store_true", help="leave target-scratch/apps-e2e for inspection")
    parser.add_argument("--skip-build", action="store_true", help="use the stand-in build instead of docker")
    parser.add_argument("--only", help="comma-separated scenario IDs (s1..s6, s8, s10)")
    opts = parser.parse_args()
    only = set(opts.only.split(",")) if opts.only else None
    _lock = only_one()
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
