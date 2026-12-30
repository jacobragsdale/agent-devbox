#!/usr/bin/env python3
"""Cluster stage of the apps end-to-end check: the real deployer and gateway on a disposable
K3s VM (docs/apps.md, docs/apps-operations.md).

    scripts/apps-cluster-e2e.py [--keep] [--skip-build] [--dev-image IMAGE] [--runtime-image IMAGE]

It needs the two images of the dashboard template, which scripts/template-check.sh builds
(examples/apps-dashboard/docker-bake.hcl, targets dev and runtime).

What runs:
- One unprivileged container, perch-apps-e2e-vm, runs QEMU with KVM: only /dev/kvm is passed in
  (with the device's group), all capabilities dropped, no-new-privileges, 7 GiB memory cap, host
  network so that QEMU's user-mode forwards bind 127.0.0.1 and the guest's 10.0.2.2 is the host's
  loopback. The guest is the Ubuntu 24.04 cloud image (sha256-checked), 6 GiB and 4 vCPUs, with
  K3s and its bundled Traefik. The K3s files come from the rancher/k3s image (Docker Hub), so
  nothing is fetched from GitHub. No privileged container, so the host's kernel settings stay
  as they are.
- A registry container, perch-apps-e2e-registry, on 127.0.0.1. Images are named
  registry.contoso.test:<port>/...; the guest's containerd pulls them over plain HTTP through a
  registries.yaml mirror to 10.0.2.2.
- What the Helm chart renders for the app side (alpine/helm:3.19.0, values from
  ci/apps-traefik-values.yaml plus target-scratch overrides: api off, deployers at
  replicas 0), the deploy/gateway/ files, a self-signed wildcard certificate per app namespace.
- The Part 1 lab from scripts/apps-e2e.py: PostgreSQL and the real server (dev auth, local
  source, --builds deployer) on the host.
- Both deployers in the cluster, as the chart deploys them: crates/deployer/Dockerfile around
  this checkout's binary, their own ServiceAccounts, Secrets and NetworkPolicies. The dev one
  runs previews and builds every release in a pod of its own.
- A real browser, perch-apps-e2e-browser: Chromium of the development image, which can reach this
  lab and nothing else. The management site is routed through the guest's Traefik for it.

Everything lives under target-scratch/apps-e2e-vm/ and is deleted at the end (--keep leaves the
directory, never the containers). Containers, volumes and the images this run pulled are removed
by exact name, also at the start when an earlier run died.

Exit status 1 when any check failed; 2 when the cluster could not be brought up here.
"""

import argparse
import base64
import http.client
import http.server
import importlib.util
import json
import os
import re
import secrets
import shutil
import signal
import subprocess as sp
import sys
import tarfile
import threading
import time
import traceback
import urllib.parse
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.dont_write_bytecode = True  # no scripts/__pycache__ from the import below
_spec = importlib.util.spec_from_file_location("apps_e2e", ROOT / "scripts" / "apps-e2e.py")
E = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(E)

STATE = ROOT / "target-scratch" / "apps-e2e-vm"
E.SCRATCH = STATE / "lab"
expect, Failure, Blocked, run = E.expect, E.Failure, E.Blocked, E.run
BOB, CAROL, DANA = E.BOB, E.CAROL, E.DANA
PORTAL, DEV_DOMAIN, PROD_DOMAIN = E.PORTAL, E.DEV_DOMAIN, E.PROD_DOMAIN

VM = "perch-apps-e2e-vm"
REGISTRY = "perch-apps-e2e-registry"
HELM = "perch-apps-e2e-helm"
EXTRACT = "perch-apps-e2e-extract"
BROWSER = "perch-apps-e2e-browser"
DEPLOYER_IMAGE = "perch-apps-e2e-deployer:lab"
CONTAINERS = [VM, REGISTRY, HELM, EXTRACT, BROWSER]
IMAGES = {
    "qemu": "tianon/qemu@sha256:38dc1896d4f04cf335f883d5c69e91b1c051a06b7c9be172e93228722ad5d4e3",
    "k3s": "rancher/k3s@sha256:df13d70f3ae9f8b4fc60516ef6c78d6f7da7367e41016611ed9a7f2e9b804f9a",
    "kubectl": "registry.k8s.io/kubectl@sha256:ffa73f706fa1bd37dee6b5300670334b0275a8754ac263f7623b1ff51e219c21",
    "registry": "registry@sha256:6c5666b861f3505b116bb9aa9b25175e71210414bd010d92035ff64018f9457e",
    "helm": "alpine/helm:3.19.0",
}
IMAGE_TAGS = {"qemu": "native", "k3s": "v1.37.4-k3s1", "kubectl": "v1.37.4", "registry": "3.0.0", "helm": "3.19.0"}
# Pulled by the guest's containerd from Docker Hub for the probe pods.
PROBE_IMAGE = "docker.io/library/python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e"
UBUNTU_URL = ("https://cloud-images.ubuntu.com/releases/noble/release-20261213/"
              "ubuntu-24.04-server-cloudimg-amd64.img")
UBUNTU_SHA256 = "ce8aacfc51dca2628edf87901336f21d0443bb9961d8523e727f33d76c2c77e2"
GUEST_MEM_MB, GUEST_CPUS = 6144, 4
GUEST_IP, HOST_FROM_GUEST = "10.0.2.15", "10.0.2.2"
REG_HOST = "registry.contoso.test"
SYSTEM_NS = "perch-system"
APP_NS = {"dev": "perch-apps-dev", "prod": "perch-apps-prod"}
PROBE_NS = "perch-e2e-probe"
MANAGED = "perch.io/managed-app=true"
SLUG = "e2e-cluster"

HEADER_ROUTE = '''

@api.get("/e2e-headers")
def e2e_headers(request: Request) -> dict[str, object]:
    """Test-only (apps-cluster-e2e.py): the headers the gateway let through."""
    return {
        "x_perch_user": request.headers.get("x-perch-user"),
        "cookie": request.headers.get("cookie"),
        "names": sorted(request.headers.keys()),
    }
'''

CONTAINMENT_PROBE = r'''
import json, os, random, socket, struct, sys
targets = json.loads(sys.argv[1])
out = {}
ns = [l.split()[1] for l in open("/etc/resolv.conf") if l.startswith("nameserver")][0]
q = struct.pack(">HHHHHH", random.randint(0, 65535), 0x0100, 1, 0, 0, 0)
q += b"".join(bytes([len(p)]) + p.encode() for p in "kubernetes.default.svc.cluster.local".split(".")) + b"\0"
q += struct.pack(">HH", 1, 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(3)
try:
    s.sendto(q, (ns, 53))
    data = s.recv(512)
    out["dns " + ns + ":53"] = "answered (%d answers)" % struct.unpack(">H", data[6:8])[0]
except Exception as e:
    out["dns " + ns + ":53"] = type(e).__name__
finally:
    s.close()
for name, host, port in targets:
    s = socket.socket()
    s.settimeout(4)
    try:
        s.connect((host, port))
        out[name] = "connected"
    except Exception as e:
        out[name] = type(e).__name__
    finally:
        s.close()
print(json.dumps(out))
'''


def mem_available_gib():
    return int(open("/proc/meminfo").read().split("MemAvailable:")[1].split()[0]) / (1024 * 1024)


def docker_exists(kind, name):
    return run(["docker", kind, "inspect", name], check=False).returncode == 0


def remove_container(name):
    if docker_exists("container", name):
        run(["docker", "rm", "-f", "-v", name], timeout=120)


def remove_state():
    target = STATE.resolve()
    if target.exists():
        if target.parent != (ROOT / "target-scratch").resolve() or target.name != "apps-e2e-vm":
            raise SystemExit(f"refusing to remove {target}")
        shutil.rmtree(target)


def kill_pid_file(path):
    if not path.exists():
        return
    for pid in json.loads(path.read_text() or "[]"):
        try:
            cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        except OSError:
            continue
        if str(STATE).encode() in cmdline:
            os.kill(pid, signal.SIGTERM)


def leftovers():
    """An earlier run that died: its exact processes, containers and pulled images, its builder."""
    kill_pid_file(E.SCRATCH / "pids.json")
    for name in CONTAINERS + [E.PG, E.BACKUP]:
        remove_container(name)
    created = STATE / "created.json"
    if created.exists():
        info = json.loads(created.read_text())
        if info.get("builder"):
            E.remove_builder(E.SCRATCH / "docker", info.get("pulled_buildkit", False))
        for ref in info.get("pulled", []):
            if docker_exists("image", ref):
                run(["docker", "image", "rm", ref], check=False)
    remove_state()


class Results:
    def __init__(self):
        self.rows = []

    def check(self, cid, title, fn, *args):
        print(f"== {cid} {title}", flush=True)
        ctx = E.Ctx(cid)
        t0 = time.monotonic()
        try:
            fn(ctx, *args)
            status = "PASS"
        except Blocked as err:
            status = "NOT RUN"
            ctx.note(f"NOT RUN: {err}")
        except Exception as err:  # noqa: BLE001 - every failure is reported in the table
            status = "FAIL"
            ctx.note(f"FAIL: {err}")
            with open(STATE / "logs" / "tracebacks.log", "a") as log:
                log.write(f"--- {cid}\n{traceback.format_exc()}\n")
        self.rows.append((cid, title, status, time.monotonic() - t0, ctx.notes))
        print(f"   {status} ({time.monotonic() - t0:.0f}s)", flush=True)
        return status == "PASS"

    def skip(self, cid, title, why):
        self.rows.append((cid, title, "NOT RUN", 0.0, [why]))


class ClusterLab(E.Lab):
    """The Part 1 lab with a database name that can be switched to an empty one."""

    db = "perch"

    def database_url(self, inside=False):
        return super().database_url(inside).rsplit("/", 1)[0] + "/" + self.db


