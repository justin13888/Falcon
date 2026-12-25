#!/usr/bin/env node
// Renders falcon-api/openapi.json as the site's API reference (adr/0085):
//
//   openapi-pages.mjs <openapi.json> <out-dir>
//
// One page per resource (the first path segment after `/api`), one with
// every schema, and an index. `bun run api` is the supported entry point.
//
// It covers what the committed document uses. A schema keyword or shape it
// does not know fails the build rather than vanishing from the page.

import { mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { slug } from "github-slugger";

/** The site route the pages are served under. */
export const ROUTE = "/reference/api/";

const METHODS = ["get", "put", "post", "delete", "options", "head", "patch", "trace", "query"];

/** Resources whose path segment is no title. */
const TITLES = {
  auth: "Sign-in",
  me: "Your account",
  setup: "First-run setup",
};

/** Schema keywords the pages render, then those that tell a reader nothing
 * the rest does not. */
const KNOWN = new Set(
  (
    "$ref type format properties required additionalProperties items enum const oneOf anyOf allOf " +
    "minimum maximum exclusiveMinimum exclusiveMaximum minLength maxLength minItems maxItems " +
    "uniqueItems pattern description default deprecated readOnly writeOnly " +
    "discriminator title example examples"
  ).split(" "),
);

/** Markdown from a doc comment: rustdoc links lose their brackets, and `<`
 * outside code cannot start HTML. */
export function prose(text = "") {
  return text
    .replace(/\[(`[^`\]]+`)\](?!\()/g, "$1")
    .split(/(`[^`]*`)/)
    .map((part, i) => (i % 2 ? part : part.replaceAll("<", "&lt;")))
    .join("")
    .trim();
}

/** `text` as one table cell. */
export const cell = (text) => text.replace(/\s*\n\s*/g, " ").replaceAll("|", "\\|");

const code = (value) => `\`${typeof value === "string" ? value : JSON.stringify(value)}\``;

const table = (head, rows) =>
  [head, head.map(() => "---"), ...rows].map((r) => `| ${r.map(cell).join(" | ")} |`).join("\n");

/** `1 to 500`, `at least 1`, or nothing. */
function range(min, max, unit = "") {
  if (min === undefined && max === undefined) return undefined;
  if (min === undefined) return `at most ${max}${unit}`;
  if (max === undefined) return `at least ${min}${unit}`;
  return `${min} to ${max}${unit}`;
}

/** `schema` without the bounds its integer format already states. */
function withoutFormatBounds(schema) {
  const [, unsigned, bits] = /^(u?)int(\d+)$/.exec(schema.format ?? "") ?? [];
  if (!bits) return schema;
  const min = unsigned ? 0 : -(2 ** (bits - 1));
  const max = unsigned ? 2 ** bits - 1 : 2 ** (bits - 1) - 1;
  return {
    ...schema,
    minimum: schema.minimum === min ? undefined : schema.minimum,
    maximum: schema.maximum === max ? undefined : schema.maximum,
  };
}

/**
 * A schema in a few words of Markdown, with `$ref`s linked.
 *
 * @param {object | boolean | undefined} schema
 * @returns {string}
 */
export function typeOf(schema) {
  if (schema === undefined || schema === true) return "any";
  for (const key of Object.keys(schema)) {
    if (!KNOWN.has(key)) throw new Error(`unknown schema keyword ${key}`);
  }
  const parts = [];
  if (schema.$ref !== undefined) {
    const name = schema.$ref.replace(/^#\/components\/schemas\//, "");
    if (name.includes("/")) throw new Error(`unsupported $ref ${schema.$ref}`);
    parts.push(`[${name}](${ROUTE}schemas/#${slug(name)})`);
  }
  if (schema.const !== undefined) parts.push(code(schema.const));
  if (schema.enum !== undefined) parts.push(schema.enum.map(code).join(", "));
  for (const [key, word] of [
    ["oneOf", " or "],
    ["anyOf", " or "],
    ["allOf", " and "],
  ]) {
    if (schema[key] !== undefined) parts.push([...new Set(schema[key].map(typeOf))].join(word));
  }
  // What stands beside a reference or a combinator applies as well.
  if (parts.length === 0 || schema.properties) parts.push(ownType(schema));
  return parts.join(" and ") + notes(schema);
}

/** The type a schema states itself, without its limits. */
function ownType(schema) {
  const types = [schema.type ?? (schema.properties ? "object" : "any")].flat();
  const words = types.map((type) => {
    if (type === "array") return `array of ${typeOf(schema.items)}`;
    if (type !== "object") return type;
    if (schema.properties) {
      const fields = Object.entries(schema.properties).map(([k, v]) => `${code(k)}: ${typeOf(v)}`);
      return `object with ${[...fields, ...otherFields(schema)].join(", ")}`;
    }
    return schema.additionalProperties ? `map of ${typeOf(schema.additionalProperties)}` : type;
  });
  return words.join(" or ");
}

/** What an object with named fields says of any others, if it allows them. */
function otherFields({ additionalProperties: other }) {
  if (!other) return [];
  return [other === true ? "any other fields" : `other fields: ${typeOf(other)}`];
}

/** The limits a schema states and how it may be used, in parentheses, or
 * nothing. */
function notes(stated) {
  const schema = withoutFormatBounds(stated);
  const limits = [
    schema.format,
    range(schema.minimum, schema.maximum),
    schema.exclusiveMinimum === undefined ? undefined : `above ${schema.exclusiveMinimum}`,
    schema.exclusiveMaximum === undefined ? undefined : `below ${schema.exclusiveMaximum}`,
    range(schema.minLength, schema.maxLength, " characters"),
    range(schema.minItems, schema.maxItems, " items"),
    schema.uniqueItems ? "no duplicates" : undefined,
    schema.pattern === undefined ? undefined : code(schema.pattern),
    schema.default === undefined ? undefined : `default ${code(schema.default)}`,
    schema.readOnly ? "read-only" : undefined,
    schema.writeOnly ? "write-only" : undefined,
    schema.deprecated ? "deprecated" : undefined,
  ].filter((l) => l !== undefined);
  return limits.length ? ` (${limits.join(", ")})` : "";
}

/** The fields of an object schema as a table. */
function fields(schema) {
  const required = new Set(schema.required);
  return table(
    ["Field", "Type", ""],
    Object.entries(schema.properties).map(([name, value]) => [
      code(name) + (required.has(name) ? "" : " (optional)"),
      typeOf(value),
      prose(value.description),
    ]),
  );
}

/** An object's fields as a table, after anything it extends; else its type. */
function shape(schema) {
  const { properties, ...rest } = schema;
  if (!properties) return typeOf(schema);
  const extended = rest.$ref || rest.allOf || rest.oneOf || rest.anyOf;
  const about = extended ? typeOf(rest) : notes(rest) && `object${notes(rest)}`;
  const others = otherFields(schema).map((other) => `May also hold ${other}.`);
  return [...(about ? [`${about}, with:`] : []), fields(schema), ...others].join("\n\n");
}

/** Whether one line says all there is to say about an alternative. */
const isTerse = (schema) => !Object.values(schema.properties ?? {}).some((p) => p.description);

/** One schema's section of the schemas page. */
export function renderSchema(name, schema) {
  const parts = [`## ${name}`];
  if (schema.description) parts.push(prose(schema.description));
  const line = typeOf(schema); // refuses what the page would leave out
  const variants = schema.properties ? undefined : (schema.oneOf ?? schema.anyOf);
  const oneOf = `One of${notes(schema)}:`;
  if (variants === undefined) {
    parts.push(schema.properties ? shape(schema) : line);
  } else if (variants.every(isTerse)) {
    const about = (v) => (v.description ? `: ${cell(prose(v.description))}` : "");
    parts.push(oneOf, variants.map((v) => `- ${typeOf(v)}${about(v)}`).join("\n"));
  } else {
    parts.push(oneOf);
    for (const v of variants)
      parts.push(...(v.description ? [prose(v.description)] : []), shape(v));
  }
  return parts.join("\n\n");
}

/** Who may call an operation. */
export function access(security) {
  if (security === undefined || security === null || security.length === 0)
    return "Needs no credentials.";
  const scopes = [...new Set(security.flatMap((s) => Object.values(s).flat()))];
  return scopes.length
    ? `Needs the ${scopes.map(code).join(" or ")} scope.`
    : "Needs any signed-in account.";
}

/** The media types of a request or response with their schemas. */
function content(body) {
  return Object.entries(body?.content ?? {}).map(([type, media]) => {
    if (media.itemSchema !== undefined) {
      const data = media.itemSchema.properties?.data;
      return `${code(type)}, a stream of ${typeOf(data?.contentSchema ?? media.itemSchema)}`;
    }
    return /^(image|video|audio)\//.test(type) || media.schema === undefined
      ? code(type)
      : typeOf(media.schema);
  });
}

const heading = ({ method, path }) => `${method.toUpperCase()} ${path}`;

/** One operation's section. */
export function renderOperation(op) {
  const { operation } = op;
  const parts = [`## ${code(heading(op))}`, prose(operation.summary)];
  if (operation.deprecated) parts.push("**Deprecated.**");
  if (operation.description) parts.push(prose(operation.description));
  parts.push(access(operation.security));
  if (operation.parameters?.length) {
    parts.push(
      table(
        ["Parameter", "In", "Type", ""],
        operation.parameters.map((p) => [
          code(p.name) + (p.required ? "" : " (optional)") + (p.deprecated ? " (deprecated)" : ""),
          p.in,
          typeOf(p.schema),
          prose(p.description ?? p.schema?.description),
        ]),
      ),
    );
  }
  const body = content(operation.requestBody);
  if (body.length) parts.push(`**Body:** ${body.join(" or ")}`);

  const responses = Object.entries(operation.responses).sort(([a], [b]) => a.localeCompare(b));
  const failed = ([status]) => /^[45]/.test(status);
  const answers = responses
    .filter((r) => !failed(r))
    .map(([status, r]) => {
      const types = content(r);
      return `${code(status)} ${types.length ? types.join(" or ") : prose(r.description)}`;
    });
  if (answers.length) parts.push(`**Answers:** ${answers.join("; ")}`);
  const errors = responses.filter(failed).map(([status]) => code(status));
  if (errors.length) parts.push(`**Errors:** ${errors.join(", ")}`);
  return parts.join("\n\n");
}

/** Every operation with its resource, in document order. */
export function operations(doc) {
  return Object.entries(doc.paths).flatMap(([path, item]) =>
    METHODS.filter((m) => item[m]).map((method) => ({
      method,
      path,
      resource: path.replace(/^\/api\//, "/").split("/")[1],
      operation: item[method],
    })),
  );
}

export function titleOf(resource) {
  const words = resource.replaceAll("-", " ");
  return TITLES[resource] ?? words.charAt(0).toUpperCase() + words.slice(1);
}

function page(title, order, body) {
  return [
    "---",
    `title: ${JSON.stringify(title)}`,
    ...(order === undefined ? [] : ["sidebar:", `  order: ${order}`]),
    'generated: "falcon-api/openapi.json"',
    "editUrl: false",
    "---",
    "",
    "<!-- Generated from falcon-api/openapi.json by falcon-docs/src/lib/openapi-pages.mjs. -->",
    "",
    body,
    "",
  ].join("\n");
}

/**
 * Renders the whole document.
 *
 * @param {object} doc an OpenAPI 3.1 or 3.2 document
 * @returns {Map<string, string>} output file name -> Markdown
 */
export function renderAll(doc) {
  const groups = Map.groupBy(operations(doc), (op) => op.resource);
  if (groups.has("schemas") || groups.has("index")) throw new Error("a resource takes a page name");

  const index = [...groups].flatMap(([resource, ops]) => [
    `## ${titleOf(resource)}`,
    table(
      ["Operation", ""],
      ops.map((op) => [
        `[${code(heading(op))}](${ROUTE}${resource}/#${slug(heading(op))})`,
        prose(op.operation.summary),
      ]),
    ),
  ]);
  const intro =
    `Every operation of version ${doc.info.version}. What they have in common is in ` +
    "[HTTP API](/reference/http/).";
  const pages = new Map([["index.md", page("API reference", 0, [intro, ...index].join("\n\n"))]]);
  for (const [resource, ops] of groups)
    pages.set(
      `${resource}.md`,
      page(titleOf(resource), undefined, ops.map(renderOperation).join("\n\n")),
    );
  const schemas = Object.entries(doc.components.schemas).sort(([a], [b]) => a.localeCompare(b));
  pages.set(
    "schemas.md",
    page("Schemas", 1000, schemas.map(([n, s]) => renderSchema(n, s)).join("\n\n")),
  );
  return pages;
}

/** Writes `pages` and removes any other *.md. Each file is replaced whole,
 * since `site:test` reads the directory while `site:build` renders it. */
export function writePages(pages, outDir) {
  mkdirSync(outDir, { recursive: true });
  for (const [name, text] of pages) {
    const partial = join(outDir, `.${name}.partial`);
    writeFileSync(partial, text);
    renameSync(partial, join(outDir, name));
  }
  for (const name of readdirSync(outDir)) {
    if (name.endsWith(".md") && !pages.has(name)) rmSync(join(outDir, name));
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [input, outDir] = process.argv.slice(2);
  if (!input || !outDir) {
    console.error("usage: openapi-pages.mjs <openapi.json> <out-dir>");
    process.exitCode = 2;
  } else {
    const pages = renderAll(JSON.parse(readFileSync(input, "utf8")));
    writePages(pages, outDir);
    console.log(`wrote ${pages.size} pages to ${outDir}`);
  }
}
