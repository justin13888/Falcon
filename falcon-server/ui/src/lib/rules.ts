// The alert rule form: a rule as the form holds it, and as the API takes it.
import type { Schemas } from "./api";
import { list, minuteToTime, timeToMinute, utcOffsetMinutes } from "./format";

export interface RuleForm {
  name: string;
  enabled: boolean;
  triggers: Schemas["AlertTrigger"][];
  cameras: string[];
  groups: string[];
  labels: string;
  zones: string;
  severities: Schemas["ReviewSeverity"][];
  modes: Schemas["ArmingMode"][];
  faultsFollowArming: boolean;
  offlineSeconds: number;
  lagSeconds: number;
  cooldownSeconds: number;
  quiet: boolean;
  quietFrom: string;
  quietTo: string;
}

export const TRIGGERS: { value: Schemas["AlertTrigger"]; label: string }[] = [
  { value: "review_item", label: "Something is seen" },
  { value: "camera_offline", label: "A camera goes offline" },
  { value: "camera_online", label: "It comes back" },
  { value: "recording_gap", label: "Footage is not stored" },
  { value: "storage_failure", label: "Storage fails" },
  { value: "footage_evicted", label: "Footage is deleted early" },
  { value: "replication_lag", label: "The off-site copy lags" },
];

/** A new rule, with what the API takes a field left out to mean. */
export const emptyRule = (): RuleForm => ({
  name: "",
  enabled: true,
  triggers: ["review_item"],
  cameras: [],
  groups: [],
  labels: "",
  zones: "",
  severities: ["alert"],
  modes: ["away"],
  faultsFollowArming: false,
  offlineSeconds: 30,
  lagSeconds: 3600,
  cooldownSeconds: 60,
  quiet: false,
  quietFrom: "22:00",
  quietTo: "07:00",
});

type Trigger = Schemas["AlertTrigger"];

/** The faults to be told of from the start. Footage a full disk makes room by is none. */
const FAULTS: Trigger[] = [
  "camera_offline",
  "camera_online",
  "recording_gap",
  "storage_failure",
  "replication_lag",
];

/** The rule that tells of Falcon's own faults, whatever the arming mode. */
export const faultRule = (): Schemas["AlertRuleInput"] =>
  formToRule({ ...emptyRule(), name: "Faults", triggers: FAULTS });

/** Whether some rule tells when a camera or the storage fails. */
export const tellsOfFaults = (rules: Schemas["AlertRule"][]): boolean =>
  (["camera_offline", "storage_failure"] as const).every((fault) =>
    rules.some((rule) => rule.enabled && rule.triggers.includes(fault)),
  );

export function ruleToForm(rule: Schemas["AlertRule"]): RuleForm {
  const { quiet_hours: quiet } = rule;
  const empty = emptyRule();
  return {
    name: rule.name,
    enabled: rule.enabled,
    triggers: [...rule.triggers],
    cameras: [...rule.cameras],
    groups: [...rule.camera_groups],
    labels: rule.labels.join(", "),
    zones: rule.zones.join(", "),
    severities: [...rule.severities],
    modes: [...rule.arming_modes],
    faultsFollowArming: rule.faults_follow_arming,
    offlineSeconds: rule.camera_offline_seconds,
    lagSeconds: rule.replication_lag_seconds,
    cooldownSeconds: rule.cooldown_seconds,
    quiet: !!quiet,
    quietFrom: quiet ? minuteToTime(quiet.start_minute) : empty.quietFrom,
    quietTo: quiet ? minuteToTime(quiet.end_minute) : empty.quietTo,
  };
}

/** Why the form cannot be sent, or null. */
export function ruleProblem(form: RuleForm): string | null {
  if (form.triggers.length === 0) return "Choose at least one thing to be told of.";
  if (form.severities.length === 0) return "Choose alerts, detections or both.";
  if (form.modes.length === 0) return "Choose at least one arming mode.";
  return null;
}

export const formToRule = (form: RuleForm): Schemas["AlertRuleInput"] => ({
  name: form.name,
  enabled: form.enabled,
  triggers: form.triggers,
  cameras: form.cameras,
  camera_groups: form.groups,
  labels: list(form.labels.toLowerCase()),
  zones: list(form.zones),
  severities: form.severities,
  arming_modes: form.modes,
  faults_follow_arming: form.faultsFollowArming,
  camera_offline_seconds: form.offlineSeconds,
  replication_lag_seconds: form.lagSeconds,
  cooldown_seconds: form.cooldownSeconds,
  quiet_hours: form.quiet
    ? {
        start_minute: timeToMinute(form.quietFrom),
        end_minute: timeToMinute(form.quietTo),
        utc_offset_minutes: utcOffsetMinutes(),
      }
    : null,
});

/** What the API takes to leave `rule` as it is, but for the cameras and groups it withholds. */
export function ruleToInput(rule: Schemas["AlertRule"]): Schemas["AlertRuleInput"] {
  const {
    id: _id,
    withheld_cameras: _cameras,
    withheld_camera_groups: _groups,
    created_at: _created,
    updated_at: _updated,
    ...input
  } = rule;
  return input;
}

/**
 * What saving `rule` for these cameras and groups does to those it names and
 * its owner can no longer see, or null when there are none.
 */
export function withheldWarning(
  rule: Schemas["AlertRule"],
  cameras: string[],
  groups: string[],
): string | null {
  if (rule.withheld_cameras + rule.withheld_camera_groups === 0) return null;
  const drops = "This rule also names cameras or groups you can no longer see. Saving drops them";
  return cameras.length + groups.length > 0
    ? `${drops}.`
    : `${drops}, and the rule is then for every camera you may see.`;
}
