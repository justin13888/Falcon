import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  access,
  cell,
  operations,
  prose,
  renderAll,
  renderOperation,
  renderSchema,
  titleOf,
  typeOf,
  writePages,
} from "./openapi-pages.mjs";

describe("typeOf", () => {
  it.each([
    [
      { $ref: "#/components/schemas/CameraZone" },
      "[CameraZone](/reference/api/schemas/#camerazone)",
    ],
    [{ type: ["string", "null"], format: "uuid" }, "string or null (uuid)"],
    [
      { type: "integer", minimum: 1, maximum: 500, default: 50 },
      "integer (1 to 500, default `50`)",
    ],
    [
      { type: "array", items: { type: "string" }, minItems: 1 },
      "array of string (at least 1 items)",
    ],
    [{ enum: ["live", null] }, "`live`, `null`"],
    [{ const: "about:blank" }, "`about:blank`"],
    [{ type: "object", additionalProperties: { type: "integer" } }, "map of integer"],
    [{ oneOf: [{ type: "string" }, { type: "null" }] }, "string or null"],
    [{ type: "object", properties: { a: { type: "string" } } }, "object with `a`: string"],
    [{ type: "integer", format: "uint8", minimum: 0, maximum: 255 }, "integer (uint8)"],
    [{ type: "integer", format: "uint8", minimum: 1, maximum: 255 }, "integer (uint8, at least 1)"],
    [
      {
        allOf: [{ $ref: "#/components/schemas/FaceMatch" }],
        type: "object",
        properties: { kind: { const: "face_match" } },
      },
      "[FaceMatch](/reference/api/schemas/#facematch) and object with `kind`: `face_match`",
    ],
    [
      { type: "array", items: { type: "string" }, uniqueItems: true },
      "array of string (no duplicates)",
    ],
    [{ type: "string", readOnly: true }, "string (read-only)"],
    [{ type: "string", writeOnly: true, deprecated: true }, "string (write-only, deprecated)"],
    [
      { $ref: "#/components/schemas/Mode", default: "home", deprecated: true },
      "[Mode](/reference/api/schemas/#mode) (default `home`, deprecated)",
    ],
    [{ enum: ["a", "b"], default: "a" }, "`a`, `b` (default `a`)"],
    [
      { properties: { a: { type: "string" } }, additionalProperties: true },
      "object with `a`: string, any other fields",
    ],
    [undefined, "any"],
  ])("%j", (schema, text) => {
    expect(typeOf(schema)).toBe(text);
  });

  it("refuses what it would otherwise leave out", () => {
    expect(() => typeOf({ type: "object", patternProperties: {} })).toThrow(/patternProperties/);
    expect(() => typeOf({ $ref: "#/components/responses/X" })).toThrow(/unsupported \$ref/);
    expect(() => typeOf({ type: "string", contentEncoding: "base64" })).toThrow(/contentEncoding/);
  });
});

describe("text", () => {
  it("unwraps rustdoc links and escapes HTML outside code", () => {
    expect(prose("See [`Camera`] in <id>, not `<id>`.")).toBe(
      "See `Camera` in &lt;id>, not `<id>`.",
    );
    expect(prose("[`a`](https://x.test)")).toBe("[`a`](https://x.test)");
  });

  it("keeps a table cell on one line", () => {
    expect(cell("a |\n b")).toBe("a \\| b");
  });

  it("names resources", () => {
    expect(titleOf("audit-log")).toBe("Audit log");
    expect(titleOf("me")).toBe("Your account");
  });

  it("tells who may call an operation", () => {
    expect(access(undefined)).toBe("Needs no credentials.");
    expect(access([{ BearerAuth: [] }])).toBe("Needs any signed-in account.");
    expect(access([{ BearerAuth: ["view"] }])).toBe("Needs the `view` scope.");
  });
});

