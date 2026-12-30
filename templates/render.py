#!/usr/bin/env python3
"""Renders a template's project the way the server does when it makes an app, for checks run outside the server.

    templates/render.py TEMPLATE_DIR OUT_DIR [--name NAME] [--slug SLUG] [--purpose TEXT]

Mirrors crates/server/src/apps/templates.rs: directories named in SAVE_IGNORED_DIRS are skipped, a symbolic link is
an error, frozen files and files that are not UTF-8 are copied byte for byte, and in every other file `{{app_name}}`,
`{{app_slug}}` and `{{app_purpose}}` are replaced; in `.json` and `.toml` files the values are escaped as string
contents. The executable bit is kept. OUT_DIR must not exist yet. Prints the number of files written.
"""

from __future__ import annotations

import argparse
import json
import shutil
import stat
import sys
import tomllib
from pathlib import Path

# crates/protocol/src/apps.rs SAVE_IGNORED_DIRS
IGNORED_DIRS = {
    ".git", "node_modules", "dist", "build", ".venv", "venv", "__pycache__", ".pytest_cache",
    ".ruff_cache", ".mypy_cache", ".perch", "test-results", "playwright-report", "coverage",
}  # fmt: skip


def substitute(text: str, values: dict[str, str], escape: bool) -> str:
    for key, value in values.items():
        if escape:
            value = json.dumps(value, ensure_ascii=False)[1:-1]
        text = text.replace("{{" + key + "}}", value)
    return text


def render(template: Path, out: Path, values: dict[str, str]) -> int:
    manifest = tomllib.loads((template / "template.toml").read_text(encoding="utf-8"))
    frozen = set(manifest.get("frozen", []))
    project = template / "project"
    written = 0
    for path in sorted(project.rglob("*")):
        rel = path.relative_to(project)
        if any(part in IGNORED_DIRS for part in rel.parts[:-1]) or (
            path.is_dir() and rel.name in IGNORED_DIRS
        ):
            continue
        if path.is_symlink():
            raise SystemExit(
                f"render: {rel} is a symbolic link; templates hold plain files only"
            )
        if path.is_dir():
            continue
        target = out / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        content = path.read_bytes()
        if rel.as_posix() not in frozen:
            try:
                text = content.decode("utf-8")
            except UnicodeDecodeError:
                pass
            else:
                escape = rel.suffix in (".json", ".toml")
                content = substitute(text, values, escape).encode("utf-8")
        target.write_bytes(content)
        if path.stat().st_mode & stat.S_IXUSR:
            target.chmod(
                target.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
            )
        written += 1
    for path in frozen:
        if not (out / path).is_file():
            raise SystemExit(f"render: frozen file {path} is not in the project")
    return written


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("template", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--name", default="Milestone Monitor")
    parser.add_argument("--slug", default="milestone-monitor")
    parser.add_argument(
        "--purpose",
        default="Show which project milestones are overdue, and who owns them.",
    )
    args = parser.parse_args()
    if args.out.exists():
        raise SystemExit(f"render: {args.out} already exists")
    values = {"app_name": args.name, "app_slug": args.slug, "app_purpose": args.purpose}
    try:
        count = render(args.template, args.out, values)
    except BaseException:
        shutil.rmtree(args.out, ignore_errors=True)
        raise
    print(count)


if __name__ == "__main__":
    sys.exit(main())
