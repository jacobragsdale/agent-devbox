# Operating managed applications

How to install, run and recover the managed-applications side of agent-devbox: the API
settings, the app namespaces, the gateway, the two deployers and the database backup.
[`apps.md`](apps.md) explains the design. Everything here is off by default. With
`apps.enabled: false` and `apps.backup.enabled: false`, the chart renders only the API.

Files:

- `deploy/helm/agent-devbox/`: the chart (values under `apps:`).
- `deploy/gateway/`: proxy settings the chart does not own (the K3s Traefik
  HelmChartConfig, and templates for the objects that hold the gateway secret).
- `deploy/helm/agent-devbox/files/`: the dump and restore scripts.

The app side of the chart ran on a disposable K3s v1.37 cluster with Traefik 3.8.1
(`scripts/apps-cluster-e2e.py`), with the API and both deployers on the host. See the
[test report](apps-report.md) for what that covered. The API Deployment and
the backup CronJob have only been rendered. The backup scripts were run against
PostgreSQL 16 in Docker. With `api.enabled=false` the chart renders no Namespace for the
release namespace, so create it first or install with `--create-namespace`.

## Install order

Each step is a `helm upgrade --install` of the same release with more values set, plus
the objects the chart cannot hold. Names below are the defaults.

1. **API with apps enabled.**
   - Create the Secret `agent-devbox-apps-api` in the release namespace (see
     [Secrets](#secrets)).
   - Set `apps.enabled=true`, `apps.managementHost`, `apps.domains.*`, `apps.api.source`
     and its settings, and the groups.
   - The server image must contain the app templates at `apps.api.templatesDir`
     (`/opt/agent-devbox/templates`).
   - Check with `kubectl -n adb-system logs deploy/agent-devbox-api` that the API
     starts with apps on.
2. **App namespaces.** Set `apps.deployer.dev.enabled=true` and
   `apps.deployer.dev.replicas=0`. Do the same for prod if prod runs in this cluster.
   The chart creates:
   - each app namespace (PSA `restricted`, default-deny NetworkPolicy, ResourceQuota,
     LimitRange);
   - the `adb-api` auth Service;
   - the gateway objects (Traefik Middlewares);
   - the deployer's ServiceAccount, Role and NetworkPolicy, with its Deployment at
     zero replicas;
   - a ValidatingAdmissionPolicy and binding that limit what that deployer may write
     (see [Deployer admission policy](#deployer-admission-policy)).

   Then create the wildcard TLS Secret (`tlsSecret`) in each app namespace.
3. **Gateway middleware.** Run Traefik 3.8 or later for the app origins (on K3s, install
   `deploy/gateway/k3s-traefik-config.yaml`). Then create the secret Middleware in each
   app namespace from `deploy/gateway/traefik-gateway-secret.yaml`. Until it exists app
   routes fail closed, because Traefik does not serve a router whose Middleware is
   missing.
4. **Dev deployer.**
   - Create the Secret `agent-devbox-deployer-dev`.
   - Set `apps.deployer.dev.replicas=1`.
   - Check that `kubectl -n adb-system logs deploy/agent-devbox-deployer-dev` shows
     passes without errors.
   - Release a test app to dev and open it.
5. **Prod deployer.**
   - Create `agent-devbox-deployer-prod`.
   - Set `apps.deployer.prod.replicas=1` (and `enabled=true`), in this release or in a
     release on the prod cluster (see
     [Deployer in another cluster](#deployer-in-another-cluster)).
   - Promote the test app.

Backups (`apps.backup.enabled`) can be turned on at any step and do not depend on
`apps.enabled`.

### Deployer in another cluster

At work, prod apps may run in a cluster without the API. Install the chart there with:

```yaml
api: {enabled: false}
apps:
  enabled: true
  managementHost: devbox.contoso.internal          # PORT:
  domains: {dev: ..., prod: ...}                   # same values as the API cluster
  gateway:
    authzUrl: https://devbox.contoso.internal/gateway/v1/authz   # PORT:
  authService:
    externalName: devbox.contoso.internal          # PORT:
    port: 443
    annotations:
      traefik.ingress.kubernetes.io/service.serversscheme: https
      traefik.ingress.kubernetes.io/service.passhostheader: "false"
  deployer:
    apiUrl: https://devbox.contoso.internal        # PORT:
    apiEgress: {cidrs: ["<api-address>/32"], ports: [443]}
    kubeApiEgress: {cidrs: ["<api-server-address>/32"], ports: [443]}
    prod: {enabled: true}
```

The `/_adb/` Ingress then reaches the API over HTTPS by its public name, which is what the
two annotations are for. The API reads the app host from `X-Forwarded-Host`, so the
management site's own proxy must pass on the value this Traefik sends. PORT: verify; this
shape has only been rendered.

## Values

Every value added for apps, under `apps:`. `PORT:` marks a value that changes at work.

### Sites

| Value | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | Renders the API settings, app namespaces, gateway objects and deployers. |
| `managementHost` | `""` (= `ingress.apiHost`) | PORT: host of the API and portal. |
| `siteLabels` | `2` | Labels in a registrable domain, used by the same-site check. PORT: `3` under a two-label public suffix such as `co.uk`. |
| `domains.dev`, `domains.prod` | `contoso-apps-dev.internal`, `contoso-apps.internal` | PORT: parents of app origins (`<name>.<domain>`). A leading `*.` and upper case are accepted. |

The chart fails when an app domain equals the management host, lies inside the
management site, or contains it. It compares the last `siteLabels` labels, because the
chart has no public-suffix list. Keep dev and prod on different sites as well:
browsers treat two origins on one site as same-site, so a cookie that a dev app's script
sets for its parent domain reaches every dev app. The chart does not enforce this.

### API (`apps.api`, rendered when `api.enabled`)

| Value | Default | Env var |
| --- | --- | --- |
| `portalUrl` | `""` (= `https://<managementHost>`) | `ADB_PORTAL_URL` |
| `templatesDir` | `/opt/agent-devbox/templates` | `ADB_TEMPLATES_DIR` |
| `source` | `memory` | `ADB_SOURCE` (`memory`, `local`, `github`) |
| `sourceLocal.dir` | `/var/lib/agent-devbox/source` | `ADB_SOURCE_LOCAL_DIR` |
| `sourceLocal.buildCommand` | `""` | `ADB_SOURCE_LOCAL_BUILD_COMMAND` |
| `sourceLocal.existingClaim` | `""` | PVC mounted at `sourceLocal.dir` |
| `github.apiUrl` | `https://api.github.com` | `ADB_GITHUB_API_URL` (PORT:) |
| `github.org` | `""` | `ADB_GITHUB_ORG` (PORT:, required for `github`) |
| `github.provisioningAppId`, `github.contentAppId` | `""` | `ADB_GITHUB_PROVISIONING_APP_ID`, `ADB_GITHUB_CONTENT_APP_ID` (PORT:) |
| `pipeline.repo`, `.workflow`, `.ref` | `""`, `app-release.yml`, `main` | `ADB_PIPELINE_REPO`, `_WORKFLOW`, `_REF` (PORT:) |
| `adminGroup`, `approverGroup` | `""` | `ADB_ADMIN_GROUP`, `ADB_APPROVER_GROUP` (PORT:) |
| `audienceDirectory` | `ad` | `ADB_AUDIENCE_DIRECTORY` (`ad` or `entra`) |
| `existingSecret` | `agent-devbox-apps-api` | Secret mounted at `/run/secrets/apps` |
| `secretKeys.githubProvisioningKey` | `github-provisioning-key.pem` | `ADB_GITHUB_PROVISIONING_KEY_PATH` (source `github` only) |
| `secretKeys.githubContentKey` | `github-content-key.pem` | `ADB_GITHUB_CONTENT_KEY_PATH` (source `github` only) |
| `secretKeys.deployerTokenDev`, `.deployerTokenProd` | `deployer-token-dev`, `deployer-token-prod` | `ADB_DEPLOYER_TOKEN_DEV_FILE`, `ADB_DEPLOYER_TOKEN_PROD_FILE` |
| `secretKeys.gatewaySecret` | `gateway-secret` | `ADB_GATEWAY_SECRET_FILE` |

The domains become `ADB_APPS_DEV_DOMAIN` and `ADB_APPS_PROD_DOMAIN`. Set a key name to
`""` to leave out both the file and its env var.

Replicas: the API runs one source read or save of an app at a time. Up to three more wait
for their turn, for ten seconds at most, and any other is refused with 409 `app_busy`. The lock lives in each API process
(`crates/server/src/apps/io_lock.rs`), so it holds per replica. The draft's
compare-and-swap still keeps concurrent saves correct across replicas; what is lost is
the bound of one in flight per app. The chart's `api.replicas` defaults to 2. In the
pilot, run the API with `api.replicas: 1`. With more replicas, the bound is one per app
per replica.

### Gateway (`apps.gateway`)

Traefik 3.8 or later is the only gateway for app origins: it can cut every response at 60
seconds and refuse protocol upgrades, which the [revocation bound](#revocation-bound)
needs. PORT: work must run one, whatever serves the management site.

| Value | Default | Meaning |
| --- | --- | --- |
| `namespace`, `podLabel` | `kube-system`, `app.kubernetes.io/name=traefik` | Proxy pods. App pods accept connections from these only (`--gateway-namespace`, `--gateway-pod-label`). `podLabel` is required as `key=value`: the chart fails without it, and so does the deployer, because every pod in the gateway namespace could then reach app pods and skip forward auth. PORT: |
| `ingressClass` | `traefik` | `ingressClassName` of app Ingresses. PORT: |
| `authzUrl` | `""` (in-cluster API) | Where the proxy sends every request. Required without the API in this cluster. |
| `extraIngressAnnotations`, `extraAuthIngressAnnotations` | `{}` | Merged into app Ingresses and `/_adb/` Ingresses. The admission policy refuses any other annotation. |
| `traefik.entryPoint` | `websecure` | `router.entrypoints` of app routers. |
| `traefik.routerWriteTimeout` | `60s` | The 60-second response cut (Traefik v3.8+). |
| `traefik.secretMiddleware` | `adb-gateway-secret` | Operator-made headers Middleware that adds the gateway secret. `""` sends no secret. |
| `traefik.safeNaming` | `false` | Match Traefik's CRD `safeNaming` (`<ns>_<name>` references). |

The chart fails if `secretKeys.gatewaySecret` is set while `secretMiddleware` is empty,
because the API would then expect a secret that the proxy never sends. The reverse is not
useful outside a dev-auth lab: an API without a gateway secret refuses every authz call
unless `ADB_DEV_AUTH` is on (`gateway_secret_ok` in `crates/server/src/apps/gateway.rs`).

### Auth Service (`apps.authService`)

| Value | Default | Meaning |
| --- | --- | --- |
| `name`, `port` | `adb-api`, `8080` | Service in each app namespace behind `/_adb/` (`--auth-service-name`, `--auth-service-port`). |
| `type` | `ExternalName` | `ExternalName` or `EndpointSlice`. |
| `externalName` | `""` (= `agent-devbox-api.<ns>.svc.cluster.local`) | DNS name of the API. |
| `addresses` | `[]` | `EndpointSlice` mode: fixed IPv4 addresses of the API. |
| `annotations` | `{}` | Service annotations, for example Traefik backend scheme. |

`ExternalName` is the default because it follows the API wherever DNS points, and it
needs no addresses in values. Traefik routes to it only with
`providers.kubernetesIngress.allowExternalNameServices`, a cluster-wide switch that
`deploy/gateway/k3s-traefik-config.yaml` turns on.

Switch to `EndpointSlice` when that switch is not acceptable, or when a policy forbids
ExternalName Services (CVE-2021-25740 guidance). The chart then renders a selector-less
ClusterIP Service and an EndpointSlice `<name>-static` with the given addresses. Use
addresses that do not change, such as an internal load balancer, never pod IPs.

### Deployers (`apps.deployer`)

Shared:

| Value | Default | Meaning |
| --- | --- | --- |
| `image.repository`, `.tag`, `.pullPolicy` | `contoso.azurecr.io/agent-devbox/deployer`, `0.1.0`, `IfNotPresent` | PORT: internal registry, pinned. |
| `apiUrl` | `""` (in-cluster API) | `--api-url`. Required without the API. |
| `apiEgress.cidrs`, `.ports` | `[]`, `[443]` | Egress to an external API. Empty: the in-cluster API pods. |
| `kubeApiEgress.cidrs`, `.ports` | `[]`, `[443, 6443]` | PORT: Kubernetes API server addresses. Required. |
| `intervalSecs` | `15` | `--interval-secs`: the longest time between two passes. A deployer also waits on the API and starts a pass as soon as something else is asked for, so this bounds only how long a hand edit or a dead pod goes unnoticed. |
| `maxRemovalsPerPass` | `5` | `--max-removals-per-pass`: the most running Deployments (one replica or more, ready or not) that one pass removes. Every removal counts except a production release replaced by the app's newer serving release. The rest wait for later passes, and the pass logs an error that names the next ones. |
| `workDir` | `/var/tmp/agent-devbox-deployer` | `--work-dir`. The emptyDir is mounted at the parent directory, which is also `TMPDIR`. |
| `appResources.*` | `100m`, `128Mi`, `500m`, `384Mi`, `128Mi` | `--cpu-request`, `--memory-request`, `--cpu-limit`, `--memory-limit`, `--ephemeral-storage` of every app pod. |
| `extraEnv` | `[]` | For example PORT: `HTTPS_PROXY`, `NO_PROXY`. |
| `resources`, `nodeSelector`, `tolerations` | | Deployer pod. |
| `admissionPolicy.enabled` | `true` | The [deployer admission policy](#deployer-admission-policy). PORT: needs Kubernetes 1.30 or later. |

Per target (`dev`, `prod`):

| Value | Default (dev / prod) | Meaning |
| --- | --- | --- |
| `enabled` | `false` | Renders the namespace, gateway objects and the deployer. |
| `replicas` | `1` | `0` keeps the deployer stopped while its namespace is prepared. Only `0` and `1` are accepted. |
| `namespace` | `""` (= release namespace) | Where the deployer pod and ServiceAccount live. |
| `appNamespace` | `adb-apps-dev` / `adb-apps-prod` | `--namespace`. The target's `apps.domains` entry is passed as `--apps-domain`, which the deployer requires: it refuses an entry whose host is not exactly one label under it. |
| `serviceAccountName` | `agent-devbox-deployer-<t>` | Also the Role and RoleBinding name. |
| `existingSecret` | `agent-devbox-deployer-<t>` | Mounted at `/run/secrets/deployer`. |
| `secretKeys.token`, `.registryAuth` | `token`, `registry-auth.json` | `--token-file`, `--registry-authfile`. |
| `secretKeys.githubToken` (dev) | `github-token` | `--github-token-file` (artifact source `github`). |
| `secretKeys.sourceRegistryAuth` (prod) | `source-registry-auth.json` | `--source-registry-authfile`. |
| `registry`, `insecureRegistry` | `registry.contoso.internal/apps-<t>`, `false` | PORT: `--registry`. |
| `sourceRegistry`, `insecureSourceRegistry` (prod) | `registry.contoso.internal/apps-dev` | PORT: `--source-registry`. |
| `registryEgress.cidrs`, `.ports` | `["10.40.10.0/24"]`, `[443]` | PORT: registry addresses. |
| `artifactSource` (dev) | `""` | Who builds releases: `pod` (this deployer, in a new pod per release), `github` (the platform repository's workflow) or `dir` (a program outside that writes files). The API follows it: it starts no build with `pod`. Prod must leave it empty. |
| `runtimeImages.<template>` (dev) | `{}` | `--runtime-image`, required with `pod`: the image a release's own layer goes on. PORT: by digest. |
| `preview.images.<template>` (dev) | `{}` | `--preview-image`: the development image that runs previews and, with `pod`, builds releases. Empty: no previews. PORT: by digest. |
| `preview.resources.*` (dev) | `250m`, `512Mi`, `2`, `1536Mi` | Requests and limits of each preview and build pod. |
| `artifactDir.path`, `.existingClaim` (dev) | `/var/lib/agent-devbox/artifacts`, `""` | `dir` source, PVC mounted read-only. |
| `github.apiUrl`, `.pipelineRepo`, `.egress` (dev) | `https://api.github.com`, `""` (= `apps.api.pipeline.repo`), `[]` | PORT: `github` source and its egress. With source `github` the dev deployer also gets `--pipeline-workflow .github/workflows/<apps.api.pipeline.workflow>` and `--pipeline-ref <apps.api.pipeline.ref>`. |
| `maxArtifactBytes` (dev) | `""` (= 2 GiB) | `--max-artifact-bytes`, the cap on the artifact zip and on the `image.tar` in it. Below 4 GiB (at most 4294967294), because artifacts are plain zips and the deployer refuses zip64. Empty or `0` keeps the default; the chart fails on anything else outside 1 to 4294967294. |
| `workDirSize` | `5Gi` / `1Gi` | emptyDir `sizeLimit` and ephemeral-storage request. |
| `tlsSecret` | `apps-<t>-wildcard-tls` | PORT: wildcard certificate Secret in the app namespace. |
| `appImagePullSecrets` | `[]` | `--image-pull-secret`. |
| `quota.*` | 60 pods dev, 40 prod | ResourceQuota of the app namespace. On dev, `limits.cpu` is what runs out first: 80 is room for 40 pods of 2 CPUs. Previews take at most 30 of them, five for one owner (`PREVIEWS_IN_ALL` and `PREVIEWS_PER_OWNER` in `crates/protocol/src/apps.rs`), so that reviews and builds always find room. PORT: raise the quota and those two together. |
| `limits.*` | 500m/384Mi default, 1/1Gi max (dev 2/1536Mi) | LimitRange of the app namespace. |

What each deployer gets:

- A ServiceAccount, and a Role and RoleBinding in its own app namespace only, with no
  ClusterRole:
  - `apps/deployments`, `services`, `networking.k8s.io/networkpolicies` and `ingresses`:
    `get, list, create, patch, delete`;
  - `pods`: `list`. It cannot create, read or enter a pod; it reaches a preview's runner over
    the network, with a token of its own for each pod.
- A `restricted` pod: non-root, read-only root, all capabilities dropped, RuntimeDefault
  seccomp.
- Secrets mounted as files, no Service, and `Recreate` updates, so two passes never run
  together.
- A NetworkPolicy that allows no ingress, and egress only to DNS, the API, the
  Kubernetes API, the registries, the runners in preview and build pods (dev), and GitHub
  (dev with source `github` only).

App pods get no ServiceAccount token: the deployer sets
`automountServiceAccountToken: false` on them. The chart does not change the namespace's
`default` ServiceAccount.

### Images for previews and builds

Each template needs two images in the registry, built together from one checkout and pinned by digest:

```bash
REPO=$PWD VENDOR_DIR=<directory with the Basis UI tarball> \
TAG=<registry>/apps-dev/dashboard-dev:<version> RUNTIME_TAG=<registry>/apps-dev/dashboard-runtime:<version> \
  docker buildx bake -f examples/apps-dashboard/docker-bake.hcl --push dev runtime
```

`dev` is about 1.8 GB, so pull it onto the nodes that run previews before people start: the first preview on a new node otherwise waits for it. `runtime` is about 140 MB, and every app of that template version shares it. A new template version needs both again.

With `artifactSource: pod` the dev deployer pulls `runtime` for each build, adds the app as one layer of some hundred kilobytes and pushes the result. No GitHub workflow, artifact or token is involved.

### What a deployer changes

The rules below are in `crates/deployer/src/converge.rs`, `runner.rs` and `artifacts.rs`.

- **Required flags.** The chart always passes `--apps-domain` and `--gateway-pod-label`,
  and the deployer refuses to start without either.
- **Removals.** A deployer removes an app's objects only in three cases:
  - the API marks the entry `absent`;
  - a dev review has expired;
  - the app's newer production release is ready and has taken over the route. The old one
    goes on the next pass, once the proxy has followed.

  A stamped Deployment that the API's answer does not name keeps serving, because after a
  restore or an empty answer, "missing" means the API forgot, not "remove". Each pass logs
  such Deployments once, as `stamped Deployments are missing from the desired list; left
  as they are`. They stay until the API marks them `absent` or an operator deletes them.
  `maxRemovalsPerPass` limits the removals above, except production replacements. A
  NetworkPolicy goes last, once no Deployment and no pod of its release is left.
- **Hand edits.** Every pass applies every object of the releases the API names, with
  server-side apply. An edit to a field the deployer sets, NetworkPolicy rules and gateway
  annotations included, lasts one pass. A field or an annotation that someone adds and the
  deployer does not set stays; on an Ingress, the
  [admission policy](#deployer-admission-policy) then refuses the deployer's apply, and the
  pass fails with that error until the annotation is removed.
- **Images.** Imports (dev) and copies (prod) run beside the passes, so a slow one never
  delays a pause or a removal. A release starts only once the registry says it holds the
  image. A failed import or copy is retried after 30 seconds, then at growing intervals of
  up to 15 minutes. After about six hours a build that still cannot be imported is reported
  as failed, with the last error.
- **Revisions.** The API gives every change of requested state a new revision: a
  release, pause, resume or removal. An entry whose revision is above every revision
  stamped on the app's Deployments may change what runs. An entry at the revision already
  stamped on its release must match the stamps: release number, release ID, image digest,
  and `agent-devbox.io/desired-state` (`serve` or `paused`). Any other entry is refused
  and logged. One exception: on dev, pausing or resuming an app gives all its reviews the
  same new revision, so each review at the app's highest revision is accepted.
- **Dev builds** (artifact source `pod`). The deployer starts a pod for the release, with the
  same policies as a preview, sends it the saved commit and waits for its five checks. It then
  removes the pod, whatever the outcome. The built pages come from the runner's record of the
  build, made before any of the app's code ran, and the backend's files from the API. A
  check that fails is reported with its reason and no image is pushed. Releases are built one
  at a time. A newer release of an app replaces one that still waits for its build, and one
  owner has at most four apps waiting.
- **Dev imports** (artifact source `github`). Before it imports a build, the dev deployer
  checks the workflow run:
  - its workflow is `--pipeline-workflow` in `--pipeline-repo`;
  - it was triggered by `workflow_dispatch` on `--pipeline-ref`;
  - it completed with conclusion `success`;
  - the `pipeline_commit` in `evidence.json` equals the run's commit;
  - `evidence.json` lists build checks, and every one passed.

  The zip must hold `image.tar` and `evidence.json` and nothing else, without zip64 and with
  sizes under `--max-artifact-bytes`. `image.tar` must be an uncompressed tar with the
  SHA-256 in the evidence. `skopeo` then pushes that file, verifying every blob, and the
  digest it stored is the one the deployer reports.

### Deployer admission policy

RBAC grants each deployer its verbs on whole resource types in its app namespace. On its
own, that would let the deployer, or anyone holding its token, do these things:

- patch or delete the chart's objects there (`default-deny-all`, the `adb-api` auth
  Service, the gateway objects);
- run a pod that mounts the wildcard TLS Secret;
- open egress;
- serve a host without forward auth.

For each enabled target the chart therefore renders a `ValidatingAdmissionPolicy` and
binding named `agent-devbox-deployer-<target>` (`admissionregistration.k8s.io/v1`,
Kubernetes 1.30 or later). They match only requests by that deployer's ServiceAccount in
its app namespace, use `failurePolicy: Fail`, and admit exactly what
`crates/deployer/src/manifests.rs` writes:

- **Ownership.** UPDATE and DELETE only of objects labelled
  `agent-devbox.io/managed-app=true` and `agent-devbox.io/target=<target>`, and every
  object it writes carries both labels. Chart objects have neither, so they are out of
  reach.
- **Deployments:**
  - `emptyDir` volumes only;
  - no `envFrom`, and no `env` taken from a Secret or ConfigMap;
  - no init or ephemeral containers;
  - `automountServiceAccountToken: false`;
  - the `default` ServiceAccount.
- **Services:** `ClusterIP` only, without `externalIPs`.
- **NetworkPolicies:** no egress rules, and ingress only from pods labelled
  `apps.gateway.podLabel` in `apps.gateway.namespace`.
- **Ingresses:**
  - class `apps.gateway.ingressClass`, no default backend;
  - hosts (rules and TLS) exactly one label under the target's app domain, as the
    deployer itself requires;
  - the annotations are the ones the chart passes to the deployer for that kind of Ingress
    (`/_adb/` to the auth Service, or any other route) and the deployer's own
    `agent-devbox.io/` stamps, and no others.

The policy does not restrict annotations on Deployments, Services or NetworkPolicies.

Operators and the chart are not affected, because their requests do not match. When an
app needs something this refuses, change the deployer and this policy together.

The policy ran on K3s v1.37 (`scripts/apps-cluster-e2e.py`, check 6). The rule against
other annotations is newer than that run, and has only been evaluated with cel-python over
the rendered chart. A real server also type-checks each expression against every matched
kind, and reports field references for other kinds as warnings in `status.typeChecking`;
that is expected. PORT: on a cluster older than 1.30, set
`apps.deployer.admissionPolicy.enabled=false` and record that the deployer's RBAC then
allows more than it uses.

### Backup (`apps.backup`)

| Value | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | Renders the CronJob, its PVC, ConfigMap, ServiceAccount and NetworkPolicy. |
| `image` | `docker.io/library/postgres:16` | PORT: pin by digest from the internal registry. Major version must match the server. |
| `schedule`, `timeZone` | `17 2 * * *`, `Etc/UTC` | Daily at 02:17 UTC. |
| `retain` | `14` | Dumps kept. |
| `storageClass`, `size`, `existingClaim` | `""`, `20Gi`, `""` | PORT: a class that is not the database's. The chart's PVC has `helm.sh/resource-policy: keep`. |
| `databaseUrlSecret.name`, `.key` | `""` (= `api.existingSecret`), `ADB_DATABASE_URL` | PORT: prefer a read-only role (`pg_read_all_data`). |
| `databaseEgress.cidrs`, `.ports` | `[]`, `[5432]` | PORT: PostgreSQL addresses. Required. |
| `runAsUser` | `999` | `postgres` UID in the stock image. |
| `resources` | 100m/128Mi, 1/512Mi | |

## Secrets

The chart names Secrets and never holds their content. Each Secret is mounted into
exactly one kind of pod.

| Secret (default name) | Keys | Mounted into | Who else can read it |
| --- | --- | --- | --- |
| `agent-devbox-api-secrets` | `ADB_DATABASE_URL`, `ADB_JWT_SECRET` (signs sessions) | API pods | Anyone who can `get secrets`, or create pods, in the release namespace. |
| `agent-devbox-apps-api` | `github-provisioning-key.pem`, `github-content-key.pem` (source `github`), `deployer-token-dev`, `deployer-token-prod`, `gateway-secret` | API pods, at `/run/secrets/apps`, mode 0440 | Anyone who can `get secrets`, or create pods, in the release namespace. |
| `agent-devbox-deployer-dev` | `token` (equal to the API's `deployer-token-dev`), `registry-auth.json` (push to the dev registry), `github-token` (artifact read, source `github`) | Dev deployer only | As above, in the dev deployer's namespace. |
| `agent-devbox-deployer-prod` | `token` (equal to `deployer-token-prod`), `registry-auth.json` (push to the prod registry), `source-registry-auth.json` (pull from the dev registry) | Prod deployer only | As above, in the prod deployer's namespace. |

Separation is by mount, not by RBAC. In one namespace, anyone who can create a pod can
mount any of these Secrets. At work:

- put each deployer in a namespace of its own (`apps.deployer.<t>.namespace`), or in its
  own cluster;
- grant `get secrets` and pod creation there only to platform operators.

The gateway secret has one more copy outside Secrets, because Traefik cannot read a Secret
for this purpose: the Middleware `adb-gateway-secret`, readable by anyone who can read
`middlewares.traefik.io` in the app namespace. The deployers cannot read it, and app pods
have no token. Rotate the secret by updating the API Secret and the Middlewares, then
restarting the API. Requests fail with 403 in between.

GitHub Apps (source `github`): three, each with its own key.

- **Provisioning App** (administration, custom properties): key
  `github-provisioning-key.pem` in `agent-devbox-apps-api`. Only the API holds it.
- **Content App** (contents only, no Workflows permission): key
  `github-content-key.pem` in the same Secret. Only the API holds it; it never reaches
  the build workflow.
- **Fetch App** (contents read only): used by the *fetch* job of the build workflow.
  Its ID and key are the Actions secrets `ADB_FETCH_APP_ID` and `ADB_FETCH_APP_KEY` in
  the platform repository (`apps.api.pipeline.repo`). Nothing in the cluster holds them.

The backup reads the database URL from `apps.backup.databaseUrlSecret`. This is the
API's own Secret unless a separate read-only role is configured.

Generate tokens and the gateway secret with `openssl rand -hex 32`.

## Gateway contract

What `GET /gateway/v1/authz` answers, checked in this order
(`crates/server/src/apps/gateway.rs`):

1. **403, plain `forbidden`,** in three cases:
   - the gateway secret is missing or wrong;
   - there is no `X-Forwarded-Host`;
   - the request carries `Service-Worker: script`. A service worker would keep serving
     cached pages to a viewer after their access is removed.
2. **The sign-in answer,** when there is no valid session for that host: 302 to
   `https://<app host>/_adb/login?rd=<path>` for GET and HEAD, and 401 for other methods.
   The session is checked before the host is looked up, so an unknown host gets the same
   answer, and a stranger learns nothing about which hosts are apps.
3. **One 403 page, "You do not have access",** when there is a session but the host is
   unknown, the app is paused, or the person has no access. The page is identical in all
   three cases and names nobody.
4. **200** otherwise, with `X-Adb-User` and an empty `Cookie`. The proxy sends the
   request to the app with no cookie at all.

authz never sends `Set-Cookie`, on any status. Sessions last 8 hours and are not
renewed; after that the person signs in again.

Sign-in, which starts and ends on the app origin:

1. `/_adb/login` on the app origin goes through the `/_adb/` Ingress to the API, with no
   authz step.
   - **Host.** It reads the host from `X-Forwarded-Host`, which Traefik sets from the
     browser's `Host`, or from `Host` when that is missing. The host must be exactly one
     label under the dev or the prod apps domain, or the answer is 400. Whether an app
     exists there is not looked up.
   - **Return path.** `rd` may be a path, or an absolute URL on the same host (a port in
     it is tolerated). Anything else becomes `/`.
   - **Hand-off.** It sets the pre-login cookie `__Host-adb-prelogin` for 10 minutes. It
     then redirects to `/gateway/v1/login` on the management site, with a `state` that
     binds the host to that cookie.
2. After sign-in, the management site mints a code for that host and that pre-login
   cookie, and redirects to `/_adb/callback` on the app origin.
3. The callback accepts the code only together with the matching pre-login cookie. A
   code is single use until its expiry plus 5 seconds. The callback then sets
   `__Host-adb-session` and redirects to the return path.

What the proxy must do for every app origin, and how Traefik does it. On K3s with Traefik
3.8.1 these ran: forward auth on every request, the sign-in redirect, header and cookie
stripping, a refused upgrade, a missing Middleware, and NetworkPolicy enforcement. The
60-second cut and the answer while authz is down come from Traefik's docs and source.

| Proxy duty | How |
| --- | --- |
| Call authz on every request, with no caching | `adb-forward-auth` Middleware, `forwardAuth.address` = authz URL. It has no cache. |
| Fail closed | When authz is down: 500. When a Middleware is missing: the router is not served (404). |
| Tell authz the real host, path, method and scheme | `trustForwardHeader: false`: incoming `X-Forwarded-*` are dropped, then Method, Proto, Host, Uri, For and Port are set from the request. |
| Send the gateway secret, and only what authz needs | Operator Middleware `adb-gateway-secret`, first in the chain, sets `X-Adb-Gateway-Secret`. `authRequestHeaders` passes that, `Cookie` and `Service-Worker` (authz answers 403 to `Service-Worker: script`). |
| Redirect to sign-in on the app origin | Non-2xx answers go to the client with their headers. A relative `Location` would be resolved against the authz URL, so the API sends an absolute one. |
| No cookie reaches the app, and `X-Adb-User` comes from authz | `authResponseHeaders: [X-Adb-User]`: Traefik deletes it from the request, then copies the API's value. `Cookie` is not listed, because an empty value would reach the app as an empty `Cookie:` line. Instead `adb-app-headers`, which runs after forwardAuth, deletes it. |
| Drop header aliases such as `X_Adb_User` | `aliasHeadersStrategy=delete` on the entry point (HelmChartConfig), and `adb-app-headers` deletes `X_Adb_User` and `X_Adb_Gateway_Secret`. |
| Remove the gateway secret before the app, and `Set-Cookie` from its responses | `adb-app-headers` deletes both. |
| Leave `/_adb/` alone (it sets and reads the sign-in cookies) | The `/_adb/` Ingress has no Middlewares. |
| Cut every response at 60 s | `router.respondingtimeouts.writetimeout: 60s`, per router, Traefik 3.8.0 and later (K3s v1.35+ ships 3.8.1). Before the response starts, the client gets 504; after it, the connection is closed. |
| Refuse protocol upgrades such as WebSockets, which escape the cut | `adb-app-headers` deletes the `Upgrade` request header. |
| Only the proxy reaches app pods | Deployer NetworkPolicy: ingress from `apps.gateway.namespace` and `podLabel`, port 8000. The admission policy refuses any other source. |

## Revocation bound

[`apps.md`](apps.md) promises that a removed viewer loses an open stream within two
minutes. The bound has two halves:

1. **Up to 60 s for authz to notice.** The API re-evaluates grants and the directory on
   every request, and caches directory answers for at most 60 seconds
   (`DEFAULT_DIRECTORY_CACHE_TTL_SECS` in `crates/server/src/auth.rs`). forwardAuth adds
   no cache.
2. **Up to 60 s for a response already admitted.** The proxy cuts any response after 60
   seconds. A request admitted just before the cache expires can therefore run until
   about 120 s.

Half 2 needs `routerWriteTimeout: 60s` and the `Upgrade` header stripped, as the chart sets
them.

## Emergency actions while the API is down

While the API is unreachable:

- authz fails, so the proxy refuses every new request;
- connections that are already open continue;
- each deployer logs `desired state unavailable; changing nothing` and leaves every
  object as it is.

To stop one app at once, use `kubectl` with rights in the app namespace. Placeholders:
`<ns>` is `adb-apps-dev` or `adb-apps-prod`, and `<app-id>` is the app ID (the
`agent-devbox.io/app-id` label).

```sh
# What the app has in this target.
kubectl -n <ns> get deployments,services,ingresses -l agent-devbox.io/app-id=<app-id>

# Stop routing to it: the proxy drops the host at its next reload.
kubectl -n <ns> delete ingress -l agent-devbox.io/app-id=<app-id>

# End open connections and stop the pods.
kubectl -n <ns> scale deployment -l agent-devbox.io/app-id=<app-id> --replicas=0
```

To stop every app of a target, use `-l agent-devbox.io/managed-app=true` in place of the
app selector.

The deployer undoes both changes on its first pass after the API returns: it restores
`replicas` and recreates missing Ingresses. Hold the app down like this:

```sh
# 1. Before the API comes back, stop that target's deployer.
kubectl -n adb-system scale deployment agent-devbox-deployer-<dev|prod> --replicas=0
# 2. Start the API, then pause the app through it.
agent-devbox admin pause <app-id> --reason "<why>"
# 3. Start the deployer again; it now converges to the paused state (0 replicas).
kubectl -n adb-system scale deployment agent-devbox-deployer-<dev|prod> --replicas=1
```

After a database restore, follow the [restore runbook](#restore-runbook) instead: the
deployers must run before `agent-devbox admin reconcile` can.

## Backup

The CronJob `agent-devbox-db-backup` runs `backup.sh` daily at 02:17 UTC
(`concurrencyPolicy: Forbid`). Each run:

- writes `adb-<UTC timestamp>.dump`, made with `pg_dump --format=custom --no-owner`;
- writes `adb-<UTC timestamp>.dump.sha256` next to it;
- uses temporary names, checks the archive with `pg_restore --list`, then renames both
  into place;
- keeps the newest `retain` dumps (14) and deletes older ones.

The volume is a PVC of its own (`agent-devbox-db-backup`), kept when the release is
uninstalled. The job can reach DNS and the database and nothing else, and runs as UID
999 with a read-only root.

Check it:

```sh
kubectl -n adb-system get cronjob agent-devbox-db-backup
kubectl -n adb-system get jobs -l app.kubernetes.io/component=db-backup
kubectl -n adb-system logs job/<job-name>
```

A dump on a volume in the same cluster does not survive losing the cluster.
PORT: copy dumps off the cluster, for example by a storage-account snapshot of the PVC,
or with the storage team's backup of that class.

### Home lab (compose)

`deploy/compose.yaml` runs PostgreSQL as `agent-devbox-postgres`. Back it up into a host
directory with the same script and the stock image, sharing the container's network:

```sh
mkdir -p ~/backups/agent-devbox
export DATABASE_URL=postgres://devbox:devbox@127.0.0.1:5432/agent_devbox
docker run --rm --network container:agent-devbox-postgres \
  --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v ~/backups/agent-devbox:/backup \
  -v "$PWD/deploy/helm/agent-devbox/files:/scripts:ro" \
  -e DATABASE_URL -e ADB_BACKUP_RETAIN=14 \
  postgres:16 bash /scripts/backup.sh /backup
```

Run it from the repository root, or from a systemd timer or cron at the same hour.
`-e DATABASE_URL` without a value copies the variable from the environment, so the URL
is not on the `docker` command line. Inside the container, `backup.sh` hands the
password to `pg_dump` in a private `PGPASSFILE`, so it is not on a command line there
either. Percent-encode `@`, `:`, `/` and `%` in a password.

## Restore runbook

`deploy/helm/agent-devbox/files/restore.sh [--replace] DUMP_FILE`, with the target URL in
`TARGET_DATABASE_URL`:

- hands the password to `psql` and `pg_restore` in a private `PGPASSFILE`, so it never
  appears on a command line (`backup.sh` does the same with `DATABASE_URL`);
- checks the dump against its `.sha256` and lists the archive;
- refuses a target database that already holds tables, sequences or views, unless
  `--replace` is given (then `--clean --if-exists`);
- restores with `--no-owner --exit-on-error --single-transaction`, so a failure leaves
  the target as it was;
- then, in a transaction of its own, creates `adb_control_flags` if needed and sets the
  `restore_pending` marker. If that fails, it says so and exits non-zero: the data is
  restored, but the database must not be started;
- prints the next steps.

It needs `pg_restore` and `psql` 16. The stock `postgres:16` image has them.

The `restore_pending` marker is what makes a restored database safe to start. The grants
and confirmations in a dump may predate revocations made after it, so while the marker
is set:

- only an app's owner can view it, and every other viewer is refused;
- every new confirmation and every new grant is refused (409, reason
  `restore_pending`), so promotions and rollbacks wait as well;
- the admin list shows `restore_pending_since`, and the admin page shows a banner;
- **any** `agent-devbox admin reconcile` runs as an after-restore reconcile, with or
  without `--after-restore`. It is refused (409, reason `deployer_not_reported`) until
  every deployer whose token the API holds has reported since the restore. The marker is
  cleared only when a pass has reached every app; a pass that could not says so in its
  notes, and the next one runs as after-restore again.

The deployers keep running through all of this. A deployer does not delete a stamped
Deployment because the API's answer leaves it out. It removes only what the API explicitly
marks `absent`, an expired dev review, or a production release that a newer one replaced,
and it refuses entries below its stamped revisions (see
[What a deployer changes](#what-a-deployer-changes)). So it leaves everything newer than
the dump alone, and its report tells the API what that is.

1. **Stop the API.** All apps refuse new requests until it is back. Running app pods are
   left as they are.
   ```sh
   kubectl -n adb-system scale deployment/agent-devbox-api --replicas=0
   ```
2. **Fetch a dump** from the backup PVC with a short-lived pod:
   ```sh
   kubectl -n adb-system run adb-restore-helper --image=docker.io/library/postgres:16 \
     --restart=Never --overrides='{"spec":{"securityContext":{"runAsUser":999,"runAsNonRoot":true},
       "containers":[{"name":"h","image":"docker.io/library/postgres:16","command":["sleep","3600"],
       "volumeMounts":[{"name":"b","mountPath":"/backup","readOnly":true}]}],
       "volumes":[{"name":"b","persistentVolumeClaim":{"claimName":"agent-devbox-db-backup","readOnly":true}}]}}'
   kubectl -n adb-system exec adb-restore-helper -- ls -l /backup
   kubectl -n adb-system cp adb-restore-helper:/backup/adb-<stamp>.dump ./adb-<stamp>.dump
   kubectl -n adb-system cp adb-restore-helper:/backup/adb-<stamp>.dump.sha256 ./adb-<stamp>.dump.sha256
   kubectl -n adb-system delete pod adb-restore-helper
   ```
   The backup NetworkPolicy does not select this pod, because its labels differ.
3. **Create the target database**, empty, owned by the API's role:
   `createdb --owner=<api-role> <new-db>`. Restoring over the old database needs
   `--replace`.
4. **Restore** from a machine that can reach PostgreSQL. Type the URL at the prompt so
   that it stays out of shell history, with the password percent-encoded:
   ```sh
   read -rs TARGET_DATABASE_URL   # postgres://<user>:<password>@<host>:5432/<new-db>
   export TARGET_DATABASE_URL
   docker run --rm -e TARGET_DATABASE_URL -v "$PWD:/work" \
     -v "<repo>/deploy/helm/agent-devbox/files:/scripts:ro" postgres:16 \
     bash /scripts/restore.sh /work/adb-<stamp>.dump
   unset TARGET_DATABASE_URL
   ```
5. **Point the API at the restored database** (`ADB_DATABASE_URL` in its Secret) and
   start it.
   ```sh
   kubectl -n adb-system scale deployment/agent-devbox-api --replicas=<n>
   ```
6. **Wait for the deployers.** Both must be running. Each reports on its next pass
   (`intervalSecs`), and logs the older requests it refuses.
7. **Reconcile:** run `agent-devbox admin reconcile` before any release, pause or
   rollback. If a target's cluster is gone for good, take its deployer token out of the
   API's configuration first. Read the report:
   - the apps rediscovered, drafts advanced and releases rediscovered. The release that
     production was last told to run is live again. A review made after the dump is
     stopped: deploy it again to review it;
   - `grants_unproven`: every grant, now suspended;
   - the number of confirmations invalidated;
   - apps paused because a deployer reports a release stopped by an order newer than the
     dump. A pause made after the dump therefore survives the restore. Resume the app if
     that pause is no longer wanted;
   - rediscovered apps that come back paused, and why: the owner is not in the directory,
     the environment is not in the catalog, or the template version is not installed on
     this server. Saves then answer `template_unknown` until an administrator installs it;
   - the other notes, such as a repository that could not be read, a release whose ID
     differs from the restored row ("left alone"), or a deployer serving a release of an
     unknown app.

   When a note asks for it, run reconcile again. To compare the report with what a target
   runs:
   ```sh
   kubectl -n <app-namespace> get deployments -l agent-devbox.io/managed-app=true -o \
     custom-columns='NAME:.metadata.name,APP:.metadata.labels.agent-devbox\.io/app-id,RELEASE:.metadata.annotations.agent-devbox\.io/release-number,REVISION:.metadata.annotations.agent-devbox\.io/revision,REPLICAS:.spec.replicas'
   ```
8. **Owners add their grants again.** Other viewers are refused until then.

What reconcile restores and what it does not:

- **Restored**, from stamps that live outside PostgreSQL (each repository's custom
  properties, which hold the app ID, slug and environment ID, and Deployment labels and
  annotations as the deployers report them):
  - apps that exist on the source host;
  - draft pointers, moved to the host's heads;
  - the releases in the deployers' reports, with their digests and revisions.
- **Paused:** an app that was stopped after the dump, and a rediscovered app whose owner,
  environment or template version is unknown to this server.
- **Invalidated:** every outstanding confirmation. Owners and approvers confirm again.
- **Suspended:** every grant, because none can be proved against
  a restored database. Each stays suspended, and its viewers are refused, until the
  owner adds it again and the confirmations complete. Nothing reinstates them
  automatically.
- **Lost:** anything written after the dump that has no stamp elsewhere, such as audit
  events and requests made between the dump and the failure.

Practise this: restore the latest dump into a scratch database once a month and drop it
afterwards.

## PORT list

Every work-specific value for apps. Each is marked `PORT:` in `values.yaml` or
`deploy/gateway/`.

| Area | Placeholder | Work value |
| --- | --- | --- |
| Domains | `apps.managementHost`, `apps.domains.dev` `contoso-apps-dev.internal`, `.prod` `contoso-apps.internal`, `apps.siteLabels: 2` | Management host and two app sites on registrable domains different from it and from each other. `siteLabels` follows the public suffix. |
| TLS | `apps.deployer.<t>.tlsSecret` `apps-<t>-wildcard-tls` | Wildcard certificates for `*.<domain>` in each app namespace, and how they are renewed. |
| Registry | `registry.contoso.internal/apps-dev` and `/apps-prod`, `registryEgress` `10.40.10.0/24`, `apps.deployer.image` `contoso.azurecr.io/...` | ACR repositories, their egress addresses (private endpoints), auth files, and a pinned deployer image. |
| Gateway | `apps.gateway.namespace`, `.podLabel`, `.ingressClass` | Traefik 3.8 or later for app origins, which work must provide. See [Gateway contract](#gateway-contract). |
| Storage classes | `apps.backup.storageClass` `""`, `apps.api.sourceLocal.existingClaim` | A backup class that is not the database's, and an off-cluster copy. |
| GitHub | `apps.api.github.*`, `apps.api.pipeline.repo`, `apps.deployer.dev.github.*` and `.egress` | GHE.com API host, org, provisioning and content App IDs and keys (API only), the read-only fetch App (`ADB_FETCH_APP_ID`, `ADB_FETCH_APP_KEY` as Actions secrets in the platform repository), and the egress addresses of the API and artifact storage. |
| Outbound proxy | `apps.deployer.extraEnv` | `HTTPS_PROXY` and `NO_PROXY` for the deployers, if egress goes through a proxy, and egress CIDRs that point at the proxy. |
| Kubernetes API | `apps.deployer.kubeApiEgress`, `apps.deployer.admissionPolicy.enabled` | The API server address as pods reach it (AKS: the private API server address on 443), and a cluster version of 1.30 or later for the deployer admission policy. |
| Database | `apps.backup.databaseEgress`, `.databaseUrlSecret`, `.image` | PostgreSQL addresses, a read-only backup role, and a pinned image of the server's major version. |
| Groups | `apps.api.adminGroup`, `.approverGroup`, `.audienceDirectory` | Directory group IDs and the directory in use. |
| Cross-cluster API | `apps.gateway.authzUrl`, `apps.authService.*`, `apps.deployer.apiUrl`, `.apiEgress` | Only when apps run in a cluster without the API. |
