// Draws the PNG icons of the installed app from pwa/icon.svg into pwa/, with
// the browser Playwright installs. The PNGs are committed: run this
// (`npm run icons`) when the SVG changes.
import { readFile, writeFile } from "node:fs/promises";
import { chromium } from "playwright";

const pwa = new URL("../pwa/", import.meta.url);
const svg = await readFile(new URL("icon.svg", pwa), "utf8");
// A launcher cuts a maskable icon to its own shape, and iOS rounds the corners
// itself, so those fill the square.
const square = svg.replace(' rx="96"', "");

const browser = await chromium.launch();
const page = await browser.newPage();
for (const [name, size, source] of [
  ["icon-192.png", 192, svg],
  ["icon-512.png", 512, svg],
  ["maskable-512.png", 512, square],
  ["apple-touch-icon.png", 180, square],
]) {
  await page.setViewportSize({ width: size, height: size });
  await page.setContent(`<style>body{margin:0}svg{display:block}</style>${source}`);
  await writeFile(new URL(name, pwa), await page.screenshot({ omitBackground: true }));
}
await browser.close();