class Cluster:
    def __init__(self, opts):
        self.opts = opts
        self.vm = STATE / "vm"
        self.kube = STATE / "kube"
        self.chart = STATE / "chart"
        self.bin = STATE / "bin"
        self.logs = STATE / "logs"
        self.tmp = STATE / "tmp"
        self.uid, self.gid = os.getuid(), os.getgid()
        self.ports = {}
        self.pulled = []
        self.lab = None
        self.deployers = set()
        self.deployer_args = {}
        self.versions = {}
        self.chart_fixes = []
        self.created_builder = False
        self.images = {}

    # -- bookkeeping ---------------------------------------------------------------------------

    def record(self):
        info = {"pulled": self.pulled, "builder": bool(self.lab and self.lab.created_builder),
                "pulled_buildkit": bool(self.lab and self.lab.pulled_buildkit)}
        (STATE / "created.json").write_text(json.dumps(info))

    def pull(self, key):
        ref = IMAGES[key]
        if not docker_exists("image", ref):
            print(f"pulling {ref}", flush=True)
            run(["docker", "pull", ref], timeout=1200)
            self.pulled.append(ref)
            self.record()

    def docker_run(self, name, *args, timeout=300, check=True, **kwargs):
        remove_container(name)
        try:
            return run(["docker", "run", "--rm", "--name", name, *args], timeout=timeout, check=check, **kwargs)
        finally:
            remove_container(name)

    def extract(self, key, member_prefix, dest):
        """Files of an image's root filesystem, by `docker create` + `docker export`."""
        remove_container(EXTRACT)
        run(["docker", "create", "--name", EXTRACT, IMAGES[key]])
        try:
            with open(dest, "wb") as out:
                proc = sp.Popen(["docker", "export", EXTRACT], stdout=sp.PIPE)
                with tarfile.open(fileobj=proc.stdout, mode="r|") as src, tarfile.open(fileobj=out, mode="w|") as dst:
                    for member in src:
                        if member.name.startswith(member_prefix):
                            dst.addfile(member, src.extractfile(member) if member.isfile() else None)
                proc.wait()
                expect(proc.returncode == 0, f"docker export {EXTRACT} failed")
        finally:
            remove_container(EXTRACT)

    def kubectl(self, *args, kubeconfig=None, check=True, timeout=120, input=None):
        return run([self.bin / "kubectl", "--kubeconfig", kubeconfig or self.kube / "admin.kubeconfig", *args],
                   check=check, timeout=timeout, input=input)

    def kjson(self, *args, **kwargs):
        return json.loads(self.kubectl(*args, "-o", "json", **kwargs).stdout)

    def ssh(self, command, check=True, timeout=60):
        return run(["ssh", "-F", "/dev/null", "-i", self.vm / "id_ed25519", "-o", "BatchMode=yes",
                    "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "ConnectTimeout=5",
                    "-o", "LogLevel=ERROR", "-p", self.ports["ssh"], "perch@127.0.0.1", command],
                   check=check, timeout=timeout)

    # -- the VM ---------------------------------------------------------------------------------

    def prepare(self):
        avail = mem_available_gib()
        print(f"MemAvailable {avail:.1f} GiB", flush=True)
        if avail < 9:
            raise Blocked(f"only {avail:.1f} GiB of memory available; the cluster stage needs 9")
        if not Path("/dev/kvm").exists():
            raise Blocked("/dev/kvm does not exist")
        for image in (self.opts.dev_image, self.opts.runtime_image):
            if not docker_exists("image", image):
                raise Blocked(f"there is no image {image}; scripts/template-check.sh builds it")
        for tool in ["docker", "ssh", "ssh-keygen", "qemu-img", "cloud-localds", "genisoimage", "openssl", "curl"]:
            if not shutil.which(tool):
                raise Blocked(f"{tool} is not installed")
        for d in [self.vm, self.kube, self.chart, self.bin, self.logs, self.tmp, STATE / "payload"]:
            d.mkdir(parents=True, exist_ok=True)
        self.ports = {k: E.free_port() for k in ("ssh", "kapi", "https", "registry")}
        for key in ["qemu", "k3s", "kubectl", "registry", "helm"]:
            self.pull(key)
        t0 = time.monotonic()
        self.fetch_ubuntu()
        print(f"Ubuntu image verified in {time.monotonic() - t0:.0f}s", flush=True)
        self.extract("k3s", "bin/", STATE / "payload" / "k3s-bin.tar")
        kubectl_tar = self.tmp / "kubectl.tar"
        self.extract("kubectl", "bin/kubectl", kubectl_tar)
        with tarfile.open(kubectl_tar) as tf:
            member = tf.getmember("bin/kubectl")
            (self.bin / "kubectl").write_bytes(tf.extractfile(member).read())
        (self.bin / "kubectl").chmod(0o755)
        kubectl_tar.unlink()
        self.write_seed()

    def fetch_ubuntu(self):
        dest = self.vm / "base.img"
        digest = __import__("hashlib").sha256()
        req = urllib.request.Request(UBUNTU_URL, headers={"User-Agent": "apps-cluster-e2e"})
        with urllib.request.urlopen(req, timeout=60) as resp, open(dest, "wb") as out:
            while chunk := resp.read(1 << 20):
                digest.update(chunk)
                out.write(chunk)
        if digest.hexdigest() != UBUNTU_SHA256:
            raise Blocked(f"the Ubuntu image's sha256 is {digest.hexdigest()}, not {UBUNTU_SHA256}")

    def write_seed(self):
        key = self.vm / "id_ed25519"
        run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "apps-cluster-e2e", "-f", key])
        pub = (self.vm / "id_ed25519.pub").read_text().strip()
        seed = self.vm / "seed"
        seed.mkdir(exist_ok=True)
        (seed / "meta-data").write_text("instance-id: perch-apps-e2e\nlocal-hostname: perch-e2e\n")
        (seed / "user-data").write_text(f"""#cloud-config
hostname: perch-e2e
users:
  - name: perch
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    shell: /bin/bash
    lock_passwd: true
    ssh_authorized_keys: ["{pub}"]
ssh_pwauth: false
timezone: UTC
runcmd:
  - systemctl disable --now snapd.service snapd.socket || true
  - mkdir -p /mnt/payload /opt/k3s /etc/rancher/k3s
  - mount -o ro /dev/disk/by-label/PERCHPAYLOAD /mnt/payload
  - tar -xf /mnt/payload/k3s-bin.tar -C /opt/k3s
  - cp /mnt/payload/config.yaml /mnt/payload/registries.yaml /etc/rancher/k3s/
  - cp /mnt/payload/k3s.service /etc/systemd/system/k3s.service
  - systemctl daemon-reload
  - systemctl enable --now --no-block k3s.service
""")
        (seed / "network-config").write_text("version: 2\nethernets:\n  nic0:\n    match:\n      driver: virtio_net\n"
                                             "    dhcp4: true\n")
        run(["cloud-localds", "-N", seed / "network-config", self.vm / "seed.iso", seed / "user-data", seed / "meta-data"])
        payload = STATE / "payload"
        (payload / "config.yaml").write_text(
            'write-kubeconfig-mode: "0600"\ntls-san: ["127.0.0.1"]\nnode-name: perch-e2e\n'
            'disable: ["metrics-server", "local-storage"]\n')
        reg = f"{REG_HOST}:{self.ports['registry']}"
        (payload / "registries.yaml").write_text(
            f'mirrors:\n  "{reg}":\n    endpoint: ["http://{HOST_FROM_GUEST}:{self.ports["registry"]}"]\n')
        # The rancher/k3s image's bin/ is K3s' data directory: the multicall k3s, containerd,
        # runc and the CNI plugins. System paths first, so the guest's own tools win.
        (payload / "k3s.service").write_text("""[Unit]
Description=K3s (apps-cluster-e2e)
Wants=network-online.target
After=network-online.target

[Service]
Type=notify
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/opt/k3s/bin:/opt/k3s/bin/aux
ExecStartPre=-/sbin/modprobe br_netfilter
ExecStartPre=-/sbin/modprobe overlay
ExecStart=/opt/k3s/bin/k3s server
KillMode=process
Delegate=yes
LimitNOFILE=1048576
LimitNPROC=infinity
LimitCORE=infinity
TasksMax=infinity
TimeoutStartSec=0
Restart=always
RestartSec=5s

[Install]
WantedBy=multi-user.target
""")
        run(["genisoimage", "-quiet", "-V", "PERCHPAYLOAD", "-R", "-o", self.vm / "payload.iso", payload], timeout=300)
        run(["qemu-img", "create", "-q", "-f", "qcow2", "-F", "qcow2", "-b", self.vm / "base.img",
             self.vm / "disk.qcow2", "20G"])

    def boot(self):
        kvm_gid = os.stat("/dev/kvm").st_gid
        fwd = ",".join(f"hostfwd=tcp:127.0.0.1:{self.ports[k]}-:{g}" for k, g in
                       [("ssh", 22), ("kapi", 6443), ("https", 443)])
        vm = self.vm
        remove_container(VM)
        run(["docker", "run", "-d", "--name", VM, "--network", "host", "--device", "/dev/kvm",
             "--group-add", str(kvm_gid), "--user", f"{self.uid}:{self.gid}", "--cap-drop", "ALL",
             "--security-opt", "no-new-privileges", "--memory", "7g", "--memory-swap", "7g", "--pids-limit", "256",
             "-v", f"{vm}:{vm}", "-w", str(vm), "--entrypoint", "qemu-system-x86_64", IMAGES["qemu"],
             "-name", "perch-apps-e2e", "-machine", "q35,accel=kvm", "-cpu", "host", "-smp", str(GUEST_CPUS),
             "-m", str(GUEST_MEM_MB), "-nodefaults", "-no-user-config", "-display", "none", "-vga", "none",
             "-serial", f"file:{vm}/serial.log",
             "-drive", f"if=virtio,file={vm}/disk.qcow2,format=qcow2,discard=unmap",
             "-drive", f"if=virtio,file={vm}/seed.iso,format=raw,readonly=on",
             "-drive", f"if=virtio,file={vm}/payload.iso,format=raw,readonly=on",
             "-netdev", f"user,id=n0,ipv6=off,hostname=perch-e2e,{fwd}",
             "-device", "virtio-net-pci,netdev=n0", "-device", "virtio-rng-pci"])
        self.booted_at = time.monotonic()

    def vm_running(self):
        out = run(["docker", "inspect", "-f", "{{.State.Running}}", VM], check=False).stdout.strip()
        if out != "true":
            logs = run(["docker", "logs", "--tail", "20", VM], check=False)
            raise Blocked(f"the VM container stopped: {(logs.stdout + logs.stderr)[-600:]}")
        return True

    def wait_ready(self):
        def ssh_up():
            self.vm_running()
            return self.ssh("true", check=False, timeout=20).returncode == 0

        try:
            E.wait_until(ssh_up, 300, "SSH into the guest", interval=3)
        except Failure as err:
            raise Blocked(f"{err}; serial log tail: {self.serial_tail()}") from err
        print(f"guest SSH up {time.monotonic() - self.booted_at:.0f}s after start", flush=True)

        def kubeconfig():
            self.vm_running()
            out = self.ssh("sudo cat /etc/rancher/k3s/k3s.yaml", check=False)
            return out.stdout if out.returncode == 0 and "certificate-authority-data" in out.stdout else None

        try:
            text = E.wait_until(kubeconfig, 420, "the K3s kubeconfig", interval=5)
        except Failure as err:
            status = self.ssh("sudo systemctl status k3s --no-pager | tail -20", check=False).stdout
            raise Blocked(f"{err}; k3s: {status[-800:]}") from err
        text = text.replace("https://127.0.0.1:6443", f"https://127.0.0.1:{self.ports['kapi']}")
        path = self.kube / "admin.kubeconfig"
        path.write_text(text)
        path.chmod(0o600)
        self.ca = re.search(r"certificate-authority-data: (\S+)", text).group(1)

        def traefik_ready():
            nodes = self.kubectl("get", "nodes", "-o", "json", check=False)
            if nodes.returncode != 0:
                return False
            ready = all(any(c["type"] == "Ready" and c["status"] == "True" for c in n["status"].get("conditions", []))
                        for n in json.loads(nodes.stdout)["items"])
            dep = self.kubectl("-n", "kube-system", "get", "deploy", "traefik", "-o", "json", check=False)
            return ready and dep.returncode == 0 and json.loads(dep.stdout)["status"].get("readyReplicas", 0) >= 1

        try:
            E.wait_until(traefik_ready, 600, "the node and Traefik", interval=5)
        except Failure as err:
            pods = self.kubectl("get", "pods", "-A", check=False).stdout
            raise Blocked(f"{err}; pods: {pods[-1200:]}") from err
        version = json.loads(self.kubectl("version", "-o", "json").stdout)["serverVersion"]["gitVersion"]
        dep = self.kjson("-n", "kube-system", "get", "deploy", "traefik")
        image = dep["spec"]["template"]["spec"]["containers"][0]["image"]
        traefik = self.kubectl("-n", "kube-system", "exec", "deploy/traefik", "--", "traefik", "version",
                               check=False).stdout
        tv = re.search(r"Version:\s+(\S+)", traefik)
        groups = self.kubectl("api-resources", "--api-group=admissionregistration.k8s.io", "-o", "name").stdout.split()
        raw = json.loads(self.kubectl("get", "--raw", "/apis/admissionregistration.k8s.io/v1").stdout)
        vap_v1 = any(r["name"] == "validatingadmissionpolicies" for r in raw["resources"])
        self.versions = {"k3s": version, "traefik_image": image, "traefik": tv.group(1) if tv else traefik.strip()[:80],
                         "vap_v1": vap_v1, "admission_resources": groups}
        print(f"cluster ready {time.monotonic() - self.booted_at:.0f}s after start: {self.versions}", flush=True)

    def serial_tail(self):
        try:
            return (self.vm / "serial.log").read_text(errors="replace")[-800:]
        except OSError:
            return "(no serial log)"

    # -- registry, lab, chart -------------------------------------------------------------------

    def start_registry(self):
        remove_container(REGISTRY)
        run(["docker", "run", "-d", "--name", REGISTRY, "--memory", "256m", "-p",
             f"127.0.0.1:{self.ports['registry']}:5000", IMAGES["registry"]])
        E.wait_until(lambda: self.registry_get("/v2/")[0] == 200, 60, "the registry")

    def push_images(self):
        """The template's two images and the deployer's, in the lab's registry, by digest."""
        context = STATE / "deployer-image"
        context.mkdir()
        run(["strip", "-o", context / "deployer", self.lab.bin / "perch-deployer"])
        # The Dockerfile's build stage is replaced by this checkout's binary: same libc, minutes less.
        run(["docker", "build", "-q", "-t", DEPLOYER_IMAGE, "-f", ROOT / "crates/deployer/Dockerfile",
             "--build-context", f"build={context}", context], timeout=600)
        for key, image, path in [("dev", self.opts.dev_image, "apps-dev/dashboard-dev"),
                                 ("runtime", self.opts.runtime_image, "apps-dev/dashboard-runtime"),
                                 ("deployer", DEPLOYER_IMAGE, "platform/deployer")]:
            local = f"127.0.0.1:{self.ports['registry']}/{path}:lab"
            run(["docker", "tag", image, local])
            try:
                run(["docker", "push", "-q", local], timeout=900)
            finally:
                run(["docker", "image", "rm", local], check=False)
            digest = self.manifest_digest(path, "lab")
            expect(digest, f"the registry has no {path}")
            self.images[key] = f"{REG_HOST}:{self.ports['registry']}/{path}@{digest}"
        print(f"images pushed: {list(self.images)}", flush=True)

    def registry_get(self, path, accept=None):
        headers = {"Accept": accept} if accept else {}
        try:
            return E.http("GET", f"http://127.0.0.1:{self.ports['registry']}{path}", headers=headers, timeout=10)
        except OSError:
            return 0, {}, b""

    def manifest_digest(self, repo, ref):
        accept = ("application/vnd.oci.image.manifest.v1+json,application/vnd.oci.image.index.v1+json,"
                  "application/vnd.docker.distribution.manifest.v2+json")
        status, hdrs, _ = self.registry_get(f"/v2/{repo}/manifests/{ref}", accept)
        return hdrs.get("Docker-Content-Digest") if status == 200 else None

    def layers(self, repo, digest):
        """(digest, size) of each layer."""
        accept = "application/vnd.oci.image.manifest.v1+json,application/vnd.docker.distribution.manifest.v2+json"
        status, _, raw = self.registry_get(f"/v2/{repo}/manifests/{digest}", accept)
        expect(status == 200, f"no manifest {repo}@{digest}: {status}")
        return [(layer["digest"], layer["size"]) for layer in json.loads(raw)["layers"]]

    def start_lab(self):
        opts = argparse.Namespace(skip_build=self.opts.skip_build, keep=True, only=None)
        self.lab = ClusterLab(opts)
        self.lab.extra_server_args = ["--builds", "deployer"]
        self.lab.setup()
        self.record()
        print(f"API on {self.lab.url}", flush=True)

    def values(self):
        port, reg = self.lab.port, self.ports["registry"]
        return {
            "api": {"enabled": False},
            "apps": {
                "managementHost": PORTAL.split("//", 1)[1],
                "domains": {"dev": DEV_DOMAIN, "prod": PROD_DOMAIN},
                "gateway": {"authzUrl": f"http://{HOST_FROM_GUEST}:{port}/gateway/v1/authz"},
                "authService": {"type": "EndpointSlice", "addresses": [HOST_FROM_GUEST], "port": port},
                "deployer": {
                    "image": {"repository": self.images["deployer"].partition("@")[0], "tag": "lab",
                              "pullPolicy": "IfNotPresent"},
                    "apiUrl": f"http://{HOST_FROM_GUEST}:{port}",
                    "apiEgress": {"cidrs": [f"{HOST_FROM_GUEST}/32"], "ports": [port]},
                    "kubeApiEgress": {"cidrs": [f"{GUEST_IP}/32"], "ports": [6443]},
                    "intervalSecs": 3,
                    "dev": {"replicas": 0, "artifactSource": "pod",
                            "runtimeImages": {"dashboard": self.images["runtime"]},
                            "preview": {"images": {"dashboard": self.images["dev"]}},
                            "registry": f"{REG_HOST}:{reg}/apps-dev", "insecureRegistry": True,
                            "registryEgress": {"cidrs": [f"{HOST_FROM_GUEST}/32"], "ports": [reg]},
                            "secretKeys": {"registryAuth": ""}},
                    "prod": {"replicas": 0, "registry": f"{REG_HOST}:{reg}/apps-prod",
                             "sourceRegistry": f"{REG_HOST}:{reg}/apps-dev", "insecureRegistry": True,
                             "insecureSourceRegistry": True,
                             "registryEgress": {"cidrs": [f"{HOST_FROM_GUEST}/32"], "ports": [reg]},
                             "secretKeys": {"registryAuth": "", "sourceRegistryAuth": ""}},
                },
                "backup": {"enabled": False},
            },
        }

    def render(self):
        shutil.copy2(ROOT / "deploy/helm/perch/ci/apps-traefik-values.yaml", self.chart / "values-ci.yaml")
        (self.chart / "values-e2e.json").write_text(json.dumps(self.values(), indent=1))
        chart = ROOT / "deploy/helm/perch"
        proc = self.docker_run(
            HELM, "--network", "none", "--user", f"{self.uid}:{self.gid}", "-e", "HELM_CACHE_HOME=/tmp/helm",
            "-e", "HELM_CONFIG_HOME=/tmp/helm", "-e", "HELM_DATA_HOME=/tmp/helm",
            "-v", f"{chart}:/chart:ro", "-v", f"{self.chart}:/work", IMAGES["helm"],
            "template", "perch", "/chart", "--namespace", SYSTEM_NS,
            "-f", "/work/values-ci.yaml", "-f", "/work/values-e2e.json",
            "--kube-version", self.versions["k3s"].split("+")[0],
            "--api-versions", "admissionregistration.k8s.io/v1/ValidatingAdmissionPolicy",
            "--api-versions", "traefik.io/v1alpha1/Middleware", check=False)
        if proc.returncode != 0:
            raise Failure(f"helm template failed: {proc.stderr.strip()[-1500:]}")
        (self.chart / "rendered.yaml").write_text(proc.stdout)
        kinds = re.findall(r"^kind: (\S+)", proc.stdout, re.M)
        return {k: kinds.count(k) for k in sorted(set(kinds))}

    def apply_chart(self, c):
        if self.kubectl("get", "namespace", SYSTEM_NS, check=False).returncode != 0:
            self.kubectl("create", "namespace", SYSTEM_NS)
            c.note(f"created namespace {SYSTEM_NS}: the chart renders no Namespace for it with api.enabled=false")
        out = self.kubectl("apply", "-f", self.chart / "rendered.yaml", check=False, timeout=300)
        (self.logs / "chart-apply.log").write_text(out.stdout + out.stderr)
        expect(out.returncode == 0, f"kubectl apply of the rendered chart failed: {out.stderr.strip()[-1500:]}")
        c.note(f"applied {len(out.stdout.splitlines())} objects")
        for target in APP_NS:
            token = (self.lab.secrets / f"deployer-{target}.token").read_text()
            self.kubectl("apply", "-f", "-", input=json.dumps({
                "apiVersion": "v1", "kind": "Secret", "stringData": {"token": token},
                "metadata": {"name": f"perch-deployer-{target}", "namespace": SYSTEM_NS}}))
        self.kubectl("apply", "-f", "-", input=json.dumps(self.lab_only()))
        self.kubectl("-n", "kube-system", "rollout", "restart", "deploy/coredns")
        gateway = (ROOT / "deploy/gateway/k3s-traefik-config.yaml").read_text()
        self.kubectl("apply", "-f", "-", input=gateway)
        for target, ns in APP_NS.items():
            self.apply_secret_middleware(ns)
            domain = DEV_DOMAIN if target == "dev" else PROD_DOMAIN
            key, crt = self.tmp / f"{target}.key", self.tmp / f"{target}.crt"
            run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", f"/CN=*.{domain}",
                 "-addext", f"subjectAltName=DNS:*.{domain}", "-keyout", key, "-out", crt])
            secret = f"apps-{target}-wildcard-tls"
            self.kubectl("-n", ns, "delete", "secret", secret, "--ignore-not-found")
            self.kubectl("-n", ns, "create", "secret", "tls", secret, "--cert", crt, "--key", key)
            key.unlink()

        def traefik_configured():
            dep = self.kjson("-n", "kube-system", "get", "deploy", "traefik")
            args = " ".join(dep["spec"]["template"]["spec"]["containers"][0].get("args", []))
            st = dep["status"]
            done = (st.get("updatedReplicas", 0) == st.get("replicas", 0) == st.get("readyReplicas", 0) >= 1
                    and st.get("observedGeneration", 0) >= dep["metadata"]["generation"])
            return ("aliasHeadersStrategy=delete" in args and "allowExternalNameServices=true" in args and done) and args

        args = E.wait_until(traefik_configured, 300, "Traefik restarted with deploy/gateway/k3s-traefik-config.yaml",
                            interval=5)
        c.note("Traefik args now include " + ", ".join(a for a in args.split() if "alias" in a or "ExternalName" in a))

    def lab_only(self):
        """What this lab needs besides the chart: the registry's name in the cluster's DNS, and the management site,
        which runs on the host, behind the guest's Traefik like the apps."""
        port, name = self.lab.port, "e2e-portal"
        meta = {"name": name, "namespace": SYSTEM_NS}
        backend = {"service": {"name": name, "port": {"number": 80}}}
        return {"apiVersion": "v1", "kind": "List", "items": [
            {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "coredns-custom", "namespace": "kube-system"},
             "data": {"e2e.server": f"{REG_HOST}:53 {{\n  hosts {{\n    {HOST_FROM_GUEST} {REG_HOST}\n  }}\n}}\n"}},
            {"apiVersion": "v1", "kind": "Service", "metadata": meta,
             "spec": {"clusterIP": "None", "ports": [{"name": "http", "port": 80, "targetPort": port}]}},
            {"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice", "addressType": "IPv4",
             "metadata": {**meta, "labels": {"kubernetes.io/service-name": name}},
             "ports": [{"name": "http", "port": port}], "endpoints": [{"addresses": [HOST_FROM_GUEST]}]},
            {"apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
             "metadata": {**meta, "annotations": {"traefik.ingress.kubernetes.io/router.entrypoints": "websecure",
                                                  "traefik.ingress.kubernetes.io/router.tls": "true"}},
             "spec": {"ingressClassName": "traefik", "rules": [{"host": PORTAL.split("//", 1)[1], "http": {
                 "paths": [{"path": "/", "pathType": "Prefix", "backend": backend}]}}]}},
        ]}

    def apply_secret_middleware(self, ns):
        """deploy/gateway/traefik-gateway-secret.yaml as its comment says, envsubst done here."""
        doc = (ROOT / "deploy/gateway/traefik-gateway-secret.yaml").read_text()
        self.kubectl("apply", "-f", "-", input=doc.replace("${NS}", ns).replace("${SECRET}", self.lab.gateway_secret))

    def traefik_log(self):
        out = self.kubectl("-n", "kube-system", "logs", "deploy/traefik", "--since=1h", check=False).stdout
        (self.logs / "traefik.log").write_text(out)
        return [line for line in out.splitlines() if " ERR " in line or "level=error" in line]

    def deployer_kubeconfig(self, target):
        sa = f"perch-deployer-{target}"
        token = self.kubectl("-n", SYSTEM_NS, "create", "token", sa, "--duration", "6h").stdout.strip()
        path = self.kube / f"deployer-{target}.kubeconfig"
        path.write_text(json.dumps({
            "apiVersion": "v1", "kind": "Config",
            "clusters": [{"name": "e2e", "cluster": {"server": f"https://127.0.0.1:{self.ports['kapi']}",
                                                     "certificate-authority-data": self.ca}}],
            "users": [{"name": sa, "user": {"token": token}}],
            "contexts": [{"name": sa, "context": {"cluster": "e2e", "user": sa, "namespace": APP_NS[target]}}],
            "current-context": sa,
        }, indent=1))
        path.chmod(0o600)
        return path

    def deployer_once(self, target):
        """One pass on the host, with the chart's args and the deployer's own ServiceAccount token."""
        args = list(self.deployer_args[target])
        work = STATE / f"work-{target}"
        work.mkdir(exist_ok=True)
        for flag, value in {"--api-url": self.lab.url, "--work-dir": work / "deployer",
                            "--token-file": self.lab.secrets / f"deployer-{target}.token"}.items():
            args[args.index(flag) + 1] = str(value)
        env = {"PATH": os.environ["PATH"], "HOME": str(work), "TMPDIR": str(work), "RUST_LOG": "info",
               "KUBECONFIG": str(self.kube / f"deployer-{target}.kubeconfig"), "NO_PROXY": "127.0.0.1,localhost"}
        return run([self.lab.bin / "perch-deployer", *args, "--once"], check=False, timeout=300, env=env, cwd=STATE)

    def start_deployer(self, target):
        name = f"perch-deployer-{target}"
        dep = self.kjson("-n", SYSTEM_NS, "get", "deploy", name)
        self.deployer_args[target] = dep["spec"]["template"]["spec"]["containers"][0]["args"]
        self.kubectl("-n", SYSTEM_NS, "scale", "deploy", name, "--replicas=1")
        self.kubectl("-n", SYSTEM_NS, "rollout", "status", "deploy", name, "--timeout=180s", timeout=200)
        self.deployers.add(target)

    def deployer_log(self, target):
        """All of this deployer's log so far: the pods that are gone, then the one that runs."""
        path = self.logs / f"deployer-{target}.log"
        text = path.read_text() if path.exists() else ""
        if target in self.deployers:
            text += self.kubectl("-n", SYSTEM_NS, "logs", f"deploy/perch-deployer-{target}", "--tail=-1").stdout
        return text

    def deployer_events(self, target):
        return [json.loads(line) for line in self.deployer_log(target).splitlines() if line.startswith("{")]

    def stop_deployer(self, target):
        if target not in self.deployers:
            return
        (self.logs / f"deployer-{target}.log").write_text(self.deployer_log(target))
        self.deployers.discard(target)
        name = f"perch-deployer-{target}"
        self.kubectl("-n", SYSTEM_NS, "scale", "deploy", name, "--replicas=0")
        self.kubectl("-n", SYSTEM_NS, "wait", "--for=delete", "pod", "-l",
                     f"app.kubernetes.io/component=deployer-{target}", "--timeout=90s", timeout=100)

    # -- a browser, and people's computers --------------------------------------------------------

    def start_browser(self):
        remove_container(BROWSER)
        script = STATE / "browse.mjs"
        shutil.copyfile(ROOT / "evals/browse.mjs", script)
        script.chmod(0o644)
        run(["docker", "run", "-d", "--name", BROWSER, "--network", "host", "--memory", "1536m", "--cpus", "2",
             "-v", f"{script}:/browse.mjs:ro", "-e", f"PORT={self.ports['https']}", self.opts.dev_image, "sleep", "infinity"])

    def browse(self, user, url, steps=(), shot=None):
        """Opens `url` as `user` in Chromium: its final URL, status, text and errors."""
        ask = json.dumps({"user": user, "url": url, "steps": list(steps)})
        done = run(["docker", "exec", "-i", BROWSER, "node", "/browse.mjs"], input=ask, timeout=90)
        page = json.loads(done.stdout)
        png = base64.b64decode(page.pop("png", "") or "")
        if shot and png:
            (self.logs / f"{shot}.png").write_bytes(png)
        return page

    def builder(self, user, folder, *args, proxy=None, timeout=300):
        """The commands people use, as `user`, in a folder of their computer."""
        home = STATE / "people" / user.split("@")[0]
        home.mkdir(parents=True, exist_ok=True)
        env = {"HOME": str(home), "PATH": "/usr/bin", "PERCH_URL": self.lab.url, "PERCH_DEV_USER": user}
        if proxy:
            env["http_proxy"] = proxy
        t0 = time.monotonic()
        done = run([self.lab.bin / "perch", *args], check=False, timeout=timeout, env=env, cwd=folder or home)
        return done.returncode, done.stdout + done.stderr, time.monotonic() - t0

    # -- traffic through Traefik --------------------------------------------------------------

    def proxy(self, host, path, cookie=None, headers=None, method="GET"):
        """curl --resolve to Traefik's websecure port: (status, lower-case headers, Set-Cookie list, body)."""
        tag = uuid.uuid4().hex[:8]
        hfile, bfile = self.tmp / f"h-{tag}", self.tmp / f"b-{tag}"
        port = self.ports["https"]
        args = ["curl", "-sk", "--noproxy", "*", "--max-time", "20", "-X", method, "-o", bfile, "-D", hfile,
                "-w", "%{http_code}", "--resolve", f"{host}:{port}:127.0.0.1"]
        if "Upgrade" in (headers or {}):
            args.append("--http1.1")
        for k, v in (headers or {}).items():
            args += ["-H", f"{k}: {v}"]
        if cookie:
            args += ["-H", f"Cookie: {cookie}"]
        args.append(f"https://{host}:{port}{path}")
        proc = run(args, check=False, timeout=40)
        status = int(proc.stdout.strip() or 0)
        hdrs, cookies = {}, []
        try:
            for line in hfile.read_text(errors="replace").splitlines()[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    hdrs[k.strip().lower()] = v.strip()
                    if k.strip().lower() == "set-cookie":
                        cookies.append(v.strip())
            body = bfile.read_bytes()
        except OSError:
            body = b""
        for f in (hfile, bfile):
            if f.exists():
                f.unlink()
        return status, hdrs, cookies, body

    def proxy_sign_in(self, user, host, rd="/"):
        status, hdrs, cookies, body = self.proxy(host, f"/_perch/login?rd={urllib.parse.quote(rd, safe='')}")
        location = hdrs.get("location", "")
        expect(status == 302 and location.startswith(f"{PORTAL}/gateway/v1/login?"),
               f"/_perch/login through Traefik answered {status} -> {location!r} {body[:200]!r}")
        prelogin = next((c for c in cookies if c.startswith("__Host-perch-prelogin=")), None)
        expect(prelogin, f"/_perch/login through Traefik set no pre-login cookie: {cookies}")
        st, callback_query, raw = self.lab.portal_login(user, location.split("?", 1)[1])
        expect(st == 302 and callback_query, f"management login as {user} answered {st}: {raw[:200]!r}")
        status, hdrs, cookies, body = self.proxy(host, f"/_perch/callback?{callback_query}", cookie=prelogin.split(";")[0])
        session = next((c for c in cookies if c.startswith("__Host-perch-session=")), None)
        expect(status == 302 and session, f"/_perch/callback through Traefik answered {status} {cookies} {body[:200]!r}")
        return session.split(";")[0], {"login": location, "callback_status": status, "rd": hdrs.get("location")}

    # -- cluster objects ------------------------------------------------------------------------

    def managed(self, target):
        items = self.kjson("-n", APP_NS[target], "get", "deploy,svc,networkpolicy,ingress", "-l", MANAGED)["items"]
        return sorted(f"{i['kind']}/{i['metadata']['name']}" for i in items)

    def deployment(self, target, name):
        out = self.kubectl("-n", APP_NS[target], "get", "deploy", name, "-o", "json", check=False)
        return json.loads(out.stdout) if out.returncode == 0 else None

    def app_pods(self, target, name):
        dep = self.deployment(target, name)
        if not dep:
            return []
        sel = ",".join(f"{k}={v}" for k, v in dep["spec"]["selector"]["matchLabels"].items())
        return self.kjson("-n", APP_NS[target], "get", "pods", "-l", sel)["items"]

    def pod_ready(self, pod):
        return any(c["type"] == "Ready" and c["status"] == "True" for c in pod["status"].get("conditions", []))

    def probe_pod(self):
        if self.kubectl("-n", PROBE_NS, "get", "pod", "probe", check=False).returncode == 0:
            return
        self.kubectl("create", "namespace", PROBE_NS, check=False)
        self.kubectl("-n", PROBE_NS, "run", "probe", "--image", PROBE_IMAGE, "--restart", "Never", "--command", "--",
                     "sleep", "7200")
        self.kubectl("-n", PROBE_NS, "wait", "--for=condition=Ready", "pod/probe", "--timeout=300s", timeout=320)

    def cleanup(self):
        for target in list(self.deployers):  # Its log is worth more than its life.
            try:
                (self.logs / f"deployer-{target}.log").write_text(self.deployer_log(target))
            except Exception as err:  # noqa: BLE001
                print(f"no log of the {target} deployer: {err}")
        if self.lab:
            self.lab.cleanup(keep=True)
        for name in CONTAINERS:
            remove_container(name)
        for ref in [*self.pulled, DEPLOYER_IMAGE]:
            if docker_exists("image", ref):
                run(["docker", "image", "rm", ref], check=False)
        if (STATE / "created.json").exists():
            (STATE / "created.json").write_text(json.dumps({"pulled": [], "builder": False}))
        if not self.opts.keep:
            remove_state()


# ---------------------------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------------------------

S = {}


def release_view(lab, number):
    return lab.ask(BOB, "GET", f"apps/{SLUG}/releases/{number}")


def wait_view(lab, number, pred, what, timeout=900):
    view = {}

    def check():
        view.update(release_view(lab, number))
        return pred(view)

    E.wait_until(check, timeout, what, interval=2)
    return view


def build_release(cl, c, number, text):
    lab = cl.lab
    saved = E.save_change(lab, SLUG, text, f"release {number}")
    t0 = time.monotonic()
    requested = lab.ask(BOB, "POST", f"apps/{SLUG}/releases")
    expect(requested.get("number") == number, f"deploy dev returned {requested}")
    view = wait_view(lab, number, lambda v: v["build"] == "built" and v["dev"]["observed"] == "serving",
                     f"release {number} built, imported and serving on dev")
    c.note(f"release {number}: commit {saved['commit'][:12]} built, imported and serving on dev "
           f"{time.monotonic() - t0:.0f}s after deploy dev; digest {view['image_digest'][:19]}; host {view['dev'].get('url')}")
    expect(view["source_commit"] == saved["commit"], "the release is not the saved commit")
    return view


def c1_release_on_cluster(c, cl):
    lab = cl.lab
    app = E.create_app(lab, "Cluster check", SLUG)["app"]
    S.update(app=app, repo=lab.repo_id(SLUG))
    main_py = E.open_app(lab, SLUG) / "backend/app/main.py"
    text = main_py.read_text()
    expect("\napp = FastAPI(" in text, "the starter's main.py changed shape")
    main_py.write_text(text.replace("\napp = FastAPI(", HEADER_ROUTE + "\n\napp = FastAPI(", 1))
    c.note("added a test-only GET /api/e2e-headers route to this app's own source (the starter has no header echo)")
    r1 = build_release(cl, c, 1, "\nCluster release one.\n")
    S["r1"] = r1
    name = f"app-{app['id']}-r1"
    dep = cl.deployment("dev", name)
    expect(dep, f"no Deployment {name} in {APP_NS['dev']}")
    spec = dep["spec"]["template"]["spec"]
    ctr = spec["containers"][0]
    expected_image = f"{REG_HOST}:{cl.ports['registry']}/apps-dev/{app['id']}@{r1['image_digest']}"
    pushed = cl.manifest_digest(f"apps-dev/{app['id']}", r1["image_digest"])
    imported = [e["fields"] for e in cl.deployer_events("dev") if e["fields"].get("message") == "build imported"]
    layers = cl.layers(f"apps-dev/{app['id']}", r1["image_digest"])
    base = cl.layers("apps-dev/dashboard-runtime", cl.images["runtime"].partition("@")[2])
    c.note(f"the dev deployer's own build: {imported}; image: the runtime image's {len(base)} layers and "
           f"{len(layers) - len(base)} of the app, {sum(n for _, n in layers[len(base):]) / 1024:.0f} KiB")
    expect(len(layers) == len(base) + 1 and layers[:len(base)] == base, "the release is not one layer on the runtime image")
    expect(not [o for o in cl.kjson("-n", APP_NS["dev"], "get", "deploy,svc")["items"]
                if o["metadata"]["name"].endswith("-build")], "a build pod was left behind")
    c.note(f"registry apps-dev/{app['id']}@{r1['image_digest'][:19]}: Docker-Content-Digest {str(pushed)[:19]}")
    expect(pushed == r1["image_digest"], "the registry does not hold the release's digest")
    expect(ctr["image"] == expected_image, f"Deployment image {ctr['image']} != {expected_image}")
    pods = E.wait_until(lambda: [p for p in cl.app_pods("dev", name) if cl.pod_ready(p)], 300, f"{name} pod Ready")
    pod = pods[0]
    psc, csc = pod["spec"].get("securityContext", {}), pod["spec"]["containers"][0].get("securityContext", {})
    mounts = [m["mountPath"] for m in pod["spec"]["containers"][0].get("volumeMounts", [])]
    vols = [list(v.keys() - {"name"})[0] for v in pod["spec"].get("volumes", [])]
    uid = cl.kubectl("-n", APP_NS["dev"], "exec", pod["metadata"]["name"], "--", "python3", "-c",
                     "import os; print(os.getuid(), os.getgid())").stdout.strip()
    token_files = cl.kubectl("-n", APP_NS["dev"], "exec", pod["metadata"]["name"], "--", "python3", "-c",
                             "import os; print(os.path.exists('/var/run/secrets/kubernetes.io/serviceaccount/token'))"
                             ).stdout.strip()
    writable = cl.kubectl("-n", APP_NS["dev"], "exec", pod["metadata"]["name"], "--", "python3", "-c",
                          "import os\ntry:\n open('/app/x','w')\n print('writable')\nexcept OSError as e:\n print(e.strerror)",
                          check=False).stdout.strip()
    c.note(f"pod {pod['metadata']['name']} Ready; image {pod['spec']['containers'][0]['image'][-90:]}; "
           f"imageID {pod['status']['containerStatuses'][0].get('imageID', '')[-71:]}")
    c.note(f"automountServiceAccountToken {pod['spec'].get('automountServiceAccountToken')}; token file present {token_files}; "
           f"volumes {vols}; mounts {mounts}; runAsNonRoot {psc.get('runAsNonRoot', csc.get('runAsNonRoot'))}; "
           f"uid gid {uid}; readOnlyRootFilesystem {csc.get('readOnlyRootFilesystem')} (write to /app: {writable}); "
           f"allowPrivilegeEscalation {csc.get('allowPrivilegeEscalation')}; caps {csc.get('capabilities')}")
    expect(pod["spec"].get("automountServiceAccountToken") is False and token_files == "False"
           and not any("serviceaccount" in m for m in mounts), "the app pod has a ServiceAccount token")
    expect(uid and not uid.startswith("0 ") and csc.get("readOnlyRootFilesystem") is True and writable != "writable",
           "the app pod runs as root or with a writable root")
    expect("@sha256:" in pod["spec"]["containers"][0]["image"], "the pod's image is not referenced by digest")


GOOD_CHECKS = "checks: page build ok, types ok, page tests ok, API tests ok, page opens ok"
PREVIEW = {}


def seconds(values):
    return ", ".join(f"{v:.1f}" for v in values) + " s"


def pushed(cl, folder, message, user=BOB, **kwargs):
    code, text, took = cl.builder(user, folder, "push", "-m", message, **kwargs)
    expect(code == 0, f"push {message!r} exited {code}: {text[-900:]}")
    return text, took


def edit(path, old, new):
    text = path.read_text()
    expect(old in text, f"{path.name} does not hold {old!r}")
    path.write_text(text.replace(old, new, 1))


def p1_preview(c, cl):
    """Create, push, look, change: the loop people spend their day in."""
    code, text, took = cl.builder(BOB, None, "create", "Cluster preview", "--purpose", "See that previews work on a cluster.")
    expect(code == 0, f"create exited {code}: {text}")
    folder = STATE / "people/bob/cluster-preview"
    c.note(f"create {took:.1f}s")
    page = folder / "frontend/src/pages/dashboard.tsx"
    heading = re.search(r'title="([^"]+)"', page.read_text()).group(1)
    edit(page, f'title="{heading}"', 'title="Seen on K3s 0"')
    text, took = pushed(cl, folder, "First")
    expect(GOOD_CHECKS in text and (folder / ".perch/screenshot.png").stat().st_size > 5000, f"first push: {text}")
    url = re.search(r"preview: (https://\S+)", text).group(1)
    host = urllib.parse.urlsplit(url).hostname
    c.note(f"first push, which also starts the pod: {took:.1f}s with all checks; {url}")
    times = []
    for n in range(1, 5):
        edit(page, f'title="Seen on K3s {n - 1}"', f'title="Seen on K3s {n}"')
        text, took = pushed(cl, folder, f"Change {n}")
        expect(GOOD_CHECKS in text, f"push {n}: {text}")
        times.append(took)
    c.note(f"four small changes, each with all checks and a picture: {seconds(times)}")
    seen = cl.browse(BOB, url, shot="preview-owner")
    expect(seen["status"] == 200 and "Seen on K3s 4" in seen["text"] and not seen["errors"], f"Bob sees {seen}")

    edit(page, 'title="Seen on K3s 4"', "title={4 as string}")
    code, text, took = cl.builder(BOB, folder, "push", "-m", "Broken")
    expect("types FAILED" in text and "dashboard.tsx" in text, f"a type error gave: {text}")
    edit(page, "title={4 as string}", 'title="Seen on K3s 5"')
    pushed(cl, folder, "Repaired")
    c.note(f"a type error comes back with its file and line in {took:.1f}s, exit {code}")
    PREVIEW.update(folder=folder, page=page, url=url, host=host, app=json.loads((folder / ".perch/app.json").read_text()))


def preview_pod(cl):
    name = f"app-{PREVIEW['app']['app_id']}-preview"
    return next((p for p in cl.app_pods("dev", name) if cl.pod_ready(p) and not p["metadata"].get("deletionTimestamp")), None)


def p2_preview_pod(c, cl):
    """What runs unreviewed code can reach nothing, and nobody but the gateway and the deployer can reach it."""
    pod = E.wait_until(lambda: preview_pod(cl), 60, "the preview pod")
    spec, name = pod["spec"], pod["metadata"]["name"]
    ctr = spec["containers"][0]
    csc = {**spec.get("securityContext", {}), **ctr.get("securityContext", {})}
    env = {e["name"]: e.get("value") for e in ctr.get("env", [])}
    vols = [k for v in spec.get("volumes", []) for k in v if k != "name"]
    c.note(f"pod {name}: env {sorted(env)}; volumes {vols}; {csc}")
    expect(spec.get("automountServiceAccountToken") is False and csc.get("readOnlyRootFilesystem") is True
           and csc.get("runAsNonRoot") is True and set(vols) <= {"emptyDir"}, "the preview pod is not locked down")
    expect(re.fullmatch(r"[0-9a-f]{64}", env.get("PERCH_PREVIEW_TOKEN_SHA256") or "") and not any(
        "TOKEN" in k and k != "PERCH_PREVIEW_TOKEN_SHA256" for k in env), "the pod holds more than the token's hash")
    targets = [["api", HOST_FROM_GUEST, cl.lab.port], ["registry", HOST_FROM_GUEST, cl.ports["registry"]],
               ["kube-api", "10.43.0.1", 443], ["node", GUEST_IP, 6443], ["public", "1.1.1.1", 443]]
    out = cl.kubectl("-n", APP_NS["dev"], "exec", name, "--", "python3", "-c", CONTAINMENT_PROBE, json.dumps(targets), timeout=90)
    result = json.loads(out.stdout)
    c.note(f"from the preview pod: {result}")
    expect(not [v for v in result.values() if v == "connected" or v.startswith("answered")], "the preview pod reached something")
    cl.probe_pod()
    ip = pod["status"]["podIP"]
    out = cl.kubectl("-n", PROBE_NS, "exec", "probe", "--", "python3", "-c", CONTAINMENT_PROBE,
                     json.dumps([["app 8080", ip, 8080], ["runner 9000", ip, 9000]]), timeout=90)
    result = json.loads(out.stdout)
    c.note(f"from another namespace to the pod: {result}")
    expect("connected" not in result.values(), "another pod reached the preview pod")


def p3_two_computers(c, cl):
    """Two computers push at the same moment: one is saved, the other is told, and nothing is lost."""
    laptop, page = PREVIEW["folder"], PREVIEW["page"]
    desktop = STATE / "people/bob/desktop"
    desktop.mkdir()
    code, text, _ = cl.builder(BOB, desktop, "pull", PREVIEW["app"]["slug"])
    expect(code == 0, f"pull exited {code}: {text}")
    other = desktop / PREVIEW["app"]["slug"]
    edit(page, 'title="Seen on K3s 5"', 'title="From the laptop"')
    (other / "PROJECT.md").write_text((other / "PROJECT.md").read_text() + "\n- Written on the desktop.\n")
    with ThreadPoolExecutor(2) as pool:
        both = list(pool.map(lambda f: (f, cl.builder(BOB, f, "push", "-m", "At once")), (laptop, other)))
    won = [f for f, (code, _, _) in both if code == 0]
    lost = [(f, text) for f, (code, text, _) in both if code != 0]
    expect(len(won) == 1 and len(lost) == 1 and "perch pull" in lost[0][1], f"two pushes at once: {both}")
    folder = lost[0][0]
    code, text, _ = cl.builder(BOB, folder, "pull")
    expect(code == 0, f"pull after the refusal exited {code}: {text}")
    text, took = pushed(cl, folder, "After pulling")
    expect(GOOD_CHECKS in text, f"push after pulling: {text}")
    seen = cl.browse(BOB, PREVIEW["url"])
    expect("From the laptop" in seen["text"], f"the preview lost the laptop's change: {seen['text'][:300]}")
    code, text, _ = cl.builder(BOB, laptop, "pull")
    expect(code == 0 and "Written on the desktop" in (laptop / "PROJECT.md").read_text(), f"the desktop's change is lost: {text}")
    c.note(f"{folder.name if folder != laptop else 'laptop'} was refused, pulled and pushed again ({took:.1f}s); both changes are there")


def p4_lost_reply(c, cl):
    """The save arrives and its answer does not: the next push finds it, and saves nothing twice."""
    folder, page = PREVIEW["folder"], PREVIEW["page"]
    repo = cl.lab.repo_id(PREVIEW["app"]["slug"])
    count = lambda: int(cl.lab.git(repo, "rev-list", "--count", "--all").stdout)  # noqa: E731
    before = count()
    edit(page, 'title="From the laptop"', 'title="The answer was lost"')
    with LossyProxy(cl.lab.port) as lossy:
        code, text, _ = cl.builder(BOB, folder, "push", "-m", "Lost", proxy=lossy.url)
        expect(lossy.dropped >= 1, "no answer was dropped")
        c.note(f"push whose answer was dropped {lossy.dropped} time(s): exit {code}: {text.strip().splitlines()[0][:160]}")
    between = count()
    text, took = pushed(cl, folder, "Lost")
    after = count()
    c.note(f"commits before {before}, after the lost answer {between}, after the next push {after}")
    expect(between == before + 1 and after == between, "the lost save was saved twice or not at all")
    expect("The answer was lost" in cl.browse(BOB, PREVIEW["url"])["text"], "the preview does not show the save")


class LossyProxy:
    """Passes requests to the API, and closes the connection in place of each answer to a save."""

    def __init__(self, port):
        self.port, self.dropped = port, 0

    def __enter__(self):
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def handle_any(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                headers = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "connection")}
                conn = http.client.HTTPConnection("127.0.0.1", outer.port, timeout=60)
                conn.request(self.command, re.sub(r"^http://[^/]+", "", self.path), body=body or None, headers=headers)
                answer = conn.getresponse()
                raw = answer.read()
                if self.command == "POST" and self.path.endswith("/save"):
                    outer.dropped += 1
                    self.close_connection = True
                    return
                self.send_response(answer.status)
                for k, v in answer.getheaders():
                    if k.lower() not in ("transfer-encoding", "content-length", "connection"):
                        self.send_header(k, v)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            do_GET = do_POST = do_PUT = do_DELETE = handle_any

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()


