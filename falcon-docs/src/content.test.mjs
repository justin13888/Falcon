// The frontmatter rules the schema (src/content.config.ts) cannot express on
// its own: every authored page states its review status, and a generated page
// states none. Reads the committed files directly, so it runs without an
// Astro build.
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { STATUSES } from "./lib/status-badge.mjs";

const CONTENT = fileURLToPath(new URL("./content/docs/", import.meta.url));

/** Gitignored build output (`bun run adr`), rewritten while a build runs
 * beside this test; PageTitle.astro refuses a status on it at build time. */
const RENDERED = new Set([path.join(CONTENT, "developer", "decisions")]);

/** Every committed Markdown page under `dir`, relative to the content root. */
function pages(dir = CONTENT) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return RENDERED.has(full) ? [] : pages(full);
    return /\.mdx?$/.test(entry.name) ? [path.relative(CONTENT, full)] : [];
  });
}

/**
 * The top-level scalar keys of a page's frontmatter block.
 *
 * @param {string} source
 * @returns {Map<string, string> | null} null when the page has no frontmatter
 */
function frontmatter(source) {
  const block = /^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/.exec(source);
  if (!block) return null;
  const keys = new Map();
  for (const line of block[1].split(/\r?\n/)) {
    const field = /^([A-Za-z][\w-]*):\s*(.*)$/.exec(line);
    if (field) keys.set(field[1], field[2].replace(/^(["'])(.*)\1$/, "$2"));
  }
  return keys;
}

describe("frontmatter", () => {
  it("reads top-level keys and unquotes their values", () => {
    const keys = frontmatter('---\ntitle: "A: b"\nstatus: draft\nsidebar:\n  order: 2\n---\nbody');
    expect(keys.get("title")).toBe("A: b");
    expect(keys.get("status")).toBe("draft");
    expect(keys.has("order")).toBe(false);
  });

  it("is null for a page with no frontmatter block", () => {
    expect(frontmatter("# Title\n")).toBeNull();
  });
});

describe("docs pages", () => {
  const all = pages();

  it("exist", () => {
    expect(all.length).toBeGreaterThan(0);
  });

  for (const page of all) {
    it(`${page} states a review status unless it is generated or the splash page`, () => {
      const keys = frontmatter(readFileSync(path.join(CONTENT, page), "utf8"));
      expect(keys, `${page} has no frontmatter`).not.toBeNull();
      expect(keys.get("title"), `${page} has no title`).toBeTruthy();
      if (keys.has("generated")) {
        expect(keys.has("status"), `${page} is generated and sets status`).toBe(false);
      } else if (keys.get("template") !== "splash") {
        expect(STATUSES, `${page} needs status: ${STATUSES.join(" | ")}`).toContain(
          keys.get("status"),
        );
      }
    });
  }
});
