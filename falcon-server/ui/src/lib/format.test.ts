import { describe, expect, it } from "vitest";

import {
  bytes,
  duration,
  fromLocalInput,
  list,
  minuteToTime,
  offsetLabel,
  timeToMinute,
  toLocalInput,
  words,
} from "./format";

describe("format", () => {
  it("writes sizes in the unit that fits", () => {
    expect([0, 1023, 1536, 5 * 1024 ** 3, 200 * 1024 ** 4].map(bytes)).toEqual([
      "0 B",
      "1023 B",
      "1.5 KiB",
      "5.0 GiB",
      "200 TiB",
    ]);
  });

  it("writes durations in their two largest units", () => {
    expect([0, 3, 303, 7500, 86_400, 90_061].map(duration)).toEqual([
      "0 s",
      "3 s",
      "5 min 3 s",
      "2 h 5 min",
      "1 d",
      "1 d 1 h",
    ]);
  });

  it("carries an instant through a datetime-local input to the minute", () => {
    const instant = Date.parse("2026-12-24T10:15:00.000Z");
    expect(fromLocalInput(toLocalInput(instant))).toBe("2026-12-24T10:15:00.000Z");
    expect(fromLocalInput("")).toBeNull();
  });

  it("carries minutes through a time input", () => {
    for (const minute of [0, 61, 1439]) expect(timeToMinute(minuteToTime(minute))).toBe(minute);
    expect(minuteToTime(545)).toBe("09:05");
  });

  it("writes offsets from UTC", () => {
    expect([0, 330, -330].map(offsetLabel)).toEqual(["+00:00", "+05:30", "-05:30"]);
  });

  it("reads lists and enumerated values", () => {
    expect(list(" person, ,car,")).toEqual(["person", "car"]);
    expect(words("camera_offline")).toBe("camera offline");
  });
});
