import { describe, expect, it } from "vitest";

import type { Schemas } from "./api";
import { utcOffsetMinutes } from "./format";
import {
  emptyRule,
  formToRule,
  ruleProblem,
  ruleToForm,
  ruleToInput,
  withheldWarning,
} from "./rules";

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
    expect(formToRule(ruleToForm(RULE))).toEqual(ruleToInput(RULE));
  });

  it("sends no quiet hours when there are none", () => {
    expect(formToRule(ruleToForm({ ...RULE, quiet_hours: null })).quiet_hours).toBeNull();
  });

  it("sends back all of a rule that the API takes, its quiet hours where they were", () => {
    const quiet_hours = { start_minute: 0, end_minute: 60, utc_offset_minutes: -765 };
    const { name, triggers, quiet_hours: sent, ...rest } = ruleToInput({ ...RULE, quiet_hours });
    expect({ name, triggers, sent }).toEqual({
      name: "Night",
      triggers: RULE.triggers,
      sent: quiet_hours,
    });
    expect(Object.keys(rest)).not.toContain("id");
    expect(Object.keys(rest).filter((key) => /withheld|_at$/.test(key))).toEqual([]);
  });

  it("warns of cameras withheld, and more when none is left", () => {
    const none = { ...RULE, withheld_cameras: 0 };
    expect(withheldWarning(none, [], [])).toBeNull();
    expect(withheldWarning(RULE, ["c"], [])).toMatch(/drops them\.$/);
    expect(withheldWarning(RULE, [], ["g"])).toMatch(/drops them\.$/);
    expect(withheldWarning(RULE, [], [])).toMatch(/every camera you may see\.$/);
    expect(withheldWarning({ ...none, withheld_camera_groups: 1 }, [], [])).not.toBeNull();
  });

  it("says what is missing before the server does", () => {
    expect(ruleProblem(emptyRule())).toBeNull();
    for (const gap of [{ triggers: [] }, { severities: [] }, { modes: [] }]) {
      expect(ruleProblem({ ...emptyRule(), ...gap })).toMatch(/^Choose/);
    }
  });
});
