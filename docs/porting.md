# Porting `agent-devbox` to work

This repository is public and uses `contoso` / `example.com` placeholders throughout. Every spot that must change in the private work copy is marked `PORT:` (`rg 'PORT:'`).

Never commit real org names, internal hostnames, cluster names, keytabs, secrets or employee data back to GitHub.

The design is in [apps.md](apps.md). Operator steps are in [apps-operations.md](apps-operations.md), and the starter and build pipeline in [app-template.md](app-template.md). Each lists its own `PORT:` values. This page holds what to settle, set and check before the first app is created.

## 1. Settle in writing

| # | Area | Question | Why it matters |
| --- | --- | --- | --- |
| 1 | GitHub organization | Can a dedicated organization hold app repositories and nothing else, with three GitHub Apps installed on **all** its repositories? | An App cannot add a new repository to its own selected-repository installation, so the Apps need the whole organization. A dedicated organization keeps that scope to app repositories. |
| 2 | GitHub App permissions | Provisioning App: repository administration, repository custom properties, organization custom properties (read), and Actions write on the platform repository only. Content App: contents only, **no Workflows permission**. Fetch App: contents read only, its key stored in the platform repository for the build workflow. Approved as three separate Apps? | Every content token is narrowed to one repository ID. Without the Workflows permission GitHub itself refuses a pushed workflow file. Repository creation and the organization property search cannot be narrowed to one repository, so those two calls use an organization-wide provisioning token. |
| 3 | Where releases are built | May the dev deployer build each release in a locked-down pod in the cluster (`artifactSource: pod`), or must every image come from the company's pipeline (`github`)? | A pod build needs no workflow, artifact, fetch App or runner pool, and takes seconds. If policy requires the pipeline, question 4 applies as well. |
| 4 | Platform repository, only for `github` builds | Which repository owns `app-release.yml`, and may the provisioning App dispatch it? Its Actions secrets are the read-only fetch App's (`ADB_FETCH_APP_ID`, `ADB_FETCH_APP_KEY`). Are its runners ephemeral, with a separate pool for the build job? | One workflow in one repository builds every app. App repositories have Actions disabled. |
| 5 | Registry | Push rights to `apps-dev/*` for the dev deployer, and to `apps-prod/*` with read on `apps-dev/*` for the prod deployer? | No build holds a registry credential. The dev deployer pushes each image after checking its evidence, and the prod deployer copies by digest. |
| 6 | App origins | Two registrable domains for app origins (dev reviews, production), different from the management site, with wildcard DNS and certificates? | `__Host-` session cookies and separate sites stop one app's script from planting cookies on another app or on the portal. |
| 7 | Gateway | **Work must provide Traefik 3.8 or later for app origins** (or an equivalent, once support for it is added). Who runs it, and in which clusters? The management site can keep its own ingress. | It asks the API about every request, keeps cookies and forged identity headers from the app, cuts every response at 60 seconds and refuses protocol upgrades. The cut is half of the two-minute revocation bound. ingress-nginx cannot do it and is retired. |
| 8 | Management ingress | Does it accept large Kerberos `Negotiate` headers (16–32 KB)? | Tickets for people in many AD groups exceed default header limits. |
| 9 | Network policy | Which CNI is deployed, and does it enforce `NetworkPolicy` for egress, the metadata address (`169.254.169.254`) included? | App pods get no egress. That rests on the CNI. |
| 10 | Audience directory | Is the audience for app viewers resolved in AD or in Entra? | One directory decides who can view. The catalog can mix both for builders; grants cannot. |
| 11 | Desktop | May builders run the signed `agent-devbox.exe` from their own agent (Cursor, GitHub Copilot, pi or OpenCode)? Which path may it run from, and does that path persist across logoff? Does Defender block programs that are new or rare (attack surface rule `01443614-cd74-433a-b99e-2ecdc07bfc25`)? | The CLI is the builder's only tool. It acts with the builder's own sign-in. That rule flagged the CLI in the lab, in audit mode. Where it blocks, each new version needs an exclusion or a wait, and a signature alone may not be enough. |
| 12 | Backup | Where does the nightly control-plane dump go, who can read it and what are the recovery objectives? | PostgreSQL is the only record of grants and approvals. |

## 2. Values to replace

