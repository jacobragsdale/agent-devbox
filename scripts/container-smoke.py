"""Run after building the workspace and agent-devbox-{base,init}:phase0.
The test-only API fixture runs separately from the production tunnel process.
"""

import hashlib
import json
import os
import secrets
import select
import socket
import subprocess as sp
import tempfile
import time
import zipfile
from contextlib import ExitStack, contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/debug"
NAME = "agent-devbox-sshd-test"
os.chdir(ROOT)
os.environ.update(CARGO_BUILD_JOBS="2", RUST_TEST_THREADS="2")


def run(*args, **kwargs):
    return sp.run(args, check=True, timeout=90, **kwargs)


@contextmanager
def child(*args, **kwargs):
    proc = sp.Popen(args, **kwargs)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait()


def wait_for(check, timeout=10):
    start = time.monotonic()
    while time.monotonic() - start < timeout:
        if check():
            return
        time.sleep(0.05)
    raise TimeoutError(str(check))


def port(host="127.0.0.1"):
    with socket.socket() as sock:
        sock.bind((host, 0))
        return sock.getsockname()[1]


def ready(host, number):
    with socket.socket() as sock:
        return sock.connect_ex((host, number)) == 0


def sign_skill(tmp):
    archive = tmp / "skill.zip"
    source = ROOT / "skills/workspace"
    with zipfile.ZipFile(archive, "w") as z:
        for path in source.rglob("*"):
            if path.is_file():
                z.write(path, path.relative_to(source))
    key = tmp / "signer"
    run("ssh-keygen", "-q", "-t", "ed25519", "-f", key, "-N", "")
    run("ssh-keygen", "-Y", "sign", "-n", "skill", "-f", key, archive)
    allowed = tmp / "allowed"
    allowed.write_text("fixture " + key.with_suffix(".pub").read_text())
    run(
        "ssh-keygen",
        "-Y",
        "verify",
        "-n",
        "skill",
        "-f",
        allowed,
        "-I",
        "fixture",
        "-s",
        str(archive) + ".sig",
        input=archive.read_bytes(),
        stdout=sp.DEVNULL,
    )
    return "sha256:" + hashlib.sha256(archive.read_bytes()).hexdigest()


def start_postgres(stack):
    name = f"{NAME}-pg-{os.getpid()}"
    run(
        *("docker", "run", "-d", "--rm", "--name", name),
        *("-e", "POSTGRES_PASSWORD=smoke", "-p", "127.0.0.1::5432"),
        "postgres:16-alpine",
        stdout=sp.DEVNULL,
    )
    stack.callback(run, "docker", "rm", "-f", name, stdout=sp.DEVNULL)
    # Over TCP: the image's first start listens on its socket only, then restarts.
    probe = ("docker", "exec", name, "pg_isready", "-q", "-h", "127.0.0.1")
    wait_for(lambda: sp.run(probe, timeout=10).returncode == 0, timeout=30)
    address = sp.check_output(["docker", "port", name, "5432/tcp"], text=True).strip()
    return f"postgres://postgres:smoke@{address}/postgres"


