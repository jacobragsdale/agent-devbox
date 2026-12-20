# Phase 0 verification

Test window 2026-12-19 to 2026-12-20 UTC. **Release held.** Real PostgreSQL, Linux SSH, Windows SSO, K3s lifecycle, forwarding and live revocation passed. The shared inspecting proxy rejected the upstream lab issuer. Both editor connections timed out before a usable Remote-SSH workspace opened. The [porting runbook](porting.md) remains the corporate acceptance test.

Results below omit identities other than the sample accounts, directory IDs, keys, tickets, machine addresses and trace payloads. Durations are wall times from individual runs, including cached builds where indicated. The Windows and server clocks differed. Revocation timings use the server clock alone.

## Local verification and implementation coverage

The post-commit verification repeated the full check in 2.181 s and all 12 smoke steps in 0.646 s with zero warnings. The public-repository scan and diff whitespace check passed.

Linux tooling included rustc 1.100.1, Docker 29.9.0, ShellCheck 0.10.0 and Helm 3.19.0. Builds used two Cargo jobs and tests used two or four threads.

| Check | Evidence and outcome |
| --- | --- |
| Workspace checks | **Pass.** `scripts/check.sh` took 3.332 s after the final test changes. Formatting, Clippy with warnings denied, hygiene, ShellCheck and Helm passed. Cargo reported 54 passed and one ignored fixture. The unconfigured PostgreSQL test returns early. Both integrations ran separately below. |
| Local CLI | **Pass.** `scripts/phase0-smoke.sh` completed 12/12 in 0.659 s. Doctor, identity, list, Bob allowed, Carol denied with missing group and request link, up, open, cert, extend, stop, proxy and removal passed. The stopped proxy reported `exit=3 stdout_bytes=0` and status stayed stopped. |
| A7 · PostgreSQL | **Live pass.** PostgreSQL 16.16, `server/tests/pg_store.rs` with TEST_DATABASE_URL, one passed in 0.39 s. Four batches of eight concurrent reservations admitted 2, 2, 1 and 0. Quotas counted in-flight starts. A second connection reran migrations and read heartbeat and explicit lease bounds, upgraded digest, generation, host key reference and audit event. Old-generation heartbeat and stale upgrade failed. SQL inspection found five workspaces, five key records and one extension audit event. Compose removed the isolated container, volume and network. |
| B1 · Feature build | **Pass.** Linux Kerberos build 5.022 s, feature Clippy 1.476 s and server tests 9.673 s on repeat. Missing `stddef.h` on the first bindgen run required the installed Clang resource include path and libclang library path. Kerberos development headers were available. |
| A1 · Images | **Live pass.** Repeated Docker builds took 1.604 s base, 1.794 s init, 29.382 s Kerberos server, 0.861 s FI and 0.882 s Risk. The default server image also built in 59.490 s and ran its help command. Both server variants and init specified UID and GID 1000. Both SBU builds initially failed to select Python correctly. Correcting the uv interpreter selection fixed both. Both image smoke scripts passed. External data queries were unrun. |
| A2 · Helper | **Pass.** `runtime.rs` tests the bin emptyDir and mount directions. `pod-init/src/lib.rs` tests mode 0755 and the relative workspace-ctl link. Both container and K3s sessions ran the staged helper. |
| A3 · SSH configuration | **Pass.** `cli/src/ssh.rs` covers missing files, existing Host and Match sections and repeated writes. The container test exercises the opt-out and isolated user config. Windows used the real Include mechanism with an isolated config path. |
| A4 · Storage and policy | **Pass.** CLI config, PVC tests and chart rendering covered default RWO, explicit class and ReadWriteOncePod. A permitted CIDR rendered. The chart rejected IMDS, a containing /7 and the default route. K3s used local-path RWO only. |
| A5 · Upgrade | **Pass.** Server tests changed the catalog digest, checked the new principal, host pin, owner, audit, live tunnel closure and preserved stopped state. Both stores reject stale generations. The live CLI and K3s checks below used the same image digest for the new generation. |
| A6 · Skills | **Pass with fixtures.** The HTTP test checked the workload header, rejected incorrect archive bytes, reread a rotated token and served the verified cache. A V2 fixture supplied the K3s archive. `agent-plugins` 2.1.0 validated both sources under `official` with zero errors, desktop 3034 bytes in 0.006 s and workspace 2731 bytes in 0.005 s. A real marketplace workload issuer was unrun. |
| B1–B3 · Identity | **Pass with tests plus live AD below.** Tests cover GUID byte order, account-disable bit, transitive security group filtering, wrong ID with identical CN, 60-second cache invalidation, fresh sweeps, 401 and 503. A local Graph HTTP fixture exercised object IDs, security-only groups, disabled users and 429. Tests cover authority selection, paging origin checks and the CLI origin guard. A real Entra tenant was unrun. |
| Role isolation | **Pass.** The tunnel rejects API credential settings. The server integration test covers a live byte relay, replay refusal and HTTP 403 for browser Origin. Trace spans omit the query string. The single relay has no database, CA private key or workspace RBAC. The Windows GNU target check passed again after review in 1.42 s. |

