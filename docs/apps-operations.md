# Operating managed applications

How to install, run and recover the managed-applications side of agent-devbox: the API
settings, the app namespaces, the gateway, the two deployers and the database backup.
[`apps.md`](apps.md) explains the design. Everything here is off by default. With
`apps.enabled: false` and `apps.backup.enabled: false`, the chart renders exactly what it
rendered before apps existed.

Files:

- `deploy/helm/agent-devbox/`: the chart (values under `apps:`).
- `deploy/gateway/`: proxy settings the chart does not own (the K3s Traefik
  HelmChartConfig, and templates for the objects that hold the gateway secret).
- `deploy/backup/backup.sh` and `restore.sh`: the dump and restore scripts. The chart
  ships a copy of `backup.sh` in `files/`, and the two must stay identical.

The app side of the chart ran on a disposable K3s v1.37 cluster with Traefik 3.8.1
(`scripts/apps-cluster-e2e.py`), with the API and both deployers on the host. See the
[test report](apps-report.md) for what that covered. The API and tunnel Deployments, the
backup CronJob and everything about ingress-nginx have only been rendered. The backup
scripts were run against PostgreSQL 16 in Docker. With `api.enabled=false` the chart
renders no Namespace for the release namespace, so create it first or install with
`--create-namespace`.

## Install order

Each step is a `helm upgrade --install` of the same release with more values set, plus
the objects the chart cannot hold. Names below are the defaults.

