// @ts-check
import { fileURLToPath } from "node:url";
import { unified } from "@astrojs/markdown-remark";
import starlight from "@astrojs/starlight";
import tailwindcss from "@tailwindcss/vite";
import { defineConfig } from "astro/config";
import starlightLinksValidator from "starlight-links-validator";
import starlightLlmsTxt from "starlight-llms-txt";
import remarkMdLinks from "./src/lib/remark-md-links.mjs";
import remarkMermaid from "./src/lib/remark-mermaid.mjs";

const contentDir = fileURLToPath(new URL("./src/content/docs/", import.meta.url));

// Deployed by Cloudflare Pages' Git integration: project root `falcon-docs/`,
// build command `bun run build`, output directory `dist`.
// https://astro.build/config
export default defineConfig({
  // Placeholder until the docs domain is chosen.
  site: "https://falcon.justinchung.net",
  // Astro 7 passes Markdown plugins to the unified processor directly. The
  // link validator appends itself as a rehype plugin, so it judges the links
  // these remark plugins produce.
  markdown: {
    processor: unified({
      remarkPlugins: [
        // ```mermaid fences compile to themed inline SVG.
        remarkMermaid,
        // `other-page.md` file links become site routes.
        [remarkMdLinks, { contentDir }],
      ],
    }),
  },
  integrations: [
    starlight({
      title: "Falcon",
      description:
        "An open surveillance service: RTSP ingest, encrypted recording, HTTP live streaming and CPU-first video analysis.",
      favicon: "/favicon.svg",
      social: [{ icon: "github", label: "GitHub", href: "https://github.com/justin13888/Falcon" }],
      editLink: {
        baseUrl: "https://github.com/justin13888/Falcon/edit/master/falcon-docs/",
      },
      components: {
        // Renders the `status` and `generated` frontmatter beside the title.
        PageTitle: "./src/components/PageTitle.astro",
      },
      // Badges every non-stable page in the sidebar.
      routeMiddleware: "./src/route-data.ts",
      sidebar: [
        {
          label: "Developer",
          items: [
            {
              label: "Decisions",
              collapsed: true,
              // Rendered from adr/ by `bun run adr` (part of `build`).
              items: [{ autogenerate: { directory: "developer/decisions" } }],
            },
          ],
        },
      ],
      customCss: ["./src/styles/global.css"],
      plugins: [
        // Fails the build on a link to a page or heading that does not exist.
        starlightLinksValidator(),
        // `/llms.txt` and its plain-text bundles, so an LLM agent reads the
        // docs without crawling HTML.
        starlightLlmsTxt({
          projectName: "Falcon",
          // Keep line breaks so headings, lists and tables stay parseable.
          minify: { whitespace: false },
          // Heading anchors would read "Section titled …" after every heading.
          customSelectors: { all: [".sl-anchor-link"] },
        }),
      ],
    }),
  ],
  vite: {
    plugins: [tailwindcss()],
  },
});
