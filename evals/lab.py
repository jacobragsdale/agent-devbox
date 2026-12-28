#!/usr/bin/env python3
"""The whole service on one machine, so that every link an eval gets opens in a real browser.

    evals/lab.py            start it, print where it is, run until Ctrl+C

It reuses the lab of scripts/apps-e2e.py: a throwaway PostgreSQL, the real server with dev
sign-in and local Git repositories, and that script's stand-in for the deployer's rules. On
top of that it runs:

- a container per preview and per release, from the development image with the preview runner
  (`adb-preview`), on a Docker network with no way out;
- Traefik with the chart's own middlewares, on 127.0.0.1 only, so the gateway decides who
  sees what;
- a headless Chromium in a container, which can be any of the lab's people. It resolves only
  the lab's names, so it never asks this machine's DNS anything.

Everything is named adb-evals-<slot>-* and removed by exact name.
"""

import base64
import importlib.util
import json
import os
import secrets
import subprocess as sp
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("apps_e2e", ROOT / "scripts/apps-e2e.py")
E = importlib.util.module_from_spec(spec)
spec.loader.exec_module(E)

# Several labs run side by side, each with its own database, gateway and apps.
SLOT = int(os.environ.get("ADB_EVALS_SLOT", "1"))
PREFIX = f"adb-evals-{SLOT}-"
SCRATCH = ROOT / "target-scratch" / f"evals-{SLOT}"
E.SCRATCH, E.PG = SCRATCH, f"{PREFIX}pg"
IMAGE = os.environ.get("ADB_EVALS_IMAGE", "adb-evals-app:1")
TRAEFIK_IMAGE = "traefik:v3.8.1"
TRAEFIK, BROWSER, NETWORK = f"{PREFIX}traefik", f"{PREFIX}browser", f"{PREFIX}net"
PORT = 18442 + SLOT
PEOPLE = {"bob": E.BOB, "carol": E.CAROL, "dana": E.DANA}


class Opts:
    skip_build, keep = True, False


class Running:
    """One app container: a preview or a release."""

    def __init__(self, lab, name, host):
        self.lab, self.name, self.host = lab, f"{PREFIX}{name}", host
        self.ip, self.applied, self.error, self.ready = None, None, None, False

    def start(self):
        E.remove_container(self.name)
        E.run([
            "docker", "run", "-d", "--name", self.name, "--network", NETWORK, "--memory", "1536m", "--cpus", "2",
            "--pids-limit", "512", "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--read-only",
            "--tmpfs", "/tmp:size=256m,mode=1777", "--mount", "type=volume,destination=/work",
            "--mount", f"type=bind,source={self.lab.secrets / 'preview.token'},destination=/run/adb/token,readonly",
            "--env", "ADB_PREVIEW_TOKEN_FILE=/run/adb/token", IMAGE, "adb-preview",
        ])  # fmt: skip
        out = E.run(
            [
                "docker",
                "inspect",
                "-f",
                "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                self.name,
            ]
        )
        self.ip = out.stdout.strip()
        E.wait_until(
            lambda: self.call("GET", "/healthz")[0] == 200,
            40,
            f"{self.name} to start",
            interval=0.1,
        )
        self.lab.route()

    def call(self, method, path, body=None, timeout=60):
        headers = {"Authorization": f"Bearer {self.lab.preview_token}"}
        try:
            status, _, raw = E.http(
                method,
                f"http://{self.ip}:9000{path}",
                headers=headers,
                body=body,
                timeout=timeout,
            )
        except OSError as err:
            return 0, str(err)
        try:
            return status, json.loads(raw)
        except ValueError:
            return status, raw

    def apply(self, snapshot):
        status, answer = self.call(
            "POST",
            "/v1/apply",
            {"commit": snapshot["commit"], "files": snapshot["files"]},
        )
        E.expect(status == 202, f"{self.name} apply answered {status}: {answer}")
        self.applied = snapshot["commit"]


