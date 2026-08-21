// Pure motion-zone editor logic (ops-ui.md "Motion zone editing"). Zones are
// normalized [0, 1] polygons with origin top-left — the same values a human
// hand-edits in the config TOML (api/graphql.md "Zone administration") — so
// this module owns the pointer→normalized mapping and a client-side mirror of
// the config loader's pinned validation rules. The server re-validates with
// `falcon_core::validate_camera_zones`; mirroring the first-line checks here
// only saves a round-trip, it is never the authority. Unit-tested in
// zones.test.ts.

/** One editable zone: the `ZoneInput` shape (api/graphql.md). */
export interface EditableZone {
  name: string;
  /** `[x, y]` pairs, normalized [0, 1], origin top-left. */
  polygon: [number, number][];
  /** Per-zone firing fraction in (0, 1]; null inherits `motion_sensitivity`. */
  sensitivity: number | null;
}

export function clamp01(v: number): number {
  return Math.min(1, Math.max(0, v));
}

/**
 * Map a pointer event position to normalized coordinates over the overlay's
 * bounding box, clamped into [0, 1] so a drag that leaves the frame still
 * yields a legal vertex.
 */
export function toNormalized(
  clientX: number,
  clientY: number,
  rect: { left: number; top: number; width: number; height: number },
): [number, number] {
  if (rect.width <= 0 || rect.height <= 0) return [0, 0];
  return [clamp01((clientX - rect.left) / rect.width), clamp01((clientY - rect.top) / rect.height)];
}

/**
 * Should this click close the in-progress polygon? True when it lands within
 * `tolerance` (normalized units) of the first vertex and the polygon already
 * has enough vertices to be legal (≥ 3).
 */
export function closesPolygon(
  drawn: [number, number][],
  point: [number, number],
  tolerance = 0.02,
): boolean {
  const first = drawn[0];
  if (first === undefined || drawn.length < 3) return false;
  const dx = point[0] - first[0];
  const dy = point[1] - first[1];
  return Math.hypot(dx, dy) <= tolerance;
}

/** SVG `points` attribute for a normalized polygon scaled to a viewBox. */
export function polygonPoints(polygon: [number, number][], width: number, height: number): string {
  return polygon.map(([x, y]) => `${(x * width).toFixed(2)},${(y * height).toFixed(2)}`).join(" ");
}

/**
 * Client-side mirror of the pinned zone validation (api/graphql.md "Zone
 * administration"): non-empty unique names, ≥ 3 vertices, coordinates in
 * [0.0, 1.0], sensitivity in (0.0, 1.0]. Returns the first violation using
 * the server's message shapes, or null when the list passes. The
 * empty-mask rasterization check needs the 320x180 mask and stays
 * server-side; its error surfaces inline from the mutation instead.
 */
export function validateZones(zones: EditableZone[]): string | null {
  const seen = new Set<string>();
  for (const zone of zones) {
    if (zone.name.trim() === "") return "zone name must be non-empty";
    if (seen.has(zone.name)) return `zone "${zone.name}": duplicate zone name within the camera`;
    seen.add(zone.name);
    if (zone.polygon.length < 3) {
      return `zone "${zone.name}": polygon must have at least 3 vertices`;
    }
    for (const [x, y] of zone.polygon) {
      if (!Number.isFinite(x) || !Number.isFinite(y) || x < 0 || x > 1 || y < 0 || y > 1) {
        return `zone "${zone.name}": polygon coordinates must be within [0.0, 1.0]`;
      }
    }
    if (zone.sensitivity !== null) {
      if (!Number.isFinite(zone.sensitivity) || zone.sensitivity <= 0 || zone.sensitivity > 1) {
        return `zone "${zone.name}": sensitivity must be in (0.0, 1.0]`;
      }
    }
  }
  return null;
}

/** Zone stroke/fill palette: cycles per zone index (SVG presentation attributes, not inline styles — the CSP has no unsafe-inline). */
export const ZONE_COLORS = ["#4f9cd9", "#3fb26f", "#d9a94f", "#c678dd", "#56b6c2", "#d95c5c"];

export function zoneColor(index: number): string {
  return ZONE_COLORS[index % ZONE_COLORS.length] ?? "#4f9cd9";
}
