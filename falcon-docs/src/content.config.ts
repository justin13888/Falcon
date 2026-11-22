import { defineCollection } from "astro:content";
import { z } from "astro/zod";
import { docsLoader } from "@astrojs/starlight/loaders";
import { docsSchema } from "@astrojs/starlight/schema";
import { STATUSES } from "./lib/status-badge.mjs";

export const collections = {
  docs: defineCollection({
    loader: docsLoader(),
    schema: docsSchema({
      extend: z.object({
        // Review state of an authored page: `draft` until a human review
        // passes it, then `stable`. Optional in the schema only because a
        // generated page carries none (it tracks its source, not a review)
        // and the splash front page has no sidebar entry to badge;
        // src/content.test.mjs fails on any other page that omits it, and
        // PageTitle.astro refuses a page that sets both fields.
        status: z.enum(STATUSES).optional(),
        // Set only by a generator: the repository path the page was
        // rendered from (e.g. `adr/0028-docs-site.pkl` for a decision
        // record). PageTitle.astro shows it as the generated-page banner.
        generated: z.string().optional(),
      }),
    }),
  }),
};
