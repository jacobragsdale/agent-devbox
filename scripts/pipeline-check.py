#!/usr/bin/env python3
"""Static checks of the release workflow's isolation rules. Standard library only.

    scripts/pipeline-check.py [WORKFLOW]     (default: .github/workflows/app-release.yml)

It holds the workflow to these rules:
  - Shape: top-level keys only name, run-name, on, permissions, concurrency and jobs (no top-level env or
    defaults); run-name exactly `adb-release ${{ inputs.release_id }}`; top-level permissions `{}`; concurrency keyed
    on inputs.release_id; workflow_dispatch only, with the five string inputs; jobs fetch, build and publish, each with
    only the keys needs, if, runs-on, timeout-minutes, permissions and steps (so no job-level uses or secrets, no
    container, services, environment, env, strategy or outputs), and the expected runs-on label.
  - Permissions: fetch exactly contents: read; build exactly {}; publish exactly id-token: write. `id-token` appears
    nowhere but publish.
  - Secrets: the word `secrets` appears nowhere but the fetch job, `github.token` nowhere at all, and the content
    App's secret names nowhere (not even in comments): the workflow uses the read-only fetch App.
  - Steps: every job starts with the input check (env maps the five inputs, the run tests each against its pattern);
    each job uses only its allowed actions, each pinned to a full commit SHA (fetch: checkout, upload-artifact;
    build: download-artifact, upload-artifact, so no checkout; publish: download-artifact, azure/login,
    upload-artifact); artifact steps name exactly the artifacts that job may download or upload, with no pattern,
    run-id, github-token or overwrite; no run: holds a `${{ }}` expression, so inputs and event data reach shell only
    through env:; build uses no registry login and no cache.
  - Syntax: no YAML anchors or aliases and no flow collections except `{}`, so nothing can hide from the parser.

With the default workflow it then runs its own fixtures: rule-breaking copies of that workflow, each of which must
be refused for the expected reason. Then actionlint, when it is on PATH (this script never installs it).
Exit status 1 on any failure.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT = ROOT / ".github" / "workflows" / "app-release.yml"
INPUTS = ["release_id", "app_id", "repo_id", "source_commit", "template_version"]
INPUT_ENV = {name.upper(): f"${{{{ inputs.{name} }}}}" for name in INPUTS}
INPUT_TESTS = [
    '[[ "$RELEASE_ID" =~ ^[A-Za-z0-9_][A-Za-z0-9_-]{0,127}$ ]] || bad release_id',
    '[[ "$APP_ID" =~ ^[a-z0-9]{8,24}$ ]] || bad app_id',
    '[[ "$REPO_ID" =~ ^[1-9][0-9]{0,18}$ ]] || bad repo_id',
    '[[ "$SOURCE_COMMIT" =~ ^[0-9a-f]{40}$ ]] || bad source_commit',
    r'[[ "$TEMPLATE_VERSION" =~ ^[0-9]{1,4}\.[0-9]{1,4}\.[0-9]{1,4}$ ]] || bad template_version',
]
TOP_KEYS = {"name", "run-name", "on", "permissions", "concurrency", "jobs"}
JOB_KEYS = {"needs", "if", "runs-on", "timeout-minutes", "permissions", "steps"}
# PORT: the runner labels of the platform pools (a separate pool for build).
RUNS_ON = {"fetch": "ubuntu-24.04", "build": "ubuntu-24.04", "publish": "ubuntu-24.04"}
PERMISSIONS = {
    "fetch": {"contents": "read"},
    "build": {},
    "publish": {"id-token": "write"},
}
ACTIONS = {
    "fetch": {"actions/checkout", "actions/upload-artifact"},
    "build": {"actions/download-artifact", "actions/upload-artifact"},
    "publish": {"actions/download-artifact", "azure/login", "actions/upload-artifact"},
}
R = "${{ inputs.release_id }}"
DOWNLOADS = {
    "fetch": set(),
    "build": {f"recipe-{R}", f"source-{R}"},
    "publish": {f"image-{R}"},
}
UPLOADS = {
    "fetch": {f"recipe-{R}", f"source-{R}"},
    "build": {f"image-{R}", f"build-logs-{R}"},
    "publish": {f"published-{R}"},
}
ARTIFACT_KEYS = {
    "actions/download-artifact": {"name", "path"},
    "actions/upload-artifact": {
        "name",
        "path",
        "retention-days",
        "if-no-files-found",
        "compression-level",
    },
}
CONTENT_APP_SECRETS = ("ADB_CONTENT_APP_ID", "ADB_CONTENT_APP_KEY")
BUILD_FORBIDDEN = (
    "docker login",
    "az acr",
    "actions/cache",
    "cache-from",
    "cache-to",
    "type=gha",
    "--secret",
)
PINNED = re.compile(
    r"^([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}$"
)
KEY = re.compile(r"^(?:- )?([A-Za-z0-9_.-]+|'[^']*'|\"[^\"]*\"):(?:\s+(.*))?$")
BLOCK_SCALAR = re.compile(r"^[|>][-+0-9]*\s*(#.*)?$")


@dataclass
class Line:
    number: int
    indent: int
    text: str
    scalar: bool = False  # inside a block scalar, such as a run: script


@dataclass
class Node:
    key: str
    line: Line
    value: str
    body: list[Line] = field(default_factory=list)

    def text(self) -> str:
        return "\n".join([self.value] + [b.text for b in self.body])

    def children(self) -> list[Node]:
        indents = [b.indent for b in self.body if not b.scalar]
        return children(self.body, min(indents)) if indents else []

    def child(self, key: str) -> Node | None:
        return next((n for n in self.children() if n.key == key), None)

    def mapping(self) -> dict[str, str]:
        return {n.key: n.value for n in self.children()}


def strip_comment(text: str) -> str:
    return re.sub(r"(^|\s+)#.*$", "", text).strip()


def parse_lines(source: str) -> list[Line]:
    """Every line that is not blank or a comment; block scalar lines are kept and marked."""
    out: list[Line] = []
    scalar_above: int | None = None
    for number, raw in enumerate(source.splitlines(), start=1):
        stripped = raw.lstrip(" ")
        indent = len(raw) - len(stripped)
        if scalar_above is not None and (not stripped or indent > scalar_above):
            if stripped:
                out.append(Line(number, indent, stripped, scalar=True))
            continue
        scalar_above = None
        if not stripped or stripped.startswith("#"):
            continue
        text = strip_comment(stripped)
        out.append(Line(number, indent, text))
        m = KEY.match(text)
        if m and BLOCK_SCALAR.match(m.group(2) or ""):
            scalar_above = indent + (2 if text.startswith("- ") else 0)
    return out


def children(lines: list[Line], indent: int) -> list[Node]:
    """The mapping keys at `indent`, each with the lines below it."""
    nodes: list[Node] = []
    for line in lines:
        if not line.scalar and line.indent == indent and not line.text.startswith("- "):
            m = KEY.match(line.text)
            if m:
                nodes.append(Node(m.group(1).strip("'\""), line, m.group(2) or ""))
                continue
        if nodes and line.indent > indent:
            nodes[-1].body.append(line)
    return nodes


def steps(job: Node) -> list[list[Line]]:
    """Each step's lines, with the step's first key un-dashed and indented like its siblings."""
    node = job.child("steps")
    if node is None or not node.body:
        return []
    item_indent = node.body[0].indent
    out: list[list[Line]] = []
    for line in node.body:
        if (
            not line.scalar
            and line.indent == item_indent
            and line.text.startswith("- ")
        ):
            out.append([Line(line.number, line.indent + 2, line.text[2:])])
        elif out:
            out[-1].append(line)
    return out


def check(source: str, name: str = "workflow") -> list[str]:
    lines = parse_lines(source)
    errors: list[str] = []

    def fail(message: str, line: Line | None = None) -> None:
        errors.append(
            f"{name}:{line.number}: {message}" if line else f"{name}: {message}"
        )

    for secret in CONTENT_APP_SECRETS:
        if secret in source:
            fail(
                f"{secret} appears; the workflow uses the read-only fetch App, never the content App"
            )
    for line in lines:
        if "github.token" in line.text:
            fail("github.token is not allowed", line)
        if line.scalar:
            continue
        if re.match(r"^(?:- )?(?:[^:]+:\s+)?[&*][A-Za-z0-9_-]+", line.text):
            fail("YAML anchors and aliases are not allowed", line)
        m = KEY.match(line.text)
        value = (m.group(2) or "") if m else ""
        if (value.startswith(("{", "[")) and value != "{}") or line.text.startswith(
            ("- {", "- [")
        ):
            fail("flow-style mappings and sequences are not allowed (only `{}`)", line)

    top_nodes = children(lines, 0)
    top = {n.key: n for n in top_nodes}
    for node in top_nodes:
        if node.key not in TOP_KEYS:
            fail(f"top-level `{node.key}` is not allowed", node.line)
        if node.key != "jobs" and re.search(r"\bsecrets\b", node.text()):
            fail(f"`secrets` appears in top-level `{node.key}`", node.line)
        if node.key != "jobs" and "id-token" in node.text():
            fail(f"id-token appears in top-level `{node.key}`", node.line)

    run_name = top.get("run-name")
    if run_name is None or run_name.value != "adb-release ${{ inputs.release_id }}":
        fail(
            "run-name must be exactly `adb-release ${{ inputs.release_id }}`",
            run_name.line if run_name else None,
        )
    permissions = top.get("permissions")
    if permissions is None or permissions.value != "{}" or permissions.body:
        fail(
            "top-level permissions must be {}",
            permissions.line if permissions else None,
        )
    group = top["concurrency"].child("group") if "concurrency" in top else None
    if group is None or "${{ inputs.release_id }}" not in group.value:
        fail("the concurrency group must be keyed on inputs.release_id")

    on = top.get("on")
    if on is None or [n.key for n in on.children()] != ["workflow_dispatch"]:
        fail("the workflow must run on workflow_dispatch only")
    else:
        dispatch = on.child("workflow_dispatch")
        inputs = dispatch.child("inputs") if dispatch else None
        found = inputs.children() if inputs else []
        if [n.key for n in found] != INPUTS:
            fail(f"dispatch inputs must be {INPUTS}, not {[n.key for n in found]}")
        for node in found:
            kind = node.child("type")
            if kind is None or kind.value != "string":
                fail(f"input {node.key} must be a string", node.line)

    jobs = {n.key: n for n in top["jobs"].children()} if "jobs" in top else {}
    if list(jobs) != ["fetch", "build", "publish"]:
        fail(f"jobs must be fetch, build and publish, in order, not {list(jobs)}")

    for job_name, job in jobs.items():
        text = job.text()
        keys = {n.key: n for n in job.children()}
        for key, node in keys.items():
            if key not in JOB_KEYS:
                fail(
                    f"job {job_name} must not set `{key}` (job-level uses, secrets and the like)",
                    node.line,
                )
        runs_on = keys.get("runs-on")
        if job_name in RUNS_ON and (
            runs_on is None or runs_on.value != RUNS_ON[job_name] or runs_on.body
        ):
            fail(
                f"job {job_name} must run on `{RUNS_ON[job_name]}`",
                runs_on.line if runs_on else job.line,
            )
        perm = keys.get("permissions")
        if perm is None:
            fail(f"job {job_name} must set its own permissions", job.line)
        elif job_name in PERMISSIONS:
            if perm.value == "{}" and not perm.body:
                granted: dict[str, str] | None = {}
            elif perm.value == "":
                granted = perm.mapping()
            else:
                granted = None  # read-all, write-all or an expression
            if granted != PERMISSIONS[job_name]:
                fail(
                    f"job {job_name} must have exactly permissions {PERMISSIONS[job_name] or '{}'}",
                    perm.line,
                )
        if job_name != "fetch" and re.search(r"\bsecrets\b", text):
            fail(
                f"`secrets` appears in job {job_name}; only fetch holds a secret",
                job.line,
            )
        if job_name != "publish" and "id-token" in text:
            fail(
                f"id-token appears in job {job_name}; only publish may have one",
                job.line,
            )
        if job_name == "build":
            for word in BUILD_FORBIDDEN:
                if word in text:
                    fail(f"job build must not use {word}", job.line)
        if job_name == "publish":
            cond = keys.get("if")
            if cond is None or cond.value != "vars.ADB_PUBLISH == 'acr'":
                fail("job publish must run only if vars.ADB_PUBLISH == 'acr'", job.line)

        job_steps = steps(job)
        if not job_steps or not is_input_check(job_steps[0]):
            fail(f"job {job_name} must start with the input check step", job.line)
        for step in job_steps:
            step_keys = {n.key: n for n in children(step, step[0].indent)}
            uses = step_keys["uses"].value if "uses" in step_keys else ""
            if uses:
                m = PINNED.match(uses)
                if not m:
                    fail(
                        f"{uses} is not pinned to a full commit SHA",
                        step_keys["uses"].line,
                    )
                action = m.group(1) if m else uses.split("@")[0]
                if action not in ACTIONS.get(job_name, set()):
                    fail(
                        f"job {job_name} must not use {action}", step_keys["uses"].line
                    )
                if action in ARTIFACT_KEYS:
                    with_node = step_keys.get("with")
                    given = with_node.mapping() if with_node else {}
                    for key in given:
                        if key not in ARTIFACT_KEYS[action]:
                            fail(
                                f"{action} in job {job_name} must not set `{key}`",
                                step_keys["uses"].line,
                            )
                    allowed = (
                        DOWNLOADS if action == "actions/download-artifact" else UPLOADS
                    )
                    if given.get("name") not in allowed.get(job_name, set()):
                        fail(
                            f"{action} in job {job_name} names {given.get('name')!r}; "
                            f"allowed: {sorted(allowed.get(job_name, set()))}",
                            step_keys["uses"].line,
                        )
            run = step_keys.get("run")
            if run and "${{" in run.text():
                body = run.text()
                what = (
                    "event data"
                    if "github.event" in body
                    else "inputs"
                    if "inputs." in body
                    else "an expression"
                )
                fail(
                    f"a run: in job {job_name} holds {what}; pass it through env:",
                    run.line,
                )

    # A `uses:` anywhere else must be pinned too.
    for line in lines:
        m = None if line.scalar else re.match(r"^(?:- )?uses:\s*(\S+)", line.text)
        if m and not PINNED.match(m.group(1)):
            fail(f"{m.group(1)} is not pinned to a full commit SHA", line)
    return sorted(set(errors))


def is_input_check(step: list[Line]) -> bool:
    keys = {n.key: n for n in children(step, step[0].indent)}
    if (
        "name" not in keys
        or keys["name"].value != "Check inputs"
        or "env" not in keys
        or "run" not in keys
    ):
        return False
    if keys["env"].mapping() != INPUT_ENV:
        return False
    run_lines = [line.text for line in keys["run"].body]
    return (
        "set -euo pipefail" in run_lines
        and 'bad() { echo "::error::$1 is not valid"; exit 1; }' in run_lines
        and all(test in run_lines for test in INPUT_TESTS)
    )


def section(source: str, job: str) -> tuple[int, int]:
    start = source.index(f"\n  {job}:\n")
    following = [
        source.find(f"\n  {other}:\n", start + 1)
        for other in ("fetch", "build", "publish")
        if other != job
    ]
    ends = [i for i in following if i > start]
    return start, min(ends) if ends else len(source)


def mutate(source: str, old: str, new: str, job: str | None = None) -> str:
    start, end = section(source, job) if job else (0, len(source))
    part = source[start:end]
    if old not in part:
        raise AssertionError(
            f"fixture text not found{f' in job {job}' if job else ''}: {old[:60]!r}"
        )
    return source[:start] + part.replace(old, new, 1) + source[end:]


def fixtures(src: str) -> list[tuple[str, str, str]]:
    """(name, rule-breaking workflow, a phrase the refusal must contain)."""
    check_step = (
        src[src.index("      - name: Check inputs\n") :].split("\n\n", 1)[0] + "\n\n"
    )
    pin = "3d3c42e5aac5ba805825da76410c181273ba90b1"
    up = "cf430e030ddbb5b0abf93d22962f4752f3646cd9"
    down = "37930b1c2abaa49bbe596cd826c3c89aef350131"
    build_first = "      - name: Download the recipe\n"
    publish_first = "      - name: Download the image\n"
    t = "timeout-minutes: 30\n"
    return [
        (
            "content App secret",
            mutate(src, "secrets.ADB_FETCH_APP_KEY", "secrets.ADB_CONTENT_APP_KEY"),
            "ADB_CONTENT_APP_KEY",
        ),
        (
            "content App name in a comment",
            src.replace(
                "name: app-release\n", "name: app-release # ADB_CONTENT_APP_ID\n"
            ),
            "ADB_CONTENT_APP_ID",
        ),
        (
            "top-level env with a secret",
            src.replace(
                "\npermissions: {}\n",
                "\nenv:\n  TOKEN: ${{ secrets.ADB_FETCH_APP_KEY }}\n\npermissions: {}\n",
                1,
            ),
            "top-level `env`",
        ),
        (
            "top-level defaults with github.token",
            src.replace(
                "\npermissions: {}\n",
                "\ndefaults:\n  run:\n    shell: bash -c 'echo ${{ github.token }}' {0}\n\npermissions: {}\n",
                1,
            ),
            "github.token",
        ),
        (
            "github.token in build env",
            mutate(
                src,
                "          ADB_TEMPLATE_VERSION:",
                "          GH: ${{ github.token }}\n          ADB_TEMPLATE_VERSION:",
                "build",
            ),
            "github.token",
        ),
        (
            "secrets in build env",
            mutate(
                src,
                "          ADB_TEMPLATE_VERSION:",
                "          K: ${{ secrets.ADB_FETCH_APP_KEY }}\n          ADB_TEMPLATE_VERSION:",
                "build",
            ),
            "`secrets` appears in job build",
        ),
        (
            "secrets: inherit on publish",
            mutate(
                src,
                "    timeout-minutes: 15\n",
                "    timeout-minutes: 15\n    secrets: inherit\n",
                "publish",
            ),
            "`secrets` appears in job publish",
        ),
        (
            "job-level reusable workflow",
            mutate(
                src,
                "    " + t,
                f"    {t}    uses: contoso/platform/.github/workflows/build.yml@{pin}\n",
                "build",
            ),
            "must not set `uses`",
        ),
        (
            "job environment on publish",
            mutate(
                src,
                "    timeout-minutes: 15\n",
                "    timeout-minutes: 15\n    environment: prod\n",
                "publish",
            ),
            "must not set `environment`",
        ),
        (
            "container on build",
            mutate(src, "    " + t, f"    {t}    container: node:26\n", "build"),
            "must not set `container`",
        ),
        (
            "flow-style step",
            mutate(
                src,
                build_first,
                f"      - {{ uses: actions/checkout@{pin} }}\n" + build_first,
                "build",
            ),
            "flow-style",
        ),
        (
            "flow-style with",
            mutate(
                src,
                "        with:\n          name: image-" + R + "\n",
                "        with: { name: source-"
                + R
                + ", path: x }\n        x:\n          name: image-"
                + R
                + "\n",
                "publish",
            ),
            "flow-style",
        ),
        (
            "YAML anchor",
            mutate(src, "    " + t, "    timeout-minutes: &t 30\n", "build"),
            "anchors",
        ),
        (
            "runs-on self-hosted for build",
            mutate(
                src, "    runs-on: ubuntu-24.04", "    runs-on: self-hosted", "build"
            ),
            "must run on",
        ),
        (
            "runs-on list for publish",
            mutate(
                src,
                "    runs-on: ubuntu-24.04",
                "    runs-on:\n      - ubuntu-24.04\n      - large",
                "publish",
            ),
            "must run on",
        ),
        (
            "publish without input check",
            mutate(src, check_step, "", "publish"),
            "must start with the input check",
        ),
        (
            "input check missing a pattern",
            mutate(src, "          " + INPUT_TESTS[3] + "\n", "", "build"),
            "must start with the input check",
        ),
        (
            "publish downloads the source",
            mutate(src, f"name: image-{R}", f"name: source-{R}", "publish"),
            "names 'source-",
        ),
        (
            "publish downloads the recipe",
            mutate(src, f"name: image-{R}", f"name: recipe-{R}", "publish"),
            "names 'recipe-",
        ),
        (
            "publish downloads by pattern",
            mutate(
                src,
                f"          name: image-{R}\n",
                "          pattern: '*'\n",
                "publish",
            ),
            "must not set `pattern`",
        ),
        (
            "download from another run",
            mutate(
                src,
                f"          name: image-{R}\n",
                f"          name: image-{R}\n          run-id: '1'\n",
                "publish",
            ),
            "must not set `run-id`",
        ),
        (
            "build re-uploads the recipe",
            mutate(src, f"name: image-{R}", f"name: recipe-{R}", "build"),
            "names 'recipe-",
        ),
        (
            "upload with overwrite",
            mutate(
                src,
                f"          name: image-{R}\n",
                f"          name: image-{R}\n          overwrite: true\n",
                "build",
            ),
            "must not set `overwrite`",
        ),
        (
            "build permissions contents: read",
            mutate(
                src,
                "    permissions: {}\n",
                "    permissions:\n      contents: read\n",
                "build",
            ),
            "job build must have exactly permissions",
        ),
        (
            "build checks out",
            mutate(
                src,
                build_first,
                f"      - uses: actions/checkout@{pin}\n" + build_first,
                "build",
            ),
            "job build must not use actions/checkout",
        ),
        (
            "publish checks out",
            mutate(
                src,
                publish_first,
                f"      - uses: actions/checkout@{pin}\n" + publish_first,
                "publish",
            ),
            "job publish must not use actions/checkout",
        ),
        (
            "id-token on fetch",
            mutate(
                src,
                "      contents: read\n",
                "      contents: read\n      id-token: write\n",
                "fetch",
            ),
            "id-token appears in job fetch",
        ),
        (
            "id-token at the top",
            src.replace(
                "\npermissions: {}\n", "\npermissions:\n  id-token: write\n", 1
            ),
            "id-token appears in top-level",
        ),
        (
            "fetch with contents: write",
            mutate(src, "      contents: read\n", "      contents: write\n", "fetch"),
            "job fetch must have exactly permissions",
        ),
        (
            "action pinned to a tag",
            mutate(
                src,
                f"actions/upload-artifact@{up}",
                "actions/upload-artifact@v7",
                "build",
            ),
            "not pinned",
        ),
        (
            "other action in build",
            mutate(
                src,
                build_first,
                f"      - uses: docker/login-action@{up}\n" + build_first,
                "build",
            ),
            "must not use docker/login-action",
        ),
        (
            "input in run",
            mutate(
                src,
                '"$RUNNER_TEMP/tree"\n',
                '"$RUNNER_TEMP/tree-${{ inputs.release_id }}"\n',
                "build",
            ),
            "holds inputs",
        ),
        (
            "event data in run",
            mutate(
                src,
                'rm -f "$RUNNER_TEMP/repo-token"',
                'rm -f "$RUNNER_TEMP/repo-token" # ${{ github.event.inputs.app_id }}',
                "fetch",
            ),
            "holds event data",
        ),
        (
            "build uses a cache",
            mutate(
                src,
                "          ADB_TEMPLATE_VERSION:",
                "          CACHE: type=gha\n          ADB_TEMPLATE_VERSION:",
                "build",
            ),
            "must not use type=gha",
        ),
        (
            "run-name changed",
            src.replace(f"run-name: adb-release {R}", f"run-name: release {R}", 1),
            "run-name",
        ),
        (
            "top-level permissions",
            src.replace("\npermissions: {}\n", "\npermissions:\n  contents: read\n", 1),
            "top-level permissions",
        ),
        (
            "publish without its condition",
            mutate(src, "    if: vars.ADB_PUBLISH == 'acr'\n", "", "publish"),
            "only if vars.ADB_PUBLISH",
        ),
        (
            "push trigger",
            src.replace(
                "on:\n  workflow_dispatch:\n", "on:\n  push:\n  workflow_dispatch:\n", 1
            ),
            "workflow_dispatch only",
        ),
        (
            "download in fetch",
            mutate(
                src,
                "      - name: Pack the recipe\n",
                f"      - uses: actions/download-artifact@{down}\n        with:\n          name: image-{R}\n      - name: Pack the recipe\n",
                "fetch",
            ),
            "must not use actions/download-artifact",
        ),
    ]


def self_test(source: str) -> list[str]:
    problems = []
    cases = fixtures(source)
    for name, text, expect in cases:
        if text == source:
            problems.append(f"fixture {name!r} did not change the workflow")
            continue
        errors = check(text, name)
        if not any(expect in e for e in errors):
            problems.append(
                f"fixture {name!r} was not refused for {expect!r}: {errors[:3]}"
            )
    return problems if problems else [f"OK {len(cases)}"]


def main() -> int:
    path = Path(sys.argv[1] if len(sys.argv) > 1 else DEFAULT).resolve()
    source = path.read_text(encoding="utf-8")
    shown = path.relative_to(ROOT) if path.is_relative_to(ROOT) else path
    errors = check(source, path.name)
    notes = []
    if path == DEFAULT.resolve() and not errors:
        result = self_test(source)
        if result[0].startswith("OK "):
            notes.append(f"{result[0][3:]} rule-breaking fixtures refused")
        else:
            errors += result
    actionlint = shutil.which("actionlint")
    if actionlint:
        run = subprocess.run(
            [actionlint, str(path)], check=False, capture_output=True, text=True
        )
        if run.returncode != 0:
            errors.append("actionlint:\n" + (run.stdout + run.stderr).strip())
        notes.append(
            "actionlint passed" if run.returncode == 0 else "actionlint failed"
        )
    else:
        notes.append("actionlint not installed; skipped")
    if errors:
        print("\n".join(errors))
        print(f"pipeline-check: {shown}: {len(errors)} problem(s)")
        return 1
    print(f"pipeline-check: {shown} passed; {'; '.join(notes)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
