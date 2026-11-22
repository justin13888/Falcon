// Tests for gen-adr.mjs. Run with `mise run adr:test`, which puts the
// pinned pkl on PATH for the cases that check output against the schema.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, test } from "node:test";
import { fileURLToPath } from "node:url";

import { REPO_URL, renderAll, renderRecord, scaffold, slugify, writePages } from "./gen-adr.mjs";

const ADR_DIR = fileURLToPath(new URL("../../adr/", import.meta.url));

const temps = [];
const tempDir = () => {
  const dir = mkdtempSync(join(tmpdir(), "gen-adr-"));
  temps.push(dir);
  return dir;
};
after(() => {
  for (const dir of temps) rmSync(dir, { recursive: true, force: true });
});

const record = (overrides) => ({
  id: 1,
  title: "Use a thing",
  status: "accepted",
  date: "2026-01-02",
  context: ["Why it matters."],
  decision: ["Use the thing."],
  consequences: ["It is used."],
  alternatives: [],
  supersedes: null,
  supersededBy: null,
  issues: [],
  tags: [],
  ...overrides,
});

const frontmatter = (page) => {
  const m = /^---\n([\s\S]*?)\n---\n/.exec(page);
  assert.ok(m, "page starts with a frontmatter block");
  return m[1];
};

