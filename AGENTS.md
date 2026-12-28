# agent-devbox: contributor guide (human or agent)

`agent-devbox` lets people who are not developers build, share and publish small internal web apps with their own AI agent. [README.md](README.md) has the layout, the commands and the checks. Read [docs/apps.md](docs/apps.md) before you change how apps are saved, built, released or viewed.

## Build and verify

Always cap parallelism on shared hosts:

```sh
./scripts/check.sh
# Or individually:
cargo fmt --all --check
CARGO_BUILD_JOBS=2 cargo clippy --locked --workspace --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 cargo test --locked --workspace -- --test-threads=4
# Windows. `sspi.rs` compiles only here:
CARGO_BUILD_JOBS=2 cargo check --locked -p agent-devbox-cli --target x86_64-pc-windows-gnu
```

The server's stores are PostgreSQL only, so its tests need `TEST_DATABASE_URL`, a server on which they may create databases. `check.sh` starts a disposable one in Docker when it is unset. Nothing is deployed yet, so the schema is one file, `crates/server/migrations/0001_initial.sql`: edit it in place. From the first deployment on, never edit a migration: add the next one.

After a change to saving, releasing or viewing, also run `scripts/apps-e2e.py --skip-build`. After a change to the deployer, the gateway or the chart, run `scripts/apps-cluster-e2e.py`. After a change to a template or the recipe, run `scripts/template-check.sh`. After a change to the preview runner, run `scripts/preview-runner-test.py`.

## Rules

- **Lints:** keep `warnings = "deny"` everywhere and `unsafe_code = "forbid"` outside the CLI. The CLI allows unsafe code only for the documented Windows calls in `sspi.rs`.
- **Enforcement:** PostgreSQL and the per-target deployer are the only enforcement points. Never make a control depend on a branch rule, pull request, required reviewer, environment approval or attestation.
- **Credentials:** the API holds no cluster or registry credentials and no Kubernetes permission. A deployer holds one target's namespace RBAC and nothing from the API but its token.
- **Saves:** persist a save's inputs, including the commit timestamp, **before** calling the source host. A retry must rebuild the same commit.
- **Branches:** `main` moves only by fast-forward when a release is observed serving in production. A rollback never moves it.
- **Confirmations:** a grant, an audience approval, a release and a rollback are confirmed only on the server-rendered portal page. No JSON route and no command confirms one.
- **Restores:** nothing is reconciled until every deployer has reported what runs. Never record a revision below one a deployer may have seen.
- **Builds:** the build job in `.github/workflows/app-release.yml` runs app code with no secrets, no OIDC token and no write permission. `scripts/pipeline-check.py` enforces it.
- **App pods:** no egress, no service account token, no secrets and a read-only root. Do not add a per-app exception.
- **Dependencies:** frozen dependency files never change in a save. A new package is a new template version.
- **CLI output:** `--json` emits `Envelope<T>`, caps stdout at `MAX_STDOUT_BYTES` (12 KB), redacts sensitive keys and tokens, and maps `ErrorCode` to exit codes `0/1/2/3/4/5/7/124`.
- **Public-repo hygiene:** use `contoso` / `example.com` placeholders only. Never commit real orgs, people, keys, tokens, or hostnames. Mark every work-specific value with `PORT:` and list it in `docs/porting.md`.
- **Safe shell commands:** never use `pkill -f` or `pgrep -f` (match exact PIDs). For `rm`, always use a literal absolute path or guarded `"${DIR:?}"` as a standalone command.
