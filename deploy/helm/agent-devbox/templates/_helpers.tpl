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