describe("renderRecord", () => {
  const slugs = new Map([
    [1, "0001-use-a-thing"],
    [2, "0002-use-another"],
  ]);

  test("frontmatter names the source record as generated", () => {
    const fm = frontmatter(renderRecord("0001-use-a-thing.pkl", record({}), slugs));
    assert.match(fm, /^title: "ADR 0001: Use a thing"$/m);
    assert.match(fm, /^generated: "adr\/0001-use-a-thing.pkl"$/m);
    assert.match(
      fm,
      new RegExp(`^editUrl: "${REPO_URL}/edit/master/adr/0001-use-a-thing.pkl"$`, "m"),
    );
    assert.match(fm, /^ {2}order: 1$/m);
  });

  test("a title with quotes stays a single valid YAML string", () => {
    const fm = frontmatter(
      renderRecord("0001-x.pkl", record({ title: 'Say "no" \\ twice' }), slugs),
    );
    assert.match(fm, /^title: "ADR 0001: Say \\"no\\" \\\\ twice"$/m);
  });

  test("every section renders its bullets in order", () => {
    const page = renderRecord(
      "0001-use-a-thing.pkl",
      record({ context: ["c1", "c2"], decision: ["d1"], consequences: ["k1", "k2"] }),
      slugs,
    );
    const body = page.slice(page.indexOf("## Context"));
    assert.equal(
      body,
      "## Context\n\n- c1\n- c2\n\n## Decision\n\n- d1\n\n## Consequences\n\n- k1\n- k2\n",
    );
  });

  test("alternatives render only when present", () => {
    const none = renderRecord("0001-use-a-thing.pkl", record({}), slugs);
    assert.doesNotMatch(none, /Alternatives/);
    const some = renderRecord(
      "0001-use-a-thing.pkl",
      record({ alternatives: [{ option: "Other", rejectedBecause: "Worse." }] }),
      slugs,
    );
    assert.match(some, /## Alternatives considered\n\n- \*\*Other\*\*: Worse\.\n/);
  });

  test("supersede links, issues and tags appear in the status line", () => {
    const page = renderRecord(
      "0001-use-a-thing.pkl",
      record({ status: "superseded", supersededBy: 2, issues: [7, 9], tags: ["api"] }),
      slugs,
    );
    assert.match(page, /\*\*Status:\*\* superseded/);
    assert.match(
      page,
      /\*\*Superseded by:\*\* \[ADR 0002\]\(\/developer\/decisions\/0002-use-another\/\)/,
    );
    assert.match(page, new RegExp(`\\[#7\\]\\(${REPO_URL}/issues/7\\), \\[#9\\]`));
    assert.match(page, /\*\*Tags:\*\* `api`/);
  });

  test("a link to a record that is not in the index is an error", () => {
    assert.throws(
      () => renderRecord("0001-x.pkl", record({ supersedes: 5 }), slugs),
      /unknown record 5/,
    );
  });
});

describe("renderAll", () => {
  test("one page per record plus an index, in id order", () => {
    const pages = renderAll({
      records: {
        "0002-second.pkl": record({ id: 2, title: "Second | piped" }),
        "0001-first.pkl": record({ id: 1, title: "First one" }),
      },
    });
    assert.deepEqual([...pages.keys()], ["index.md", "0001-first.md", "0002-second.md"]);
    const index = pages.get("index.md");
    assert.match(frontmatter(index), /^generated: "adr\/index.pkl"$/m);
    assert.match(frontmatter(index), /^editUrl: false$/m);
    assert.ok(index.indexOf("0001-first") < index.indexOf("0002-second"));
    assert.match(index, /\| \[0001\]\(\/developer\/decisions\/0001-first\/\) \|/);
    assert.match(index, /\| Second \\\| piped \|/);
  });

  test("renders the repository's own records", () => {
    const json = execFileSync(
      "pkl",
      ["eval", "--no-cache", "-f", "json", join(ADR_DIR, "index.pkl")],
      {
        encoding: "utf8",
      },
    );
    const index = JSON.parse(json);
    const pages = renderAll(index);
    assert.equal(pages.size, Object.keys(index.records).length + 1);
    for (const [name, page] of pages) {
      assert.match(frontmatter(page), /^generated: "adr\/.+\.pkl"$/m, name);
    }
  });
});

describe("writePages", () => {
  test("replaces every page, leaving no stale one behind", () => {
    const out = tempDir();
    writeFileSync(join(out, "0009-removed.md"), "stale");
    writeFileSync(join(out, "keep.txt"), "not a page");
    writePages(new Map([["index.md", "fresh"]]), out);
    assert.deepEqual(readdirSync(out).sort(), ["index.md", "keep.txt"]);
    assert.equal(readFileSync(join(out, "index.md"), "utf8"), "fresh");
  });

  test("creates the output directory", () => {
    const out = join(tempDir(), "a", "b");
    writePages(new Map([["index.md", "x"]]), out);
    assert.deepEqual(readdirSync(out), ["index.md"]);
  });
});

describe("scaffold", () => {
  test("numbers after the highest record, ignoring other files", () => {
    const { file } = scaffold(
      "Adopt a new thing",
      [
        "Adr.pkl",
        "index.pkl",
        "fixtures",
        "0001-a.pkl",
        "0030-b.pkl",
        "0007-c.pkl",
        "99-stray.pkl",
      ],
      "2026-01-02",
    );
    assert.equal(file, "0031-adopt-a-new-thing.pkl");
  });

  test("the first record is 0001", () => {
    assert.equal(scaffold("First record", ["Adr.pkl"], "2026-01-02").file, "0001-first-record.pkl");
  });

  test("slugs are kebab-case and cut at a word within 48 characters", () => {
    assert.equal(slugify("Use SQLite & PostgreSQL (v2)!"), "use-sqlite-postgresql-v2");
    const long = slugify("one two three four five six seven eight nine ten eleven twelve");
    assert.ok(long.length <= 48, long);
    assert.equal(long, "one-two-three-four-five-six-seven-eight-nine-ten");
  });

  test("titles the schema would refuse are refused up front", () => {
    assert.throws(() => scaffold("abcd", [], "2026-01-02"), /5 to 80/);
    assert.throws(() => scaffold("x".repeat(81), [], "2026-01-02"), /5 to 80/);
    assert.throws(() => scaffold("two\nlines", [], "2026-01-02"), /single line/);
    assert.throws(() => scaffold("!!!!!", [], "2026-01-02"), /letter or digit/);
    assert.throws(() => scaffold("Fine title", [], "2 Jan"), /YYYY-MM-DD/);
  });

  test("the scaffold is a valid record that adr/index.pkl accepts", () => {
    const dir = tempDir();
    copyFileSync(join(ADR_DIR, "Adr.pkl"), join(dir, "Adr.pkl"));
    copyFileSync(join(ADR_DIR, "index.pkl"), join(dir, "index.pkl"));
    const title = String.raw`Quote "this" and \(not) interpolate`;
    const { file, source } = scaffold(title, readdirSync(dir), "2026-01-02");
    writeFileSync(join(dir, file), source);
    const json = execFileSync("pkl", ["eval", "--no-cache", "-f", "json", join(dir, "index.pkl")], {
      encoding: "utf8",
    });
    const { records } = JSON.parse(json);
    assert.deepEqual(Object.keys(records), [file]);
    assert.equal(records[file].id, 1);
    assert.equal(records[file].title, title);
    assert.equal(records[file].status, "proposed");
  });
});
