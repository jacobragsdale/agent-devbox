#!/usr/bin/env python3
"""Checks and moves an app's source tree between the release workflow's jobs, without running any of it.

    source-tree.py normalize TARBALL COMMIT OUT.tar
        TARBALL is GitHub's tarball of one commit (`GET /repositories/{id}/tarball/{sha}`, gzip). Confirms that git
        wrote it for COMMIT (the pax comment), then writes OUT.tar: the same files without the top directory, as
        plain files and directories only, owned by root, with modes 0644 or 0755 and a zero timestamp.
    source-tree.py extract TAR DIR
        Unpacks OUT.tar from `normalize` into DIR (which must not exist), checking every entry again.

Refused, so the whole tree is refused: a symbolic or hard link, a device or FIFO, an absolute path, a `..` part, a
path that is not UTF-8, two entries with one path, more than MAX_ENTRIES entries, a file over MAX_FILE_BYTES, or
more than MAX_TOTAL_BYTES in all. The limits are well above what a save allows (600 files, 512 KiB each, 12 MiB).
Standard library only; Python 3.11 or later.
"""

from __future__ import annotations

import io
import sys
import tarfile
from pathlib import Path, PurePosixPath

MAX_ENTRIES = 5000
MAX_FILE_BYTES = 8 * 1024 * 1024
MAX_TOTAL_BYTES = 64 * 1024 * 1024


class Refused(Exception):
    pass


def clean_path(name: str) -> str:
    if "\\" in name or "\0" in name:
        raise Refused(f"{name!r}: backslash or NUL in a path")
    path = PurePosixPath(name)
    if path.is_absolute() or any(part in ("..", "") for part in path.parts):
        raise Refused(f"{name!r}: absolute path or `..`")
    parts = [p for p in path.parts if p != "."]
    if not parts:
        raise Refused(f"{name!r}: empty path")
    return "/".join(parts)


def entries(tar: tarfile.TarFile, strip_top: bool):
    """Yields (path, member) for every file and directory, after the checks."""
    seen: set[str] = set()
    total = 0
    top: str | None = None
    for count, member in enumerate(tar, start=1):
        if count > MAX_ENTRIES:
            raise Refused(f"more than {MAX_ENTRIES} entries")
        if member.type in (
            tarfile.XGLTYPE,
            tarfile.XHDTYPE,
            tarfile.GNUTYPE_LONGNAME,
            tarfile.GNUTYPE_LONGLINK,
        ):
            continue
        if not (member.isfile() or member.isdir()):
            raise Refused(f"{member.name!r} is a link or a special file")
        name = clean_path(member.name)
        if strip_top:
            first, _, rest = name.partition("/")
            if top is None:
                top = first
            if first != top:
                raise Refused(f"{name!r} is outside the tarball's one top directory")
            if not rest:
                continue
            name = rest
        if name in seen:
            raise Refused(f"{name!r} appears twice")
        seen.add(name)
        if member.isfile():
            if member.size > MAX_FILE_BYTES:
                raise Refused(f"{name!r} is {member.size} bytes")
            total += member.size
            if total > MAX_TOTAL_BYTES:
                raise Refused(f"more than {MAX_TOTAL_BYTES} bytes in all")
        yield name, member


def normalize(tarball: Path, commit: str, out: Path) -> str:
    files = dirs = size = 0
    with tarfile.open(tarball, "r:*") as src:
        # Opening reads the first member, and with it git's pax global header, whose comment is the commit ID.
        if src.pax_headers.get("comment") != commit:
            found = src.pax_headers.get("comment")
            raise Refused(f"the tarball is of commit {found!r}, not {commit}")
        try:
            with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
                for name, member in entries(src, strip_top=True):
                    info = tarfile.TarInfo(name)
                    info.mtime = 0
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    if member.isdir():
                        info.type = tarfile.DIRTYPE
                        info.mode = 0o755
                        dst.addfile(info)
                        dirs += 1
                        continue
                    data = src.extractfile(member).read()
                    info.size = len(data)
                    info.mode = 0o755 if member.mode & 0o111 else 0o644
                    dst.addfile(info, io.BytesIO(data))
                    files += 1
                    size += len(data)
        except BaseException:
            out.unlink(missing_ok=True)
            raise
    return f"{files} files, {dirs} directories, {size} bytes"


def extract(archive: Path, dest: Path) -> str:
    dest.mkdir(parents=False, exist_ok=False)
    files = 0
    with tarfile.open(archive, "r:") as tar:
        for name, member in entries(tar, strip_top=False):
            target = dest / name
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            with open(target, "xb") as f:
                f.write(tar.extractfile(member).read())
            target.chmod(0o755 if member.mode & 0o111 else 0o644)
            files += 1
    return f"{files} files"


def main(argv: list[str]) -> int:
    try:
        if len(argv) == 4 and argv[0] == "normalize":
            print(normalize(Path(argv[1]), argv[2], Path(argv[3])))
        elif len(argv) == 3 and argv[0] == "extract":
            print(extract(Path(argv[1]), Path(argv[2])))
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (Refused, tarfile.TarError) as e:
        print(f"source-tree: refused: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
