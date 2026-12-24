// How the screens write times, sizes and enumerated values.
import type { Schemas } from "./api";

/** `person_down` as "person down". */
export const words = (value: string): string => value.replaceAll("_", " ");

export const dateTime = (instant: string | number): string =>
  new Date(instant).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "medium" });

export const clock = (instant: string | number): string => new Date(instant).toLocaleTimeString();

/** `1536` as "1.5 KiB". */
export function bytes(n: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  const digits = unit === 0 || value >= 100 ? 0 : 1;
  return `${value.toFixed(digits)} ${units[unit]}`;
}

/** Seconds as "2 h 5 min", "5 min 3 s" or "3 s". */
export function duration(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  const parts: [number, string][] = [
    [Math.floor(s / 86_400), "d"],
    [Math.floor((s % 86_400) / 3_600), "h"],
    [Math.floor((s % 3_600) / 60), "min"],
    [s % 60, "s"],
  ];
  const first = parts.findIndex(([n]) => n > 0);
  if (first === -1) return "0 s";
  return parts
    .slice(first, first + 2)
    .filter(([n]) => n > 0)
    .map(([n, unit]) => `${n} ${unit}`)
    .join(" ");
}

export const percent = (fraction: number): string => `${Math.round(fraction * 100)}%`;

const pad = (n: number) => String(n).padStart(2, "0");

/** An instant as the value of a `datetime-local` input. */
export function toLocalInput(ms: number): string {
  const d = new Date(ms);
  const day = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  return `${day}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** The instant a `datetime-local` input holds, or null while it holds none. */
export function fromLocalInput(value: string): string | null {
  const ms = Date.parse(value);
  return Number.isNaN(ms) ? null : new Date(ms).toISOString();
}

/** Minutes after midnight as `HH:MM`. */
export const minuteToTime = (minute: number): string =>
  `${pad(Math.floor(minute / 60))}:${pad(minute % 60)}`;

/** `HH:MM` as minutes after midnight. */
export function timeToMinute(time: string): number {
  const [h = 0, m = 0] = time.split(":").map(Number);
  return h * 60 + m;
}

/** Minutes this browser's clock is ahead of UTC. */
export const utcOffsetMinutes = (): number => 0 - new Date().getTimezoneOffset();

/** `-330` as `-05:30`. */
export function offsetLabel(minutes: number): string {
  const size = Math.abs(minutes);
  return `${minutes < 0 ? "-" : "+"}${minuteToTime(size)}`;
}

/** Text of a comma-separated input as its values. */
export const list = (text: string): string[] =>
  text
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");

export const WEEKDAYS: Schemas["Weekday"][] = [
  "monday",
  "tuesday",
  "wednesday",
  "thursday",
  "friday",
  "saturday",
  "sunday",
];
