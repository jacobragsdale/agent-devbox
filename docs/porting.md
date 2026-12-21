# Porting `agent-devbox` to Work

This repository is public on GitHub and uses `contoso` / `example.com` placeholders throughout. Every spot that must be replaced in the private work Azure DevOps (or GHE Cloud) copy is marked with `PORT:`.

Never commit real org names, internal hostnames, cluster names, keytabs, secrets, or employee data back to GitHub.

## 1. Pre-Phase 1 Cloud Team & InfoSec Questionnaire

Settle these items in writing before deploying Phase 1 to corporate AKS:

| # | Area | Question to confirm in writing | Why it matters | Owner | Status |
| --- | --- | --- | --- | --- | --- |
| 1 | AKS node pool & storage | Will we get a dedicated user-workload node pool (`minCount: 0`) with **single-zone or ZRS** managed disks (`ReadWriteOncePod` if supported)? What is the VM SKU disk-attachment limit (e.g. 8 disks per 4-vCPU D-series)? | Prevents multi-zone `volume node affinity conflict` on RWO Azure disks and sets pod density limits. | Cloud / AKS | ☐ |
| 2 | AKS networking & CNI | Which CNI is deployed (Azure CNI / Cilium)? How is IMDS (`169.254.169.254`) blocked for user pods? | Required to enforce per-SBU `NetworkPolicy` and prevent node identity theft. | Cloud / NetSec | ☐ |
| 3 | Ingress & WebSockets | Does cluster ingress support long-lived HTTP/1.1 WebSockets (8-hour idle/ping) **and** large Kerberos `Negotiate` header buffers (e.g. 16–32 KB)? | SSH tunnels ride HTTP/1.1 WebSockets; Kerberos tickets for users in many AD groups exceed default header limits. | Cloud / Ingress | ☐ |
| 4 | Kubernetes RBAC | Will cloud team approve `agent-devbox-api`'s ServiceAccount managing `StatefulSet`s, `PVC`s, and host-key `Secret`s strictly inside allowlisted `adb-sbu-*` namespaces (never cluster-wide)? | Core least-privilege boundary (`agent-devbox-tunnel` gets zero K8s RBAC). | Cloud / AKS | ☐ |
| 5 | EDR / InfoSec sign-off | Written approval for `ssh.exe` spawning signed `agent-devbox.exe ssh-proxy` to tunnel SSH over authenticated HTTPS/1.1 WebSocket? | Prevents EDR from flagging or killing the Remote-SSH helper as a covert channel. | InfoSec | ☐ |
| 6 | Citrix VDI session model | Are corporate Citrix VDIs **single-session** or **multi-session**? | On multi-session hosts, `127.0.0.1` port forwarding is shared between users on the same VM. | EUC / InfoSec | ☐ |
| 7 | VDI OpenSSH & profiles | Is Windows OpenSSH client present, and what exact version? What AppLocker/WDAC paths allow execution? Does `%LOCALAPPDATA%` persist across Citrix logoff? | Determines `Match exec` support, binary install path, and whether SSH config must rebuild on logon. | EUC / Desktop | ☐ |
| 8 | Git backend decision | Will Phase 2 managed repos target **GitHub Enterprise Cloud** or **Azure DevOps**? | Determines the smart-HTTP Git pass-through auth/ruleset adapter. | Platform / Eng | ☐ |

## 2. `PORT:` Checklist (Work Copy Only)

Search the repository for `PORT:` before deploying internally (`rg 'PORT:'`). Replace every placeholder only in the private work copy:

