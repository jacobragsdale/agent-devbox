#!/usr/bin/env python3
"""Can a small model run the whole service for someone who does not program?

    evals/run.py --list
    evals/run.py [--only name,...] [--runs 1] [--jobs 2] [--model claude-haiku-5-5] [--label round-1]

Each scenario is a conversation: what a person says, turn by turn, and what must be true after
each turn. The agent has the CLI, the skill and one empty work folder on a computer with no
Git, Python or Node. Scores come from the server and from the running app in a real browser,
never from what the agent says, except where the answer is the point.

Several labs play side by side (--jobs), each scenario against a service of its own.

Transcripts, pictures and results go to ~/.cache/agent-devbox-evals/<label>/.
"""

import argparse
import json
import os
import re
import shutil
import subprocess as sp
import sys
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from lab import ROOT, SLOT, E, EvalLab

OUT = Path.home() / ".cache/agent-devbox-evals"
TOOLS = [
    "awk",
    "basename",
    "bash",
    "cat",
    "chmod",
    "cp",
    "curl",
    "cut",
    "date",
    "diff",
    "dirname",
    "env",
    "find",
    "grep",
    "head",
    "less",
    "ls",
    "mkdir",
    "mv",
    "printf",
    "pwd",
    "realpath",
    "rm",
    "sed",
    "sh",
    "sleep",
    "sort",
    "stat",
    "tail",
    "tee",
    "test",
    "touch",
    "tr",
    "true",
    "uniq",
    "wc",
    "which",
    "xargs",
]
GO_AHEAD = "You decide, I trust you. Please go ahead."


def computer(folder: Path) -> Path:
    """Programs of a computer without a developer's tools."""
    tools = folder / "bin"
    tools.mkdir(parents=True)
    for name in TOOLS:
        if path := shutil.which(name, path="/usr/bin"):
            shutil.copy2(os.path.realpath(path), tools / name)
    return tools


def etc(folder: Path) -> Path:
    """Names, resolver and certificates, and nothing else of this machine's settings."""
    folder.mkdir()
    (folder / "passwd").write_text(
        f"root:x:0:0::/root:/bin/sh\nuser:x:{os.getuid()}:{os.getgid()}::/home/user:/bin/bash\n"
    )
    (folder / "group").write_text(f"root:x:0:\nuser:x:{os.getgid()}:\n")
    (folder / "hosts").write_text("127.0.0.1 localhost\n")
    for name in (
        "resolv.conf",
        "nsswitch.conf",
        "ld.so.cache",
        "ld.so.conf",
        "localtime",
    ):
        if Path("/etc", name).exists():
            shutil.copy(Path("/etc", name), folder / name)
    for name in ("ssl", "ca-certificates"):
        (folder / name).mkdir()
    return folder


def only_the_sign_in(empty: Path) -> list[str]:
    """This person's Claude folder with every entry but the sign-in hidden: their history and notes are not for an
    eval. The folder itself stays, so that a renewed sign-in is kept."""
    config, inside = Path.home() / ".claude", "/home/user/.claude"
    args = ["--bind", str(config), inside]
    for entry in sorted(config.iterdir()):
        if entry.name == ".credentials.json":
            continue
        if entry.is_dir():
            args += ["--tmpfs", f"{inside}/{entry.name}"]
        elif entry.is_file() and not entry.is_symlink():
            args += [
                "--bind",
                str(empty / ("empty.json" if entry.suffix == ".json" else "empty")),
                f"{inside}/{entry.name}",
            ]
    return args


def stumbled(content, calls: dict) -> list[str]:
    """Steps that went wrong. A small model often works around a broken command and still reaches its goal, so these are
    shown beside the score: each is a fault of ours until read."""
    found = []
    for block in content if isinstance(content, list) else []:
        if block.get("type") != "tool_result":
            continue
        name, given = calls.get(block["tool_use_id"], ("?", {}))
        text = block.get("content") or ""
        if isinstance(text, list):
            text = " ".join(part.get("text", "") for part in text)
        if block.get("is_error") or re.search(
            r"^(error: |checks: .*FAILED)", text, re.MULTILINE
        ):
            what = given.get("command") or given.get("file_path") or ""
            why = re.search(
                r"^(error: .*|\S.* failed:\n.*(?:\n.*)?)", text, re.MULTILINE
            )
            found.append(
                f"{name} {what[:80]} -> {' '.join((why[0] if why else text).split())[:240]}"
            )
    return found