| Area | Placeholder | Work value | Where |
| --- | --- | --- | --- |
| API URL | `https://devbox.contoso.internal` | The internal HTTPS origin | CLI default in `crates/cli/src/args.rs`, Helm values |
| Kerberos | Service principal and keytab | `HTTP/<devbox-host>@<REALM>`, `krb5.conf` and a keytab the non-root user can read | `api.kerberosSecret` |
| LDAP | Domain, server and bind | The AD domain and an LDAPS endpoint | `api.directoryEnvSecret` |
| Entra, if used | Tenant and client IDs | Tenant, API app registration and Graph group lookup | `api.directoryEnvSecret` |
| Catalog | Directory group IDs and access links | Real `objectGUID`s or Entra object IDs, and where to request access | `catalog/envs.toml`, supplied as the ConfigMap in `api.catalogConfigMap` |
| Database and sessions | Local PostgreSQL | A PostgreSQL 16 URL and a random `ADB_JWT_SECRET` | `api.existingSecret` |
| Images and root CA | Public images | Internal mirrors pinned by digest, and the corporate CA bundle | Helm values, `crates/*/Dockerfile`, `examples/apps-dashboard/Dockerfile`, `pipeline/recipe/` |
| Preview and runtime images | None | One `dev` and one `runtime` image per template, built from `examples/apps-dashboard` and pinned by digest ([how](apps-operations.md#images-for-previews-and-builds)) | `apps.deployer.dev.preview.images`, `apps.deployer.dev.runtimeImages` |
| Windows CLI and skill | None | Publish the signed `agent-devbox.exe` and `skills/desktop` through the `agent-plugins` release pipeline | `agent-plugins` |

### Directory settings

| Setting | How to supply and verify it |
| --- | --- |
| AD | Build the server image with `--build-arg FEATURES=kerberos`. Set `api.kerberosSecret` to a Secret with `http.keytab` and `krb5.conf`. Register the HTTP service principal for the API hostname. The chart uses the keytab for both acceptor and LDAP client credentials. Grant only directory read access. |
| LDAP | Reference a Secret with `api.directoryEnvSecret`. Set `ADB_LDAP_URL`, `ADB_LDAP_DOMAIN` (DNS realm) and `ADB_LDAP_BASE_DN`. The default bind is SASL GSSAPI. A simple bind requires LDAPS and both `ADB_LDAP_BIND_DN` and `ADB_LDAP_BIND_PASSWORD`. Test with nested security groups and a disabled account. |
| Entra | Set `ADB_ENTRA_TENANT_ID`, `ADB_ENTRA_CLIENT_ID` and exactly one of `ADB_ENTRA_CLIENT_SECRET` or `ADB_ENTRA_TOKEN_FILE`. For federation, mount the rotating assertion separately on the API and configure the matching issuer, subject and audience. Grant Graph permission to read account status and transitive security groups. |
| Hybrid identity | Keep AD as the owner authority and verify that Entra `onPremisesImmutableId` is the base64 encoding of the binary AD `objectGUID` before enabling Entra environments. Deployments using another source anchor need an explicit mapping. Do not join accounts by UPN, CN or display name. |

## 3. Try it on `winbox` first

`winbox` (`ssh winbox`) shows how a tool behaves under Defender's attack surface rules and behind a TLS-inspecting HTTP/1.1 proxy. Check that `agent-devbox doctor` passes there. The CLI needs no setting of its own: it reads the Windows certificate store, `HTTPS_PROXY` and `NO_PROXY`. `NO_PROXY` must name the API's address if the proxy does not pass it on. Other tools behind that proxy need:

- `git` on Windows: `http.sslBackend=schannel`
- `uv`: `UV_SYSTEM_CERTS=1`
- `npm` and Node: `NODE_EXTRA_CA_CERTS`

Check trust in both directions. The desktop must trust the inspection CA, and the proxy must validate the upstream chain and hostname. Keep TLS and revocation checking on.

## 4. Verify on the real services

The [test report](apps-report.md) lists what ran in the lab. None of these ran against real GitHub, AKS, ACR, Entra or a corporate AD through this code. Each is marked `PORT: verify` in the code where it applies.

- **GitHub REST.** The `/repositories/{id}/...` alias, the `organization_custom_properties` permission key, the repository-creation permission for an App, the property search syntax, nested paths in one create-tree call, the workflow dispatch body, and that a commit created with explicit author and committer is unsigned and reproducible. Also: the property search works with `organization_custom_properties: read` alone, `metadata: read` alone reads a private repository and its property values, the format of a run's `path` (with or without an `@ref` suffix), and what `head_branch` holds for a run dispatched on a tag.
- **GitHub plan.** Custom properties and disabling Actions per repository on the plan in use. No branch ruleset, required reviewer, environment approval or attestation is needed.
- **Empty repositories.** The Git Data API refuses an empty repository, so provisioning writes one commit on a branch named `adb-init`. Confirm `draft` and `main` start absent.
- **Build workflow.** A real run: the fetch job's narrowed token and property check, a build job with no secrets and no OIDC token, and the artifact layout as the dev deployer reads it.
- **Deployer.** Server-side apply and RBAC in the app namespace, NetworkPolicy enforcement by the CNI (no egress from an app pod, including DNS and the metadata address), `skopeo` copies that preserve the digest, two Ingresses on one host, and artifact download through the proxy.
- **Previews and pod builds.** The admission policy accepts the preview pod and refuses anything else on work's Kubernetes version. The dev deployer reaches a runner's port and nobody else does: from another app's pod and from the gateway, a request to port 9000 must time out. The `dev` image starts under work's pod security, runtime class and image policy, Chromium included. Measure the first preview on a node that has not pulled the image, and set the dev quota and `PREVIEWS_IN_ALL` for the number of people who edit at once (30 in the lab's settings).
- **Waiting requests.** The CLI and the dev deployer each hold a request to the API open for up to 20 seconds. Confirm that no proxy or ingress between them cuts it sooner or buffers the answer.
- **Gateway.** The forward-auth contract on work's Traefik, including the 60-second cut, and across clusters that `X-Forwarded-Host` reaches the API.
- **Directory.** Sign-in from Windows, nested groups and a disabled account work against a Samba domain over LDAP with the Kerberos service principal. Repeat them against the corporate AD over LDAPS, with someone who is in several hundred groups. Entra group resolution never ran.
- **Desktop.** One whole app, made by a builder's own agent (the lab stopped at the agent finding the skill, because its model needs a sign-in). The signed CLI on the corporate VDI: AppLocker or WDAC, EDR, Windows sign-in through the proxy, and whether its state folder persists across logoff.
