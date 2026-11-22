#!/usr/bin/env node
// Decision-record generator: renders adr/ into the docs site and scaffolds
// new records.
//
//   gen-adr.mjs render <index.json|-> <out-dir>
//       Reads `pkl eval -f json adr/index.pkl` and writes one Markdown page
//       per record plus an index page into <out-dir>. The directory is
//       wholly generated: every *.md already in it is removed first, so a
//       deleted or renamed record leaves no stale page behind.
//
//   gen-adr.mjs new <title> <adr-dir> [date]
//       Writes the next-numbered `NNNN-slug.pkl` into <adr-dir> with status
//       "proposed" and placeholder bullets that already satisfy Adr.pkl.
//
// `mise run adr:render` and `mise run adr:new` are the supported entry
// points; this file has no dependencies beyond Node itself.

import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const REPO_URL = "https://github.com/justin13888/Falcon";

/** The site route the pages are served under: the docs site's link
 * validator refuses relative links, so pages link by absolute route. */
export const ROUTE = "/developer/decisions/";

/** A record file name, as adr/index.pkl's stray-file rule accepts it. */
const RECORD_FILE = /^(\d{4})(-[a-z0-9]+)+\.pkl$/;

/** `7` -> `"0007"`. */
export const pad = (id) => String(id).padStart(4, "0");

/** `0007-ha-model.pkl` -> `0007-ha-model`, the page slug. */
export const pageSlug = (file) => file.replace(/\.pkl$/, "");

/** YAML double-quoted scalar; JSON string syntax is a subset of it. */
const yamlString = (s) => JSON.stringify(s);

const bullets = (items) => items.map((b) => `- ${b}`).join("\n");

/**
 * Renders one record as a Starlight page.
 *
 * @param {string} file the record's file name, e.g. `0001-api-style.pkl`
 * @param {object} record the record as `pkl eval -f json` renders it
 * @param {Map<number, string>} slugs record id -> page slug, for links
 */
export function renderRecord(file, record, slugs) {
  const link = (id) => {
    const slug = slugs.get(id);
    if (slug === undefined) throw new Error(`${file}: links to unknown record ${id}`);
    return `[ADR ${pad(id)}](${ROUTE}${slug}/)`;
  };
  const meta = [`**Status:** ${record.status}`, `**Date:** ${record.date}`];
  if (record.supersedes != null) meta.push(`**Supersedes:** ${link(record.supersedes)}`);
  if (record.supersededBy != null) meta.push(`**Superseded by:** ${link(record.supersededBy)}`);
  if (record.issues.length > 0) {
    meta.push(
      `**Issues:** ${record.issues.map((n) => `[#${n}](${REPO_URL}/issues/${n})`).join(", ")}`,
    );
  }
  if (record.tags.length > 0)
    meta.push(`**Tags:** ${record.tags.map((t) => `\`${t}\``).join(", ")}`);

  const sections = [
    ["Context", bullets(record.context)],
    ["Decision", bullets(record.decision)],
    ["Consequences", bullets(record.consequences)],
  ];
  if (record.alternatives.length > 0) {
    sections.push([
      "Alternatives considered",
      record.alternatives.map((a) => `- **${a.option}**: ${a.rejectedBecause}`).join("\n"),
    ]);
  }

  return [
    "---",
    `title: ${yamlString(`ADR ${pad(record.id)}: ${record.title}`)}`,
    "sidebar:",
    `  label: ${yamlString(`${pad(record.id)} ${record.title}`)}`,
    `  order: ${record.id}`,
    `generated: ${yamlString(`adr/${file}`)}`,
    // The page is gitignored output: "Edit page" opens the record instead.
    `editUrl: ${yamlString(`${REPO_URL}/edit/master/adr/${file}`)}`,
    "---",
    "",
    `<!-- Generated from adr/${file} by falcon-docs/scripts/gen-adr.mjs; edit the record, not this page. -->`,
    "",
    meta.join(" · "),
    "",
    ...sections.flatMap(([heading, body]) => [`## ${heading}`, "", body, ""]),
  ].join("\n");
}

