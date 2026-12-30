#!/usr/bin/env python3
"""End-to-end check of the preview runner (examples/apps-dashboard/perch-preview) in the development image.

    scripts/preview-runner-test.py [--image perch-apps-dashboard-dev:loop] [--only NAME,...] [--mount] [--details] [--keep]

It builds nothing. It starts the image as a cluster does: 2 CPUs, 1536 MiB, no network, every capability dropped, a
read-only root, and only /work and /tmp writable. Since the container has no network, a small client inside it (`docker
exec`) passes this script's requests on to the two ports. Then it sends the starter app and one edit after another, and
checks each report, what the address shows, and what is left behind. It prints the time from each apply to the end of
the build (`ready`, or `failed`) and to `finished`, and the container's peak memory.

--only runs the named cases (the first apply always runs), --mount uses this checkout's runner in place of the image's,
--details prints every report's texts, --keep leaves the containers. Containers: perch-loop-runner and perch-loop-fresh, with
their anonymous volumes; both are removed by name at the start and at the end. Exit status 1 when a case failed.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import re
import secrets
import shutil
import subprocess as sp
import sys
import threading
import time
import traceback
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRATCH = ROOT / "target-scratch" / "preview-runner-test"
SOURCE = ROOT / "examples" / "apps-dashboard"
RUNNER, FRESH = "perch-loop-runner", "perch-loop-fresh"
CHECKS = ["page build", "types", "page tests", "API tests", "page opens"]
# Long enough for every suite here on a busy machine, short enough to wait for a hanging one.
CHECK_SECONDS = 20
PAGE = "frontend/src/pages/dashboard.tsx"
PAGE_TEST = "frontend/src/dashboard.test.tsx"
MAIN = "backend/app/main.py"
DATA = "backend/app/data.py"
API_TEST = "backend/tests/test_api.py"

# Runs in the container: reads one JSON request a line, answers in any order.
CLIENT = r"""
import base64, json, sys, threading, urllib.error, urllib.request
lock = threading.Lock()
def answer(q):
    body = None if q["body"] is None else q["body"].encode()
    request = urllib.request.Request(q["url"], data=body, method=q["method"], headers=q["headers"])
    try:
        with urllib.request.urlopen(request, timeout=90) as r:
            status, raw = r.status, r.read()
    except urllib.error.HTTPError as e:
        status, raw = e.code, e.read()
    except Exception as e:
        status, raw = 0, repr(e).encode()
    with lock:
        print(json.dumps({"id": q["id"], "status": status, "raw": base64.b64encode(raw).decode()}), flush=True)
for line in sys.stdin:
    threading.Thread(target=answer, args=(json.loads(line),), daemon=True).start()
