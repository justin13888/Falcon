// Pure logic of the zone and mask editor (ops-ui.md "Zones and masks").
// Polygons are normalized [0, 1] with origin top-left, as the API takes them.
// The server validates what is saved; the same first checks here only save a
// round-trip. Unit-tested in zones.test.ts.
import type { components } from "../api/client";

export type Point = [number, number];

/** A zone being edited: the API's `CameraZone`, its vertices known to be pairs. */
export type EditableZone = Omit<components["schemas"]["CameraZone"], "polygon"> & {
  polygon: Point[];
};

/** A mask being edited. */
export type EditableMask = Pick<EditableZone, "name" | "polygon">;

/** Vertices as the API sends them, as pairs. */
export const points = (polygon: number[][]): Point[] => polygon.map(([x = 0, y = 0]) => [x, y]);

/** The first of `prefix-1`, `prefix-2`, … that no region has. */
export function freeName(regions: { name: string }[], prefix: string): string {
  const used = new Set(regions.map((region) => region.name));
  let n = 1;
  while (used.has(`${prefix}-${n}`)) n++;
  return `${prefix}-${n}`;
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
): Point {
  if (rect.width <= 0 || rect.height <= 0) return [0, 0];
  return [clamp01((clientX - rect.left) / rect.width), clamp01((clientY - rect.top) / rect.height)];
}

/**
 * Should this click close the in-progress polygon? True when it lands within
 * `tolerance` (normalized units) of the first vertex and the polygon already
 * has enough vertices to be legal (≥ 3).
 */
export function closesPolygon(drawn: Point[], point: Point, tolerance = 0.02): boolean {
  const first = drawn[0];
  if (first === undefined || drawn.length < 3) return false;
  const dx = point[0] - first[0];
  const dy = point[1] - first[1];
  return Math.hypot(dx, dy) <= tolerance;
}

/** SVG `points` attribute for a normalized polygon scaled to a viewBox. */
export function polygonPoints(polygon: Point[], width: number, height: number): string {
  return polygon.map(([x, y]) => `${(x * width).toFixed(2)},${(y * height).toFixed(2)}`).join(" ");
}

/**
 * Why the server would refuse these zones or masks, or null: non-empty
 * unique names, at least 3 vertices, coordinates in [0.0, 1.0], sensitivity
 * in (0.0, 1.0]. A polygon too small to cover anything is only found by the
 * server.
 */
export function validateZones(zones: EditableZone[], what = "zone"): string | null {
  const seen = new Set<string>();
  for (const zone of zones) {
    if (zone.name.trim() === "") return `${what} name must be non-empty`;
    if (seen.has(zone.name)) return `${what} "${zone.name}": duplicate name within the camera`;
    seen.add(zone.name);
    if (zone.polygon.length < 3) {
      return `${what} "${zone.name}": polygon must have at least 3 vertices`;
    }
    for (const [x, y] of zone.polygon) {
      if (!Number.isFinite(x) || !Number.isFinite(y) || x < 0 || x > 1 || y < 0 || y > 1) {
        return `${what} "${zone.name}": polygon coordinates must be within [0.0, 1.0]`;
      }
    }
    if (zone.sensitivity != null) {
      if (!Number.isFinite(zone.sensitivity) || zone.sensitivity <= 0 || zone.sensitivity > 1) {
        return `${what} "${zone.name}": sensitivity must be in (0.0, 1.0]`;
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
