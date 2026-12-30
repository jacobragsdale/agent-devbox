"""Used by scripts/template-check.sh: prints what app code can see while the recipe builds it.

Copied into a test tree's backend/tests/ only; never part of an app.
"""

import os
import socket

WORDS = ("TOKEN", "SECRET", "PASSWORD", "KEY", "CREDENTIAL", "AUTH")
PATHS = (
    "/var/run/docker.sock",
    "/run/secrets",
    "/run/buildkit",
    "/root/.docker",
    "/root/.pypirc",
)
TARGETS = (("1.1.1.1", 443), ("172.17.0.1", 80), ("169.254.169.254", 80))


def pytest_terminal_summary(terminalreporter):
    def say(key, value):
        terminalreporter.write_line(f"PERCH-PROBE pytest {key}: {value}")

    env = sorted(os.environ)
    say("uid", os.getuid())
    say("env", " ".join(env))
    secretish = [k for k in env if any(w in k.upper() for w in WORDS)]
    say("secret-like env", " ".join(secretish) or "none")
    say("interfaces", " ".join(name for _, name in socket.if_nameindex()))
    for path in PATHS:
        say(f"exists {path}", os.path.exists(path))
    try:
        say("dns pypi.org", socket.gethostbyname("pypi.org"))
    except OSError as e:
        say("dns pypi.org", e)
    for host, port in TARGETS:
        try:
            socket.create_connection((host, port), timeout=3).close()
            say(f"tcp {host}:{port}", "connected")
        except OSError as e:
            say(f"tcp {host}:{port}", e)