### Real container SSH through the WebSocket relay

**Live pass** in 2.85 s on repeat. `scripts/container-smoke.py` ran the production API router in a test process with mutable directory and memory runtime adapters, a separate tunnel binary, the real init image and `agent-devbox-sshd-test`. The fixture signed and verified the ZIP with ssh-keygen before seeding the SHA-256 cache. This tests local signing and digest enforcement. It does not test marketplace signature issuance.

The client was OpenSSH 10.0p2 with OpenSSL 3.5.10. The container used Debian OpenSSH 9.2p1 (2+deb12u10) with OpenSSL 3.0.22.

1. After `open --editor none`, removing the cached cert forced synchronous Match refresh. Pinned SSH succeeded, status returned running, the repository was writable and the mounted skill was readable. Writing the skill returned `Read-only file system`.
2. A cert signed for a second workspace using the same key failed with exit 255. The server recorded `Certificate does not contain an authorized principal`.
3. Local forwarding returned the preview body. Reverse forwarding with ExitOnForwardFailure returned 255 and `remote port forwarding failed`.
4. The stopped proxy returned 3 with zero stdout bytes. Show still reported stopped. A stopped upgrade cleared the cached cert without waking the pod.
5. A separate authenticated SSH command printed `connected` and slept. Removing the group and forcing a fresh sweep terminated that open process with SSH exit 255 in 0.050 s. The workspace became stopped. Docker removed the named test containers.

## Windows, AD and K3s

**Live setup.** The lab preceded the final cache-index hardening, query-free tracing and Graph fixture tests. Those changes passed the repeated local checks. The live cluster was not redeployed for them. Preflight passed on the Citrix profile with CPU capped at 60%, GPU disabled, 35 ms proxy delay and 16 blocking ASR rules. All four directory lab services were healthy. The cluster ran K3s v1.37.3+k3s1 on Ubuntu 24.04.5. The API used real Kerberos, SASL LDAP and a namespace-scoped KubeRuntime with an in-memory store. PostgreSQL was exercised separately. The tunnel ran in its own restricted namespace with token automount disabled. The default relay account could not read workspace pods. A separate TLS listener served the lab without changing the pilot.

| Check | Observed result |
| --- | --- |
| Windows build | **Pass.** Windows 10.0.26300.0. The x86_64-pc-windows-gnu release build took 41.685 s initially and 10.729 s after the quoting fix. The lab signature verified locally and Windows reported Valid. |
| SSO and access | **Live pass.** Non-admin Bob and Carol both returned 0 for doctor and whoami with SSPI Negotiate. Doctor warned about editor commands absent from PATH. Bob's FI environment check returned allowed and 0. Carol's returned false and 3, the missing AD objectGUID matched the temporary security group, and the request URL ended in `/request/sg-fi-dev-data`. |
| Workspace | **Live pass.** Creation took 5.740 s on a warm node with imported images. The restricted FI namespace contained a 1/1 StatefulSet and a bound 1 GiB local-path claim. SSH verified the pinned host and ran workspace-ctl. |
| Windows OpenSSH | **Live pass.** OpenSSH_for_Windows_10.4p1 with LibreSSL 4.3.3 used the global Include, Match and ProxyCommand. The private key ACL showed only the owner with full control. Inbox 9.5p2 with LibreSSL 3.8.2 rejected nested quoting with `Missing Match criteria`. Avoiding nested quotes for shell-safe executable paths fixed this. Both clients returned 0 with the revised stanza. |
| Expiry | **Live pass.** An early PowerShell harness parsed multiline JSON one line at a time. A follow-up piped process was stopped after a hang. A fresh noninteractive batch run waited past the real five-minute expiry at 19:56:08 Windows time. At 19:56:53 SSH silently refreshed the cert, returned running and exited 0 in 2015 ms. The replacement expired at 20:01:35. |
| Shared HTTP/1.1 proxy | **Failed.** The trusted direct WSS control passed. The standard inspecting proxy returned 502 on the WebSocket path and SSH exited 255. Proxy diagnostics reported upstream certificate verification failure, unable to get local issuer certificate. Its trust configuration was left unchanged. |
| Isolated inspecting proxy | **Live pass.** A disposable Winbox proxy trusted the lab issuer. Only the test process trusted its inspection CA. An inspection hook recorded `HTTP/1.1 101` for the WebSocket upgrade and the in-pod command exited 0. This covers inspected WSS. API SSO used direct verified HTTPS. |
| Pod egress | **Live pass.** The VM could reach the internet control (301). The pod reached the allowed control API (200). Pod probes to public HTTPS and IMDS each failed with curl exit 7. The workspace firewall reject counter progressed from 0 to 1 to 2 packets. |
| Preview | **Live pass.** Bob's loopback-only local forward to pod port 8080 served the expected marker in headless Edge 157.0.4341.46. A loopback bind by itself cannot isolate users on a multi-session host. |
| Upgrade | **Live pass.** Dry-run succeeded. Upgrade completed in 1793 ms and rotated generation 1 to 2. The replacement pod returned generation 2 and read the existing preview file. The host key, StatefulSet UID and PVC UID stayed identical. |
| In-pod control | **Live SSH pass.** Status returned running, extend returned true and the skill was accessible through the home symlink. Stop cut the requesting SSH connection (255) before a JSON acknowledgement. The relay logged one session closed for `pod requested stop`. K3s showed zero replicas and no pod. |