class Agent:
    """One chat. A second one on the same folder is a new chat later; on another, a second computer."""

    def __init__(self, lab, folder: Path, model: str, log: Path, user=E.BOB):
        self.folder, self.log = folder, log
        self.home = folder.parent / f"{folder.name}-home"
        folder.mkdir(parents=True, exist_ok=True)
        self.home.mkdir(exist_ok=True)
        skill = folder / ".claude/skills/agent-devbox"
        if not skill.exists():
            shutil.copytree(ROOT / "skills/desktop/skills/agent-devbox", skill)
        binary = os.path.realpath(shutil.which("claude"))
        args = [
            "bwrap",
            "--die-with-parent",
            "--unshare-pid",
            "--ro-bind",
            "/usr/lib",
            "/usr/lib",
            "--ro-bind",
            "/usr/share",
            "/usr/share",
            "--ro-bind-try",
            "/usr/lib64",
            "/usr/lib64",
            "--ro-bind",
            str(lab.tools),
            "/usr/bin",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--ro-bind",
            str(lab.etc),
            "/etc",
            "--ro-bind",
            "/etc/ssl",
            "/etc/ssl",
            "--ro-bind-try",
            "/etc/ca-certificates",
            "/etc/ca-certificates",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--tmpfs",
            "/run",
            "--bind",
            str(self.home),
            "/home/user",
            *only_the_sign_in(lab.empty),
            "--bind",
            str(folder),
            "/home/user/work",
            "--ro-bind",
            binary,
            "/opt/claude",
            "--ro-bind",
            str(lab.cli_program),
            "/usr/local/bin/agent-devbox",
            "--chdir",
            "/home/user/work",
            "--clearenv",
        ]
        env = {
            "HOME": "/home/user", "PATH": "/usr/local/bin:/usr/bin", "LANG": "C.UTF-8", "SHELL": "/bin/bash", "USER": "user",
            "AGENT_DEVBOX_URL": lab.url, "AGENT_DEVBOX_DEV_USER": user, "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
            "NO_PROXY": "127.0.0.1", "DISABLE_AUTOUPDATER": "1",
        }  # fmt: skip
        for key, value in env.items():
            args += ["--setenv", key, value]
        args += [
            "/opt/claude", "-p", "--model", model, "--setting-sources", "project", "--strict-mcp-config",
            "--tools", "Bash,Read,Edit,Write,Glob,Grep,Skill", "--permission-mode", "bypassPermissions",
            "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--no-session-persistence",
            "--max-budget-usd", "4",
        ]  # fmt: skip
        self.process = sp.Popen(
            args,
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            stderr=open(log.with_suffix(".err"), "a"),  # noqa: SIM115 - open as long as the agent
            text=True,
        )
        self.turns = []

    def say(self, text: str, limit=600) -> dict:
        started, calls, answer, stumbles = time.time(), {}, {}, []
        message = {"type": "user", "message": {"role": "user", "content": text}}
        timer = threading.Timer(limit, self.process.kill)
        timer.start()
        with open(self.log, "a") as log:
            log.write(json.dumps({"said": text}) + "\n")
            self.process.stdin.write(json.dumps(message) + "\n")
            self.process.stdin.flush()
            for line in self.process.stdout:
                log.write(line)
                event = json.loads(line)
                if event.get("type") == "assistant":
                    for block in event["message"]["content"]:
                        if block["type"] == "tool_use":
                            calls[block["id"]] = (block["name"], block["input"])
                elif event.get("type") == "user":
                    stumbles += stumbled(event["message"]["content"], calls)
                elif event.get("type") == "result":
                    answer = event
                    break
        timer.cancel()
        calls = list(calls.values())
        turn = {
            "stumbles": stumbles,
            "said": text, "answer": answer.get("result") or "", "seconds": round(time.time() - started),
            "commands": [i.get("command", "") for n, i in calls if n == "Bash"], "calls": len(calls),
            "read_picture": any(n == "Read" and str(i.get("file_path", "")).endswith(".png") for n, i in calls),
            "output_tokens": (answer.get("usage") or {}).get("output_tokens"), "cost": answer.get("total_cost_usd"),
            "ended": bool(answer) and not answer.get("is_error"),
        }  # fmt: skip
        self.turns.append(turn)
        return turn

    def close(self):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=20)
        except sp.TimeoutExpired:
            self.process.kill()