1. **API with apps enabled.**
   - Create the Secret `agent-devbox-apps-api` in the release namespace (see
     [Secrets](#secrets)).
   - Set `apps.enabled=true`, `apps.managementHost`, `apps.domains.*`, `apps.api.source`
     and its settings, the groups, and `apps.gateway.kind`.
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
   - the gateway objects (Traefik Middlewares, or ingress-nginx ConfigMaps);
   - the deployer's ServiceAccount, Role and NetworkPolicy, with its Deployment at
     zero replicas;
   - a ValidatingAdmissionPolicy and binding that limit what that deployer may write
     (see [Deployer admission policy](#deployer-admission-policy)).

   Then create the wildcard TLS Secret (`tlsSecret`) in each app namespace.
3. **Gateway middleware.**
   - **Traefik on K3s:** install `deploy/gateway/k3s-traefik-config.yaml`, then create
     the secret Middleware in each app namespace from
     `deploy/gateway/traefik-gateway-secret.yaml`.
   - **ingress-nginx:**
     - add `Set-Cookie` to `global-allowed-response-headers` in the controller
       ConfigMap;
     - check that `annotations-risk-level` is `High` or above (the default is
       `High`);
     - create the ConfigMap from `deploy/gateway/nginx-auth-headers.yaml` in each
       app namespace.

   Until these exist, app routes fail closed. Traefik does not serve a router whose
   Middleware is missing. ingress-nginx answers 503 for a location whose ConfigMap is
   missing, or whose custom header is not allowed. App Ingresses only appear after a
   release, so nothing is exposed before this step.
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
tunnel: {enabled: false}
apps:
  enabled: true
  managementHost: devbox.contoso.internal          # PORT:
  domains: {dev: ..., prod: ...}                   # same values as the API cluster
  gateway:
    authzUrl: https://devbox.contoso.internal/gateway/v1/authz   # PORT:
  authService:
    externalName: devbox.contoso.internal          # PORT:
    port: 443
  deployer:
    apiUrl: https://devbox.contoso.internal        # PORT:
    apiEgress: {cidrs: ["<api-address>/32"], ports: [443]}
    kubeApiEgress: {cidrs: ["<api-server-address>/32"], ports: [443]}
    prod: {enabled: true}
```

The `/_adb/` Ingress then reaches the API over HTTPS by its public name, which needs
backend TLS and the right Host:

- **ingress-nginx:** set these annotations in `apps.gateway.extraAuthIngressAnnotations`:
  - `nginx.ingress.kubernetes.io/backend-protocol: HTTPS`
  - `nginx.ingress.kubernetes.io/upstream-vhost: <management host>`
- **Traefik:** set `traefik.ingress.kubernetes.io/service.serversscheme: https` in
  `apps.authService.annotations`.

The chart renders only the API, tunnel and SBU objects when `api.enabled` and
`tunnel.enabled` are true, and both default to true.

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
`""` to leave out both the file and its env var. `apps.gateway.kind` sets
`ADB_GATEWAY_UNAUTHENTICATED`: `unauthorized` for nginx (authz answers 401 and nginx
redirects through `auth-signin`), `redirect` for Traefik (authz answers 302 to sign-in).

Replicas: the API allows one source read or save of an app at a time, and refuses a
second one that arrives meanwhile with 409 `app_busy`. The lock lives in each API process
(`crates/server/src/apps/io_lock.rs`), so it holds per replica. The draft's
compare-and-swap still keeps concurrent saves correct across replicas; what is lost is
the bound of one in flight per app. The chart's `api.replicas` defaults to 2. In the
pilot, run the API with `api.replicas: 1`. With more replicas, the bound is one per app
per replica.

The server flag `--memory-runtime-dir` is for the home lab only: it needs `--dev-auth`
and `--runtime memory`. The chart does not set it.

### Gateway (`apps.gateway`)

| Value | Default | Meaning |
| --- | --- | --- |
| `kind` | `traefik` | `traefik` or `nginx`. PORT: the work controller. |
| `namespace`, `podLabel` | `kube-system`, `app.kubernetes.io/name=traefik` | Proxy pods. App pods accept connections from these only (`--gateway-namespace`, `--gateway-pod-label`). `podLabel` is required as `key=value`: the chart fails without it, and so does the deployer, because every pod in the gateway namespace could then reach app pods and skip forward auth. PORT: |
| `ingressClass` | `traefik` | `ingressClassName` of app Ingresses. PORT: |
| `authzUrl` | `""` (in-cluster API) | Where the proxy sends every request. Required without the API in this cluster. |
| `extraIngressAnnotations`, `extraAuthIngressAnnotations` | `{}` | Merged into app Ingresses and `/_adb/` Ingresses. |
| `traefik.entryPoint` | `websecure` | `router.entrypoints` of app routers. |
| `traefik.routerWriteTimeout` | `60s` | The 60-second response cut (Traefik v3.8+). |
| `traefik.secretMiddleware` | `adb-gateway-secret` | Operator-made headers Middleware that adds the gateway secret. `""` sends no secret. |
| `traefik.safeNaming` | `false` | Match Traefik's CRD `safeNaming` (`<ns>_<name>` references). |
| (removed) `nginx.signinUrl` | | Sign-in starts on the app origin. The chart sets `auth-signin` to `https://$host/_adb/login` and fails if `signinUrl` is still set. |
| `nginx.authHeadersConfigMap` | `adb-gateway-auth-headers` | Operator-made `auth-proxy-set-headers` ConfigMap holding the secret. `""`: the chart renders one without the secret. |
| `nginx.stripSetCookie` | `true` | Clears `Set-Cookie` on app responses (`custom-headers`). |
| `nginx.proxyBodySize` | `1m` | `proxy-body-size`. |
| `nginx.proxyTimeoutSeconds` | `60` | `proxy-read-timeout` and `proxy-send-timeout` (idle timeouts, not a cap). |

The chart fails if `secretKeys.gatewaySecret` is set while the matching
`secretMiddleware` or `authHeadersConfigMap` is empty. In that state the API would
expect a secret that the proxy never sends. The reverse is not useful outside a dev-auth
lab: an API without a gateway secret refuses every authz call unless `ADB_DEV_AUTH` is
on (`gateway_secret_ok` in `crates/server/src/apps/gateway.rs`).

### Auth Service (`apps.authService`)

| Value | Default | Meaning |
| --- | --- | --- |
| `name`, `port` | `adb-api`, `8080` | Service in each app namespace behind `/_adb/` (`--auth-service-name`, `--auth-service-port`). |
| `type` | `ExternalName` | `ExternalName` or `EndpointSlice`. |
| `externalName` | `""` (= `agent-devbox-api.<ns>.svc.cluster.local`) | DNS name of the API. |
| `addresses` | `[]` | `EndpointSlice` mode: fixed IPv4 addresses of the API. |
| `annotations` | `{}` | Service annotations, for example Traefik backend scheme. |

`ExternalName` is the default because it follows the API wherever DNS points, and it
needs no addresses in values:

- ingress-nginx routes to it unless the controller runs with
  `--disable-svc-external-name`.
- Traefik routes to it only with `providers.kubernetesIngress.allowExternalNameServices`,
  a cluster-wide switch that `deploy/gateway/k3s-traefik-config.yaml` turns on.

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
| `intervalSecs` | `15` | `--interval-secs`. |
| `maxRemovalsPerPass` | `5` | `--max-removals-per-pass`: the most running Deployments (one replica or more, ready or not) that one pass may remove. Every removal counts except a production release replaced by the app's newer serving release. Above it, the pass deletes nothing and fails. |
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
| `artifactSource` (dev) | `""` | `github` (work) or `dir` (home lab). Prod must leave it empty. |
| `artifactDir.path`, `.existingClaim` (dev) | `/var/lib/agent-devbox/artifacts`, `""` | `dir` source, PVC mounted read-only. |
| `github.apiUrl`, `.pipelineRepo`, `.egress` (dev) | `https://api.github.com`, `""` (= `apps.api.pipeline.repo`), `[]` | PORT: `github` source and its egress. With source `github` the dev deployer also gets `--pipeline-workflow .github/workflows/<apps.api.pipeline.workflow>` and `--pipeline-ref <apps.api.pipeline.ref>`. |
| `maxArtifactBytes` (dev) | `""` (= 2 GiB) | `--max-artifact-bytes`, the cap on the artifact zip and on the `image.tar` in it. Below 4 GiB (at most 4294967294), because artifacts are plain zips and the deployer refuses zip64. Empty or `0` keeps the default; the chart fails on anything else outside 1 to 4294967294. |
| `workDirSize` | `5Gi` / `1Gi` | emptyDir `sizeLimit` and ephemeral-storage request. |
| `tlsSecret` | `apps-<t>-wildcard-tls` | PORT: wildcard certificate Secret in the app namespace. |
| `appImagePullSecrets` | `[]` | `--image-pull-secret`. |
| `quota.*` | 60 pods dev, 40 prod | ResourceQuota of the app namespace. |
| `limits.*` | 500m/384Mi default, 1/1Gi max | LimitRange of the app namespace. |

What each deployer gets:

- A ServiceAccount, and a Role and RoleBinding in its own app namespace only, with no
  ClusterRole:
  - `apps/deployments`, `services`, `networking.k8s.io/networkpolicies` and `ingresses`:
    `get, list, create, patch, delete`;
  - `pods`: `list`.
- A `restricted` pod: non-root, read-only root, all capabilities dropped, RuntimeDefault
  seccomp.
- Secrets mounted as files, no Service, and `Recreate` updates, so two passes never run
  together.
- A NetworkPolicy that allows no ingress, and egress only to DNS, the API, the
  Kubernetes API, the registries, and GitHub (dev with source `github` only).

App pods get no ServiceAccount token: the deployer sets
`automountServiceAccountToken: false` on them. The chart does not change the namespace's
`default` ServiceAccount.

### What a deployer changes

The rules below are in `crates/deployer/src/converge.rs` and `artifacts.rs`.

- **Required flags.** The chart always passes `--apps-domain` and `--gateway-pod-label`,
  and the deployer refuses to start without either.
- **Removals.** A deployer removes an app's objects only in three cases:
  - the API marks the entry `absent`;
  - a dev review has expired;
  - the app's newer production release, once serving, replaces the old one.

  A stamped Deployment that the API's answer does not name keeps serving, because after a
  restore or an empty answer, "missing" means the API forgot, not "remove". Each pass logs
  such Deployments once, as `stamped Deployments are missing from the desired list; left
  as they are`, and lists them as `unlisted` in the pass report. They stay until the API
  marks them `absent` or an operator deletes them. `maxRemovalsPerPass` limits the
  removals above, except production replacements.
- **Revisions.** The API gives every change of requested state a new revision: a
  release, pause, resume or removal. An entry whose revision is above every revision
  stamped on the app's Deployments may change what runs. An entry at the revision already
  stamped on its release must match the stamps: release number, release ID, image digest,
  and `agent-devbox.io/desired-state` (`serve` or `paused`). Any other entry is refused
  and logged. One exception: on dev, pausing or resuming an app gives all its reviews the
  same new revision, so each review at the app's highest revision is accepted. Deployments
  stamped before `desired-state` existed are compared by their replica count.
- **Dev imports** (artifact source `github`). Before it imports a build, the dev deployer
  checks the workflow run:
  - its workflow is `--pipeline-workflow` in `--pipeline-repo`;
  - it was triggered by `workflow_dispatch` on `--pipeline-ref`;
  - it completed with conclusion `success`;
  - the `pipeline_commit` in `evidence.json` equals the run's commit;
  - `evidence.json` lists build checks, and every one passed.

  It then inspects the archive before `skopeo` reads it:
  - the zip: an entry count bound, only `image.tar` and `evidence.json`, no zip64, and
    sizes under `--max-artifact-bytes`;
  - `image.tar`: an OCI layout (`oci-layout` 1.0.0), and an `index.json` that names
    exactly one manifest.
- **Dry runs.**
  - `--dry-run` reads the cluster and changes nothing. It prints manifests and planned
    actions as JSON, and posts no report to the API.
  - `--dry-run --dry-run-empty-cluster` plans against an empty in-memory cluster and
    registry, so it needs neither a kubeconfig nor registry access, only the API.
    Every image is assumed present.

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
  - any route other than `/_adb/` to the auth Service must carry exactly the gateway
    annotations that the chart passes to the deployer.

The policy does not restrict annotations on Deployments, Services or NetworkPolicies, so
the deployer's stamps, `agent-devbox.io/desired-state` included, are admitted. On
Ingresses it checks only the gateway annotations, so the stamps there are admitted too.

Operators and the chart are not affected, because their requests do not match. When an
app needs something this refuses, change the deployer and this policy together.

Status: the expressions were compiled and evaluated with cel-python against objects
carrying the labels, annotations and fields that `manifests.rs` writes, in the three
`ci/` scenarios. That covered every
allowed case and the refused cases listed above. They have not been admitted by a real
API server. A real server type-checks each expression against every matched kind, and
reports field references for other kinds as warnings in the policy's
`status.typeChecking`; that is expected, because each rule first checks
`request.kind.kind`. PORT: on a cluster older than 1.30, set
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
| `agent-devbox-apps-api` | `github-provisioning-key.pem`, `github-content-key.pem` (source `github`), `deployer-token-dev`, `deployer-token-prod`, `gateway-secret` | API pods, at `/run/secrets/apps`, mode 0440 | Anyone who can `get secrets`, or create pods, in the release namespace. |
| `agent-devbox-deployer-dev` | `token` (equal to the API's `deployer-token-dev`), `registry-auth.json` (push to the dev registry), `github-token` (artifact read, source `github`) | Dev deployer only | As above, in the dev deployer's namespace. |
| `agent-devbox-deployer-prod` | `token` (equal to `deployer-token-prod`), `registry-auth.json` (push to the prod registry), `source-registry-auth.json` (pull from the dev registry) | Prod deployer only | As above, in the prod deployer's namespace. |

Separation is by mount, not by RBAC. In one namespace, anyone who can create a pod can
mount any of these Secrets. At work:

- put each deployer in a namespace of its own (`apps.deployer.<t>.namespace`), or in its
  own cluster;
- grant `get secrets` and pod creation there only to platform operators.

The gateway secret has two more copies outside Secrets, because neither proxy can read
a Secret for this purpose:

- the Traefik Middleware `adb-gateway-secret`, readable by anyone who can read
  `middlewares.traefik.io` in the app namespace;
- the ingress-nginx ConfigMap `adb-gateway-auth-headers`, readable by anyone who can read
  ConfigMaps in the app namespace, which includes the built-in `view` role.

Neither deployer can read either copy, and app pods have no token. Rotate the secret by
updating the API Secret and both copies, then restarting the API. Requests fail with 403
in between.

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
2. **The sign-in answer,** when there is no valid session for that host. The session is
   checked before the host is looked up, so an unknown host gets the sign-in answer as
   well, and a stranger learns nothing about which hosts are apps.
   - **Traefik** (`redirect`): 302 to `https://<app host>/_adb/login?rd=<path>` for GET
     and HEAD, and 401 for other methods.
   - **ingress-nginx** (`unauthorized`): 401. nginx then redirects to
     `https://$host/_adb/login?rd=<scheme>://<Host header><escaped request URI>`.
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
   - **Host.** It reads the host from `X-Forwarded-Host`, or from `Host` when that is
     missing; both proxies set `X-Forwarded-Host` from the browser's `Host`, and
     ingress-nginx's `upstream-vhost` changes only `Host`. The host must be exactly one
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

What the proxy must do for every app origin, and how each controller does it. The
sources were read: Traefik v3.7.19, v3.8.1 and master docs and source; ingress-nginx
main-branch docs, template and annotation parsers; nginx and headers-more docs. The
Traefik column was then run on K3s with Traefik 3.8.1: forward auth on every request, the
sign-in redirect, header and cookie stripping, a refused protocol upgrade, a 404 when the
secret Middleware is missing, and NetworkPolicy enforcement. The ingress-nginx column has
not been run against a live controller, and the "Not verified" column now applies to it
alone, except the 60-second response cut, which was not measured on either.

| Proxy duty | Traefik (lab) | ingress-nginx (work) | Not verified |
| --- | --- | --- | --- |
| Call authz on every request, with no caching | `adb-forward-auth` Middleware, `forwardAuth.address` = authz URL. Has no cache. | `auth-url`, `auth-method: GET`. No `auth-cache-key`, so no cache. | Run on a controller. |
| Fail closed when authz is down | Connection error: 500 (`forward.go`). | Subrequest error: 500 (`auth_request`). | Run on a controller. |
| Fail closed when gateway config is missing | A router whose Middleware is missing is not served. | A missing `auth-proxy-set-headers` or `custom-headers` ConfigMap, or a header not in `global-allowed-response-headers`, makes the location return 503 (parser `LocationDenied`, template `return 503`). | Traefik's response to a missing Middleware was not checked. |
| Tell authz the real host, path, method and scheme | `trustForwardHeader: false`: incoming `X-Forwarded-*` are dropped, then Method, Proto, Host, Uri, For and Port are set from the request. | Nothing by default: browser headers are passed, X-Forwarded-Host/Uri/Method are not set, and X-Forwarded-Proto is cleared. The `auth-proxy-set-headers` ConfigMap sets them from `$host`, `$request_uri`, `$request_method` and `$pass_access_scheme`. | That those variables hold the original request's values inside the auth location. The stock template uses `$request_uri` there for `X-Original-URL`. |
| Send the gateway secret | Operator Middleware `adb-gateway-secret`, first in the chain, sets `X-Adb-Gateway-Secret`. `authRequestHeaders` lets it through. | `X-Adb-Gateway-Secret` in the same `auth-proxy-set-headers` ConfigMap. | |
| Send authz only what it needs | `authRequestHeaders: [Cookie, Service-Worker, X-Adb-Gateway-Secret]`. | **Lost:** every browser header is sent (`proxy_pass_request_headers on`). Limiting them needs `auth-snippet`, which is Critical risk and off by default. | |
| Let authz refuse service workers (it answers 403 to `Service-Worker: script`) | `Service-Worker` is in `authRequestHeaders`. | Passed with every other browser header. | Run on a controller. |
| Redirect to sign-in on the app origin | Non-2xx responses go to the client with their headers. A relative `Location` is resolved against the authz URL, so the API sends an absolute one: `https://<app host>/_adb/login?rd=...`. | Only 401 and 403 count as denial; any other status, a 302 included, is an error (500). The API answers 401. `auth-signin: https://$host/_adb/login`: the annotation accepts nginx variables (`URLWithNginxVariableRegex`, and the project's own example uses `https://$host/...`). With no query in it, nginx appends `rd=$pass_access_scheme://$http_host$escaped_request_uri`, which is a full URL: the scheme and the client's Host header unescaped (with a port if the client sent one), then the request URI escaped by `set_escape_uri` (`buildAuthSignURL` in `template.go`). | The chart sets `ADB_GATEWAY_UNAUTHENTICATED` from `apps.gateway.kind`: `redirect` for Traefik, `unauthorized` (401) for nginx. A missing or wrong gateway secret gets 403 on both. The API accepts `rd` as a path or as a same-host absolute URL with or without a port, which covers nginx's form. Not run against either proxy. |
| No cookie reaches the app, and `X-Adb-User` comes from authz | `authResponseHeaders: [X-Adb-User]`: Traefik deletes it from the request, then copies the API's value (`forward.go`), so a browser's own never survives. `Cookie` is not listed, because Traefik would copy the API's empty value and Go would send it as an empty `Cookie:` line. Instead, `adb-app-headers` sets `Cookie: ""`, which deletes the header (`header.go`). It runs after forwardAuth, which has already sent the browser's `Cookie` to authz. | `auth-response-headers: Cookie,X-Adb-User` renders `auth_request_set $authHeaderN $upstream_http_cookie;` and `proxy_set_header 'Cookie' $authHeaderN;` (`buildAuthResponseHeaders`). nginx passes a client header only when no `proxy_set_header` names it, and sends no header for an empty value (nginx docs, the `Accept-Encoding ""` example). The API's empty `Cookie` therefore means no `Cookie` header at all. `Cookie` stays listed for exactly that reason; no snippet is needed. | Run on a controller. |
| No cookie set through authz | Not applicable: forwardAuth does not copy authz's `Set-Cookie` on a 2xx. | ingress-nginx copies a `Set-Cookie` from a 2xx authz answer onto the app response (`auth_request_set $auth_cookie`, `add_header Set-Cookie`). authz never sends `Set-Cookie`, on any status: its handler removes the header from every answer. The API sets cookies only on `/_adb/` routes. | |
| Drop header aliases such as `X_Adb_User` | `aliasHeadersStrategy=delete` on the entry point (HelmChartConfig), plus the `adb-app-headers` Middleware deleting `X_Adb_User` and `X_Adb_Gateway_Secret`. | nginx drops headers with underscores (`enable-underscores-in-headers` defaults to false). | |
| Remove the gateway secret before the app | `adb-app-headers` deletes `X-Adb-Gateway-Secret`. | It is set only on the auth subrequest, never on the app request. | |
| Remove `Set-Cookie` from app responses | `adb-app-headers` `customResponseHeaders: {Set-Cookie: ""}` deletes it. | `custom-headers` ConfigMap `Set-Cookie: " "`. headers-more clears a header set to whitespace, for every status. Needs `Set-Cookie` in `global-allowed-response-headers`. | Run on a controller, especially the ingress-nginx form. |
| Leave `/_adb/` alone (`/_adb/login` sets the pre-login cookie, `/_adb/callback` the session cookie, and both read the browser's cookies) | The `/_adb/` Ingress has no Middlewares. | The `/_adb/` Ingress has no auth or custom-headers annotations. | |
| Cut every response at 60 s | `router.respondingtimeouts.writetimeout: 60s`, per router, Traefik v3.8.0 and later (K3s v1.35+ ships v3.8.1). Before the response starts, the client gets 504; after it, the connection is closed. Does not apply to protocol upgrades. | **Not available.** `proxy-read-timeout` and `proxy-send-timeout` are idle timeouts between two reads or writes, so a stream that keeps sending stays open. | Run on Traefik v3.8.1. |
| Refuse WebSocket upgrades (they escape the cut) | `adb-app-headers` deletes the `Upgrade` request header, so no upgrade happens. | **Lost:** the template always forwards `Upgrade` and `Connection`. Blocking them needs a snippet. | Traefik: that removing `Upgrade` prevents the upgrade. |
| Buffer and bound requests | No buffering Middleware: not needed for the cut. | `proxy-buffering: on`, `proxy-body-size: 1m`. | |
| Only the proxy reaches app pods | Deployer NetworkPolicy: ingress from `apps.gateway.namespace` and `podLabel` (required), port 8000. The admission policy refuses any other source. | Same. | That the CNI enforces it (K3s: the embedded network policy controller). |

**Behind ingress-nginx, the two-minute revocation bound in [`apps.md`](apps.md) does not
hold for a response that stays open.** ingress-nginx has no hard cap on response time:
its timeouts only measure idle gaps. It also passes WebSocket upgrades through. So a
viewer whose access is removed keeps any stream or socket that is already open, for as
long as the app keeps it busy. New requests are still checked.

PORT: before apps go live at work, the operator must choose one of these and record the
choice:

- serve app origins through Traefik v3.8 or later, which gives every row as written for
  the lab;
- use a Gateway API implementation that supports `HTTPRoute` `timeouts.request`
  (Extended support) together with forward auth. The deployer would then have to write
  HTTPRoutes instead of Ingresses, which it does not do today;
- accept the gap in writing, and end open streams by pausing the app or with the
  [emergency actions](#emergency-actions-while-the-api-is-down).

ingress-nginx is also retired: best-effort maintenance ended in March 2026, and there
will be no further releases or security fixes (kubernetes.io, 2025-11-11).

## Revocation bound

[`apps.md`](apps.md) promises that a removed viewer loses an open stream within two
minutes. The bound has two halves:

1. **Up to 60 s for authz to notice.** The API re-evaluates grants and the directory on
   every request, and caches directory answers for at most 60 seconds
   (`DEFAULT_DIRECTORY_CACHE_TTL_SECS` in `crates/server/src/auth.rs`). The proxies add
   no cache of their own: no `auth-cache-key`, and forwardAuth has none.
2. **Up to 60 s for a response already admitted.** The proxy cuts any response after 60
   seconds. A request admitted just before the cache expires can therefore run until
   about 120 s.

Half 2 holds only on Traefik v3.8+ with `routerWriteTimeout: 60s` and the `Upgrade`
header stripped. On ingress-nginx it does not hold: a response that keeps sending data,
or a WebSocket, stays open until the app or the client closes it. Until the work proxy
can cut responses, the way to end open streams is to pause the app (the deployer scales
it to zero) or to use the emergency actions below.

## Emergency actions while the API is down

While the API is unreachable:

- authz fails, so both proxies refuse every new request;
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

After a database restore, follow the [restore runbook](#restore-runbook) instead: both
deployers stay at zero until `agent-devbox admin reconcile --after-restore` has run.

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
  -v "$PWD/deploy/backup:/scripts:ro" \
  -e DATABASE_URL -e ADB_BACKUP_RETAIN=14 \
  postgres:16 bash /scripts/backup.sh /backup
```

Run it from the repository root, or from a systemd timer or cron at the same hour.
`-e DATABASE_URL` without a value copies the variable from the environment, so the URL
is not on the `docker` command line. Inside the container, `backup.sh` hands the
password to `pg_dump` in a private `PGPASSFILE`, so it is not on a command line there
either. Percent-encode `@`, `:`, `/` and `%` in a password.

## Restore runbook

`deploy/backup/restore.sh [--replace] DUMP_FILE`, with the target URL in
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
  without `--after-restore`. The marker is cleared only when that pass completes, so a
  pass that fails leaves it set and the next one runs as after-restore again.

The deployers still stay at zero replicas from before the API starts on the restored
database until reconcile has run. A deployer does not delete a stamped Deployment just
because the API's answer leaves it out. It removes only what the API explicitly marks
`absent`, an expired dev review, or a production release that a newer one replaced. It
also refuses entries below its stamped revisions (see
[What a deployer changes](#what-a-deployer-changes)). Until reconcile has run, though,
the restored desired state is older than the cluster, and nothing a deployer could do
then is needed.

1. **Stop the API and both deployers.**
   ```sh
   kubectl -n adb-system scale deployment/agent-devbox-api --replicas=0
   kubectl -n adb-system scale deployment/agent-devbox-deployer-dev \
     deployment/agent-devbox-deployer-prod --replicas=0
   ```
   - All apps refuse new requests until the API is back. Running app pods are left as
     they are.
   - Scale a deployer in another cluster there.
   - Also set `apps.deployer.<target>.replicas=0` in the values, so that a Helm upgrade
     during the restore does not start them again.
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
     -v "<repo>/deploy/backup:/scripts:ro" postgres:16 \
     bash /scripts/restore.sh /work/adb-<stamp>.dump
   unset TARGET_DATABASE_URL
   ```
5. **Point the API at the restored database** (`ADB_DATABASE_URL` in its Secret) and
   start it. The deployers stay at zero.
   ```sh
   kubectl -n adb-system scale deployment/agent-devbox-api --replicas=<n>
   ```
6. **Reconcile:** run `agent-devbox admin reconcile --after-restore` before any release,
   pause or rollback. While the marker is set, a reconcile without the flag does the
   same. It clears the `restore_pending` marker when it completes. Read its report:
   - the apps rediscovered, drafts advanced and releases rediscovered;
   - `grants_unproven`: every grant, now suspended;
   - the number of confirmations invalidated;
   - apps paused because production was stopped after the backup was taken: production
     reports their release stopped at a revision newer than the dump. A pause made
     after the dump therefore survives the restore. Resume the app if that pause is no
     longer wanted;
   - rediscovered apps that stay paused because their template version is not installed
     on this server. Their saves answer `template_unknown` until an administrator
     installs or fixes that template version;
   - the other notes, such as a release whose ID differs from the restored row ("left
     alone"), or a deployer serving a release of an unknown app.
7. **Start the deployers, then reconcile once more.** While the deployers are stopped,
   reconcile records releases from the last report each deployer sent before the dump.
   List what each target runs, to compare with the report:
   ```sh
   kubectl -n <app-namespace> get deployments -l agent-devbox.io/managed-app=true -o \
     custom-columns='NAME:.metadata.name,APP:.metadata.labels.agent-devbox\.io/app-id,RELEASE:.metadata.annotations.agent-devbox\.io/release-number,REVISION:.metadata.annotations.agent-devbox\.io/revision,REPLICAS:.spec.replicas'
   ```
   A Deployment that the report does not account for is a release made after the dump.
   The deployer leaves it serving, because the API does not mark it absent. Each pass
   logs it once and lists it as `unlisted` in its report.
   - Scale both deployers back to one replica, with `kubectl scale` and
     `apps.deployer.<target>.replicas=1`.
   - After one pass (`intervalSecs`), run `agent-devbox admin reconcile` again, without
     `--after-restore`, to record what the deployers now report.
8. **Owners add their grants again.** Other viewers are refused until then.

What reconcile restores and what it does not:

- **Restored**, from stamps that live outside PostgreSQL (repository custom properties,
  and Deployment labels and annotations as the deployers report them):
  - apps that exist on the source host;
  - draft pointers, moved to the host's heads;
  - the releases in the deployers' reports, with their digests and revisions.
- **Paused:** an app whose production release was stopped after the dump, and a
  rediscovered app whose template version this server does not have.
- **Invalidated:** every outstanding confirmation. Owners and approvers confirm again.
- **Suspended:** with `--after-restore`, every grant, because none can be proved against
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
| Ingress class and proxy | `apps.gateway.kind`, `.namespace`, `.podLabel`, `.ingressClass` | The work controller. ingress-nginx is retired and cannot cut responses at 60 s. See [Gateway contract](#gateway-contract). |
| Storage classes | `apps.backup.storageClass` `""`, `apps.api.sourceLocal.existingClaim` | A backup class that is not the database's, and an off-cluster copy. |
| GitHub | `apps.api.github.*`, `apps.api.pipeline.repo`, `apps.deployer.dev.github.*` and `.egress` | GHE.com API host, org, provisioning and content App IDs and keys (API only), the read-only fetch App (`ADB_FETCH_APP_ID`, `ADB_FETCH_APP_KEY` as Actions secrets in the platform repository), and the egress addresses of the API and artifact storage. |
| Outbound proxy | `apps.deployer.extraEnv` | `HTTPS_PROXY` and `NO_PROXY` for the deployers, if egress goes through a proxy, and egress CIDRs that point at the proxy. |
| Kubernetes API | `apps.deployer.kubeApiEgress`, `apps.deployer.admissionPolicy.enabled` | The API server address as pods reach it (AKS: the private API server address on 443), and a cluster version of 1.30 or later for the deployer admission policy. |
| Database | `apps.backup.databaseEgress`, `.databaseUrlSecret`, `.image` | PostgreSQL addresses, a read-only backup role, and a pinned image of the server's major version. |
| Groups | `apps.api.adminGroup`, `.approverGroup`, `.audienceDirectory` | Directory group IDs and the directory in use. |
| Cross-cluster API | `apps.gateway.authzUrl`, `apps.authService.*`, `apps.deployer.apiUrl`, `.apiEgress` | Only when apps run in a cluster without the API. |
