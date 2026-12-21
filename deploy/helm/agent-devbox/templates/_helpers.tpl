{{/* Compare IPv4 network numbers, including supernets of link-local addresses. */}}
{{- define "agent-devbox.egress" -}}
{{- if not (regexMatch "^([0-9]{1,3}[.]){3}[0-9]{1,3}/([1-9]|[12][0-9]|3[0-2])$" .) -}}
  {{- fail "egress requires a specific IPv4 CIDR" -}}
{{- end -}}
{{- $parts := splitList "/" . -}}
{{- $block := 1 -}}
{{- range until (int (sub 32 (int (last $parts)))) -}}
  {{- $block = mul $block 2 -}}
{{- end -}}
{{- $ip := 0 -}}
{{- range splitList "." (first $parts) -}}
  {{- if or (gt (atoi .) 255) (ne (toString (atoi .)) .) -}}{{ fail "invalid IPv4 octet" }}{{- end -}}
  {{- $ip = add (mul $ip 256) (atoi .) -}}
{{- end -}}
{{- if eq (div $ip $block) (div 2852039166 $block) -}}{{ fail "egress includes IMDS" }}{{- end -}}
{{- . -}}
{{- end -}}

{{/* ---------------------------------------------------------------------------
     Managed applications (docs/apps-operations.md)
     --------------------------------------------------------------------------- */}}

{{/* A lowercase DNS name: "*." and a trailing dot are dropped, anything else fails. */}}
{{- define "agent-devbox.apps.domain" -}}
{{- $d := lower (trimSuffix "." (trimPrefix "*." (toString .))) -}}
{{- if not (regexMatch "^([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?[.])+[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$" $d) -}}
  {{- fail (printf "%q is not a DNS name with at least two labels" (toString .)) -}}
{{- end -}}
{{- $d -}}
{{- end -}}

{{/* The last siteLabels labels of a host: a best-effort registrable domain. */}}
{{- define "agent-devbox.apps.site" -}}
{{- $parts := splitList "." .host -}}
{{- $n := int .labels -}}
{{- if lt (len $parts) $n -}}
  {{- fail (printf "%s has fewer than %d labels (apps.siteLabels)" .host $n) -}}
{{- end -}}
{{- join "." (slice $parts (sub (len $parts) $n)) -}}
{{- end -}}

{{- define "agent-devbox.apps.managementHost" -}}
{{- include "agent-devbox.apps.domain" (default .Values.ingress.apiHost .Values.apps.managementHost) -}}
{{- end -}}

{{- define "agent-devbox.apps.portalUrl" -}}
{{- trimSuffix "/" (default (printf "https://%s" (include "agent-devbox.apps.managementHost" .)) .Values.apps.api.portalUrl) -}}
{{- end -}}

{{/* The API Service inside this cluster, when the chart renders the API. */}}
{{- define "agent-devbox.apps.apiHost" -}}
{{- printf "agent-devbox-api.%s.svc.cluster.local" .Values.namespace -}}
{{- end -}}

{{- define "agent-devbox.apps.apiUrl" -}}
{{- if .Values.apps.deployer.apiUrl -}}
{{- trimSuffix "/" .Values.apps.deployer.apiUrl -}}
{{- else if .Values.api.enabled -}}
{{- printf "http://%s:%v" (include "agent-devbox.apps.apiHost" .) .Values.api.port -}}
{{- else -}}
{{- fail "apps.deployer.apiUrl is required when api.enabled is false" -}}
{{- end -}}
{{- end -}}

{{- define "agent-devbox.apps.authzUrl" -}}
{{- if .Values.apps.gateway.authzUrl -}}
{{- .Values.apps.gateway.authzUrl -}}
{{- else if .Values.api.enabled -}}
{{- printf "http://%s:%v/gateway/v1/authz" (include "agent-devbox.apps.apiHost" .) .Values.api.port -}}
{{- else -}}
{{- fail "apps.gateway.authzUrl is required when api.enabled is false" -}}
{{- end -}}
{{- end -}}

