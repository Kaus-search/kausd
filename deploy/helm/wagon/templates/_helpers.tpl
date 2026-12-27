{{/* vim: set filetype=mustache: */}}

{{/*
Chart name, overridable.
*/}}
{{- define "wagon.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Fully qualified app name. Truncated at 63 so that the generated pod names
(<fullname>-<ordinal>) and the PVC names derived from them stay inside the
label and DNS limits.
*/}}
{{- define "wagon.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "wagon.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Selector labels.

These go into the StatefulSet's immutable `.spec.selector`, so nothing that
changes on an upgrade may appear here — notably not the app version. Putting
the version in a selector means every version bump needs the StatefulSet
deleted and recreated.
*/}}
{{- define "wagon.selectorLabels" -}}
app.kubernetes.io/name: {{ include "wagon.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
Full label set for metadata.
*/}}
{{- define "wagon.labels" -}}
helm.sh/chart: {{ include "wagon.chart" . }}
{{ include "wagon.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/component: search
app.kubernetes.io/part-of: wagon
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- with .Values.commonLabels }}
{{ toYaml . }}
{{- end }}
{{- end -}}

{{- define "wagon.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "wagon.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "wagon.headlessServiceName" -}}
{{- printf "%s-headless" (include "wagon.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "wagon.configMapName" -}}
{{- printf "%s-config" (include "wagon.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "wagon.image" -}}
{{- $tag := default .Chart.AppVersion .Values.image.tag -}}
{{- printf "%s:%s" .Values.image.repository $tag -}}
{{- end -}}

{{/*
Where the seed corpus is mounted, when enabled.
*/}}
{{- define "wagon.seedPath" -}}
/etc/wagon/seed/seed.json
{{- end -}}

{{/*
The WAGON_* environment block.

Rendered as explicit `env` entries rather than `envFrom` a ConfigMap, so that
changing a value changes the pod template and therefore rolls the StatefulSet.
An `envFrom` ConfigMap edit would silently take effect only at the next
unrelated restart.
*/}}
{{- define "wagon.env" -}}
- name: WAGON_DATA_DIR
  value: {{ .Values.config.dataDir | quote }}
- name: WAGON_ADDR
  value: {{ printf "0.0.0.0:%v" .Values.config.port | quote }}
- name: WAGON_COMMIT_INTERVAL_MS
  value: {{ .Values.config.commitIntervalMs | quote }}
- name: WAGON_SNAPSHOT_INTERVAL_S
  value: {{ .Values.config.snapshotIntervalS | quote }}
- name: WAGON_WAL_SYNC
  value: {{ .Values.config.walSync | quote }}
- name: WAGON_LOG_FORMAT
  value: {{ .Values.config.logFormat | quote }}
- name: WAGON_LOG_LEVEL
  value: {{ .Values.config.logLevel | quote }}
- name: WAGON_SEARCH_TIMEOUT_MS
  value: {{ .Values.config.searchTimeoutMs | quote }}
- name: WAGON_SHUTDOWN_GRACE_MS
  value: {{ .Values.config.shutdownGraceMs | quote }}
{{- if .Values.seed.enabled }}
- name: WAGON_SEED
  value: {{ include "wagon.seedPath" . | quote }}
{{- end }}
{{- if .Values.replication.enabled }}
- name: WAGON_KAFKA_BROKERS
  value: {{ join "," .Values.replication.brokers | quote }}
- name: WAGON_KAFKA_TOPIC_PREFIX
  value: {{ .Values.replication.topicPrefix | quote }}
{{- end }}
{{- range $key, $value := .Values.config.extraEnv }}
- name: {{ $key }}
  value: {{ $value | quote }}
{{- end }}
{{- end -}}

{{/*
Guardrails. Fail at template time rather than letting a typo become a
CrashLoopBackOff, or a misunderstanding become quietly diverging data.
*/}}
{{- define "wagon.validateValues" -}}
{{- $walSync := .Values.config.walSync -}}
{{- if not (has $walSync (list "always" "interval" "never")) -}}
{{- fail (printf "config.walSync must be always, interval or never, got %q" $walSync) -}}
{{- end -}}
{{- if not (has .Values.config.logFormat (list "text" "json")) -}}
{{- fail (printf "config.logFormat must be text or json, got %q" .Values.config.logFormat) -}}
{{- end -}}
{{- if .Values.replication.enabled -}}
{{- if not .Values.replication.brokers -}}
{{- fail "replication.enabled needs replication.brokers: a follower with no log to follow refuses every write and never receives any" -}}
{{- end -}}
{{- if not .Values.replication.topicPrefix -}}
{{- fail "replication.topicPrefix must not be empty" -}}
{{- end -}}
{{- end -}}
{{- if and (not .Values.replication.enabled) (gt (int .Values.replicaCount) 1) -}}
{{- fail (printf "replicaCount is %v but replication is off. Each replica would open its own private write log and they would diverge on the first write. Set replication.enabled with replication.brokers, or run a single replica." .Values.replicaCount) -}}
{{- end -}}
{{- if and .Values.podAntiAffinity.enabled (not (has .Values.podAntiAffinity.type (list "soft" "hard"))) -}}
{{- fail (printf "podAntiAffinity.type must be soft or hard, got %q" .Values.podAntiAffinity.type) -}}
{{- end -}}
{{- if and .Values.autoscaling.enabled (lt (int .Values.autoscaling.maxReplicas) (int .Values.autoscaling.minReplicas)) -}}
{{- fail "autoscaling.maxReplicas must be >= autoscaling.minReplicas" -}}
{{- end -}}
{{- if and .Values.seed.enabled (not .Values.seed.contents) -}}
{{- fail "seed.enabled is true but seed.contents is empty" -}}
{{- end -}}
{{- end -}}

{{/*
Whether this cluster runs the `sleep` lifecycle handler.

`PodLifecycleSleepAction` is alpha and disabled before 1.30. The failure when
it is off is the worst shape a failure can take: the API server strips the
field rather than rejecting it, so `helm install` succeeds, the StatefulSet is
created, and every pod it tries to create is rejected for a `preStop` with no
handler type. Nothing surfaces it but a StatefulSet event.

Empty string is false to `if`, so callers can use this directly.
*/}}
{{- define "wagon.supportsSleepHook" -}}
{{- if semverCompare ">=1.30.0-0" .Capabilities.KubeVersion.Version -}}
true
{{- end -}}
{{- end -}}