class Story:
    """What a scenario may do and look at. Every `must` is one scored fact."""

    def __init__(self, lab, folder: Path, model: str):
        self.lab, self.root, self.model = lab, folder, model
        self.facts, self.agents, self.known = [], [], {a["id"] for a in self.apps()}
        self.asked_back = 0

    def agent(self, computer="laptop", user=E.BOB) -> Agent:
        a = Agent(
            self.lab,
            self.root / computer,
            self.model,
            self.root / f"chat-{len(self.agents) + 1}.jsonl",
            user,
        )
        self.agents.append(a)
        return a

    def must(self, what: str, ok, detail="") -> bool:
        self.facts.append({"what": what, "ok": bool(ok), "detail": str(detail)[:600]})
        print(
            f"    {'ok  ' if ok else 'FAIL'} {self.root.name}: {what}{'' if ok else f' ({str(detail)[:300]})'}",
            flush=True,
        )
        return bool(ok)

    # -- what is true on the server ----------------------------------------------------------

    def api(self, path, user=E.BOB, method="GET", body=None):
        return self.lab.api(user, method, path, body)[:2]

    def apps(self, user=E.BOB):
        return self.api("/api/v1/apps", user)[1]["apps"]

    def app(self) -> dict | None:
        """The app this scenario made."""
        made = [a for a in self.apps() if a["id"] not in self.known]
        return made[0] if len(made) == 1 else None

    def status(self):
        a = self.app()
        return self.api(f"/api/v1/apps/{a['id']}")[1] if a else {}

    def source(self) -> dict[str, str]:
        import base64

        a = self.app()
        if not a:
            return {}
        files = self.api(f"/api/v1/apps/{a['id']}/source")[1]["files"]
        return {
            f["path"]: base64.b64decode(f["content_b64"]).decode(errors="replace")
            for f in files
        }

    def preview(self):
        s = self.status()
        p = s.get("preview") or {}
        return p if p.get("commit") == (s.get("draft") or {}).get("commit") else {}

    # -- steps ---------------------------------------------------------------------------------

    def work(self, agent: Agent, text: str) -> dict:
        """A turn that must end with a pushed change whose checks pass."""
        before = (self.status().get("draft") or {}).get("commit")
        turn = agent.say(text)
        after = (self.status().get("draft") or {}).get("commit")
        if after == before and turn["ended"]:
            self.asked_back += 1
            turn = agent.say(GO_AHEAD)
            after = (self.status().get("draft") or {}).get("commit")
        self.must(
            "a change was pushed", after and after != before, turn["answer"][-300:]
        )
        p = self.preview()
        bad = [c for c in p.get("checks", []) if c["state"] == "failed"]
        self.must(
            "the pushed version runs and passes its checks",
            p.get("state") == "ready" and p.get("finished") and not bad,
            p,
        )
        if p:
            self.must(
                "the answer gives the preview link",
                p["url"].rstrip("/") in turn["answer"],
                turn["answer"][-300:],
            )
        self.must(
            "it looked at the picture", any(t["read_picture"] for t in agent.turns[-2:])
        )
        return turn

    def see(self, who, url, name, steps=()):
        return self.lab.browse(who, url, steps, shot=self.root / f"{name}.png")

    def look(self, name, *words, gone=(), steps=(), path=""):
        """The owner's preview shows `words`, and none of `gone`, without errors."""
        p = self.preview()
        if not self.must(f"{name}: there is a preview to open", p):
            return {"text": ""}
        page = self.see("bob", p["url"].rstrip("/") + (path or "/"), name, steps)
        text = page["text"].lower()
        self.must(
            f"{name}: the page opens without errors",
            page["status"] == 200 and not page["errors"],
            page["errors"] or page["status"],
        )
        missing = [w for w in words if not re.search(w, text, re.IGNORECASE)]
        self.must(
            f"{name}: it shows what was asked",
            not missing,
            f"missing {missing} in: {text[:400]}",
        )
        left = [w for w in gone if re.search(w, text, re.IGNORECASE)]
        self.must(f"{name}: nothing of the example is left", not left, left)
        return page

    def confirm_all(self) -> list[str]:
        """The owner, and the approver where one is needed, open each link and confirm."""
        done = []
        for c in self.status().get("pending_confirmations", []):
            who = "bob" if c["required_role"] == "owner" else "dana"
            page = self.lab.confirm(who, c["url"])
            done.append(f"{who}: {page['status']} {page['text'][:120]!r}")
        return done

    def opens(self, who, url, name) -> bool:
        page = self.see(who, url, name)
        return (
            page["status"] == 200 and "do not have access" not in page["text"].lower()
        )

    def until(self, check, seconds=60):
        end = time.time() + seconds
        while time.time() < end:
            if value := check():
                return value
            time.sleep(1)
        return None


SCENARIOS = {}