| Area | Placeholder in public repo | Work value to supply | Where to update |
| --- | --- | --- | --- |
| API & tunnel URLs | `https://devbox.contoso.internal`, `wss://tunnel.contoso.internal` | Real internal HTTPS origins (separate hostnames or paths matching ingress) | `skills/desktop/skills/agent-devbox/SKILL.md`, Helm values (`deploy/helm/agent-devbox/`), CLI defaults / fleet policy |
| Kerberos SSO / SPN | Placeholder SPN & keytab path | Real `HTTP/<devbox-host>@CORP.CONTOSO.COM` SPN, `KRB5_KTNAME`, `krb5.conf`, readable by non-root UID | Server Helm values & Secret mount (build `--role api` with `--features kerberos`) |
| LDAP group checks | Placeholder domain/DC/bind | Real AD domain/LDAPS endpoint, query by `objectGUID`, and explicit disabled-account filter `(!(userAccountControl:1.2.840.113556.1.4.803:=2))` with 60s TTL & fail-closed (`503`) | `crates/server` config / Helm values |
| Entra OIDC / Graph (if used) | Placeholder tenant/client IDs | Real Entra tenant ID, API app registration, and Graph group lookup (using stable Entra OIDs) | `crates/server` config / Helm values |
| `agent-plugins` workload auth | `https://marketplace.contoso.internal` | Real marketplace URL + `Auth__Machines` / `Auth__WorkloadReaders` workload JWT config for server-side skill caching | `crates/server` config / Helm values, `skills/desktop/skills/agent-devbox/SKILL.md` |
| ACR & base image | `contoso.azurecr.io/agent-devbox/base:debian-12` | Real internal ACR registry, pull secrets/workload identity, and SBU image `@sha256:...` digests | `base-image/`, `catalog/envs.toml`, Helm values |
| Private PyPI mirror | `internal_pypi = true` | Real internal PyPI index URL + egress CIDR allowlist in `adb-sbu-<sbu>` `NetworkPolicy` | `base-image/`, `deploy/helm/agent-devbox/`, `catalog/envs.toml` |
| Corporate root CA bundle | Placeholder CA bundle | Real internal root/intermediate CA PEMs wired to `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `UV_NATIVE_TLS=1`, `NODE_EXTRA_CA_CERTS` | `base-image/Dockerfile` |
| AKS pool, storage & zones | Placeholder storage class / node selector | Real AKS user node pool labels/taints (`minCount: 0`), single-zone or ZRS `StorageClass`, disk size & count limits | `deploy/helm/agent-devbox/` |
| SBU namespaces, ESO & CIDRs | `adb-sbu-fi`, `10.20.40.0/24`, placeholder `objectGUID`s | Real `adb-sbu-<sbu>` namespaces, Azure Key Vault / ExternalSecrets `SecretStore`, approved DB/API CIDRs, real AD/Entra group GUIDs/OIDs, real `[data]` owner sign-off | `catalog/envs.toml`, `deploy/helm/agent-devbox/` |
| SSH CA signing key & Postgres | Dev ephemeral key / local PostgreSQL | Production PostgreSQL 16 connection string + isolated ed25519 User SSH CA key (Key Vault / dedicated K8s Secret mounted on `--role api` **only**) | Helm values / Secrets |
| Signed Windows CLI distribution | Placeholder release URL | Publish signed `agent-devbox.exe` through the existing `agent-plugins` signed Windows release pipeline (no duplicate `/downloads` server) | `agent-plugins` release pipeline & `skills/desktop/skills/agent-devbox/SKILL.md` |
| Git pass-through (Phase 2) | Disabled / placeholder | GHE Cloud GitHub App or ADO scoped token integration, immutable repo ID persistence, branch/size/secret rulesets | `crates/server` config / Helm values |

### API deployment settings

| PORT: setting | How to supply and verify it |
| --- | --- |
| AD | Build the server image with `--build-arg FEATURES=kerberos`. Set `api.kerberosSecret` to a Secret with `http.keytab` and `krb5.conf`. Register the HTTP service principal for the configured API hostname. The chart uses the keytab for both acceptor and LDAP client credentials. Grant only directory read access. |
| LDAP | Reference a Secret via `api.directoryEnvSecret`. Set `ADB_LDAP_URL`, `ADB_LDAP_DOMAIN` (DNS realm) and `ADB_LDAP_BASE_DN`. Default bind is SASL GSSAPI. Simple bind requires LDAPS and both `ADB_LDAP_BIND_DN` and `ADB_LDAP_BIND_PASSWORD`. Test with nested security groups and a disabled account. AD rule 803 checks bits, 1941 follows membership chains. |
| Entra | Set `ADB_ENTRA_TENANT_ID`, `ADB_ENTRA_CLIENT_ID` and exactly one of `ADB_ENTRA_CLIENT_SECRET` or `ADB_ENTRA_TOKEN_FILE`. For federation, mount the rotating assertion separately on the API and configure the matching issuer, subject and audience. Grant Graph permission to read account status and transitive security groups. Graph supplies authorization data. |
| Hybrid identity | Keep AD as the owner authority and verify that Entra `onPremisesImmutableId` is the base64 encoding of the binary AD objectGUID before enabling Entra environments. Deployments using another source anchor require an explicit mapping. Do not join accounts by UPN, CN or display name. |
| Skill reader | Set `api.skillFetcherUrl` to the trusted HTTPS marketplace origin and `api.skillAudience` to its workload audience. The API reads the rotating projected JWT via `ADB_SKILL_FETCHER_TOKEN_FILE` for V2 package metadata and archive requests. Register that workload as a reader. Pin the returned archive digest, including the `sha256:` prefix. |
| Storage | Use `api.storageClass` / `ADB_STORAGE_CLASS` and `api.rwoPod` / `ADB_RWO_POD` for new claims. An empty class uses the cluster default. Test CSI support before opting into ReadWriteOncePod. Existing claims retain their class and access mode across upgrades. |
| Role separation | Put the catalog in `api.catalogConfigMap` under `envs.toml`. Use distinct API and tunnel Secrets. Only the API gets `ADB_DATABASE_URL` and `SSH_USER_CA_KEY`. Both roles share `ADB_INTERNAL_SECRET` and `ADB_TICKET_SECRET`, which signs tunnel tickets and nothing else. `ADB_JWT_SECRET` signs workspace and app-origin tokens: give it to the API only, with a value of its own. The relay refuses to start when it is set. Restrict internal endpoints. Add `ADB_TICKET_SECRET` to both Secrets before upgrading. The CLI puts the single-use ticket in a sensitive Authorization header during the WebSocket upgrade. Keep the header intact and suppress credentials in both access and error logs at every hop. The chart disables nginx access logs for the relay. Keep one tunnel replica until replay and revocation state can be shared. |
| Workspace helper | Mount a writable `emptyDir` on init at `/opt/agent-devbox/bin` (`AGENT_DEVBOX_BIN_DIR` or `--bin-dir`), read-only in the main container. Keep the `/usr/local/bin/workspace-ctl` link in derived images. Test a login shell because `/etc/profile` can reset PATH during Remote-SSH setup. |

### Lab findings to reproduce on VDI

See the [observed results](phase0-report.md). Keep the signed CLI on a path without spaces for inbox Windows OpenSSH 9.5. The managed Include belongs before all Host and Match blocks. Test persistence across logons separately from any isolated config override.

**PORT: TLS inspection.** Check trust in both directions. The desktop must trust the inspection CA, and the proxy must validate the upstream chain and hostname with an approved public root bundle. A direct success followed by an inspected 502 can mean a missing upstream issuer. Test a trusted destination and a wrong hostname before and after changing trust. Keep TLS and revocation checking enabled. Give Node the approved public CA bundle via §4 when an extension installer uses its own trust store.

**PORT: Remote-SSH client.** Test scripted input as well as batch commands. In Winbox Session 0, a file-fed shell worked with Windows OpenSSH, but a pipe stalled after sshd accepted the command. The following settings worked in both editors with the Git for Windows OpenSSH client. Confirm that this client and its shell are approved before adopting them.

1. Install the editor's Remote-SSH extension and put its launcher on PATH. Start a fresh editor process with `SHELL` pointing to `C:\Program Files\Git\usr\bin\bash.exe`. Scope this variable to the editor. Set `remote.SSH.path` to `C:\Program Files\Git\usr\bin\ssh.exe`.
2. Use `agent-devbox open demo --editor none --no-ssh-include`. Point `remote.SSH.configFile` at the managed config from open. The Git client did not follow an absolute Windows Include in this setup. Set `remote.SSH.remotePlatform` for the generated alias to `linux`.
3. Set `remote.SSH.localServerDownload` to `always`. The lab used `remote.SSH.useLocalServer=true`, `remote.SSH.useExecServer=false` and a 75-second timeout where supported. Run `agent-devbox open demo --editor code --no-ssh-include` and repeat with `--editor cursor`. Verify desktop transfer, terminal status, skill access and a reconnect past five minutes. Preserve normal workspace trust checks on user desktops.

Both versions transferred their servers from the desktop without pod internet access. If a different build needs pre-staging, check distribution rights before implementing an API cache and a digest-verified, architecture- and commit-specific init extraction under `/work/.home`. Keep pod egress restricted. Loopback forwarding limits network exposure but other users on a shared desktop may reach that port. Require session isolation or separate application authentication before exposing sensitive previews.

## 3. Phase 0 Real-VDI Verification Runbook

Run these checks on a **real corporate Citrix Windows VDI** (after pre-testing against `winbox` `strict` mode). Record exact versions, timings, and screenshots/logs before starting Phase 1 implementation.

1. **OpenSSH, AppLocker/WDAC, and profile persistence**
   - Record `ssh -V` output on the corporate VDI.
   - Verify the signed `agent-devbox.exe` executes from its approved path (`%ProgramData%\agent-devbox\` or `%LOCALAPPDATA%\agent-plugins\bin\`).
   - Verify owner-only Windows ACLs on `id_ed25519`, `known_hosts`, and the isolated SSH config pass OpenSSH strict checks.
   - Confirm whether `Match exec` and quoted `ProxyCommand` execute cleanly without EDR/AppLocker blocks.
   - Log off and back into Citrix; note whether `%LOCALAPPDATA%\agent-devbox\` persists or must be rebuilt on logon.

2. **SSH certificate expiry & silent reconnect**
   - Issue a 5-minute user certificate scoped to `ws-<id>-g<gen>`.
   - Wait for expiry (or force an expired cert in the test dir), then reconnect in **both** Cursor and VS Code Remote-SSH.
   - Confirm `Match exec` invokes `agent-devbox.exe ssh-cert <alias>` synchronously and reconnects without prompting the user.

3. **Zero-egress Remote-SSH editor test**
   - Launch a test pod with outbound internet blocked and an empty `/work/.home`.
   - Connect with **Cursor** (Cursor's own Remote-SSH extension) and separately with **VS Code**.
   - Verify both install their remote server (via `remote.SSH.localServerDownload` or control-plane pre-staged tarballs), load an extension, and **complete one real AI agent coding task** in `/work/repo`.
   - Record where AI model requests originate (desktop editor vs. pod).

4. **In-pod skill discovery**
   - Mount a server-cached skill read-only at `/opt/agent-devbox/skills/`.
   - Confirm both Cursor and VS Code discover and invoke it over Remote-SSH.

5. **Ingress WebSocket & AKS timing reality check**
   - Hold an authenticated HTTP/1.1 WebSocket tunnel open through corporate ingress with large Kerberos `Negotiate` headers for an **8-hour** window (keepalive pings active).
   - Measure real AKS scale-from-zero timing (node boot + SBU image pull + zonal/ZRS disk attach) vs. warm-node resume.
   - Confirm written sign-offs from Cloud Team and InfoSec (§1).

### Stop condition

> **Stop before Phase 1** if corporate VDI policy/EDR blocks OpenSSH `ProxyCommand` (or `Match exec`), **or** if neither Cursor nor VS Code can run its agent against a zero-egress pod. Revisit an HTTP CLI-exec transport before investing in the SSH tunnel stack.

## 4. Pre-testing on `winbox`

Use `winbox` (`ssh winbox`) to catch corporate proxy/TLS/ASR issues before spending work tokens. Tools on Windows/WSL behind the TLS-inspecting HTTP/1.1 proxy require:

- `git` on Windows: `http.sslBackend=schannel`
- `uv`: `UV_SYSTEM_CERTS=1` (Windows and WSL)
- `npm` / Node: `NODE_EXTRA_CA_CERTS`

Note that `winbox` proves Defender ASR and proxy/TLS behavior; real work verification still requires §3 above.

## 5. Not Verified From Here

The following cannot be tested from the home environment and must be verified at work:

- Real corporate Citrix VDI session isolation (single vs. multi-session), OpenSSH build, AppLocker/WDAC, and EDR policies.
- Real corporate ingress 8-hour WebSocket idle limits and Kerberos `Negotiate` header buffer sizes.
- Real AKS scale-from-zero timing, ZRS/single-zone disk behavior, `ReadWriteOncePod` CSI support, and Cilium/Azure CNI `NetworkPolicy` enforcement.
- Real AD LDAPS / Kerberos SPN + disabled-account queries and Entra OIDC/Graph group resolution.
- Real Azure Key Vault + External Secrets Operator mounts for Tier B SBU secrets.
- Real GHE Cloud or Azure DevOps Git pass-through authentication and ruleset enforcement.
- Cursor and VS Code Remote-SSH AI agent behavior against zero-egress pods on the corporate network.

## 6. Managed applications

The design is in [apps.md](apps.md). Operator steps are in [apps-operations.md](apps-operations.md), the desktop profile in [opencode.md](opencode.md) and the starter and build pipeline in [app-template.md](app-template.md). Each of those lists its own `PORT:` values. This section holds what must be settled or checked at work before the first app is created.

### Questions to settle in writing

| # | Area | Question | Why it matters |
| --- | --- | --- | --- |
| 9 | GitHub organization | Can a dedicated organization hold app repositories and nothing else, with three GitHub Apps installed on **all** its repositories? | An App cannot add a new repository to its own selected-repository installation, so the Apps need the whole organization. A dedicated organization keeps that scope to app repositories. |
| 10 | GitHub App permissions | Provisioning App: repository administration, repository custom properties, organization custom properties (read), and Actions write on the platform repository only. Content App: contents only, **no Workflows permission**. Fetch App: contents read only, its key stored in the platform repository for the build workflow. Approved as three separate Apps? | Every content token is narrowed to one repository ID. Without the Workflows permission GitHub itself refuses a pushed workflow file. Repository creation and the organization property search cannot be narrowed to one repository, so those two calls use an organization-wide provisioning token. |
| 11 | Platform repository | Which repository owns `app-release.yml`, and may it be dispatched by the provisioning App? Its Actions secrets are the read-only fetch App's (`ADB_FETCH_APP_ID`, `ADB_FETCH_APP_KEY`). Are the runners for it ephemeral, with a separate pool for the build job? | One workflow in one repository builds every app. App repositories have Actions disabled. |
| 12 | Registry | Push rights to `apps-dev/*` for the dev deployer, and to `apps-prod/*` with read on `apps-dev/*` for the prod deployer? | The workflow holds no registry credential. The dev deployer imports each build after checking it, and the prod deployer copies by digest. |
| 13 | App origins | Two registrable domains for app origins (dev reviews, production), different from the management site, with wildcard DNS and certificates? | `__Host-` session cookies and separate sites stop one app's script from planting cookies on another app or on the portal. |
| 14 | Gateway | **Work must provide Traefik 3.8 or later for app origins** (or an equivalent, once support for it is added). Who runs it, and in which clusters? The management site can keep its own ingress. | It asks the API about every request, keeps cookies and forged identity headers from the app, cuts every response at 60 seconds and refuses protocol upgrades. The cut is half of the two-minute revocation bound. ingress-nginx cannot do it and is retired. |
| 15 | Audience directory | Is the audience for app viewers resolved in AD or in Entra? | One directory decides who can view. The catalog can mix both for workspaces; grants cannot. |
| 16 | Desktop profile | May IT install the managed OpenCode configuration (system scope) that registers `agent-devbox mcp` and denies local edit and shell? Which OpenCode build is deployed? | Remote-only editing is enforced by that profile. Older builds ignore some of its policies. |
| 17 | Backup | Where does the nightly control-plane dump go, who can read it and what are the recovery objectives? | PostgreSQL is the only record of grants and approvals. |

### Verify on the real services

The [test report](apps-report.md) lists what ran in the lab. None of these ran against real GitHub, AKS, ACR or OpenCode. Each is marked `PORT: verify` in the code where it applies.

- **GitHub REST.** The `/repositories/{id}/...` alias, the `organization_custom_properties` permission key, the repository-creation permission for an App, the property search syntax, nested paths in one create-tree call, the workflow dispatch body, and that a commit created with explicit author and committer is unsigned and reproducible. Also: the property search works with `organization_custom_properties: read` alone, `metadata: read` alone reads a private repository and its property values, the format of a run's `path` (with or without an `@ref` suffix), and what `head_branch` holds for a run dispatched on a tag.
- **GitHub plan.** Custom properties and disabling Actions per repository on the plan in use. No branch ruleset, required reviewer, environment approval or attestation is needed.
- **Empty repositories.** The Git Data API refuses an empty repository, so provisioning writes one commit on a branch named `adb-init`. Confirm `draft` and `main` start absent.
- **Build workflow.** A real run: the fetch job's narrowed token and property check, a build job with no secrets and no OIDC token, and the artifact layout as the dev deployer reads it.
- **Deployer.** Server-side apply and RBAC in the app namespace, NetworkPolicy enforcement by the CNI (no egress from an app pod, including DNS and the metadata address), `skopeo` copies that preserve the digest, two Ingresses on one host, and artifact download through the proxy.
- **Gateway.** The forward-auth contract on work's Traefik, including the 60-second cut, and across clusters that `X-Forwarded-Host` reaches the API.
- **Desktop.** Real OpenCode on the VDI: the two acceptance tests in [opencode.md](opencode.md), the chat ID in each tool call, piped stdin with the approved SSH client, and warm tool latency through the inspecting proxy.
- **Workspace.** The resource numbers in [app-template.md](app-template.md) were measured with `docker run` limits, not in a pod.

