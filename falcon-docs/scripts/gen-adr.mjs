#!/usr/bin/env node
// Decision-record generator: renders adr/ into the docs site.
//
//   gen-adr.mjs render <index.json|-> <out-dir>
//       Reads `pkl eval -f json adr/index.pkl` and writes one Markdown page
//       per record plus an index page into <out-dir>. The directory is
//       wholly generated: every *.md already in it is removed first, so a
//       deleted or renamed record leaves no stale page behind.
//
// `mise run adr:render` is the supported entry point; this file has no
// dependencies beyond Node itself.

import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const REPO_URL = "https://github.com/justin13888/Falcon";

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
    return `[ADR ${pad(id)}](../${slug}/)`;
  };
  const meta = [`**Status:** ${record.status}`, `**Date:** ${record.date}`];
  if (record.supersedes != null) meta.push(`**Supersedes:** ${link(record.supersedes)}`);
  if (record.supersededBy != null) meta.push(`**Superseded by:** ${link(record.supersededBy)}`);
  if (record.issues.length > 0) {
    meta.push(`**Issues:** ${record.issues.map((n) => `[#${n}](${REPO_URL}/issues/${n})`).join(", ")}`);
  }
  if (record.tags.length > 0) meta.push(`**Tags:** ${record.tags.map((t) => `\`${t}\``).join(", ")}`);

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
    ([file, r]) => `| [${pad(r.id)}](./${pageSlug(file)}/) | ${r.title.replaceAll("|", "\\|")} | ${r.status} |`,
  );
  return [
    "---",
    `title: "Decisions"`,
    "sidebar:",
    "  order: 0",
    `generated: "adr/index.pkl"`,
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
  for (const [file, record] of entries) pages.set(`${pageSlug(file)}.md`, renderRecord(file, record, slugs));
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

function main([command, ...args]) {
  if (command === "render" && args.length === 2) {
    const [input, outDir] = args;
    const json = readFileSync(input === "-" ? 0 : input, "utf8");
    const pages = renderAll(JSON.parse(json));
    writePages(pages, outDir);
    console.log(`wrote ${pages.size} pages to ${outDir}`);
    return;
  }
  console.error("usage: gen-adr.mjs render <index.json|-> <out-dir>");
  process.exitCode = 2;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main(process.argv.slice(2));
