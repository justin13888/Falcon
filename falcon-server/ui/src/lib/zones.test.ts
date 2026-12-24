// Zone-editor logic tests (ops-ui.md "Zones and masks"): normalized
// coordinate mapping, polygon-close detection, and the checks that mirror the
// server's (which remains the authority).
import { describe, expect, it } from "vitest";

import {
  clamp01,
  closesPolygon,
  freeName,
  polygonPoints,
  toNormalized,
  validateZones,
  zoneColor,
  ZONE_COLORS,
  type EditableZone,
} from "./zones";

const rect = { left: 100, top: 50, width: 640, height: 360 };

const zone = (over: Partial<EditableZone> = {}): EditableZone => ({
  name: "gate",
  polygon: [
    [0.1, 0.1],
    [0.9, 0.1],
    [0.5, 0.9],
  ],
  sensitivity: null,
  ...over,
});

describe("toNormalized", () => {
  it("maps pointer positions into [0, 1] with origin top-left", () => {
    expect(toNormalized(100, 50, rect)).toEqual([0, 0]);
    expect(toNormalized(740, 410, rect)).toEqual([1, 1]);
    expect(toNormalized(420, 230, rect)).toEqual([0.5, 0.5]);
  });

  it("clamps positions outside the frame to legal vertices", () => {
    expect(toNormalized(0, 0, rect)).toEqual([0, 0]);
    expect(toNormalized(9999, 9999, rect)).toEqual([1, 1]);
  });

  it("degrades to origin on a zero-sized rect", () => {
    expect(toNormalized(5, 5, { left: 0, top: 0, width: 0, height: 0 })).toEqual([0, 0]);
  });
});

describe("clamp01", () => {
  it("clamps into the unit interval", () => {
    expect(clamp01(-0.5)).toBe(0);
    expect(clamp01(0.25)).toBe(0.25);
    expect(clamp01(1.5)).toBe(1);
  });
});

describe("closesPolygon", () => {
  const drawn: [number, number][] = [
    [0.5, 0.5],
    [0.7, 0.5],
    [0.6, 0.7],
  ];

  it("closes on a click near the first vertex once 3 vertices exist", () => {
    expect(closesPolygon(drawn, [0.505, 0.495])).toBe(true);
  });

  it("does not close far from the first vertex", () => {
    expect(closesPolygon(drawn, [0.6, 0.6])).toBe(false);
  });

  it("never closes a would-be-degenerate polygon (< 3 vertices)", () => {
    expect(closesPolygon(drawn.slice(0, 2), [0.5, 0.5])).toBe(false);
    expect(closesPolygon([], [0.5, 0.5])).toBe(false);
  });
});

describe("validateZones", () => {
  it("passes a legal zone list", () => {
    expect(validateZones([zone(), zone({ name: "door", sensitivity: 0.5 })])).toBeNull();
  });

  it("pins the server's message for an empty name", () => {
    expect(validateZones([zone({ name: "" })])).toBe("zone name must be non-empty");
  });

  it("pins the server's message for a duplicate name", () => {
    expect(validateZones([zone(), zone()])).toBe('zone "gate": duplicate name within the camera');
  });

  it("pins the server's message for a degenerate polygon", () => {
    expect(
      validateZones([
        zone({
          polygon: [
            [0.1, 0.1],
            [0.9, 0.9],
          ],
        }),
      ]),
    ).toBe('zone "gate": polygon must have at least 3 vertices');
  });

  it("pins the server's message for out-of-range coordinates", () => {
    expect(
      validateZones([
        zone({
          polygon: [
            [0.1, 0.1],
            [1.2, 0.1],
            [0.5, 0.9],
          ],
        }),
      ]),
    ).toBe('zone "gate": polygon coordinates must be within [0.0, 1.0]');
  });

  it("pins the server's message for out-of-range sensitivity", () => {
    expect(validateZones([zone({ sensitivity: 0 })])).toBe(
      'zone "gate": sensitivity must be in (0.0, 1.0]',
    );
    expect(validateZones([zone({ sensitivity: 1.5 })])).toBe(
      'zone "gate": sensitivity must be in (0.0, 1.0]',
    );
  });
});

describe("polygonPoints", () => {
  it("scales normalized vertices to the viewBox", () => {
    expect(
      polygonPoints(
        [
          [0, 0],
          [1, 0.5],
        ],
        160,
        90,
      ),
    ).toBe("0.00,0.00 160.00,45.00");
  });
});

describe("zoneColor", () => {
  it("cycles the palette", () => {
    expect(zoneColor(0)).toBe(ZONE_COLORS[0]);
    expect(zoneColor(ZONE_COLORS.length)).toBe(ZONE_COLORS[0]);
  });
});

describe("freeName", () => {
  it("takes the first number not in use", () => {
    expect(freeName([], "zone")).toBe("zone-1");
    expect(freeName([{ name: "zone-1" }, { name: "zone-3" }], "zone")).toBe("zone-2");
  });
});
