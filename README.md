# agent-devbox

A small platform that lets people who are not developers use their own AI agent to build, share and publish small internal web apps. A builder's agent edits ordinary files on the builder's computer. The service keeps the source in Git, builds it, serves it for review and publishes it once a person confirms in a browser.

[docs/apps.md](docs/apps.md) is the design. The [test report](docs/apps-report.md) says what has run and what has not. The [porting guide](docs/porting.md) lists what must change at work.

> **Tried in a lab only.** The whole loop runs on K3s with a local Git source, and with a small model as the builder's agent. It has not run against GitHub, AKS, ACR or a corporate directory. Apps show made-up data: there is no data source yet.

## How it fits together

```text
Builder's agent ── files in a local folder
      │
agent-devbox CLI ──HTTPS──► API and portal ──► PostgreSQL
                               │    ▲
                   source host │    │ asks what to run, reports what runs
                    (GitHub)   ▼    │
                  one repository       one deployer per target (dev, prod):
                  per app              previews and builds in pods, then apps
                                            │
Viewer ──► Traefik ──► app pod ◄────────────┘
              └─ asks the API about every request
```

- **Source:** one private repository per app. A save is one commit on `draft`. `main` moves only when a release is serving in production.
- **Preview:** one warm pod per app takes each push, rebuilds the page, runs the checks and returns a picture.
- **Release:** a fresh pod, or one platform workflow, builds an image from frozen dependencies with no credentials in reach of app code. A deployer per target applies it. Approval is recorded in PostgreSQL and confirmed by a person on a portal page.
- **Containment:** every app runs with no egress, no credentials and a read-only root, behind a gateway that asks the API on every request.

## Repository

```text
crates/protocol/   Shared wire types, the envs.toml schema, exit codes, redaction
crates/cli/        `agent-devbox`, the command line for Windows and Linux
crates/server/     `agent-devbox-server`: API, portal and the gateway's access check
crates/source/     Source hosts: GitHub, local Git for the lab, memory for tests
crates/deployer/   `agent-devbox-deployer`, one per target
templates/         App starters (`dashboard/`: Basis UI and FastAPI, frozen dependencies)
examples/          `apps-dashboard/`: the image that previews and checks an app made from the starter
pipeline/          The release recipe and the lab's local build
catalog/           `envs.toml`: who may build apps, by business unit
skills/desktop/    The skill for the builder's agent
evals/             A small model uses the whole service for a person; scored from the server and a real browser
deploy/            Helm chart, Traefik settings, and PostgreSQL for the lab
scripts/           Checks (see below)
```

## Commands

```text
agent-devbox create "<name>" --purpose "<one sentence>"
agent-devbox list | pull <app>        what is there, and its files into a folder
agent-devbox push -m "<what changed>" save, run, check and photograph it
agent-devbox status | history | restore <version>
agent-devbox share | unshare <email>... | viewers
agent-devbox publish | rollback
agent-devbox doctor | whoami
agent-devbox admin apps | pause | resume | reconcile
```

Every command takes `--json` and prints `{ "ok": true, "data": ... }` or `{ "ok": false, "error": { "code", "message", "hint", "details" } }`. No command confirms anything: a new viewer, a publish and a rollback wait for a person on the portal page.

**Exit codes:** `0` ok, `1` internal, `2` usage, `3` setup or access denied, `4` not found, `5` conflict, `6` saved but a check failed, `7` unauthorized, `124` timeout.

## Checks

| Command | What it does |
| --- | --- |
| `scripts/check.sh` | Formatting, lints, every Rust test, the Helm chart, shell scripts and public-repo hygiene. CI runs this. |
| `scripts/apps-e2e.py --skip-build` | The real server and CLI against PostgreSQL and local Git, from creating an app to restoring a backup |
| `scripts/apps-cluster-e2e.py` | The real deployers and gateway on a throwaway K3s virtual machine |
| `scripts/template-check.sh` | Real builds of the starter, its development image and the release recipe |
| `scripts/preview-runner-test.py` | The preview runner in the development image, from a first version to hostile tests |

`check.sh` starts a disposable PostgreSQL in Docker. To use your own, set `TEST_DATABASE_URL` to a server on which the tests may create databases.

## License

[MIT](LICENSE). The repository is public and uses `contoso` and `example.com` placeholders only.
