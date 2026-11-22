// Remark plugin: rewrites a relative link to another docs page's Markdown
// file (`../stream/hls.md#routes`) to that page's site route
// (`/stream/hls/#routes`). Pages are written with file links so they read
// correctly where the repository is browsed as plain Markdown (the root
// `docs` symlink points here); the site serves routes, and the link
// validator, which runs after this plugin, checks the rewritten route.
//
// A link that leaves the content directory, or that names no `.md`/`.mdx`
// file, is left alone for the validator to judge.
//
// A page that overrides its route with a `slug` frontmatter field is not
// followed: link to it by route.
import path from "node:path";
import { slug } from "github-slugger";

/**
 * The site route of a content file, given its path relative to the content
 * directory, derived as Astro derives an entry's slug: no extension, each
 * segment through github-slugger, a trailing `index` dropped; then a
 * trailing slash.
 *
 * @param {string} relative POSIX path, e.g. `stream/hls.md`
 * @returns {string} e.g. `/stream/hls/`
 */
export function routeOf(relative) {
  const segments = relative
    .replace(/\.mdx?$/, "")
    .split("/")
    .map((segment) => slug(segment));
  if (segments.at(-1) === "index") segments.pop();
  const route = segments.join("/");
  return route === "" ? "/" : `/${route}/`;
}

/**
 * The route a link from `fromFile` to `url` points at, or null when the link
 * is not a relative link to a Markdown page inside `contentDir`.
 *
 * @param {string} url the link's destination as written
 * @param {string} fromFile absolute path of the page holding the link
 * @param {string} contentDir absolute path of the content directory
 * @returns {string | null}
 */
export function rewriteLink(url, fromFile, contentDir) {
  // Absolute paths, protocol URLs (`https:`, `mailto:`) and pure fragments
  // are not file links.
  if (url.startsWith("/") || url.startsWith("#") || /^[a-z][a-z0-9+.-]*:/i.test(url)) {
    return null;
  }
  const match = /^([^?#]*\.mdx?)((?:[?#].*)?)$/.exec(url);
  if (!match) return null;
  const [, file, suffix] = match;
  const target = path.resolve(path.dirname(fromFile), decodeURI(file));
  const relative = path.relative(contentDir, target);
  if (relative.startsWith("..") || path.isAbsolute(relative)) return null;
  return routeOf(relative.split(path.sep).join("/")) + suffix;
}

/** @param {{ contentDir: string }} options */
export default function remarkMdLinks({ contentDir }) {
  const root = path.resolve(contentDir);
  return (tree, file) => {
    if (!file.path) return;
    const from = path.resolve(file.path);
    const visit = (node) => {
      if ((node.type === "link" || node.type === "definition") && typeof node.url === "string") {
        const route = rewriteLink(node.url, from, root);
        if (route !== null) node.url = route;
      }
      if (Array.isArray(node.children)) node.children.forEach(visit);
    };
    visit(tree);
  };
}
