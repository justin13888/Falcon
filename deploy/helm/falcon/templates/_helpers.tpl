{{- define "falcon.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "falcon.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "falcon.selectorLabels" -}}
app.kubernetes.io/name: {{ include "falcon.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "falcon.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "falcon.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "falcon.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "falcon.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* The Secret holding the master key: the operator's, or the chart's. */}}
{{- define "falcon.masterKeySecret" -}}
{{- default (printf "%s-master-key" (include "falcon.fullname" .)) .Values.masterKey.existingSecret }}
{{- end }}

{{/*
Refuse values that would start a broken or unsafe deployment. Rendering
fails, so `helm install` and `helm template` both stop before anything is
applied.
*/}}
{{- define "falcon.validate" -}}
{{- $replicas := int .Values.replicaCount }}
{{- if and (gt $replicas 1) (not .Values.database.existingSecret) }}
{{- fail "replicaCount > 1 needs PostgreSQL: SQLite serves exactly one replica (adr/0075). Set database.existingSecret, or replicaCount: 1." }}
{{- end }}
{{- if and (gt $replicas 1) .Values.persistence.enabled (has "ReadWriteOnce" .Values.persistence.accessModes) }}
{{- fail "replicaCount > 1 cannot share a ReadWriteOnce data volume. Set persistence.enabled: false (values-ha.yaml) and keep the database and storage outside the pod." }}
{{- end }}
{{- if and (or .Values.persistence.database.enabled .Values.persistence.spool.enabled) (or (gt $replicas 1) (not .Values.persistence.enabled)) }}
{{- fail "persistence.database and persistence.spool are for one replica with persistence.enabled: true." }}
{{- end }}
{{- if and .Values.persistence.database.enabled .Values.database.existingSecret }}
{{- fail "persistence.database holds the SQLite database, and database.existingSecret names another: set one." }}
{{- end }}
{{- if and .Values.masterKey.enabled (not .Values.masterKey.existingSecret) (not .Values.masterKey.value) }}
{{- fail "masterKey: set masterKey.existingSecret (a Secret holding `falcon generate-key` output) or masterKey.value. Set masterKey.enabled: false only with storage encryption disabled in config." }}
{{- end }}
{{- if and .Values.oidc.clientKey.existingSecret .Values.oidc.clientSecret.existingSecret }}
{{- fail "oidc.clientKey and oidc.clientSecret are alternatives: set one." }}
{{- end }}
{{- if and .Values.ingress.enabled .Values.httpRoute.enabled }}
{{- fail "ingress and httpRoute are alternatives: enable one." }}
{{- end }}
{{- if and .Values.httpRoute.enabled (not .Values.httpRoute.parentRefs) }}
{{- fail "httpRoute.parentRefs must name the Gateway the route attaches to." }}
{{- end }}
{{- if eq (int .Values.service.port) (int .Values.service.opsPort) }}
{{- fail "service.port and service.opsPort must differ: /metrics is never served on the main listener (adr/0076)." }}
{{- end }}
{{- end }}