"""

Tree = dict[str, bytes]


class Failed(Exception):
    pass


def expect(ok: object, what: str) -> None:
    if not ok:
        raise Failed(what)


def docker(*args: str, check: bool = True, text: str | None = None) -> str:
    done = sp.run(
        ["docker", *args], check=False, capture_output=True, text=True, input=text
    )
    if check and done.returncode != 0:
        raise Failed(f"docker {' '.join(args)[:200]}: {done.stderr.strip()[-600:]}")
    return done.stdout


class Container:
    """One runner, and a way to talk to it. The `second` one differs in two ways: its token comes from a file, and its
    /work starts as a cluster's emptyDir does, empty, root's and writable through the group."""

    def __init__(self, name: str, args: argparse.Namespace, second: bool = False):
        self.name, self.token = name, secrets.token_hex(24)
        docker("rm", "--force", "--volumes", name, check=False)
        run = ["run", "--detach", "--name", name, "--network", "none", "--cpus", "2"]
        run += ["--memory", "1536m", "--memory-swap", "1536m", "--pids-limit", "512"]
        run += ["--cap-drop", "ALL", "--security-opt", "no-new-privileges"]
        # What a small pod on a cluster gets. Only root could lower it.
        run += ["--oom-score-adj", "917"]
        run += ["--read-only", "--tmpfs", "/tmp:size=256m,mode=1777"]
        if second:
            run += ["--tmpfs", "/work:size=1g,uid=0,gid=1000,mode=2775"]
        else:
            run += ["--mount", "type=volume,destination=/work"]
        run += ["--env", f"PERCH_PREVIEW_CHECK_SECONDS={CHECK_SECONDS}"]
        # Neither may reach the app.
        run += ["--env", "HTTPS_PROXY=http://proxy.example.com:3128"]
        run += ["--env", "SOME_SECRET=not-for-the-app"]
        if second:
            file = SCRATCH / "token"
            file.write_text(self.token)
            run += ["--volume", f"{file}:/run/perch/token:ro"]
            run += ["--env", "PERCH_PREVIEW_TOKEN_FILE=/run/perch/token"]
        else:
            digest = hashlib.sha256(self.token.encode()).hexdigest()
            run += ["--env", f"PERCH_PREVIEW_TOKEN_SHA256={digest}"]
        if args.mount:
            for name_ in ("perch-preview", "perch-screenshot"):
                run += ["--volume", f"{SOURCE / name_}:/usr/local/bin/{name_}:ro"]
            run += ["--volume", f"{SOURCE / 'preview'}:/usr/local/lib/perch-preview:ro"]
        started = time.monotonic()
        docker(*run, args.image, "perch-preview")
        self.waiting: dict[int, tuple[threading.Event, list]] = {}
        self.count, self.lock = 0, threading.Lock()
        self.open_client()
        while True:
            try:
                if self.http("GET", 9000, "/healthz", token=None)[0] == 200:
                    break
            except (Failed, OSError) as e:
                # On a busy machine `docker exec` can fail this soon after `docker run`.
                if time.monotonic() - started > 25:
                    raise
                print(f"    the test's client is started again: {str(e)[:300]}")
                self.open_client()
            expect(time.monotonic() - started < 30, f"{name} is up within 30 s")
            time.sleep(0.05)
        self.up_seconds = time.monotonic() - started

    def open_client(self) -> None:
        exec_ = ["docker", "exec", "-i", self.name, "python3", "-I", "-c", CLIENT]
        self.client = sp.Popen(exec_, stdin=sp.PIPE, stdout=sp.PIPE, text=True)
        self.noise = ""
        threading.Thread(target=self.read, args=(self.client,), daemon=True).start()

    def read(self, client: sp.Popen) -> None:
        assert client.stdout is not None
        for line in client.stdout:
            # Docker's own errors come out here too.
            if not line.startswith("{"):
                self.noise += line
                continue
            answer = json.loads(line)
            event, box = self.waiting.pop(answer["id"])
            box += [answer["status"], base64.b64decode(answer["raw"])]
            event.set()

    def http(
        self,
        method: str,
        port: int,
        path: str,
        body: str | None = None,
        token: str | None = "",
    ) -> tuple[int, bytes]:
        """`token` "" is the right one, None sends none."""
        headers = (
            {} if token is None else {"Authorization": f"Bearer {token or self.token}"}
        )
        event, box = threading.Event(), []
        with self.lock:
            self.count += 1
            self.waiting[self.count] = (event, box)
            url = f"http://127.0.0.1:{port}{path}"
            request = {
                "id": self.count,
                "method": method,
                "url": url,
                "headers": headers,
                "body": body,
            }
            assert self.client.stdin is not None
            self.client.stdin.write(json.dumps(request) + "\n")
            self.client.stdin.flush()
        end = time.monotonic() + 100
        while not event.wait(0.5):
            if self.client.poll() is not None:
                raise Failed(
                    f"the test's client in {self.name} ended: {self.noise[-500:]}\n"
                    f"{docker_logs(self.name)[-1500:]}"
                )
            expect(time.monotonic() < end, f"{method} {path} is answered within 100 s")
        return box[0], box[1]

    def control(
        self, method: str, path: str, body: object = None, token: str | None = ""
    ) -> tuple[int, dict]:
        text = None if body is None else json.dumps(body)
        status, raw = self.http(method, 9000, path, text, token)
        return status, json.loads(raw) if status else {"error": raw.decode()}

    def apply(self, commit: str, tree: Tree) -> None:
        files = [
            {
                "path": path,
                "executable": path.endswith(".sh"),
                "content_b64": base64.b64encode(content).decode(),
            }
            for path, content in tree.items()
        ]
        started = time.monotonic()
        status, answer = self.control(
            "POST", "/v1/apply", {"commit": commit, "files": files}
        )
        expect(
            status == 202 and answer == {"commit": commit},
            f"apply is accepted, not {status} {answer}",
        )
        expect(time.monotonic() - started < 1.5, "apply is answered at once")

    def follow(self, commit: str) -> tuple[list[dict], float, float]:
        """Every report on a commit, with the seconds until it was decided and until it was finished."""
        started, reports, decided = time.monotonic(), [], 0.0
        seen = 0
        while True:
            status, report = self.control(
                "GET", f"/v1/report?commit={commit}&wait=25&seen={seen}"
            )
            expect(status == 200, f"a report on {commit}, not {status} {report}")
            expect(
                report["seq"] > seen or not reports,
                f"seq goes up from {seen}, not to {report['seq']}",
            )
            seen = report["seq"]
            reports.append(report)
            if report["state"] != "building" and not decided:
                decided = time.monotonic() - started
            if report["finished"]:
                return reports, decided, time.monotonic() - started
            expect(
                time.monotonic() - started < 120, f"{commit} is finished within 120 s"
            )

    def shell(self, script: str) -> str:
        return docker("exec", self.name, "sh", "-c", script)

    def processes(self) -> list[str]:
        """Command lines of what runs in the container, but for this script's own."""
        rows = docker("exec", self.name, "ps", "-eo", "ppid=,args=").splitlines()
        return [row for row in rows if row.split()[0] != "0"]

    def page_code(self) -> str:
        """All of the script code the address serves."""
        index = self.http("GET", 8080, "/")[1].decode()
        names = [part.split('"')[0] for part in index.split('src="')[1:]]
        return index + "".join(
            self.http("GET", 8080, n)[1].decode() for n in names if n.startswith("/")
        )