class EvalLab(E.Lab):
    def __init__(self):
        super().__init__(Opts())
        self.preview_token = secrets.token_hex(24)
        self.previews, self.releases = {}, {}
        self.stop = threading.Event()
        self.lock = threading.RLock()
        self.problems = []

    # -- setup -----------------------------------------------------------------------------

    def setup(self):
        clear()
        if SCRATCH.exists():
            E.shutil.rmtree(SCRATCH)
        super().setup()
        # Its own copy: a build beside a running eval must not change what agents run.
        self.cli_program = SCRATCH / "agent-devbox"
        E.shutil.copy2(self.bin / "agent-devbox", self.cli_program)
        token = self.secrets / "preview.token"
        token.write_text(self.preview_token)
        token.chmod(0o644)  # The container's user is not this one.
        E.run(["docker", "network", "create", "--internal", NETWORK])
        (SCRATCH / "traefik").mkdir()
        (SCRATCH / "shots").mkdir()
        self.route()
        E.run([
            "docker", "run", "-d", "--name", TRAEFIK, "--network", "host", "--memory", "256m",
            "--volume", f"{SCRATCH / 'traefik'}:/dynamic:ro", TRAEFIK_IMAGE,
            f"--entryPoints.websecure.address=127.0.0.1:{PORT}", "--entryPoints.websecure.http.tls=true",
            "--entryPoints.websecure.http.aliasHeadersStrategy=delete",
            "--providers.file.directory=/dynamic", "--providers.file.watch=true", "--log.level=ERROR",
        ])  # fmt: skip
        browser = SCRATCH / "browse.mjs"
        browser.write_text(BROWSE)
        browser.chmod(0o644)
        E.run([
            "docker", "run", "-d", "--name", BROWSER, "--network", "host", "--memory", "1536m", "--cpus", "2",
            "--volume", f"{browser}:/browse.mjs:ro", "--env", f"PORT={PORT}", IMAGE, "sleep", "infinity",
        ])  # fmt: skip
        for loop in (
            self.preview_loop,
            lambda: self.release_loop("dev"),
            lambda: self.release_loop("prod"),
        ):
            threading.Thread(target=loop, daemon=True).start()

    def cleanup(self, keep=False):
        self.stop.set()
        # Not asked politely: that would wait for the loops' long polls.
        if self.server and self.server.poll() is None:
            self.server.kill()
            self.server.wait()
        clear()

    # -- routing ---------------------------------------------------------------------------

    def route(self):
        """Traefik's file: what the deployer's Ingresses and the chart's middlewares say."""
        with self.lock:
            api = f"http://127.0.0.1:{self.port}"
            routers = {
                "portal": {
                    "rule": f"Host(`{E.PORTAL.removeprefix('https://')}`)",
                    "service": "api",
                }
            }
            services = {"api": {"loadBalancer": {"servers": [{"url": api}]}}}
            for r in [*self.previews.values(), *self.releases.values()]:
                if not r.ip:
                    continue
                routers[f"{r.name}-auth"] = {
                    "rule": f"Host(`{r.host}`) && PathPrefix(`/_adb/`)",
                    "service": "api",
                }
                routers[r.name] = {
                    "rule": f"Host(`{r.host}`)",
                    "service": r.name,
                    "middlewares": ["secret", "auth", "clean"],
                }
                services[r.name] = {
                    "loadBalancer": {"servers": [{"url": f"http://{r.ip}:8080"}]}
                }
            for router in routers.values():
                router.update(entryPoints=["websecure"], tls={})
            stripped = [
                "Cookie",
                "X-Adb-Gateway-Secret",
                "X_Adb_Gateway_Secret",
                "X_Adb_User",
                "Upgrade",
            ]
            middlewares = {
                "secret": {"headers": {"customRequestHeaders": {"X-Adb-Gateway-Secret": self.gateway_secret}}},
                "auth": {"forwardAuth": {
                    "address": f"{api}/gateway/v1/authz", "trustForwardHeader": False,
                    "authRequestHeaders": ["Cookie", "Service-Worker", "X-Adb-Gateway-Secret"],
                    "authResponseHeaders": ["X-Adb-User"]}},
                "clean": {"headers": {"customRequestHeaders": dict.fromkeys(stripped, ""),
                                      "customResponseHeaders": {"Set-Cookie": ""}}},
            }  # fmt: skip
            body = {
                "http": {
                    "routers": routers,
                    "services": services,
                    "middlewares": middlewares,
                }
            }
            path = SCRATCH / "traefik/apps.yml"
            path.write_text(json.dumps(body))  # JSON is YAML.

    # -- the dev deployer's previews -------------------------------------------------------

    def deployer_call(self, method, path, body=None, timeout=40):
        token = self.deployers["dev"].token
        status, _, raw = E.http(
            method,
            f"{self.url}/deployer/v1/dev/{path}",
            headers={"Authorization": f"Bearer {token}"},
            body=body,
            timeout=timeout,
        )
        return status, E.unwrap(raw)

    def preview_loop(self):
        cursor = ""
        while not self.stop.is_set():
            try:
                status, desired = self.deployer_call(
                    "GET", f"previews?wait=20&since={cursor}"
                )
                E.expect(status == 200, f"previews answered {status}: {desired}")
                cursor = desired["cursor"]
                wanted = {p["app_id"]: p for p in desired["previews"]}
                for app_id in set(self.previews) - set(wanted):
                    E.remove_container(self.previews.pop(app_id).name)
                    self.route()
                for app_id, p in wanted.items():
                    r = self.previews.get(app_id)
                    if r is None:
                        r = self.previews[app_id] = Running(
                            self, f"preview-{app_id}", p["host"]
                        )
                    if r.applied != p["commit"]:
                        threading.Thread(
                            target=self.show_preview,
                            args=(r, app_id, p["commit"]),
                            daemon=True,
                        ).start()
            except Exception as err:  # noqa: BLE001
                if not self.stop.is_set():
                    self.problems.append(f"preview loop: {err}")
                    time.sleep(0.5)

    def show_preview(self, r, app_id, commit):
        r.applied = commit
        try:
            with self.lock:
                if not r.ip:
                    r.start()
            _, snapshot = self.deployer_call("GET", f"previews/{app_id}/source")
            if snapshot.get("commit") != commit:
                return
            r.apply(snapshot)
            seen, until = 0, time.time() + 180
            while (
                r.applied == commit and time.time() < until and not self.stop.is_set()
            ):
                status, report = r.call(
                    "GET", f"/v1/report?commit={commit}&wait=20&seen={seen}"
                )
                if status != 200:
                    time.sleep(0.3)
                    continue
                if report.get("seq", 0) <= seen:
                    continue
                seen = report.pop("seq")
                self.deployer_call("POST", f"previews/{app_id}", report)
                if report["finished"]:
                    return
        except Exception as err:  # noqa: BLE001
            self.problems.append(f"preview of {app_id}: {err}")

    # -- releases --------------------------------------------------------------------------

    def release_loop(self, target):
        d = self.deployers[target]
        plain = d.observed

        def observed():
            """Serving only once the page answers, as a Deployment's readiness says it."""
            rows = plain()
            for row in rows:
                r = self.releases.get((target, row["app_id"], row["release_number"]))
                if row["state"] == "serving" and not (r and r.ready):
                    row["state"] = "failed" if r and r.error else "progressing"
                    row["message"] = r.error if r else None
            return rows

        d.observed = observed
        while not self.stop.is_set():
            try:
                hosts = {
                    (x["app_id"], x["release_number"]): x["host"]
                    for x in d.run_pass()["desired"]
                }
                want = {
                    (target, app, n)
                    for (app, n), o in d.objects.items()
                    if o["desired"] == "serve"
                }
                for key in [
                    k for k in self.releases if k[0] == target and k not in want
                ]:
                    E.remove_container(self.releases.pop(key).name)
                    self.route()
                for key in want - set(self.releases):
                    _, app, n = key
                    r = self.releases[key] = Running(
                        self, f"{target}-{app}-r{n}", hosts[(app, n)]
                    )
                    commit = d.objects[(app, n)]["source_commit"]
                    threading.Thread(
                        target=self.show_release, args=(r, app, commit), daemon=True
                    ).start()
            except Exception as err:  # noqa: BLE001
                if not self.stop.is_set():
                    self.problems.append(f"{target} releases: {err}")
            self.stop.wait(0.7)

    def show_release(self, r, app_id, commit):
        try:
            with self.lock:
                r.start()
            repo = self.repo_id(app_id)
            names = (
                self.git(repo, "ls-tree", "-r", "-z", commit)
                .stdout.rstrip("\0")
                .split("\0")
            )
            files = []
            for entry in names:
                meta, path = entry.split("\t", 1)
                raw = sp.run(["git", "--git-dir", self.source / "repos" / f"{repo}.git", "cat-file", "blob", meta.split()[2]],
                             capture_output=True, check=True).stdout  # fmt: skip
                files.append(
                    {
                        "path": path,
                        "executable": meta.startswith("100755"),
                        "content_b64": base64.b64encode(raw).decode(),
                    }
                )
            r.apply({"commit": commit, "files": files})
            seen = 0
            while not self.stop.is_set():
                status, report = r.call(
                    "GET", f"/v1/report?commit={commit}&wait=20&seen={seen}"
                )
                if status != 200:
                    time.sleep(0.3)
                    continue
                seen = report.get("seq", seen)
                if report["state"] == "ready":
                    r.ready = True
                    return
                if report["state"] == "failed":
                    r.error = report.get("message") or "the app did not start"
                    return
        except Exception as err:  # noqa: BLE001
            r.error = str(err)
            self.problems.append(f"release {r.name}: {err}")

    def retire(self, app_id):
        """Stops what an app still runs, once its scenario is over."""
        body = {"reason": "The scenario is over."}
        self.api(E.DANA, "POST", f"/api/v1/admin/apps/{app_id}/pause", body)

    # -- a browser as one of the people ----------------------------------------------------

    def browse(self, who, url, steps=(), shot=None, timeout=90):
        """Opens `url` as `who` and does `steps`; what the page then says and shows."""
        ask = {"user": PEOPLE.get(who, who), "url": url, "steps": list(steps)}
        done = sp.run(["docker", "exec", "-i", BROWSER, "node", "/browse.mjs"], input=json.dumps(ask), capture_output=True,
                      text=True, timeout=timeout, check=False)  # fmt: skip
        E.expect(
            done.returncode == 0 and done.stdout,
            f"the browser failed on {url}: {done.stderr[-800:]}",
        )
        page = json.loads(done.stdout)
        png = page.pop("png", None)
        if shot and png:
            Path(shot).write_bytes(base64.b64decode(png))
        return page

    def confirm(self, who, url):
        """A person reads the confirmation page and presses its button."""
        return self.browse(who, url, steps=[{"click": 'button[value="confirm"]'}])