### Open-session revocation and stopped-state controls

**Live pass.** With access still granted, the stopped proxy returned 3 in 378 ms with **zero stdout bytes**. Stderr said `workspace is stopped` and suggested the explicit open command. Show reported stopped before and after. The StatefulSet remained at zero.

Only then did an explicit open wake the workspace. Windows SSH printed `connected`. A marker and the running 310-second sleep were verified inside the pod before group removal at 04:02:36.686 UTC. The scheduled 120-second sweep detected the missing required group at 04:03:21.865. The relay logged one active session revoked for that group at 04:03:21.897, **45.211 seconds after removal**. Windows SSH returned 255 after 47.220 seconds total. By 04:03:22.680 the disconnect and zero replicas were both confirmed.

After restoring membership, the access check again returned allowed. The stopped proxy repeated the same denial in 336 ms with exit 3, zero stdout bytes and both live and desired state still stopped. This distinguishes a deliberate stopped-state refusal from an entitlement failure.

### Editor gate

**Failed in noninteractive Windows Session 0.** Both tests targeted `/work/repo` with isolated profiles and `remote.SSH.localServerDownload=always`. Providing the public trust roots to Node fixed the initial extension installation certificate error.

- VS Code 1.151.1 with Remote-SSH 0.128.0 timed out after 17 seconds and again with a 92-second timeout, including local-server mode.
- Cursor 3.34.23 with Remote-SSH 1.1.20 timed out after 120 seconds without receiving install data, including a retry after correcting inbox Match parsing.
- A file-fed shell ran a marker. A redirected pipe reproduced the stall even with Match removed for diagnosis. SSH logged `exec request accepted` while the remote shell waited on input. No usable editor server appeared. These observations do not establish whether a server archive needs pre-staging. The fallback and verification steps are in [porting.md](porting.md).

**Unrun** inside a functioning editor were server download completion, opening the folder, terminal control, skill invocation and AI tasks. Shell and browser passes above are independent. Strict ASR and interactive desktop testing were skipped to preserve an existing active desktop session. Diagnostics showed zero Defender/ASR events and zero application crashes during the sampled retries.

### Cleanup

The required group was absent initially. Only Bob was added to the temporary group. After restoring and checking membership, the test verified the group ID and sole member, deleted that group and confirmed it was absent. Both Windows run directories were removed and checked. Test listeners and forwarding processes were stopped. Both namespaces, the bound volume, imported image references and the two lab containers were removed. Winbox status, AD status and work-lab status all exited 0 with four healthy AD services, six ready lab deployments and five HTTP 200 responses.

## Still unverified on real corporate VDI / AKS

- Interactive VS Code and Cursor installation, silent reconnect, offline extension and AI execution, skill discovery, model traffic origin and any required server staging.
- Approved code signing, executable paths including spaces, profile persistence, strict ASR, WDAC, AppLocker, EDR and isolation on shared desktops.
- Corporate proxy trust, long-lived WebSockets, large Kerberos headers, service key rotation, disabled and nested accounts on corporate AD, LDAPS and live Entra federation and Graph.
- AKS scale from zero, CSI ReadWriteOncePod, disk limits and zones, production CNI policy and IMDS enforcement, and combined API, PostgreSQL and cluster recovery.
- Marketplace workload authorization and rotation, private registry and package mirrors, read-only SBU data access, Key Vault and External Secrets.