describe("sections", () => {
  it("renders an operation", () => {
    const text = renderOperation({
      method: "put",
      path: "/api/cameras/{id}",
      operation: {
        summary: "Changes a camera.",
        security: [{ BearerAuth: ["admin"] }],
        parameters: [
          {
            name: "id",
            in: "path",
            required: true,
            schema: { type: "string" },
          },
        ],
        requestBody: {
          content: {
            "application/json": {
              schema: { $ref: "#/components/schemas/Camera" },
            },
          },
        },
        responses: {
          404: { description: "Not found" },
          204: { description: "No Content" },
          200: { description: "OK", content: { "image/jpeg": {} } },
        },
      },
    });
    expect(text).toBe(
      [
        "## `PUT /api/cameras/{id}`",
        "Changes a camera.",
        "Needs the `admin` scope.",
        "| Parameter | In | Type |  |\n| --- | --- | --- | --- |\n| `id` | path | string |  |",
        "**Body:** [Camera](/reference/api/schemas/#camera)",
        "**Answers:** `200` `image/jpeg`; `204` No Content",
        "**Errors:** `404`",
      ].join("\n\n"),
    );
  });

  it("marks the optional fields of a schema", () => {
    const text = renderSchema("Camera", {
      description: "One camera.",
      type: "object",
      required: ["id"],
      properties: {
        id: { type: "string" },
        name: { type: "string", description: "Shown." },
      },
    });
    expect(text).toContain("| `id` | string |  |");
    expect(text).toContain("| `name` (optional) | string | Shown. |");
  });

  it("lists the alternatives of a union", () => {
    const text = renderSchema("Status", {
      oneOf: [{ const: "live", description: "Is\nrecording." }, { const: "off" }],
    });
    expect(text).toBe("## Status\n\nOne of:\n\n- `live`: Is recording.\n- `off`");
  });

  it("gives each alternative with described fields its own table", () => {
    const text = renderSchema("Source", {
      deprecated: true,
      oneOf: [
        {
          description: "From a file.",
          type: "object",
          required: ["path"],
          properties: { path: { type: "string", description: "Where it is." } },
        },
        { type: "object", properties: { url: { type: "string" } } },
      ],
    });
    expect(text).toBe(
      [
        "## Source",
        "One of (deprecated):",
        "From a file.",
        "| Field | Type |  |\n| --- | --- | --- |\n| `path` | string | Where it is. |",
        "| Field | Type |  |\n| --- | --- | --- |\n| `url` (optional) | string |  |",
      ].join("\n\n"),
    );
  });

  it("names what an object extends before its own fields", () => {
    const text = renderSchema("Seen", {
      allOf: [{ $ref: "#/components/schemas/Event" }],
      type: "object",
      required: ["kind"],
      properties: { kind: { const: "seen" } },
    });
    expect(text).toBe(
      [
        "## Seen",
        "[Event](/reference/api/schemas/#event), with:",
        "| Field | Type |  |\n| --- | --- | --- |\n| `kind` | `seen` |  |",
      ].join("\n\n"),
    );
  });

  it("keeps what an object says besides its fields", () => {
    const text = renderSchema("Old", {
      type: "object",
      deprecated: true,
      additionalProperties: { type: "integer" },
      properties: { a: { type: "string" } },
    });
    expect(text).toContain("\n\nobject (deprecated), with:\n\n| Field");
    expect(text).toMatch(/\n\nMay also hold other fields: integer\.$/);
  });

  it("renders an event stream as what its events carry", () => {
    const stream = (itemSchema) =>
      renderOperation({
        method: "get",
        path: "/api/events/stream",
        operation: {
          summary: "Follows events.",
          deprecated: true,
          parameters: [{ name: "kind", in: "query", deprecated: true, schema: { type: "string" } }],
          responses: {
            200: { description: "OK", content: { "text/event-stream": { itemSchema } } },
          },
        },
      });
    const data = {
      type: "string",
      contentMediaType: "application/json",
      contentSchema: { $ref: "#/components/schemas/StreamEvent" },
    };
    const text = stream({ type: "object", required: ["data"], properties: { data } });
    expect(text).toContain(
      "**Answers:** `200` `text/event-stream`, a stream of " +
        "[StreamEvent](/reference/api/schemas/#streamevent)",
    );
    expect(text).toContain("\n\n**Deprecated.**\n\n");
    expect(text).toContain("| `kind` (optional) (deprecated) | query | string |  |");
    expect(stream({ type: "object", properties: { data: { type: "string" } } })).toContain(
      "a stream of object with `data`: string",
    );
  });
});

describe("the committed document", () => {
  const doc = JSON.parse(
    readFileSync(
      fileURLToPath(new URL("../../../falcon-api/openapi.json", import.meta.url)),
      "utf8",
    ),
  );
  const pages = renderAll(doc);
  const all = [...pages.values()].join("\n");

  it("has every operation and schema", () => {
    const ops = operations(doc);
    expect(ops.length).toBeGreaterThan(0);
    for (const { method, path: route } of ops)
      expect(all).toContain(`\n## \`${method.toUpperCase()} ${route}\`\n`);
    for (const name of Object.keys(doc.components.schemas))
      expect(pages.get("schemas.md")).toContain(`\n## ${name}\n`);
  });
});

describe("writePages", () => {
  let dir;
  beforeEach(() => {
    dir = mkdtempSync(path.join(tmpdir(), "openapi-pages-"));
  });
  afterEach(() => rmSync(dir, { recursive: true }));

  it("replaces stale pages and nothing else", () => {
    writeFileSync(path.join(dir, "gone.md"), "old");
    writeFileSync(path.join(dir, ".gitignore"), "*");
    writePages(new Map([["index.md", "new"]]), dir);
    expect(readdirSync(dir).sort()).toEqual([".gitignore", "index.md"]);
    expect(readFileSync(path.join(dir, "index.md"), "utf8")).toBe("new");
    expect(existsSync(path.join(dir, "gone.md"))).toBe(false);
  });
});