{{/* Validations that hold for every install with apps enabled. */}}
{{- define "agent-devbox.apps.checks" -}}
{{- $v := .Values.apps -}}
{{- if not (has $v.authService.type (list "ExternalName" "EndpointSlice")) -}}
  {{- fail "apps.authService.type must be ExternalName or EndpointSlice" -}}
{{- end -}}
{{- if not (has $v.api.source (list "memory" "local" "github")) -}}
  {{- fail "apps.api.source must be memory, local or github" -}}
{{- end -}}
{{- if not (has $v.api.audienceDirectory (list "ad" "entra")) -}}
  {{- fail "apps.api.audienceDirectory must be ad or entra" -}}
{{- end -}}
{{- if lt (int $v.siteLabels) 2 -}}
  {{- fail "apps.siteLabels must be at least 2" -}}
{{- end -}}
{{- /* App pods admit only the proxy pods: an empty or malformed label would admit every
pod in the gateway namespace and skip forward auth. */ -}}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" (toString $v.gateway.namespace)) -}}
  {{- fail "apps.gateway.namespace must be the namespace of the proxy pods" -}}
{{- end -}}
{{- $labelPart := "[A-Za-z0-9]([-A-Za-z0-9_.]{0,61}[A-Za-z0-9])?" -}}
{{- $labelPrefix := "([a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*/)?" -}}
{{- if not (regexMatch (printf "^%s%s=%s$" $labelPrefix $labelPart $labelPart) (toString $v.gateway.podLabel)) -}}
  {{- fail (printf "apps.gateway.podLabel must be key=value selecting only the proxy pods (got %q): without it every pod in %s could reach app pods directly" (toString $v.gateway.podLabel) (toString $v.gateway.namespace)) -}}
{{- end -}}
{{- /* App origins and the management site must be different registrable sites. */ -}}
{{- $mgmt := include "agent-devbox.apps.managementHost" . -}}
{{- $mgmtSite := include "agent-devbox.apps.site" (dict "host" $mgmt "labels" $v.siteLabels) -}}
{{- range $target := list "dev" "prod" -}}
  {{- $d := include "agent-devbox.apps.domain" (index $v.domains $target) -}}
  {{- $site := include "agent-devbox.apps.site" (dict "host" $d "labels" $v.siteLabels) -}}
  {{- if or (eq $d $mgmt) (eq $site $mgmtSite) (hasSuffix (printf ".%s" $mgmtSite) $d) (hasSuffix (printf ".%s" $d) $mgmt) -}}
    {{- fail (printf "apps.domains.%s (%s) is in the management site %s (host %s): app origins need a different registrable domain" $target $d $mgmtSite $mgmt) -}}
  {{- end -}}
{{- end -}}
{{- /* The API checks X-Adb-Gateway-Secret when it has one, so the proxy must send it. */ -}}
{{- if and .Values.api.enabled $v.api.secretKeys.gatewaySecret (not $v.gateway.traefik.secretMiddleware) -}}
  {{- fail "apps.api.secretKeys.gatewaySecret is set but apps.gateway.traefik.secretMiddleware is empty: Traefik would not send the secret. Set both or neither." -}}
{{- end -}}
{{- end -}}

{{/* Items of the API's app Secret, as a YAML list; file names are fixed. */}}
{{- define "agent-devbox.apps.apiSecretItems" -}}
{{- $k := .Values.apps.api.secretKeys -}}
{{- $items := list -}}
{{- if eq .Values.apps.api.source "github" -}}
  {{- $items = append $items (dict "key" (required "apps.api.secretKeys.githubProvisioningKey is required with source github" $k.githubProvisioningKey) "path" "github-provisioning-key.pem") -}}
  {{- $items = append $items (dict "key" (required "apps.api.secretKeys.githubContentKey is required with source github" $k.githubContentKey) "path" "github-content-key.pem") -}}
{{- end -}}
{{- with $k.deployerTokenDev }}{{ $items = append $items (dict "key" . "path" "deployer-token-dev") }}{{ end -}}
{{- with $k.deployerTokenProd }}{{ $items = append $items (dict "key" . "path" "deployer-token-prod") }}{{ end -}}
{{- with $k.gatewaySecret }}{{ $items = append $items (dict "key" . "path" "gateway-secret") }}{{ end -}}
{{- toYaml $items -}}
{{- end -}}