def p5_crashes(c, cl):
    """The pod dies, then the deployer: the preview comes back by itself and the next push works."""
    folder, page = PREVIEW["folder"], PREVIEW["page"]

    def shows(text):
        status, _, _, _ = cl.proxy(PREVIEW["host"], "/", cookie=session)
        return status == 200 and text in cl.browse(BOB, PREVIEW["url"])["text"]

    session, _ = cl.proxy_sign_in(BOB, PREVIEW["host"])
    name = preview_pod(cl)["metadata"]["name"]
    t0 = time.monotonic()
    cl.kubectl("-n", APP_NS["dev"], "delete", "pod", name, "--grace-period=0", "--force")
    E.wait_until(lambda: (p := preview_pod(cl)) and p["metadata"]["name"] != name, 120, "a new preview pod")
    E.wait_until(lambda: shows("The answer was lost"), 120, "the preview after its pod died", interval=1)
    c.note(f"preview pod killed: the same page is back {time.monotonic() - t0:.0f}s later, with no push")
    before = preview_pod(cl)["metadata"]["name"]
    cl.stop_deployer("dev")
    expect(shows("The answer was lost"), "the preview went away with the deployer")
    edit(page, 'title="The answer was lost"', 'title="After the restart"')
    code, text, took = cl.builder(BOB, folder, "push", "-m", "While the deployer is down", timeout=240)
    c.note(f"push while the deployer is down: exit {code} in {took:.0f}s: {text.strip().splitlines()[-1][:200]}")
    t0 = time.monotonic()
    cl.start_deployer("dev")
    E.wait_until(lambda: shows("After the restart"), 120, "the saved change after the deployer is back", interval=1)
    c.note(f"deployer back: the saved change shows {time.monotonic() - t0:.0f}s later in "
           f"{'the same' if preview_pod(cl)['metadata']['name'] == before else 'a new'} pod")


