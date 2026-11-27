import { fromMarkdown } from "mdast-util-from-markdown";
import { describe, expect, it } from "vitest";
import remarkMdLinks, { rewriteLink, routeOf } from "./remark-md-links.mjs";

const CONTENT = "/site/src/content/docs";
const PAGE = `${CONTENT}/stream/recording.md`;

describe("routeOf", () => {
  it("drops the extension and a trailing index, and ends in a slash", () => {
    expect(routeOf("stream/hls.md")).toBe("/stream/hls/");
    expect(routeOf("guide/index.mdx")).toBe("/guide/");
    expect(routeOf("index.md")).toBe("/");
  });

  it("slugs each segment the way Astro derives entry slugs", () => {
    expect(routeOf("README.md")).toBe("/readme/");
    expect(routeOf("Ops/Host Setup.md")).toBe("/ops/host-setup/");
  });
});

describe("rewriteLink", () => {
  it("resolves sibling, parent and child page links against the page", () => {
    expect(rewriteLink("hls.md", PAGE, CONTENT)).toBe("/stream/hls/");
    expect(rewriteLink("./hls.md", PAGE, CONTENT)).toBe("/stream/hls/");
    expect(rewriteLink("../db/schema.md", PAGE, CONTENT)).toBe("/db/schema/");
    expect(rewriteLink("../architecture.md", PAGE, CONTENT)).toBe("/architecture/");
  });

  it("keeps the fragment and query", () => {
    expect(rewriteLink("hls.md#routes", PAGE, CONTENT)).toBe("/stream/hls/#routes");
    expect(rewriteLink("hls.md?x=1#y", PAGE, CONTENT)).toBe("/stream/hls/?x=1#y");
  });

  it("decodes an escaped file name", () => {
    expect(rewriteLink("my%20page.md", PAGE, CONTENT)).toBe("/stream/my-page/");
  });

  it("leaves links that are not relative page links alone", () => {
    for (const url of [
      "https://example.com/a.md",
      "mailto:a@b.c",
      "/stream/hls/",
      "#local",
      "image.png",
      "hls",
    ]) {
      expect(rewriteLink(url, PAGE, CONTENT)).toBeNull();
    }
  });

  it("leaves a link that leaves the content directory alone", () => {
    expect(rewriteLink("../../../CONTRIBUTING.md", PAGE, CONTENT)).toBeNull();
    expect(rewriteLink("../../docs-other/a.md", PAGE, CONTENT)).toBeNull();
  });
});

describe("remarkMdLinks", () => {
  const run = (markdown, path = PAGE) => {
    const tree = fromMarkdown(markdown);
    remarkMdLinks({ contentDir: CONTENT })(tree, { path });
    return tree;
  };

  it("rewrites inline links, nested links and reference definitions", () => {
    const tree = run(
      "[a](hls.md) **[b](../db/schema.md#rows)** [c][ref]\n\n[ref]: ../api/http.md\n",
    );
    const urls = [];
    const collect = (node) => {
      if (node.url) urls.push(node.url);
      node.children?.forEach(collect);
    };
    collect(tree);
    expect(urls).toEqual(["/stream/hls/", "/db/schema/#rows", "/api/http/"]);
  });

  it("does nothing for a file with no path", () => {
    const tree = run("[a](hls.md)", null);
    expect(tree.children[0].children[0].url).toBe("hls.md");
  });
});
