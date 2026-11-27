// @ts-check
import { defineConfig } from "astro/config";

// Served as a GitHub Pages project site at https://ayagmar.github.io/tomte/.
export default defineConfig({
  site: "https://ayagmar.github.io",
  base: "/tomte",
  output: "static",
  trailingSlash: "ignore",
  build: { inlineStylesheets: "always" },
  devToolbar: { enabled: false },
});
