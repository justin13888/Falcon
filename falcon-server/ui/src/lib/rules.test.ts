import { describe, expect, it } from "vitest";

import type { Schemas } from "./api";
import { utcOffsetMinutes } from "./format";
import { emptyRule, formToRule, ruleProblem, ruleToForm } from "./rules";

const RULE: Schemas["AlertRule"] = {
  id: "r",
  name: "Night",
  enabled: false,
  triggers: ["review_item", "camera_offline"],
  cameras: ["c"],
  withheld_cameras: 1,
  camera_groups: ["g"],
  withheld_camera_groups: 0,
  labels: ["person", "car"],
  zones: ["gate"],
  severities: ["alert", "detection"],
  arming_modes: ["home", "away"],
  faults_follow_arming: true,
  camera_offline_seconds: 45,
  replication_lag_seconds: 120,
  cooldown_seconds: 5,
  quiet_hours: { start_minute: 1320, end_minute: 420, utc_offset_minutes: utcOffsetMinutes() },
  created_at: "2026-12-24T00:00:00Z",
  updated_at: "2026-12-24T00:00:00Z",
};

describe("rule form", () => {
  it("carries every field of a rule through the form", () => {
    const {
      id: _id,
      withheld_cameras: _cameras,
      withheld_camera_groups: _groups,
      created_at: _created,
      updated_at: _updated,
      ...input
    } = RULE;
    expect(formToRule(ruleToForm(RULE))).toEqual(input);
  });

  it("sends no quiet hours when there are none", () => {
    expect(formToRule(ruleToForm({ ...RULE, quiet_hours: null })).quiet_hours).toBeNull();
  });

  it("says what is missing before the server does", () => {
    expect(ruleProblem(emptyRule())).toBeNull();
    for (const gap of [{ triggers: [] }, { severities: [] }, { modes: [] }]) {
      expect(ruleProblem({ ...emptyRule(), ...gap })).toMatch(/^Choose/);
    }
  });
});
