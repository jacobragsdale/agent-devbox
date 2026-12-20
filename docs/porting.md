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
| SSH CA signing key & Postgres | Dev ephemeral key / memory store | Production PostgreSQL 16 connection string + isolated ed25519 User SSH CA key (Key Vault / dedicated K8s Secret mounted on `--role api` **only**) | Helm values / Secrets |
| Signed Windows CLI distribution | Placeholder release URL | Publish signed `agent-devbox.exe` through the existing `agent-plugins` signed Windows release pipeline (no duplicate `/downloads` server) | `agent-plugins` release pipeline & `skills/desktop/skills/agent-devbox/SKILL.md` |
| Git pass-through (Phase 2) | Disabled / placeholder | GHE Cloud GitHub App or ADO scoped token integration, immutable repo ID persistence, branch/size/secret rulesets | `crates/server` config / Helm values |

### API deployment settings

| PORT: setting | How to supply and verify it |
| --- | --- |
| AD | Build the server image with `--build-arg FEATURES=kerberos`. Set `api.kerberosSecret` to a Secret with `http.keytab` and `krb5.conf`. Register the HTTP service principal for the configured API hostname. The chart uses the keytab for both acceptor and LDAP client credentials. Grant only directory read access. |
| LDAP | Reference a Secret via `api.directoryEnvSecret`. Set `ADB_LDAP_URL`, `ADB_LDAP_DOMAIN` (DNS realm) and `ADB_LDAP_BASE_DN`. Default bind is SASL GSSAPI. Simple bind requires LDAPS and both `ADB_LDAP_BIND_DN` and `ADB_LDAP_BIND_PASSWORD`. Test with nested security groups and a disabled account. AD rule 803 checks bits, 1941 follows membership chains. |
| Entra | Set `ADB_ENTRA_TENANT_ID`, `ADB_ENTRA_CLIENT_ID` and exactly one of `ADB_ENTRA_CLIENT_SECRET` or `ADB_ENTRA_TOKEN_FILE`. For federation, mount the rotating assertion separately on the API and configure the matching issuer, subject and audience. Grant Graph permission to read account status and transitive security groups. Graph supplies authorization data. The CLI bearer override expects the service's signed user JWT. |
| Hybrid identity | Keep AD as the owner authority and verify that Entra `onPremisesImmutableId` is the base64 encoding of the binary AD objectGUID before enabling Entra environments. Deployments using another source anchor require an explicit mapping. Do not join accounts by UPN, CN or display name. |
| Skill reader | Set `api.skillFetcherUrl` to the trusted HTTPS marketplace origin and `api.skillAudience` to its workload audience. The API reads the rotating projected JWT via `ADB_SKILL_FETCHER_TOKEN_FILE` for V2 package metadata and archive requests. Register that workload as a reader. Pin the returned archive digest, including the `sha256:` prefix. |
| Storage | Use `api.storageClass` / `ADB_STORAGE_CLASS` and `api.rwoPod` / `ADB_RWO_POD` for new claims. An empty class uses the cluster default. Test CSI support before opting into ReadWriteOncePod. Existing claims retain their class and access mode across upgrades. |
| Role separation | Put the catalog in `api.catalogConfigMap` under `envs.toml`. Use distinct API and tunnel Secrets. Only the API gets `ADB_DATABASE_URL` and `SSH_USER_CA_KEY`. Both roles currently share `ADB_INTERNAL_SECRET` and the symmetric `ADB_JWT_SECRET`. Restrict internal endpoints. Upgrade the relay first, then roll out the CLI. The CLI puts the single-use ticket in a sensitive Authorization header during the WebSocket upgrade. The relay still accepts a legacy query ticket alone. Keep the header intact and suppress credentials and queries in both access and error logs at every hop. The chart disables nginx access logs for the relay. Keep one tunnel replica until replay and revocation state can be shared. |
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