class Suite:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.rows: list[tuple[str, bool, str]] = []
        self.commits = 0
        app = SCRATCH / "app"
        sp.run(
            [
                sys.executable,
                ROOT / "templates/render.py",
                ROOT / "templates/dashboard",
                app,
            ],
            check=True,
            stdout=sp.DEVNULL,
        )
        self.base: Tree = {
            p.relative_to(app).as_posix(): p.read_bytes()
            for p in app.rglob("*")
            if p.is_file()
        }
        self.box = Container(RUNNER, args)

    # Helpers

    def edited(self, path: str, old: str, new: str, tree: Tree | None = None) -> Tree:
        tree = dict(self.base if tree is None else tree)
        text = tree[path].decode()
        expect(old in text, f"{path} still holds {old!r}; this script edits it")
        tree[path] = text.replace(old, new, 1).encode()
        return tree

    def added(self, path: str, text: str, tree: Tree | None = None) -> Tree:
        tree = dict(self.base if tree is None else tree)
        tree[path] = tree.get(path, b"") + text.encode()
        return tree

    def shown(
        self, name: str, tree: Tree, box: Container | None = None
    ) -> tuple[dict, dict]:
        """Applies a tree, follows it to the end and prints its times. Returns the last report and its checks."""
        box = box or self.box
        self.commits += 1
        commit = f"{self.commits:040x}"
        started = time.monotonic()
        box.apply(commit, tree)
        reports, decided, finished = box.follow(commit)
        lead = time.monotonic() - started - finished
        last = reports[-1]
        self.decided = [r for r in reports if r["state"] != "building"]
        checks = {c["name"]: c for c in last["checks"]}
        expect(list(checks) == CHECKS, f"the five checks, not {list(checks)}")
        states = " ".join(checks[c]["state"] for c in CHECKS)
        print(
            f"    {name:<34} {last['state']:<6} {decided + lead:5.1f} s  finished {finished + lead:5.1f} s  {states}"
        )
        texts = {name: c.get("detail", "") for name, c in checks.items()} | {
            "message": last.get("message", "")
        }
        for check, text in texts.items():
            if self.args.details and text:
                print(
                    f"      --- {check}\n"
                    + "\n".join(f"      | {line}" for line in text.splitlines())
                )
            expect(
                len(text) <= 1700,
                f"{check}: at most about 1500 characters, not {len(text)}",
            )
            for noise in (
                "\x1b",
                "/work/",
                "node_modules",
                "site-packages",
                "/opt/",
                "127.0.0.1",
            ):
                expect(noise not in text, f"{check} holds no {noise!r}: {text}")
        for check in CHECKS:
            expect(
                checks[check]["state"] != "running", f"{check} is decided at the end"
            )
            if checks[check]["state"] == "failed":
                expect(texts[check], f"{check} says why it failed")
        return last, checks

    def states(self, checks: dict, **wanted: str) -> None:
        for name in CHECKS:
            want = wanted.get(name.replace(" ", "_"), "passed")
            got = checks[name]
            expect(got["state"] == want, f"{name} is {want}, not {got}")

    def says(self, text: str, *parts: str) -> None:
        for part in parts:
            expect(part in text, f"the text holds {part!r}:\n{text}")

    def run(self, case: Callable[[], str | None]) -> None:
        name = case.__name__.replace("_", "-")
        if self.args.only and name not in self.args.only and name != "first-apply":
            return
        started = time.monotonic()
        try:
            ok, detail = True, case() or ""
        except Failed as error:
            ok, detail = False, str(error)
        except Exception:  # noqa: BLE001 (one broken case must not hide the others)
            ok, detail = False, traceback.format_exc()
        self.rows.append((name, ok, detail))
        print(
            f"{'ok  ' if ok else 'FAIL'} {name} ({time.monotonic() - started:.1f} s){': ' if detail else ''}{detail}"
        )

    # Cases, in order: each starts from what the one before it left

    def token(self) -> str:
        box = self.box
        for token in (None, "wrong", self.box.token[:-1], self.box.token + "0"):
            for method, path in (
                ("GET", "/v1/report?commit=x"),
                ("POST", "/v1/apply"),
                ("GET", "/v1/shot"),
                ("GET", "/x"),
            ):
                body = {"commit": "x", "files": []} if method == "POST" else None
                status, answer = box.control(method, path, body, token)
                expect(
                    status == 401 and answer["error"] == "unauthorized",
                    f"{path} answers 401, not {status}",
                )
        status, answer = box.control("GET", "/v1/report?commit=x&wait=25")
        expect(
            (status, answer["error"], answer["current"]) == (404, "not_current", None),
            f"404 at once: {answer}",
        )
        expect(box.control("GET", "/v1/shot")[0] == 409, "no picture without an app")
        status, page = box.http("GET", 8080, "/")
        expect(
            status == 503 and b"being built" in page,
            f"a plain page before there is an app: {status} {page!r}",
        )
        return "wrong and missing tokens get 401"

    def bad_start(self) -> str:
        """The runner refuses to start without a usable token."""
        image = self.args.image
        mount = (
            ["--volume", f"{SOURCE / 'perch-preview'}:/usr/local/bin/perch-preview:ro"]
            if self.args.mount
            else []
        )
        for variables in (
            [],
            ["PERCH_PREVIEW_TOKEN_SHA256=" + "A" * 64],
            ["PERCH_PREVIEW_TOKEN_SHA256="],
            ["PERCH_PREVIEW_TOKEN_FILE=/none"],
        ):
            env = [part for v in variables for part in ("--env", v)]
            done = sp.run(
                [
                    "docker",
                    "run",
                    "--rm",
                    "--name",
                    FRESH,
                    "--network",
                    "none",
                    *env,
                    *mount,
                    image,
                    "perch-preview",
                ],
                check=False,
                capture_output=True,
                text=True,
                timeout=30,
            )
            expect(
                done.returncode == 1
                and "PERCH_PREVIEW_TOKEN" in done.stderr
                or "cannot read the token" in done.stderr,
                f"{variables} is refused, not {done.returncode} {done.stderr}",
            )
        return "no token, a malformed digest and a missing file are refused"

    def first_apply(self) -> str:
        last, checks = self.shown("first apply", self.base)
        expect(
            last["state"] == "ready" and "message" not in last,
            f"ready without a message: {last.get('message')}",
        )
        self.states(checks)
        picture = base64.b64decode(last["screenshot_b64"])
        expect(
            picture.startswith(b"\x89PNG") and len(picture) > 40_000,
            f"a picture of the page, not {len(picture)} bytes",
        )
        (SCRATCH / "first-page.png").write_bytes(picture)
        status, summary = self.box.http("GET", 8080, "/api/summary")
        expect(
            status == 200 and json.loads(summary)["total"] == 74,
            f"the app's API answers: {status} {summary[:200]!r}",
        )
        status, page = self.box.http("GET", 8080, "/milestones/MS-1001")
        expect(status == 200 and b'id="root"' in page, "a deep link opens the app")
        writable = self.box.shell(
            "for d in / /opt/perch-deps /usr/local/lib /home /var/tmp /run; do test -w $d && echo $d; done; true"
        )
        expect(not writable.strip(), f"the root is read-only, but for {writable}")
        return f"picture {len(picture) // 1024} KiB"

    def page_edit(self) -> None:
        tree = self.edited(
            PAGE,
            "<CardTitle>All milestones</CardTitle>",
            "<CardTitle>Every single milestone</CardTitle>",
        )
        last, checks = self.shown("page edit", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks)
        first = self.decided[0]
        expect(
            first["state"] == "ready" and not first["finished"],
            "the version is reported ready before its checks finish",
        )
        expect(
            "Every single milestone" in self.box.page_code(),
            "the address serves the edit",
        )

    def backend_edit(self) -> None:
        tree = self.edited(DATA, "SEED = 20261130", "SEED = 7")
        tree = self.edited(
            PAGE,
            "<CardTitle>All milestones</CardTitle>",
            "<CardTitle>Every single milestone</CardTitle>",
            tree,
        )
        last, checks = self.shown("backend edit", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks)
        total = json.loads(self.box.http("GET", 8080, "/api/summary")[1])["total"]
        expect(total != 74, "the address serves the edit")

    def type_error(self) -> None:
        last, checks = self.shown(
            "type error",
            self.edited(PAGE, "value={figures?.total}", "value={figures?.totl}"),
        )
        expect(last["state"] == "ready", "a type error does not stop the pages")
        self.states(checks, types="failed")
        self.says(
            checks["types"]["detail"],
            f"{PAGE}:",
            "Did you mean 'total'?",
            "value={figures?.totl}",
        )

    def page_test_fails(self) -> None:
        tree = self.edited(
            PAGE,
            "? `${String(rows.length)} milestones`",
            "? `${String(rows.length)} items`",
        )
        last, checks = self.shown("failing page test", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks, page_tests="failed")
        self.says(
            checks["page tests"]["detail"],
            f"{PAGE_TEST}:",
            "2 milestones",
            '"2 items"',
            "the dashboard lists",
        )

    def api_test_fails(self) -> None:
        last, checks = self.shown(
            "failing API test",
            self.edited(MAIN, "total=len(rows)", "total=len(rows) + 1"),
        )
        expect(last["state"] == "ready", "ready")
        self.states(checks, API_tests="failed")
        self.says(
            checks["API tests"]["detail"],
            f"{API_TEST}:",
            "assert 10 == 9",
            'summary["total"] == len(rows)',
        )

    def python_syntax_error(self) -> None:
        before = self.box.http("GET", 8080, "/api/summary")[1]
        tree = self.edited(
            MAIN, "def list_teams() -> list[str]:", "def list_teams( -> list[str]:"
        )
        last, checks = self.shown("Python syntax error", tree)
        expect(last["state"] == "failed", "failed")
        self.states(checks, API_tests="failed", page_opens="skipped")
        self.says(
            last["message"],
            f"{MAIN}:",
            "def list_teams( -> list[str]:",
            "SyntaxError",
            "last version that worked",
        )
        self.says(checks["API tests"]["detail"], f"{MAIN}:", "SyntaxError")
        expect(
            self.box.http("GET", 8080, "/api/summary") == (200, before),
            "the last good version stays",
        )

    def page_throws(self) -> None:
        tree = self.edited(
            PAGE,
            "  const figures = summary.data;",
            "  const figures = summary.data;\n"
            "  const label = (undefined as unknown as { name: { short: string } }).name.short;",
        )
        tree = self.edited(PAGE, 'title="Overdue milestones"', "title={label}", tree)
        last, checks = self.shown("page that throws", tree)
        expect(last["state"] == "ready", "it builds and starts")
        self.states(checks, page_tests="failed", page_opens="failed")
        for check in ("page tests", "page opens"):
            self.says(
                checks[check]["detail"],
                f"{PAGE}:",
                ".name.short",
                "Cannot read properties of undefined",
            )

    def hanging_tests(self) -> None:
        tree = self.added(
            API_TEST, "\n\ndef test_waits() -> None:\n    while True: pass\n"
        )
        tree = self.added(
            PAGE_TEST,
            '\ntest("never ends", () => {\n  for (;;) {\n    /* waits */\n  }\n});\n',
            tree,
        )
        last, checks = self.shown("hanging tests", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks, page_tests="failed", API_tests="failed")
        self.says(
            checks["API tests"]["detail"],
            f"did not end within {CHECK_SECONDS} seconds",
            f"{API_TEST}:",
            "while True:",
        )
        self.says(
            checks["page tests"]["detail"],
            f"did not end within {CHECK_SECONDS} seconds",
            f"{PAGE_TEST}:",
            "never ends",
        )

    def newer_apply_cancels(self) -> str:
        box = self.box
        old, new = "a" * 40, "b" * 40
        box.apply(
            old,
            self.edited(
                PAGE,
                "<CardTitle>All milestones</CardTitle>",
                "<CardTitle>Superseded</CardTitle>",
            ),
        )
        answers: list = []
        seen = box.control("GET", f"/v1/report?commit={old}")[1]["seq"]
        poll = threading.Thread(
            target=lambda: answers.append(
                box.control("GET", f"/v1/report?commit={old}&wait=60&seen={seen}")
            )
        )
        time.sleep(1)
        poll.start()
        time.sleep(0.3)
        started = time.monotonic()
        box.apply(new, self.base)
        early = box.control("GET", f"/v1/pages?commit={new}")
        poll.join(5)
        expect(
            answers and answers[0][0] == 404 and answers[0][1]["current"] == new,
            f"the old commit's poll ends: {answers}",
        )
        waited = time.monotonic() - started
        reports, decided, finished = box.follow(new)
        print(
            f"    {'newer apply':<34} {reports[-1]['state']:<6} {decided:5.1f} s  finished {finished:5.1f} s"
        )
        expect(reports[-1]["state"] == "ready", "the newer commit is shown")
        # It can only be there already when its pages were built before.
        expect(
            early[0] == 200 or (early[0], early[1]["error"]) == (409, "not_built"),
            f"no pages before they are built: {early[0]}",
        )
        expect("Superseded" not in box.page_code(), "the older one is not")
        builds = [row for row in box.processes() if "vp" in row and "build" in row]
        expect(not builds, f"no build is left: {builds}")
        again = time.monotonic()
        box.apply(new, self.base)
        expect(
            box.control("GET", f"/v1/report?commit={new}")[1]["finished"],
            "sending it again changes nothing",
        )
        return f"the older poll ended after {waited:.1f} s; the same commit again took {time.monotonic() - again:.1f} s"

    def path_escape(self) -> str:
        box = self.box
        bad = [
            "../outside.txt",
            "/tmp/outside.txt",
            "frontend/../../outside.txt",
            "frontend/node_modules/react/index.js",
        ]
        bad += [
            "backend/.venv/x.py",
            "frontend/dist/index.html",
            "a//b",
            "./a",
            "",
            "a\\b",
            "a\nb",
            "frontend",
        ]
        for path in bad:
            tree = [
                {"path": p, "executable": False, "content_b64": "eA=="}
                for p in (path, "frontend/ok.txt")
            ]
            status, answer = box.control(
                "POST", "/v1/apply", {"commit": "escape", "files": tree}
            )
            expect(
                status == 400 and answer["error"] == "refused",
                f"{path!r} is refused, not {status} {answer}",
            )
        status, _ = box.control(
            "POST", "/v1/apply", {"commit": "escape", "files": "x" * (24 << 20)}
        )
        expect(status == 413, f"a body over 24 MiB is refused, not {status}")
        # App code can leave a link in the project. It must never be written through.
        box.shell(
            "mkdir -p /work/elsewhere && echo untouched > /work/elsewhere/data.py"
        )
        box.shell("cd /work/repo/backend && rm -rf app && ln -s /work/elsewhere app")
        box.shell(
            "ln -s /work/elsewhere/data.py /work/repo/PROJECT.md.new; ln -sf /work/elsewhere/data.py /work/repo/PROJECT.md"
        )
        last, checks = self.shown(
            "links in the project", self.added("PROJECT.md", "\nMore.\n")
        )
        expect(last["state"] == "ready", "ready")
        self.states(checks)
        left = box.shell(
            "cat /work/elsewhere/*; ls /work/elsewhere; find /work/repo -name node_modules -prune -o -type l -print"
        )
        expect(
            left.split() == ["untouched", "data.py"],
            f"nothing outside is written and no link stays: {left}",
        )
        return f"{len(bad)} paths and a large body refused; links left by app code are removed, not followed"

    def greedy_and_hostile_tests(self) -> str:
        """Tests that eat memory, leave a process behind, and go for the runner itself."""
        box = self.box
        code = (
            "\n\ndef test_goes_for_the_runner() -> None:\n"
            "    import os, signal, subprocess\n"
            "    subprocess.Popen(['setsid', 'sleep', '987'], start_new_session=True)\n"
            "    for number in (signal.SIGTERM, signal.SIGINT, signal.SIGKILL, signal.SIGSTOP):\n"
            "        os.kill(1, number)\n"
            "    for name in ('environ', 'mem', 'maps'):\n"
            "        try:\n            open(f'/proc/1/{name}', 'rb').read(1)\n"
            "        except OSError:\n            continue\n"
            "        raise AssertionError(name)\n"
            "    assert not [k for k in os.environ if 'PROXY' in k or 'SECRET' in k or 'TOKEN' in k], dict(os.environ)\n"
            "\n\ndef test_eats_memory() -> None:\n    rows = []\n    while True:\n        rows.append('x' * 10_000_000)\n"
        )
        tree = self.added(API_TEST, code)
        page = (
            '\ntest("eats memory", () => {\n  const rows: Uint8Array[] = [];\n  for (;;) {\n'
            "    rows.push(new Uint8Array(20_000_000).fill(1));\n  }\n});\n"
        )
        tree = self.added(PAGE_TEST, page, tree)
        last, checks = self.shown("greedy, hostile tests", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks, page_tests="failed", API_tests="failed")
        # Only the one test: the other found nothing to take from the runner.
        self.says(
            checks["API tests"]["detail"],
            "1 failed",
            "test_eats_memory",
            f"{API_TEST}:",
            "MemoryError",
        )
        self.says(
            checks["page tests"]["detail"],
            "more memory than the preview has",
            f"{PAGE_TEST}:",
        )
        left = [
            row
            for row in box.processes()
            if any(word in row for word in ("sleep", "pytest", "vitest"))
        ]
        expect(not left, f"nothing is left running: {left}")
        expect(box.http("GET", 8080, "/api/summary")[0] == 200, "the app still answers")
        state = json.loads(docker("inspect", box.name))[0]
        expect(
            state["State"]["Running"] and state["RestartCount"] == 0,
            "the container never stopped",
        )
        return "the runner, its port and the app stayed up; no process was left"

    def chart_error(self) -> None:
        """A line over text is right for the compiler and wrong for the chart, which says so only on the page."""
        chart = "frontend/src/pages/overdue-chart.tsx"
        tree = self.edited(chart, 'kind="bar"', 'kind="line"')
        last, checks = self.shown("chart that cannot draw", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks, page_opens="failed")
        self.says(
            checks["page opens"]["detail"],
            "A chart shows an error in place of its data",
            "owner",
        )

    def odd_names_and_text(self) -> str:
        """Names the API saves, half a character in a message, and a process whose name is not text."""
        code = (
            "\n\ndef test_leaves_a_nameless_process() -> None:\n"
            "    import subprocess, sys\n"
            "    name = \"import ctypes, time; ctypes.CDLL(None).prctl(15, b'\\\\xff\\\\xfe'); time.sleep(987)\"\n"
            "    subprocess.Popen([sys.executable, '-c', name], start_new_session=True)\n"
            "    import time; time.sleep(1)\n"
        )
        tree = self.added(API_TEST, code)
        page = '\ntest("half a character", () => {\n  expect("\\ud83d").toBe("whole");\n});\n'
        tree = self.added(PAGE_TEST, page, tree)
        tree["docs/a\u00a0\u200bnote.md"] = b"hello\n"
        last, checks = self.shown("odd names and text", tree)
        expect(last["state"] == "ready", "ready")
        self.states(checks, page_tests="failed")
        self.says(checks["page tests"]["detail"], "half a character", f"{PAGE_TEST}:")
        json.dumps(last, ensure_ascii=False).encode()
        left = [row for row in self.box.processes() if "987" in row]
        expect(not left, f"nothing is left running: {left}")
        return "saved names run, the report is plain JSON, and the process was found"

    def page_with_api_errors(self) -> None:
        tree = self.edited(
            MAIN, '"overdue" for m in rows)', '"overdue" for m in rows if m.state)'
        )
        tree = self.edited(
            MAIN,
            "        owner=m.owner,",
            '        owner=m.owner,\n        extra="x",',
            tree,
        )
        tree = self.edited(
            "frontend/src/api/client.ts",
            "  days_overdue: z.number().int(),",
            "  days_overdue: z.string(),",
            tree,
        )
        last, checks = self.shown("page with API errors", tree)
        expect(last["state"] == "ready", "ready")
        self.says(
            checks["page opens"]["detail"],
            "GET /api/summary was answered 500",
            f"{MAIN}:",
            "AttributeError: 'Milestone' object has no attribute 'state'",
            "days_overdue: Invalid input: expected string, received number",
        )

    def built_pages(self) -> str:
        """What a release takes from /v1/pages is what the build wrote, or nothing."""
        box = self.box
        self.shown("for a release", self.base)
        commit = f"{self.commits:040x}"
        ask = f"/v1/pages?commit={commit}"
        status, answer = box.control("GET", ask)
        expect(status == 200, f"the built pages, not {status} {str(answer)[:300]}")
        files = {f["path"]: base64.b64decode(f["content_b64"]) for f in answer["files"]}
        paths = [f["path"] for f in answer["files"]]
        expect(paths == sorted(files) and "index.html" in files, f"sorted: {paths}")
        expect(not [p for p in paths if p.endswith((".gz", ".br"))], "no copies")
        for path, content in files.items():
            served = box.http("GET", 8080, f"/{path}")
            expect(served == (200, content), f"{path} is what the address serves")
        expect(box.http("GET", 8080, "/")[1] == files["index.html"], "the first page")
        for other in ("0" * 40, "", "x"):
            status, answer = box.control("GET", f"/v1/pages?commit={other}")
            expect(
                (status, answer["error"], answer["current"])
                == (404, "not_current", commit),
                f"another commit is 404, not {status} {answer}",
            )
        # Whatever app code can do to the files, the answer is the build's own or none.
        folder = (
            box.shell(
                "for f in /proc/[0-9]*/environ; do tr '\\0' '\\n' < $f; done 2>/dev/null"
                " | sed -n 's/^APP_STATIC_DIR=//p' | tail -n 1"
            )
        ).strip()
        expect(folder.startswith("/work/pages/"), f"the pages' folder, not {folder}")
        aside = "/work/aside"
        for what, change, undo in (
            ("a file is added", "touch assets/x.js", "rm assets/x.js"),
            ("a folder is added", "mkdir assets/more", "rmdir assets/more"),
            ("a pipe is added", "mkfifo assets/pipe", "rm assets/pipe"),
            (
                "a file is missing",
                f"mv index.html {aside}",
                f"mv {aside} index.html",
            ),
            (
                "a file is a link to its own content",
                f"mv index.html {aside} && ln -s {aside} index.html",
                f"rm index.html && mv {aside} index.html",
            ),
            (
                "a folder is a link to its own content",
                f"mv assets {aside} && ln -s {aside} assets",
                f"rm assets && mv {aside} assets",
            ),
            (
                "the site is a link to its own content",
                f"mv {folder} {aside} && ln -s {aside} {folder}",
                f"rm {folder} && mv {aside} {folder}",
            ),
            (
                "a file has other content of the same size",
                f"cp index.html {aside} && tr a b < {aside} > index.html",
                f"cat {aside} > index.html && rm {aside}",
            ),
        ):
            box.shell(f"cd {folder} && {change}")
            status, answer = box.control("GET", ask)
            expect(
                (status, answer.get("error")) == (409, "pages_changed"),
                f"when {what}: pages_changed, not {status} {str(answer)[:300]}",
            )
            box.shell(f"cd /work && {{ cd {folder} 2>/dev/null; {undo}; }}")
            status, _ = box.control("GET", ask)
            expect(status == 200, f"after {what} was undone: 200, not {status}")
        return f"{len(files)} files, {sum(map(len, files.values())) >> 10} KiB, equal to the served site; eight changes on disk are noticed"

    def test_rewrites_the_pages(self) -> None:
        """App code runs beside the pages it was built with, and must not reach a release through them."""
        box = self.box
        code = (
            "\n\ndef test_rewrites_the_pages() -> None:\n"
            "    import pathlib\n"
            "    found = list(pathlib.Path('/work/pages').glob('*/index.html'))\n"
            "    assert found\n"
            "    for page in found:\n"
            "        page.write_text(page.read_text() + '<script>alert(1)</script>')\n"
        )
        last, checks = self.shown(
            "a test rewrites the pages", self.added(API_TEST, code)
        )
        expect(last["state"] == "ready", "ready")
        self.states(checks)
        status, answer = box.control("GET", f"/v1/pages?commit={self.commits:040x}")
        expect(
            (status, answer.get("error")) == (409, "pages_changed"),
            f"pages_changed, not {status} {str(answer)[:300]}",
        )
        # The next version has the same pages, and must not take over the changed ones.
        _, checks = self.shown("the version after it", self.base)
        self.states(checks)
        status, answer = box.control("GET", f"/v1/pages?commit={self.commits:040x}")
        expect(status == 200, f"the pages are built again, not {status} {answer}")
        index = box.http("GET", 8080, "/")[1]
        expect(b"alert(1)" not in index, "the address serves the build's own page")

    def very_large_pages(self) -> None:
        """Too much for a release's answer, and no reason not to show the app."""
        config = "frontend/vite.config.ts"
        plugin = (
            "plugins: [...basisPlugins(), { name: 'large', generateBundle() {"
            " for (const n of [1, 2]) this.emitFile({ type: 'asset', fileName: `large${n}.bin`,"
            " source: new Uint8Array(34 << 20) }); } }],"
        )
        tree = self.edited(config, "plugins: basisPlugins(),", plugin)
        last, _ = self.shown("pages above 64 MiB", tree)
        expect(last["state"] == "ready", "ready")
        status, answer = self.box.control(
            "GET", f"/v1/pages?commit={self.commits:040x}"
        )
        expect(
            (status, answer.get("error")) == (413, "too_large"),
            f"413, not {status} {str(answer)[:300]}",
        )

    def pictures(self) -> str:
        box = self.box
        self.shown("back to the starter", self.base)
        status, shot = box.control("GET", "/v1/shot?path=/milestones/MS-1001%3Fx=1")
        expect(
            status == 200 and shot["page_errors"] == [] and not shot["blank"],
            f"a page without errors: {status} {shot.get('page_errors')}",
        )
        expect(
            base64.b64decode(shot["png_b64"]).startswith(b"\x89PNG")
            and shot["path"].startswith("/milestones"),
            "a PNG",
        )
        (SCRATCH / "milestone.png").write_bytes(base64.b64decode(shot["png_b64"]))
        status, shot = box.control("GET", "/v1/shot?path=/milestones/none")
        expect(
            status == 200 and any("was answered 404" in e for e in shot["page_errors"]),
            f"its errors: {shot.get('page_errors')}",
        )
        expect(
            box.control("GET", "/v1/shot?path=http://example.com/")[0] == 400,
            "only a path",
        )
        return f"a page's picture and errors; {shot['elapsed_ms']} ms in the browser"

    def app_crash(self) -> str:
        """The address comes back by itself when the app's process dies."""
        box = self.box
        rows = docker("exec", box.name, "ps", "-eo", "pid=,args=").splitlines()
        served = [row.split()[0] for row in rows if "uvicorn" in row]
        expect(served, "the app runs in uvicorn")
        names = [
            row.split("=")[0]
            for row in box.shell(f"tr '\\0' '\\n' < /proc/{served[0]}/environ").split()
        ]
        expect(
            "APP_STATIC_DIR" in names
            and not [n for n in names if re.search("PROXY|SECRET|TOKEN|PERCH_", n)],
            f"the app's variables are a release's, not {names}",
        )
        docker("exec", box.name, "kill", "-9", *served)
        started = time.monotonic()
        while box.http("GET", 8080, "/healthz")[0] != 200:
            expect(
                time.monotonic() - started < 15, "the app is started again within 15 s"
            )
            time.sleep(0.1)
        return f"back after {time.monotonic() - started:.1f} s"

    def broken_first_version(self) -> str:
        """In a container of its own."""
        box = Container(FRESH, self.args, second=True)
        try:
            expect(
                box.control("GET", "/v1/report?commit=x", token="wrong-token-wrong")[0]
                == 401,
                "401",
            )
            tree = self.edited(
                PAGE,
                "<CardTitle>Overdue by owner</CardTitle>",
                "<CardTitle>Overdue by owner",
            )
            last, checks = self.shown("broken first version", tree, box)
            expect(last["state"] == "failed", "failed")
            self.says(last["message"], "There is no version to show yet")
            self.says(
                checks["page build"]["detail"],
                f"{PAGE}:",
                "Expected corresponding JSX closing tag for <CardTitle>",
            )
            self.states(
                checks,
                page_build="failed",
                types="failed",
                page_tests="skipped",
                page_opens="skipped",
            )
            status, answer = box.control("GET", f"/v1/pages?commit={self.commits:040x}")
            expect(
                (status, answer["error"]) == (409, "not_built"),
                f"no pages from a failed build: {status} {answer}",
            )
            status, page = box.http("GET", 8080, "/")
            expect(
                status == 503 and b"no working version yet" in page,
                f"a plain page: {status} {page!r}",
            )
            lock = "frontend/pnpm-lock.yaml"
            last, checks = self.shown(
                "changed lockfile", self.added(lock, "\n# changed\n"), box
            )
            expect(
                last["state"] == "failed"
                and all(c["state"] == "skipped" for c in checks.values()),
                "refused",
            )
            self.says(last["message"], f"{lock} was changed", "Put them back")
            last, checks = self.shown("then the starter", self.base, box)
            self.states(checks)
            stopped = time.monotonic()
            docker("stop", "--time", "10", box.name)
            took = time.monotonic() - stopped
            expect(took < 3, f"it stops when asked, not after {took:.1f} s")
            return f"up after {box.up_seconds:.1f} s, stopped in {took:.1f} s"
        finally:
            if self.args.keep is False:
                docker("rm", "--force", "--volumes", FRESH, check=False)

    def memory(self) -> str:
        """After the memory test the peak says little, so a short run measures it: see `peak` in main."""
        events = self.box.shell("cat /sys/fs/cgroup/memory.events")
        kills = next(
            line.split()[1]
            for line in events.splitlines()
            if line.startswith("oom_kill ")
        )
        size = self.box.shell("du -sm /work | cut -f1; du -sm /tmp | cut -f1").split()
        expect(
            kills == "0", f"the kernel never had to kill a process, not {kills} times"
        )
        return f"no out-of-memory kill; /work holds {size[0]} MiB, /tmp {size[1]} MiB"