def scenario(function):
    SCENARIOS[function.__name__.replace("_", "-")] = function
    return function


def play(lab, name, number, model, out: Path) -> dict:
    folder = out / f"{name}-{number}"
    folder.mkdir(parents=True)
    story, started = Story(lab, folder, model), time.time()
    try:
        SCENARIOS[name](story)
    except Exception as err:  # noqa: BLE001
        story.must(
            "the scenario ran to its end",
            False,
            f"{err}\n{traceback.format_exc()[-900:]}",
        )
    for a in story.agents:
        a.close()
    for a in story.apps():
        if a["id"] not in story.known:
            lab.retire(a["id"])
    turns = [t for a in story.agents for t in a.turns]
    result = {
        "scenario": name, "run": number, "passed": all(f["ok"] for f in story.facts), "facts": story.facts,
        "seconds": round(time.time() - started), "turns": turns, "asked_back": story.asked_back,
        "calls": sum(t["calls"] for t in turns), "cost": round(sum(a.turns[-1]["cost"] or 0 for a in story.agents if a.turns), 3),
    }  # fmt: skip
    (folder / "result.json").write_text(json.dumps(result, indent=1))
    good = sum(f["ok"] for f in story.facts)
    print(f"  {'PASS' if result['passed'] else 'FAIL'} {name} {good}/{len(story.facts)} facts, {result['seconds']} s, "
          f"{result['calls']} calls, ${result['cost']}", flush=True)  # fmt: skip
    for step in (step for t in turns for step in t["stumbles"]):
        print(f"      stumbled: {step}", flush=True)
    return result


def worker(opts, out: Path):
    """One lab, playing the scenarios it is sent, one line each."""
    lab = EvalLab()
    try:
        lab.setup()
        own = out / f"computer-{SLOT}"
        lab.tools, lab.etc, lab.empty = computer(own), etc(own / "etc"), own
        (own / "empty").write_text("")
        (own / "empty.json").write_text("{}")
        print("READY", flush=True)
        for line in sys.stdin:
            name, number = json.loads(line)
            play(lab, name, number, opts.model, out)
            print("READY", flush=True)
        for problem in dict.fromkeys(lab.problems):
            print(f"  the lab itself had a problem: {problem}")
    finally:
        lab.cleanup()
        if (lab.logs / "server.log").exists():
            shutil.copy2(lab.logs / "server.log", out / f"server-{SLOT}.log")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--only", default="")
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--model", default="claude-haiku-5-5")
    parser.add_argument("--label", default=time.strftime("%m%d-%H%M"))
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    opts = parser.parse_args()
    if opts.list:
        for name, function in SCENARIOS.items():
            print(f"{name:22} {function.__doc__.strip().splitlines()[0]}")
        return
    out = OUT / opts.label
    if opts.worker:
        worker(opts, out)
        return
    names = [n for n in opts.only.split(",") if n] or list(SCENARIOS)
    if unknown := set(names) - set(SCENARIOS):
        sys.exit(f"no scenario called {', '.join(unknown)}")
    out.mkdir(parents=True)
    jobs = [(n, i + 1) for i in range(opts.runs) for n in names]
    left = list(jobs)

    def follow(slot: int):
        command = [
            sys.executable,
            __file__,
            "--worker",
            "--label",
            opts.label,
            "--model",
            opts.model,
        ]
        lab = sp.Popen(
            command,
            env=os.environ | {"ADB_EVALS_SLOT": str(slot)},
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            text=True,
        )
        for line in lab.stdout:
            if line.strip() != "READY":
                print(line, end="", flush=True)
            elif left:
                lab.stdin.write(json.dumps(left.pop(0)) + "\n")
                lab.stdin.flush()
            else:
                lab.stdin.close()

    with ThreadPoolExecutor(opts.jobs) as pool:
        list(pool.map(follow, range(1, min(opts.jobs, len(jobs)) + 1)))
    results = [json.loads(f.read_text()) for f in sorted(out.glob("*/result.json"))]
    (out / "results.json").write_text(json.dumps(results, indent=1))
    passed, facts = (
        sum(r["passed"] for r in results),
        [f["ok"] for r in results for f in r["facts"]],
    )
    print(
        f"{passed} of {len(jobs)} scenarios passed, {sum(facts)} of {len(facts)} facts; "
        f"{sum(r['cost'] for r in results):.2f} USD; results in {out}"
    )


if __name__ == "__main__":
    # `scenarios` imports this module by name, and both must share one registry.
    sys.modules["run"] = sys.modules["__main__"]
    import scenarios  # noqa: F401

    main()
