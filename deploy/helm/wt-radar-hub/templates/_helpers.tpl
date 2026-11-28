{{/*
Expand the name of the chart.
*/}}
{{- define "wt-radar-hub.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "wt-radar-hub.fullname" -}}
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

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "wt-radar-hub.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "wt-radar-hub.labels" -}}
helm.sh/chart: {{ include "wt-radar-hub.chart" . }}
{{ include "wt-radar-hub.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/component: coordination-hub
{{- end }}

{{/*
Selector labels
*/}}
{{- define "wt-radar-hub.selectorLabels" -}}
app.kubernetes.io/name: {{ include "wt-radar-hub.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "wt-radar-hub.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "wt-radar-hub.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
Resolve container image reference supporting immutable SHA-256 digest pinning.
*/}}
{{- define "wt-radar-hub.image" -}}
{{- if .Values.image.digest }}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else }}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) }}
{{- end }}
{{- end }}

{{/*
Resolve secret name for database/backend credentials.
*/}}
{{- define "wt-radar-hub.secretName" -}}
{{- if .Values.hub.storage.existingSecret }}
{{- .Values.hub.storage.existingSecret }}
{{- else }}
{{- printf "%s-secrets" (include "wt-radar-hub.fullname" .) }}
{{- end }}
{{- end }}