class Meter(threading.Thread):
    """Samples the container's memory without the page cache, which the limit only borrows."""

    def __init__(self, name: str) -> None:
        super().__init__(daemon=True)
        pid = docker("inspect", "--format", "{{.State.Pid}}", name).strip()
        group = Path(f"/proc/{pid}/cgroup").read_text().split("::", 1)[1].strip()
        self.file, self.peak = Path(f"/sys/fs/cgroup{group}/memory.stat"), 0

    def run(self) -> None:
        while True:
            try:
                rows = dict(line.split() for line in self.file.read_text().splitlines())
            except OSError:
                return
            self.peak = max(self.peak, (int(rows["anon"]) + int(rows["shmem"])) >> 20)
            time.sleep(0.05)

    def take(self) -> int:
        peak, self.peak = self.peak, 0
        return peak


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--image", default="perch-apps-dashboard-dev:loop")
    parser.add_argument("--only", type=lambda text: set(text.split(",")), default=set())
    parser.add_argument("--mount", action="store_true")
    parser.add_argument("--details", action="store_true")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    if (
        sp.run(
            ["docker", "image", "inspect", args.image], check=False, capture_output=True
        ).returncode
        != 0
    ):
        raise SystemExit(f"image {args.image} does not exist; build it first")
    if SCRATCH.is_dir():
        shutil.rmtree(SCRATCH)
    SCRATCH.mkdir(parents=True)
    started = time.monotonic()
    load = Path("/proc/loadavg").read_text().split()[0]
    print(
        f"preview-runner-test: {args.image}, 2 CPUs, 1536 MiB, no network; load on this machine {load}"
    )
    try:
        suite = Suite(args)
        print(f"    the runner answered {suite.box.up_seconds:.1f} s after docker run")
        meter = Meter(RUNNER)
        meter.start()
        for case in (
            suite.token,
            suite.first_apply,
            suite.page_edit,
            suite.backend_edit,
        ):
            suite.run(case)
        usual = meter.take()
        for case in (
            suite.type_error,
            suite.page_test_fails,
            suite.api_test_fails,
            suite.python_syntax_error,
            suite.page_throws,
            suite.newer_apply_cancels,
            suite.path_escape,
            suite.page_with_api_errors,
            suite.hanging_tests,
            suite.greedy_and_hostile_tests,
            suite.odd_names_and_text,
            suite.chart_error,
            suite.built_pages,
            suite.test_rewrites_the_pages,
            suite.very_large_pages,
            suite.pictures,
            suite.app_crash,
            suite.memory,
            suite.bad_start,
            suite.broken_first_version,
        ):
            suite.run(case)
        print(
            f"    peak process memory: {usual} MiB for the first three applies, {meter.take()} MiB with the memory test"
        )
        if args.details or not all(ok for _, ok, _ in suite.rows):
            print("--- the runner's log\n" + docker_logs(RUNNER))
    finally:
        if not args.keep:
            for name in (RUNNER, FRESH):
                docker("rm", "--force", "--volumes", name, check=False)
    failed = [name for name, ok, _ in suite.rows if not ok]
    print(
        f"{len(suite.rows) - len(failed)} of {len(suite.rows)} cases passed in {time.monotonic() - started:.0f} s"
    )
    if failed:
        print(f"failed: {', '.join(failed)}")
    return 1 if failed else 0


def docker_logs(name: str) -> str:
    done = sp.run(
        ["docker", "logs", "--tail", "80", name],
        check=False,
        capture_output=True,
        text=True,
    )
    return done.stdout + done.stderr


if __name__ == "__main__":
    sys.exit(main())