# Everything the browser may reach is the lab. Any other name fails at once, unasked.
BROWSE = r"""
import { chromium } from "/opt/adb/tools/node_modules/playwright-core/index.mjs";
let text = "";
for await (const chunk of process.stdin) text += chunk;
const ask = JSON.parse(text);
const lab = ["*.contoso-apps.test", "*.contoso-review.test", "devbox.contoso.test"].map((n) => `MAP ${n} 127.0.0.1:${process.env.PORT}`);
const browser = await chromium.launch({ args: ["--disable-dev-shm-usage", "--disable-gpu", `--host-resolver-rules=${[...lab, "MAP * ~NOTFOUND"].join(",")}`] });
// Work signs people in with Windows. The lab's server takes a name instead.
const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1366, height: 900 }, extraHTTPHeaders: { "x-dev-user": ask.user } });
const page = await context.newPage();
const errors = [];
let busy = 0, last = Date.now();
page.on("request", () => { busy += 1; last = Date.now(); });
for (const e of ["requestfinished", "requestfailed"]) page.on(e, () => { busy -= 1; last = Date.now(); });
page.on("pageerror", (e) => errors.push(`page error: ${e.message}`));
page.on("console", (m) => { if (m.type() === "error") errors.push(`console: ${m.text()}`); });
page.on("response", (r) => { if (r.status() >= 400) errors.push(`HTTP ${r.status()} ${r.url()}`); });
const settle = async () => { const end = Date.now() + 12000; while (Date.now() < end && (busy > 0 || Date.now() - last < 600)) await page.waitForTimeout(80); };
const out = { status: 0 };
try {
  const answer = await page.goto(ask.url, { waitUntil: "load", timeout: 30000 });
  out.status = answer?.status() ?? 0;
  await settle();
  for (const s of ask.steps) {
    if (s.click) await page.locator(s.click).first().click({ timeout: 6000 });
    if (s.fill) await page.locator(s.fill).first().fill(s.text, { timeout: 6000 });
    if (s.select) await page.locator(s.select).first().selectOption(s.option, { timeout: 6000 });
    if (s.eval) out.eval = await page.evaluate(s.eval);
    await settle();
  }
} catch (e) { errors.push(`browser: ${e.message.split("\n")[0]}`); }
out.url = page.url(); out.title = await page.title().catch(() => "");
out.text = await page.locator("body").innerText().catch(() => "");
out.errors = errors.slice(0, 20);
out.png = (await page.screenshot({ fullPage: false }).catch(() => Buffer.alloc(0))).toString("base64");
await browser.close();
process.stdout.write(JSON.stringify(out));
"""


def clear():
    """Removes what a lab made, by exact name."""
    names = E.run(
        ["docker", "ps", "-a", "--format", "{{.Names}}", "--filter", f"name=^{PREFIX}"]
    ).stdout.split()
    for name in names:
        E.remove_container(name)
    if E.run(["docker", "network", "inspect", NETWORK], check=False).returncode == 0:
        E.run(["docker", "network", "rm", NETWORK])


if __name__ == "__main__":
    lab = EvalLab()
    try:
        lab.setup()
        print(
            f"API {lab.url}; pages on 127.0.0.1:{PORT}. Ctrl+C stops it and removes it."
        )
        while True:
            time.sleep(5)
            while lab.problems:
                print(lab.problems.pop(0), flush=True)
    except KeyboardInterrupt:
        pass
    finally:
        lab.cleanup()