/** The section's landing page: every record in id order with its status. */
export function renderIndex(entries) {
  const rows = entries.map(
    ([file, r]) =>
      `| [${pad(r.id)}](${ROUTE}${pageSlug(file)}/) | ${r.title.replaceAll("|", "\\|")} | ${r.status} |`,
  );
  return [
    "---",
    `title: "Decisions"`,
    "sidebar:",
    "  order: 0",
    `generated: "adr/index.pkl"`,
    // An index of every record has no one file to edit.
    "editUrl: false",
    "---",
    "",
    "<!-- Generated from adr/ by falcon-docs/scripts/gen-adr.mjs; edit the records, not this page. -->",
    "",
    "Architecture decision records. Each is a Pkl file in `adr/` checked against `adr/Adr.pkl`;",
    "a decision changes only through a new record or one that supersedes an old one.",
    "",
    "| ADR | Title | Status |",
    "| --- | --- | --- |",
    ...rows,
    "",
  ].join("\n");
}

/**
 * Renders the whole index.
 *
 * @param {{records: Record<string, object>}} index `pkl eval -f json adr/index.pkl`
 * @returns {Map<string, string>} output file name -> Markdown
 */
export function renderAll(index) {
  const entries = Object.entries(index.records).sort(([, a], [, b]) => a.id - b.id);
  const slugs = new Map(entries.map(([file, r]) => [r.id, pageSlug(file)]));
  const pages = new Map([["index.md", renderIndex(entries)]]);
  for (const [file, record] of entries)
    pages.set(`${pageSlug(file)}.md`, renderRecord(file, record, slugs));
  return pages;
}

/** Replaces every *.md in `outDir` with `pages`. */
export function writePages(pages, outDir) {
  mkdirSync(outDir, { recursive: true });
  for (const name of readdirSync(outDir)) {
    if (name.endsWith(".md")) rmSync(join(outDir, name));
  }
  for (const [name, text] of pages) writeFileSync(join(outDir, name), text);
}

/** Title -> kebab-case slug of at most 48 characters, cut at a word. */
export function slugify(title) {
  const words = title
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
  let slug = "";
  for (const w of words) {
    const next = slug ? `${slug}-${w}` : w;
    if (next.length > 48 && slug) break;
    slug = next.slice(0, 48);
  }
  return slug;
}

/** A Pkl string literal; `\` is escaped first, which also defuses `\(`. */
const pklString = (s) => `"${s.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;

/**
 * A new record numbered after the highest in `existingFiles`.
 *
 * @param {string} title 5 to 80 characters on one line
 * @param {string[]} existingFiles file names already in adr/
 * @param {string} date `YYYY-MM-DD`
 * @returns {{file: string, source: string}}
 */
export function scaffold(title, existingFiles, date) {
  if (/[\r\n]/.test(title)) throw new Error("title must be a single line");
  if (title.length < 5 || title.length > 80) throw new Error("title must be 5 to 80 characters");
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) throw new Error(`date must be YYYY-MM-DD, got ${date}`);
  const slug = slugify(title);
  if (!slug) throw new Error("title must contain a letter or digit");
  const ids = existingFiles
    .map((f) => RECORD_FILE.exec(f))
    .filter(Boolean)
    .map((m) => Number(m[1]));
  const id = Math.max(0, ...ids) + 1;
  if (id > 9999) throw new Error("record ids are exhausted at 9999");
  const file = `${pad(id)}-${slug}.pkl`;
  const source = `amends "Adr.pkl"

id = ${id}
title = ${pklString(title)}
status = "proposed"
date = "${date}"
context {
  "TODO: the forces that make this decision necessary."
}
decision {
  "TODO: what is decided."
}
consequences {
  "TODO: what follows from it, good and bad."
}
alternatives {
  new {
    option = "TODO: an option that was considered"
    rejectedBecause = "TODO: why it lost."
  }
}
issues {}
tags {}
`;
  return { file, source };
}

function main([command, ...args]) {
  if (command === "render" && args.length === 2) {
    const [input, outDir] = args;
    const json = readFileSync(input === "-" ? 0 : input, "utf8");
    const pages = renderAll(JSON.parse(json));
    writePages(pages, outDir);
    console.log(`wrote ${pages.size} pages to ${outDir}`);
    return;
  }
  if (command === "new" && (args.length === 2 || args.length === 3)) {
    const [title, adrDir, date = new Date().toISOString().slice(0, 10)] = args;
    const { file, source } = scaffold(title, readdirSync(adrDir), date);
    const path = join(adrDir, file);
    if (existsSync(path)) throw new Error(`${path} already exists`);
    writeFileSync(path, source);
    console.log(path);
    return;
  }
  console.error(
    "usage: gen-adr.mjs render <index.json|-> <out-dir>\n       gen-adr.mjs new <title> <adr-dir> [date]",
  );
  process.exitCode = 2;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main(process.argv.slice(2));
