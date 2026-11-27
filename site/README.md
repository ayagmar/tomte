# Tomte landing page

Static Astro site published at <https://ayagmar.github.io/tomte/>.

```sh
pnpm install --frozen-lockfile
pnpm dev      # local server
pnpm build    # astro check, then static build into dist/
```

- Brand tokens live in `src/styles/global.css` (from `docs/plan.md` section 1).
- The repo URL, project status and install commands live in `src/data/site.ts`.
- `.github/workflows/site.yml` builds on pull requests touching `site/**` and deploys on
  `main`. The repository's Pages source must be set to "GitHub Actions".

## Release checklist

Do this in the same change that follows publishing a release, not before: the page must
never advertise artifacts that are not downloadable yet.

1. Confirm the GitHub Release assets, the crates.io crates and the npm package for the
   version all exist.
2. In `src/data/site.ts`, set `release.version`, set `release.published` to `true`, and
   rewrite the `status` rows so "Now" describes what that release actually does.
3. Check `installMethods` against the release pipeline's `README.md` and `install.sh`
   (URL, package names, environment variables).
4. Run `pnpm build` and read the rendered page before merging.