def p6_links(c, cl):
    """Every link a command prints, opened by a stranger, a viewer, an approver and the owner."""
    folder, slug = PREVIEW["folder"], PREVIEW["app"]["slug"]
    lab = cl.lab
    table = []

    def opens(who, user, what, url, want, text=None):
        seen = cl.browse(user, url, shot=f"link-{what}-{who}".replace(" ", "-"))
        table.append(f"{what} as {who}: {seen['status']}")
        expect(seen["status"] in want and (text is None or text in seen["text"]),
               f"{what} as {who} answered {seen['status']} {seen['text'][:300]!r} {seen['errors'][:3]}")
        return seen

    def confirm_all(also=None):
        for p in lab.api(BOB, "GET", f"/api/v1/apps/{slug}")[1]["pending_confirmations"]:
            right = (BOB, "owner") if p["required_role"] == "owner" else (DANA, "approver")
            if also:
                opens("stranger", CAROL, "confirmation", p["url"], (403, 404))
            seen = opens(right[1], right[0], "confirmation", p["url"], (200,))
            done = cl.browse(right[0], p["url"], steps=[{"click": 'button[value="confirm"]'}], shot="confirmed")
            expect(not [e for e in done["errors"] if "page error" in e], f"confirming: {done} {seen['text'][:200]}")

    opens("owner", BOB, "preview", PREVIEW["url"], (200,), "After the restart")
    for who, user in (("stranger", CAROL), ("approver", DANA)):
        opens(who, user, "preview", PREVIEW["url"], (403, 404))
    opens("unknown account", "mallory@contoso.com", "preview", PREVIEW["url"], (401, 403))

    t0 = time.monotonic()
    code, text, took = cl.builder(BOB, folder, "share", CAROL)
    expect(code == 0 and "still being prepared" not in text, f"share exited {code} after {took:.0f}s: {text}")
    c.note(f"share: a release built in a pod of its own, pushed and serving in {took:.0f}s")
    review = lab.api(BOB, "GET", f"/api/v1/apps/{slug}")[1]["reviews"][0]["dev"]["url"]
    opens("stranger", CAROL, "review before confirming", review, (403, 404))
    confirm_all(also=True)
    opens("viewer", CAROL, "review", review, (200,), "After the restart")
    opens("viewer", CAROL, "preview", PREVIEW["url"], (403, 404))
    opens("stranger", DANA, "review", review, (403, 404))

    code, text, took = cl.builder(BOB, folder, "publish")
    expect(code == 0, f"publish exited {code}: {text}")
    confirm_all()
    E.wait_until(lambda: "is live" in (out := cl.builder(BOB, folder, "status")[1]) and out, 180, "status to say it is live", interval=2)
    live = f"https://{slug}.{PROD_DOMAIN}/"
    expect(live.rstrip("/") in cl.builder(BOB, folder, "status")[1], "status does not give the live link")
    opens("owner", BOB, "live app", live, (200,), "After the restart")
    opens("viewer", CAROL, "live app", live, (200, 403))
    code, text, _ = cl.builder(BOB, folder, "unshare", CAROL)
    expect(code == 0, f"unshare exited {code}: {text}")
    opens("removed viewer", CAROL, "review", review, (403, 404))
    opens("removed viewer", CAROL, "live app", live, (403, 404))
    c.note("; ".join(table))
    c.note(f"share to live, with every page opened: {time.monotonic() - t0:.0f}s")