def exercise(tmp, stack):
    digest = sign_skill(tmp)
    gateway = sp.check_output(
        [
            "docker",
            "network",
            "inspect",
            "bridge",
            "--format",
            "{{(index .IPAM.Config 0).Gateway}}",
        ],
        text=True,
    ).strip()
    api_port, tunnel_port, ssh_port = port(gateway), port(), port()
    listen = f"{gateway}:{api_port}"
    url = f"http://{listen}"
    tunnel = f"127.0.0.1:{tunnel_port}"
    for name in ("bin", "runtime", "work", "skills", "ssh"):
        (tmp / name).mkdir()
    env = dict(os.environ, NO_PROXY=f"{gateway},127.0.0.1", RUST_LOG="info")
    # Exercise only the fixture identity and its live group membership.
    env.pop("AGENT_DEVBOX_DEV_GROUPS", None)
    auth = dict(
        env,
        ADB_TICKET_SECRET=secrets.token_hex(32),
        ADB_INTERNAL_SECRET=secrets.token_hex(32),
    )
    stack.enter_context(
        child(
            BIN / "agent-devbox-server",
            "--role",
            "tunnel",
            "--listen",
            tunnel,
            "--api-internal-url",
            url,
            env=auth,
        )
    )
    fixture = stack.enter_context(
        child(
            os.environ["CONTAINER_API"],
            "--ignored",
            "--nocapture",
            "--test-threads=2",
            env=dict(
                auth,
                ADB_JWT_SECRET=secrets.token_hex(32),
                TEST_DATABASE_URL=start_postgres(stack),
                ADB_FIXTURE_DIR=str(tmp),
                ADB_FIXTURE_LISTEN=listen,
                ADB_FIXTURE_SSH=f"127.0.0.1:{ssh_port}",
                ADB_FIXTURE_TUNNEL=tunnel,
            ),
        )
    )
    wait_for(lambda: ready(gateway, api_port) and ready("127.0.0.1", tunnel_port))
    env.update(
        AGENT_DEVBOX_URL=url,
        AGENT_DEVBOX_DEV_USER="bob@contoso.com",
        AGENT_DEVBOX_STATE_DIR=str(tmp / "state"),
        AGENT_DEVBOX_USER_SSH_CONFIG=str(tmp / ".ssh/config"),
    )

    def cli(*args):
        return json.loads(
            run(BIN / "agent-devbox", *args, "--json", env=env, stdout=sp.PIPE).stdout
        )["data"]

    def create(name):
        return cli("ws", "up", "--name", name, "--env", "fi/python-data")["workspace"]

    ws = create("demo")
    wait_for((tmp / "ready").exists)
    assert (tmp / "ready").read_text() == digest
    for path in (tmp / "ssh").iterdir():
        path.chmod(0o600)
    mounts = ["-v", f"{tmp}/work:/work", "-v", f"{tmp}/ssh:/run/agent-devbox/ssh:ro"]
    for folder in ("bin", "skills", "runtime"):
        mounts += ["-v", f"{tmp}/{folder}:/opt/agent-devbox/{folder}"]
    common = ["docker", "run", "--cap-drop=ALL", "--security-opt=no-new-privileges"]
    run(
        *common,
        "--rm",
        "--name",
        NAME + "-init",
        *mounts,
        "agent-devbox-init:phase0",
        "init",
        "--workspace-id",
        ws["id"],
        "--generation",
        str(ws["generation"]),
        "--api-url",
        url,
        "--host-key-path",
        "/run/agent-devbox/ssh/host_key",
        "--user-ca-pubkey-path",
        "/run/agent-devbox/ssh/user_ca.pub",
        "--skill",
        "official/agent-devbox-workspace=" + digest,
    )
    readonly = [m + ":ro" if ":/opt/" in m else m for m in mounts]
    container = run(
        *common,
        "-d",
        "--name",
        NAME,
        "-p",
        f"127.0.0.1:{ssh_port}:2222",
        *readonly,
        "agent-devbox-base:phase0",
        stdout=sp.PIPE,
        text=True,
    ).stdout.strip()
    stack.callback(run, "docker", "rm", "-f", container, stdout=sp.DEVNULL)
    wait_for(lambda: ready("127.0.0.1", ssh_port))
    opened = cli("open", "demo", "--editor", "none")
    alias = opened["host_alias"]
    config, cert = Path(opened["ssh_config_path"]), Path(opened["cert_path"])
    ssh = [
        "ssh",
        "-F",
        config,
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ExitOnForwardFailure=yes",
    ]
    cert.unlink()
    result = run(
        *ssh,
        alias,
        "workspace-ctl status --json && ls -la /opt/agent-devbox/skills",
        env=env,
        stdout=sp.PIPE,
    )
    assert (
        cert.exists()
        and b'"running"' in result.stdout
        and b"agent-devbox-workspace" in result.stdout
    )
    run(
        *ssh,
        alias,
        'test "$HOME" = /work/.home && touch /work/repo/ok && test -r ~/.agents/skills/agent-devbox-workspace/SKILL.md',
        env=env,
    )
    # Editors derive their terminal PATH from a login shell, which can reset sshd's PATH.
    login = run(
        *ssh,
        alias,
        "bash -lc 'workspace-ctl status --json'",
        env=env,
        stdout=sp.PIPE,
    )
    assert json.loads(login.stdout)["data"]["status"] == "running"
    print(
        "PASS Match exec refresh, pinned SSH, workspace-ctl status in normal and login shells, writable repo, skill discovery"
    )
    denied = sp.run(
        [*ssh, alias, "touch /opt/agent-devbox/skills/test"],
        check=False,
        env=env,
        capture_output=True,
        timeout=12,
    )
    assert denied.returncode == 1 and b"Read-only file system" in denied.stderr, (
        denied.stderr
    )
    print("PASS read-only mount rejected write")
    # A second valid cert for the same key, signed by the same CA.
    create("other")
    user_config = Path(env["AGENT_DEVBOX_USER_SSH_CONFIG"])
    assert user_config.read_text().startswith("Include ")
    user_config.unlink()
    other = cli("open", "other", "--editor", "none", "--no-ssh-include")
    assert not user_config.exists()
    original = cert.read_bytes()
    cert.write_bytes(Path(other["cert_path"]).read_bytes())
    denied = sp.run(
        [*ssh, alias, "true"], check=False, env=env, capture_output=True, timeout=12
    )
    cert.write_bytes(original)
    assert (
        denied.returncode == 255 and b"Permission denied (publickey)" in denied.stderr
    ), denied.stderr
    logs = run("docker", "logs", container, capture_output=True)
    assert b"Certificate does not contain an authorized principal" in (
        logs.stdout + logs.stderr
    ), logs.stderr
    print("PASS wrong principal rejected")
    # A tiny static listener avoids adding Python or networking tools to the base image.
    run(
        "rustc",
        "-Ctarget-feature=+crt-static",
        "-o",
        tmp / "preview",
        "-",
        input=b"""
        use std::io::{Read,Write};
        fn main(){
            for mut client in std::net::TcpListener::bind("127.0.0.1:8080").unwrap().incoming().flatten(){
                if client.read(&mut [0;1024]).unwrap_or(0)>0 {
                    let _=client.write_all(b"HTTP/1.0 200 OK\\r\\nContent-Length: 7\\r\\n\\r\\npreview");
                }
            }
        }
    """,
    )
    run("docker", "cp", tmp / "preview", container + ":/tmp/preview")
    run("docker", "exec", "-d", container, "/tmp/preview")
    local = port()
    with child(
        *ssh, "-L", f"127.0.0.1:{local}:127.0.0.1:8080", "-N", alias, env=env
    ) as forward:
        wait_for(lambda: ready("127.0.0.1", local))
        assert (
            run(
                "curl",
                "-fsS",
                "--max-time",
                "4",
                f"http://127.0.0.1:{local}/",
                stdout=sp.PIPE,
            ).stdout
            == b"preview"
        )
        assert forward.poll() is None
    print("PASS -L preview")
    denied = sp.run(
        [*ssh, "-R", "127.0.0.1:0:127.0.0.1:8080", alias, "true"],
        check=False,
        env=env,
        capture_output=True,
        timeout=12,
    )
    assert (
        denied.returncode == 255 and b"remote port forwarding failed" in denied.stderr
    ), denied.stderr
    print("PASS -R rejected")

    def assert_stopped(name, host_alias):
        assert cli("env", "check", "fi/python-data")["allowed"]
        before = cli("ws", "show", name)
        assert before["status"] == before["desired_state"] == "stopped"
        stopped = sp.run(
            [BIN / "agent-devbox", "ssh-proxy", host_alias],
            check=False,
            env=env,
            capture_output=True,
            timeout=4,
        )
        assert stopped.returncode == 3 and stopped.stdout == b""
        assert b"workspace is stopped" in stopped.stderr
        assert f"agent-devbox open {name}".encode() in stopped.stderr
        after = cli("ws", "show", name)
        assert after["status"] == after["desired_state"] == "stopped"
        assert after["generation"] == before["generation"]
        print(f"PASS {name} stopped proxy exit 3 stdout_bytes=0 still stopped")

    assert cli("ws", "show", "other")["status"] == "running"
    cli("ws", "stop", "other")
    assert_stopped("other", other["host_alias"])
    upgraded = cli("ws", "upgrade", "other")["workspace"]
    assert upgraded["status"] == "stopped"
    assert not Path(other["cert_path"]).exists()
    with child(
        *ssh, alias, "echo connected; exec sleep 60", env=env, stdout=sp.PIPE
    ) as session:
        assert select.select([session.stdout], [], [], 12)[0], "SSH did not connect"
        assert session.stdout.readline() == b"connected\n" and session.poll() is None
        start = time.monotonic()
        (tmp / "revoke").touch()
        wait_for((tmp / "revoked").exists)
        assert session.wait(timeout=5) == 255
        print(
            f"PASS live session dropped {(time.monotonic() - start):.3f}s after removal"
        )
    # Restore access only after the live session has actually terminated.
    (tmp / "restore").touch()
    wait_for((tmp / "restored").exists)
    assert_stopped("demo", alias)
    (tmp / "done").touch()
    assert fixture.wait(timeout=3) == 0


if __name__ == "__main__":
    run("cargo", "build", "--locked", "--workspace")
    built = run(
        "cargo",
        "test",
        "--locked",
        "-p",
        "agent-devbox-server",
        "--test",
        "container_api",
        "--no-run",
        "--message-format=json",
        stdout=sp.PIPE,
        text=True,
    )
    os.environ["CONTAINER_API"] = next(
        obj["executable"]
        for line in built.stdout.splitlines()
        if (obj := json.loads(line)).get("executable")
        and obj["target"]["name"] == "container_api"
    )
    with (
        tempfile.TemporaryDirectory(dir=ROOT / "target") as folder,
        ExitStack() as cleanup,
    ):
        exercise(Path(folder), cleanup)
