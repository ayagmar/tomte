# Tomte landing page

Static Astro site published at <https://ayagmar.github.io/tomte/>.

```sh
pnpm install --frozen-lockfile
pnpm dev      # local server
pnpm build    # astro check, then static build into dist/
```

- Brand tokens live in `src/styles/global.css` (from `docs/plan.md` section 1).
- The repo URL, release status and install commands live in `src/data/site.ts`. Keep the
  `install.sh` URL in step with the release pipeline (S1-11).
- `.github/workflows/site.yml` builds on pull requests touching `site/**` and deploys on
  `main`. The repository's Pages source must be set to "GitHub Actions".