{{/* A Traefik reference to a Middleware in an app namespace. */}}
{{- define "agent-devbox.apps.traefikRef" -}}
{{- printf "%s%s%s@kubernetescrd" .ns (ternary "_" "-" (.root.Values.apps.gateway.traefik.safeNaming | default false)) .name -}}
{{- end -}}

{{/* Annotations of every app Ingress (path /), as a YAML map: those of the /_adb/ Ingress and
the gateway rules. Input: root, appNamespace. */}}
{{- define "agent-devbox.apps.ingressAnnotations" -}}
{{- $root := .root -}}
{{- $ns := .appNamespace -}}
{{- $t := $root.Values.apps.gateway.traefik -}}
{{- $chain := list -}}
{{- range $name := compact (list $t.secretMiddleware "adb-forward-auth" "adb-app-headers") -}}
  {{- $chain = append $chain (include "agent-devbox.apps.traefikRef" (dict "root" $root "ns" $ns "name" $name)) -}}
{{- end -}}
{{- $a := include "agent-devbox.apps.routerAnnotations" $root | fromYaml -}}
{{- $_ := set $a "traefik.ingress.kubernetes.io/router.middlewares" (join "," $chain) -}}
{{- with $t.routerWriteTimeout -}}
  {{- $_ := set $a "traefik.ingress.kubernetes.io/router.respondingtimeouts.writetimeout" (toString .) -}}
{{- end -}}
{{- range $k, $v := $root.Values.apps.gateway.extraIngressAnnotations -}}
  {{- $_ := set $a $k (toString $v) -}}
{{- end -}}
{{- toYaml $a -}}
{{- end -}}

{{/* Annotations of every /_adb/ Ingress: routing only, none of the gateway rules. */}}
{{- define "agent-devbox.apps.authIngressAnnotations" -}}
{{- $a := include "agent-devbox.apps.routerAnnotations" .root | fromYaml -}}
{{- range $k, $v := .root.Values.apps.gateway.extraAuthIngressAnnotations -}}
  {{- $_ := set $a $k (toString $v) -}}
{{- end -}}
{{- toYaml $a -}}
{{- end -}}

{{- define "agent-devbox.apps.routerAnnotations" -}}
traefik.ingress.kubernetes.io/router.tls: "true"
{{- with .Values.apps.gateway.traefik.entryPoint }}
traefik.ingress.kubernetes.io/router.entrypoints: {{ . | quote }}
{{- end }}
{{- end -}}

{{/* NetworkPolicy egress rules for a list of CIDRs on TCP ports. Input: cidrs, ports. */}}
{{- define "agent-devbox.apps.cidrEgress" -}}
{{- $ports := .ports -}}
{{- range .cidrs }}
- to:
    - ipBlock:
        cidr: {{ include "agent-devbox.egress" . | quote }}
  ports:
    {{- range $ports }}
    - protocol: TCP
      port: {{ . }}
    {{- end }}
{{- end }}
{{- end -}}

{{/* Cluster DNS egress, from the same values as the SBU policies. */}}
{{- define "agent-devbox.apps.dnsEgress" -}}
- to:
    - namespaceSelector:
        matchLabels:
          {{ .Values.network.dnsNamespaceLabel }}: {{ .Values.network.dnsNamespaceValue }}
      podSelector:
        matchLabels:
          {{ .Values.network.dnsPodLabelKey }}: {{ .Values.network.dnsPodLabelValue }}
  ports:
    - protocol: UDP
      port: 53
    - protocol: TCP
      port: 53
{{- end -}}

{{/* A CEL string literal: single-quoted, with backslash and quote escaped. */}}
{{- define "agent-devbox.cel.string" -}}
'{{ toString . | replace "\\" "\\\\" | replace "'" "\\'" }}'
{{- end -}}

{{/* A CEL map literal of strings. */}}
{{- define "agent-devbox.cel.map" -}}
{{- $pairs := list -}}
{{- range $k, $v := . -}}
  {{- $pairs = append $pairs (printf "%s: %s" (include "agent-devbox.cel.string" $k) (include "agent-devbox.cel.string" $v)) -}}
{{- end -}}
{ {{- join ", " $pairs -}} }
{{- end -}}