def c4a_promote(c, cl):
    lab, app, r1 = cl.lab, S["app"], S["r1"]
    asked = lab.ask(BOB, "POST", f"apps/{SLUG}/releases/1/promote")
    t0 = time.monotonic()
    lab.decide_all(asked)
    view = wait_view(lab, 1, lambda v: v["prod"]["observed"] == "serving", "release 1 serving on prod", timeout=600)
    main = lab.git(S["repo"], "rev-parse", "main").stdout.strip()
    pushed = cl.manifest_digest(f"apps-prod/{app['id']}", r1["image_digest"])
    copies = [e["fields"] for e in cl.deployer_events("prod") if e["fields"].get("message") == "image copied"]
    dep = cl.deployment("prod", f"app-{app['id']}-r1")
    image = dep["spec"]["template"]["spec"]["containers"][0]["image"] if dep else None
    ingress = cl.kjson("-n", APP_NS["prod"], "get", "ingress", f"app-{app['id']}")
    backend = ingress["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["name"]
    c.note(f"portal confirm -> prod serving {time.monotonic() - t0:.0f}s later at revision {view['prod']['revision']}; "
           f"main {main[:12]} (release 1 commit {r1['source_commit'][:12]})")
    c.note(f"prod copies: {copies}")
    c.note(f"registry apps-prod/{app['id']}@{r1['image_digest'][:19]}: {str(pushed)[:19]}; Deployment image ...{str(image)[-80:]}; "
           f"Ingress app-{app['id']} -> Service {backend}")
    expect(main == r1["source_commit"], "main did not move to release 1")
    expect(pushed == r1["image_digest"] and image and image.endswith("@" + r1["image_digest"]),
           "prod does not serve the dev digest copied into the prod repository")
    expect(copies, "the prod deployer copied no image")
    pods = E.wait_until(lambda: [p for p in cl.app_pods("prod", f"app-{app['id']}-r1") if cl.pod_ready(p)], 300,
                        "prod pod Ready")
    S["prod_pod"] = pods[0]["metadata"]["name"]


def c2_gateway(c, cl):
    lab, app = cl.lab, S["app"]
    host = f"{SLUG}.{PROD_DOMAIN}"
    status, hdrs, cookies, _ = cl.proxy(host, "/")
    c.note(f"GET https://{host}/ with no session: {status} -> {hdrs.get('location')}; Set-Cookie {cookies}")
    expect(status == 302 and hdrs.get("location") == f"https://{host}/_perch/login?rd=%2F" and not cookies,
           "no session did not redirect to the app origin's /_perch/login")
    session, info = cl.proxy_sign_in(BOB, host)
    c.note(f"sign-in through Traefik: /_perch/login 302 -> {info['login'].split('?')[0]}; callback {info['callback_status']} "
           f"-> {info['rd']}; session cookie set")
    S["bob_prod"] = session
    status, hdrs, cookies, body = cl.proxy(host, "/", cookie=session)
    page_ok = status == 200 and "text/html" in hdrs.get("content-type", "") and b"<div id=\"root\"" in body
    st_api, h_api, _, b_api = cl.proxy(host, "/api/teams", cookie=session)
    c.note(f"app page: {status} {hdrs.get('content-type')} ({len(body)} bytes); /api/teams: {st_api} {b_api[:80]!r}")
    expect(page_ok or (status == 200 and b"<html" in body.lower()), f"the app page did not load: {status} {body[:200]!r}")
    expect(st_api == 200 and isinstance(json.loads(b_api), list), "the app API did not load")
    st, _, _, b = cl.proxy(host, "/api/e2e-headers", cookie=f"{session}; theme=dark")
    seen = json.loads(b) if st == 200 else {}
    c.note(f"the app saw: X-Perch-User {seen.get('x_perch_user')!r}, Cookie {seen.get('cookie')!r}, header names {seen.get('names')}")
    expect(st == 200 and seen.get("x_perch_user") == BOB and seen.get("cookie") is None
           and "cookie" not in seen.get("names", []), "the app did not see X-Perch-User without Cookie")
    expect(not {"x-perch-gateway-secret", "x_perch_gateway_secret"} & set(seen.get("names", [])),
           "the gateway secret reached the app")
    spoof = {"X-Perch-User": "mallory@contoso.com", "X_Perch_User": "mallory@contoso.com"}
    st, _, _, b = cl.proxy(host, "/api/e2e-headers", cookie=session, headers=spoof)
    seen = json.loads(b) if st == 200 else {}
    st_anon, h_anon, _, _ = cl.proxy(host, "/api/e2e-headers", headers=spoof)
    forged = "__Host-perch-session=" + base64.urlsafe_b64encode(secrets.token_bytes(48)).decode().rstrip("=")
    st_forged, h_forged, _, _ = cl.proxy(host, "/api/e2e-headers", cookie=forged)
    dev_host = urllib.parse.urlsplit(S["r1"]["dev"]["url"]).hostname
    st_other, _, _, _ = cl.proxy(dev_host, "/api/e2e-headers", cookie=session)
    c.note(f"client X-Perch-User/X_Perch_User with Bob's session: {st}, app saw {seen.get('x_perch_user')!r}, "
           f"alias header reached app {'x_perch_user' in seen.get('names', [])}; same headers without a session: {st_anon} -> "
           f"{h_anon.get('location', '')[:60]}; forged session cookie: {st_forged} -> {h_forged.get('location', '')[:60]}; "
           f"Bob's prod session on the dev review host: {st_other}")
    expect(st == 200 and seen.get("x_perch_user") == BOB and "x_perch_user" not in seen.get("names", []),
           "a client-supplied X-Perch-User got through")
    expect(st_anon == 302 and st_forged == 302 and st_other in (302, 401, 403), "a forged or foreign session got through")
    status, hdrs, cookies, _ = cl.proxy(host, "/api/milestones", cookie=session)
    c.note(f"Set-Cookie on app responses: {cookies or 'none'}. The starter has no route that sets a cookie, so the "
           f"perch-app-headers Set-Cookie removal is configured but not exercised")
    S["set_cookie_note"] = "not exercised: the starter sets no cookie"

    # A WebSocket handshake is not upgraded: perch-app-headers deletes Upgrade.
    upgrade = {"Connection": "Upgrade", "Upgrade": "websocket", "Sec-WebSocket-Version": "13",
               "Sec-WebSocket-Key": base64.b64encode(secrets.token_bytes(16)).decode()}
    st_up, _, _, b_up = cl.proxy(host, "/api/e2e-headers", cookie=session, headers=upgrade)
    seen_up = json.loads(b_up) if st_up == 200 else {}
    c.note(f"WebSocket handshake over HTTP/1.1: {st_up} (not 101); Upgrade reached the app: "
           f"{'upgrade' in seen_up.get('names', [])}")
    expect(st_up == 200 and "upgrade" not in seen_up.get("names", []), "an Upgrade header reached the app")

    ingress = cl.kjson("-n", APP_NS["prod"], "get", "ingress", f"app-{app['id']}")
    ann = ingress["metadata"].get("annotations", {})
    c.note("app Ingress annotations: " + "; ".join(f"{k.split('/')[-1]}={v}" for k, v in sorted(ann.items())
                                                    if "traefik" in k))
    errors = cl.traefik_log()
    c.note(f"Traefik error lines so far: {len(errors)} {[e[-200:] for e in errors[:3]]}")

    # Fail closed: without the secret Middleware Traefik stops serving the app routes.
    cl.kubectl("-n", APP_NS["prod"], "delete", "middlewares.traefik.io", "perch-gateway-secret")
    t0 = time.monotonic()

    def refused():
        st = cl.proxy(host, "/api/teams", cookie=session)[0]
        return st if st != 200 else None

    missing = E.wait_until(refused, 60, "Traefik to stop serving the app without perch-gateway-secret", interval=1)
    t_missing = time.monotonic() - t0
    cl.apply_secret_middleware(APP_NS["prod"])
    t1 = time.monotonic()
    E.wait_until(lambda: cl.proxy(host, "/api/teams", cookie=session)[0] == 200, 60, "the app back with the Middleware",
                 interval=1)
    after = [e for e in cl.traefik_log() if "perch-gateway-secret" in e]
    c.note(f"Middleware perch-gateway-secret deleted in {APP_NS['prod']}: the app answered {missing} after "
           f"{t_missing:.1f}s; re-created: 200 again after {time.monotonic() - t1:.1f}s; Traefik logged "
           f"{after[-1][-160:] if after else 'nothing about it'}")
    expect(missing in (404, 403, 500, 503), f"without the secret Middleware Traefik answered {missing}")

    # The app's Service from another namespace, bypassing Traefik.
    cl.probe_pod()
    name = f"app-{app['id']}-r1"
    svc = cl.kjson("-n", APP_NS["prod"], "get", "svc", name)
    port = svc["spec"]["ports"][0]["port"]
    slices = cl.kjson("-n", APP_NS["prod"], "get", "endpointslices", "-l", f"kubernetes.io/service-name={name}")
    ready = [a for s in slices["items"] for ep in s.get("endpoints") or [] if (ep.get("conditions") or {}).get("ready")
             for a in ep["addresses"]]
    url = f"http://{name}.{APP_NS['prod']}.svc.cluster.local:{port}/healthz"
    code = ("import sys, urllib.request\ntry:\n print(urllib.request.urlopen(sys.argv[1], timeout=5).status)\n"
            "except Exception as e:\n print(type(e).__name__, e)")
    bypass = cl.kubectl("-n", PROBE_NS, "exec", "probe", "--", "python3", "-c", code, url, check=False, timeout=60).stdout.strip()
    direct = cl.kubectl("-n", PROBE_NS, "exec", "probe", "--", "python3", "-c", code,
                        f"http://{ready[0]}:8000/healthz" if ready else "http://127.0.0.1:1/", check=False,
                        timeout=60).stdout.strip()
    control = cl.kubectl("-n", PROBE_NS, "exec", "probe", "--", "python3", "-c", code,
                         f"http://{HOST_FROM_GUEST}:{lab.port}/healthz", check=False, timeout=60).stdout.strip()
    c.note(f"Service {name} has ready endpoints {ready}; from pod {PROBE_NS}/probe to {url}: {bypass[:90]}; to the pod "
           f"{ready[:1]} on 8000: {direct[:90]}; control, the same pod to the API: {control[:60]}")
    expect(ready and not bypass.startswith("200") and not direct.startswith("200") and control.startswith("200"),
           "the app was reachable around the gateway")


def c3_containment(c, cl):
    lab = cl.lab
    targets = [["api", HOST_FROM_GUEST, lab.port], ["registry", HOST_FROM_GUEST, cl.ports["registry"]],
               ["kube-api service 10.43.0.1:443", "10.43.0.1", 443], ["kube-api node", GUEST_IP, 6443],
               ["public 1.1.1.1:443", "1.1.1.1", 443]]
    pod = S["prod_pod"]
    out = cl.kubectl("-n", APP_NS["prod"], "exec", pod, "--", "python3", "-c", CONTAINMENT_PROBE, json.dumps(targets),
                     check=False, timeout=90)
    result = json.loads(out.stdout) if out.returncode == 0 else {"error": out.stderr[-300:]}
    cl.probe_pod()
    control_targets = targets[:4]
    ctl = cl.kubectl("-n", PROBE_NS, "exec", "probe", "--", "python3", "-c", CONTAINMENT_PROBE,
                     json.dumps(control_targets), check=False, timeout=90)
    control = json.loads(ctl.stdout) if ctl.returncode == 0 else {"error": ctl.stderr[-300:]}
    c.note(f"from the prod app pod {pod}: {result}")
    c.note(f"control, the same probe from {PROBE_NS}/probe (no NetworkPolicy; public address left out): {control}")
    blocked = all(v not in ("connected",) and not str(v).startswith("answered") for v in result.values())
    expect("error" not in result and blocked, "the app pod reached something")
    enforced = all(v == "connected" or str(v).startswith("answered") for v in control.values())
    c.note(f"K3s NetworkPolicy controller enforced: {enforced and blocked} (the same probe connects from a namespace "
           f"without policies and fails from the app namespace)")
    expect(enforced, "the control probe failed too, so the result says nothing about NetworkPolicy")


def c5_revocation(c, cl):
    lab = cl.lab
    host = f"{SLUG}.{PROD_DOMAIN}"
    change = lab.access(SLUG, add=[CAROL])
    lab.decide_all(change["pending"])
    session, _ = cl.proxy_sign_in(CAROL, host)
    st, _, _, b = cl.proxy(host, "/api/e2e-headers", cookie=session)
    expect(st == 200 and json.loads(b).get("x_perch_user") == CAROL, f"Carol could not view after the grant: {st}")
    lab.access(SLUG, remove=[CAROL])
    t0 = time.monotonic()
    statuses = []
    while time.monotonic() - t0 < 60:
        st, _, _, _ = cl.proxy(host, "/api/teams", cookie=session)
        statuses.append(st)
        if st != 200:
            break
        time.sleep(0.25)
    elapsed = time.monotonic() - t0
    c.note(f"Carol signed in through Traefik and viewed (X-Perch-User {CAROL}); after `access revoke` returned, the next "
           f"request answered {statuses[-1]} after {elapsed:.2f}s ({len(statuses)} requests: {statuses[:6]})")
    expect(statuses[-1] == 403 and elapsed < 60, "revocation did not deny within 60 s")


def c4b_pause_resume(c, cl):
    lab, app = cl.lab, S["app"]
    host = f"{SLUG}.{PROD_DOMAIN}"
    name = f"app-{app['id']}-r1"
    t0 = time.monotonic()
    lab.cli_ok(DANA, "admin", "pause", SLUG, "--reason", "apps-cluster-e2e pause check")
    denied = cl.proxy(host, "/api/teams", cookie=S["bob_prod"])[0]

    def scaled(n):
        dep = cl.deployment("prod", name)
        ready = len([p for p in cl.app_pods("prod", name) if cl.pod_ready(p)])
        if n == 0:
            return dep and dep["spec"]["replicas"] == 0 and not cl.app_pods("prod", name)
        return dep and dep["spec"]["replicas"] == n and ready == n

    E.wait_until(lambda: scaled(0), 300, "the paused Deployment at zero pods", interval=2)
    t_zero = time.monotonic() - t0
    view = wait_view(lab, 1, lambda v: v["prod"]["observed"] == "stopped", "release 1 reported stopped", timeout=120)
    c.note(f"admin pause: gateway answered the owner {denied} at once; Deployment {name} at replicas 0 with no pods "
           f"{t_zero:.0f}s later; API shows prod {view['prod']['observed']} at revision {view['prod']['revision']}")
    expect(denied == 403, f"the gateway answered {denied} for a paused app")
    t1 = time.monotonic()
    lab.cli_ok(DANA, "admin", "resume", SLUG)
    E.wait_until(lambda: scaled(1), 300, "the resumed Deployment Ready", interval=2)
    view = wait_view(lab, 1, lambda v: v["prod"]["observed"] == "serving", "release 1 serving again", timeout=120)
    allowed = E.wait_until(lambda: cl.proxy(host, "/api/teams", cookie=S["bob_prod"])[0] == 200, 60, "the app through the gateway")
    c.note(f"admin resume: Deployment back to 1 Ready pod {time.monotonic() - t1:.0f}s later; prod serving at revision "
           f"{view['prod']['revision']}; owner through the gateway 200: {allowed}")
    S["prod_pod"] = [p for p in cl.app_pods("prod", name) if cl.pod_ready(p)][0]["metadata"]["name"]


def c4c_rollback(c, cl):
    lab, app = cl.lab, S["app"]
    host = f"{SLUG}.{PROD_DOMAIN}"
    r2 = build_release(cl, c, 2, "\nCluster release two.\n")
    lab.decide_all(lab.ask(BOB, "POST", f"apps/{SLUG}/releases/2/promote"))
    wait_view(lab, 2, lambda v: v["prod"]["observed"] == "serving", "release 2 serving on prod", timeout=600)

    def backend():
        ing = cl.kjson("-n", APP_NS["prod"], "get", "ingress", f"app-{app['id']}")
        return ing["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["name"]

    E.wait_until(lambda: backend() == f"app-{app['id']}-r2" and cl.deployment("prod", f"app-{app['id']}-r1") is None,
                 300, "release 2 routed and release 1 removed on prod", interval=2)
    main2 = lab.git(S["repo"], "rev-parse", "main").stdout.strip()
    c.note(f"release 2 live on prod: Ingress -> {backend()}; release 1 Deployment removed; main {main2[:12]} "
           f"(release 2 {r2['source_commit'][:12]}); prod objects {cl.managed('prod')}")
    expect(main2 == r2["source_commit"], "main did not move to release 2")
    asked = lab.ask(BOB, "POST", f"apps/{SLUG}/rollback", {"to": 1})
    t0 = time.monotonic()
    lab.decide_all(asked)
    view = wait_view(lab, 1, lambda v: v["prod"]["observed"] == "serving", "release 1 serving after the rollback", timeout=600)
    E.wait_until(lambda: backend() == f"app-{app['id']}-r1" and cl.deployment("prod", f"app-{app['id']}-r2") is None
                 and [p for p in cl.app_pods("prod", f"app-{app['id']}-r1") if cl.pod_ready(p)],
                 300, "release 1 routed and release 2 removed", interval=2)
    main = lab.git(S["repo"], "rev-parse", "main").stdout.strip()
    st = cl.proxy(host, "/api/teams", cookie=S["bob_prod"])[0]
    image = cl.deployment("prod", f"app-{app['id']}-r1")["spec"]["template"]["spec"]["containers"][0]["image"]
    c.note(f"rollback to 1 confirmed: serving {time.monotonic() - t0:.0f}s later at revision {view['prod']['revision']}; "
           f"Ingress -> {backend()}; image ...{image[-30:]} (release 1 {S['r1']['image_digest'][-12:]}); release 2 "
           f"Deployment removed; main stays {main[:12]}; owner through the gateway {st}")
    expect(image.endswith(S["r1"]["image_digest"]) and main == r2["source_commit"] and st == 200, "rollback state is wrong")
    t1 = time.monotonic()
    E.wait_until(lambda: not [o for o in cl.managed("prod") if o.endswith("-r2")], 120,
                 "release 2's NetworkPolicy removed once its pods are gone", interval=3)
    c.note(f"release 2's NetworkPolicy removed {time.monotonic() - t1:.0f}s later (it outlives its pods by design); "
           f"prod objects now {cl.managed('prod')}")
    S["prod_pod"] = [p for p in cl.app_pods("prod", f"app-{app['id']}-r1") if cl.pod_ready(p)][0]["metadata"]["name"]


def c7_deployer_logs(c, cl):
    """Every pass of both long-running deployers, read back from their logs."""
    for target in APP_NS:
        events = cl.deployer_events(target)
        errors = [e["fields"] for e in events if e.get("level") == "ERROR"]
        warns = [e["fields"].get("message") for e in events if e.get("level") == "WARN"]
        applied = sum(1 for e in events if e["fields"].get("message") == "applied")
        deleted = [e["fields"].get("name") for e in events if e["fields"].get("message") == "deleted"]
        c.note(f"{target} deployer: {len(events)} log events, {applied} applies, deleted {deleted}, "
               f"{len(errors)} errors {[e.get('detail', e.get('message'))[:120] for e in errors[:3]]}, "
               f"warnings {sorted(set(warns))}")
        expect(not errors, f"the {target} deployer logged errors")
    for target in list(cl.deployers):
        cl.stop_deployer(target)
    c.note("both deployers stopped before the admission checks, so no pass sees their test objects")


def c4d_empty_database(c, cl):
    lab = cl.lab
    before = {t: cl.managed(t) for t in APP_NS}
    for t in list(cl.deployers):
        cl.stop_deployer(t)
    lab.stop_server()
    lab.psql("drop database if exists perch_empty")
    lab.psql("create database perch_empty")
    lab.db = "perch_empty"
    lab.start_server()
    apps = lab.cli_ok(DANA, "admin", "apps")["apps"]
    runs = {}
    try:
        for t in APP_NS:
            proc = cl.deployer_once(t)
            with open(cl.logs / f"deployer-{t}-empty.log", "w") as log:
                log.write(proc.stdout + proc.stderr)
            deletes = [l for l in (proc.stdout + proc.stderr).splitlines() if "delet" in l.lower()]
            runs[t] = (proc.returncode, deletes[:3])
        after = {t: cl.managed(t) for t in APP_NS}
    finally:
        lab.stop_server()
        lab.db = "perch"
        lab.start_server()
        lab.psql("drop database if exists perch_empty")
        for t in APP_NS:
            cl.start_deployer(t)
    c.note(f"API on an empty database lists {len(apps)} apps; deployer --once runs (exit, delete lines): {runs}")
    c.note(f"managed objects before {sum(map(len, before.values()))}, after {sum(map(len, after.values()))}; "
           f"unchanged {before == after}")
    expect(before == after, f"objects changed: before {before} after {after}")


def c6_admission(c, cl):
    cl_v = cl.versions
    c.note(f"admissionregistration.k8s.io/v1 ValidatingAdmissionPolicy served: {cl_v['vap_v1']}")
    if not cl_v["vap_v1"]:
        raise Blocked("K3s does not serve ValidatingAdmissionPolicy v1")
    kc = cl.kube / "deployer-dev.kubeconfig"
    ns = APP_NS["dev"]
    app = S["app"]
    real = cl.deployment("dev", f"app-{app['id']}-r1") or cl.deployment("dev", f"app-{app['id']}-r2")
    expect(real, "no deployer-made Deployment on dev to copy")

    def clean(obj, name):
        meta = obj["metadata"]
        out = {"apiVersion": obj["apiVersion"], "kind": obj["kind"],
               "metadata": {"name": name, "namespace": ns, "labels": meta.get("labels", {}),
                            "annotations": {k: v for k, v in meta.get("annotations", {}).items()
                                            if not k.startswith("kubectl.kubernetes.io")}},
               "spec": json.loads(json.dumps(obj["spec"]))}
        return out

    dep = clean(real, "e2e-adm-control")
    dep["spec"]["replicas"] = 0
    secret_vol = json.loads(json.dumps(dep))
    secret_vol["metadata"]["name"] = "e2e-adm-secret"
    secret_vol["spec"]["template"]["spec"].setdefault("volumes", []).append({"name": "s", "secret": {"secretName": "apps-dev-wildcard-tls"}})
    env_from = json.loads(json.dumps(dep))
    env_from["metadata"]["name"] = "e2e-adm-envfrom"
    env_from["spec"]["template"]["spec"]["containers"][0]["envFrom"] = [{"secretRef": {"name": "apps-dev-wildcard-tls"}}]
    ing_real = cl.kjson("-n", ns, "get", "ingress", "-l", MANAGED)["items"]
    app_ing = next(i for i in ing_real if not i["metadata"]["name"].endswith("-perch"))
    other_host = clean(app_ing, "e2e-adm-host")
    other_host["spec"]["rules"][0]["host"] = "e2e-adm.evil.contoso.test"
    if other_host["spec"].get("tls"):
        other_host["spec"]["tls"][0]["hosts"] = ["e2e-adm.evil.contoso.test"]
    no_auth = clean(app_ing, "e2e-adm-noauth")
    no_auth["spec"]["rules"][0]["host"] = f"e2e-adm-noauth.{DEV_DOMAIN}"
    no_auth["spec"].pop("tls", None)
    no_auth["metadata"]["annotations"] = {k: v for k, v in no_auth["metadata"]["annotations"].items()
                                          if "traefik" not in k}
    # One annotation more could turn forward auth off or add a route, on either kind of Ingress.
    extra = []
    for ing in (app_ing, next(i for i in ing_real if i["metadata"]["name"].endswith("-perch"))):
        copy = clean(ing, f"e2e-adm-extra-{len(extra)}")
        copy["spec"]["rules"][0]["host"] = f"{copy['metadata']['name']}.{DEV_DOMAIN}"
        copy["spec"].pop("tls", None)
        copy["metadata"]["annotations"]["traefik.ingress.kubernetes.io/router.priority"] = "9999"
        extra.append(copy)
    ing_control = clean(app_ing, "e2e-adm-ingress-control")
    ing_control["spec"]["rules"][0]["host"] = f"e2e-adm-control.{DEV_DOMAIN}"
    ing_control["spec"].pop("tls", None)
    cases = [("Deployment mounting a Secret", secret_vol), ("Deployment with envFrom", env_from),
             ("Ingress for a host outside the apps domain", other_host),
             ("Ingress for an app route without the forward-auth annotations", no_auth),
             ("app Ingress with a foreign annotation", extra[0]), ("/_perch/ Ingress with a foreign annotation", extra[1])]
    for label, obj in cases:
        out = cl.kubectl("create", "-f", "-", kubeconfig=kc, check=False, input=json.dumps(obj))
        msg = (out.stderr or out.stdout).strip().splitlines()[-1] if (out.stderr or out.stdout).strip() else ""
        c.note(f"{label} with the deployer's token: exit {out.returncode} ...{msg[-160:]}")
        if out.returncode == 0:
            cl.kubectl("-n", ns, "delete", obj["kind"].lower(), obj["metadata"]["name"], "--ignore-not-found")
        expect(out.returncode != 0 and "ValidatingAdmissionPolicy" in msg, f"{label} was not denied by the policy")
    out = cl.kubectl("-n", ns, "delete", "networkpolicy", "default-deny-all", kubeconfig=kc, check=False)
    msg = (out.stderr or out.stdout).strip()
    c.note(f"delete NetworkPolicy default-deny-all with the deployer's token: exit {out.returncode} {msg[-220:]}")
    expect(out.returncode != 0 and "ValidatingAdmissionPolicy" in msg, "deleting default-deny-all was not denied by the policy")
    expect(cl.kubectl("-n", ns, "get", "networkpolicy", "default-deny-all", check=False).returncode == 0,
           "default-deny-all is gone")
    for label, obj in [("Deployment", dep), ("Ingress", ing_control)]:
        out = cl.kubectl("create", "-f", "-", kubeconfig=kc, check=False, input=json.dumps(obj))
        c.note(f"control: a copy of the deployer's own {label} ({obj['metadata']['name']}) with its token: exit "
               f"{out.returncode} {(out.stdout or out.stderr).strip()[:120]}")
        deleted = cl.kubectl("-n", ns, "delete", obj["kind"].lower(), obj["metadata"]["name"], kubeconfig=kc, check=False)
        expect(out.returncode == 0 and deleted.returncode == 0, f"the deployer's normal {label} was not admitted")
    can = {verb: cl.kubectl("auth", "can-i", *verb.split(), "-n", ns, kubeconfig=kc, check=False).stdout.strip()
           for verb in ["get secrets", "create pods", "patch deployments"]}
    other = cl.kubectl("auth", "can-i", "create", "deployments", "-n", APP_NS["prod"], kubeconfig=kc, check=False).stdout.strip()
    c.note(f"dev deployer token, can-i in {ns}: {can}; create deployments in {APP_NS['prod']}: {other}")
    expect(can["get secrets"] == "no" and can["create pods"] == "no" and other == "no", "the deployer token can do more")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dev-image", default="perch-apps-dashboard-dev:test")
    parser.add_argument("--runtime-image", default="perch-apps-dashboard-runtime:test")
    parser.add_argument("--skip-build", action="store_true", help="use the binaries that are there")
    parser.add_argument("--keep", action="store_true", help="leave target-scratch/apps-e2e-vm for inspection")
    opts = parser.parse_args()
    _lock = E.only_one()
    started = time.monotonic()
    leftovers()
    STATE.mkdir(parents=True)
    cl = Cluster(opts)
    res = Results()
    bring_up = None
    try:
        try:
            cl.prepare()
            cl.boot()
            cl.start_registry()
            cl.start_lab()
            cl.push_images()
            cl.start_browser()
            cl.wait_ready()
        except Blocked as err:
            bring_up = str(err)
        if bring_up is None:
            def chart(c):
                kinds = cl.render()
                c.note(f"rendered kinds: {kinds}")
                cl.apply_chart(c)
                for t in APP_NS:
                    cl.deployer_kubeconfig(t)
                    cl.start_deployer(t)
                c.note("deployers started with the chart's args: " + " ".join(cl.deployer_args["dev"]))

            if res.check("setup", "chart applied, deployers running", chart):
                if res.check("P1", "create, push, change, a mistake: on a real pod", p1_preview, cl):
                    res.check("P2", "the preview pod reaches nothing", p2_preview_pod, cl)
                    res.check("P3", "two computers push at once", p3_two_computers, cl)
                    res.check("P4", "a save whose answer is lost", p4_lost_reply, cl)
                    res.check("P5", "the preview pod dies, then the deployer", p5_crashes, cl)
                    res.check("P6", "every link in a real browser, as each kind of person", p6_links, cl)
                res.check("1", "real release imported, pushed by digest, applied, Ready", c1_release_on_cluster, cl)
                if res.rows[-1][2] == "PASS":
                    res.check("4a", "promote: prod copies by digest and serves; main moves", c4a_promote, cl)
                if res.rows[-1][2] == "PASS":
                    res.check("2", "through Traefik: sign-in, app, headers, forgery, bypass", c2_gateway, cl)
                    res.check("3", "egress from the app pod", c3_containment, cl)
                    res.check("5", "revocation timing", c5_revocation, cl)
                    res.check("4b", "pause and resume", c4b_pause_resume, cl)
                    res.check("4c", "release 2, then rollback to release 1", c4c_rollback, cl)
                    res.check("4d", "deployers against an emptied database", c4d_empty_database, cl)
                if cl.deployers:
                    res.check("7", "deployer logs over the whole run", c7_deployer_logs, cl)
                res.check("6", "admission policy with the deployer's own token", c6_admission, cl)
    finally:
        if STATE.exists():
            (STATE / "results.json").write_text(json.dumps(res.rows, indent=1))
        cl.cleanup()
    if bring_up:
        print(f"\nCould not be done here: {bring_up}")
    print(f"\nversions: {json.dumps(cl.versions)}")
    print("\n| ID | Check | Result | Time | Evidence |\n| --- | --- | --- | --- | --- |")
    for cid, title, status, secs, notes in res.rows:
        shown = "; ".join(notes).replace("|", "/")
        print(f"| {cid} | {title} | {status} | {secs:.0f}s | {shown[:1500]} |")
    print(f"\ntotal {time.monotonic() - started:.0f}s; state {'kept at ' + str(STATE) if opts.keep else 'removed'}; "
          f"removed containers {', '.join(CONTAINERS)}, {E.PG}; images pulled and removed: {cl.pulled or 'none'}")
    if bring_up:
        return 2
    return 1 if any(r[2] == "FAIL" for r in res.rows) else 0


if __name__ == "__main__":
    sys.exit(main())
