# Roost website

From the repository root, enter `nix develop`. The shell supplies Node.js, npm, Rust and just.

- `just docs-serve` starts Astro on localhost with live updates. Pass `--host 0.0.0.0` to share it on a trusted network.
- `just docs` builds the static site in `website/dist/`.
- `just docs-check` builds the site and tests the reading order, reference, local links, fragments and assets.
- `npm --prefix website run preview` serves the last build, including Pagefind search.

The first run installs locked dependencies. After pulling a new lockfile, run
`npm --prefix website ci --ignore-scripts`. Use `npm --prefix website run format` to format site code.

## Editing

Write guides in `docs/guide/` at the root of the repository. Set `title` and `description`
in the Markdown frontmatter. The filename becomes the URL under `/docs/`.
Add the guide to the sidebar in `website/astro.config.mjs`. Introduce the terms and
setup a reader needs before the first example that uses them. Follow the Next links
from `/docs/` and check direct links from the installation selector too. When a new
guide depends on earlier lessons, add the sequence to `website/scripts/site.test.mjs`.

The home page, installation selector and project pages are under `website/src/pages/`.

The build reads the CLI help, manifest schema and evaluated NixOS module into
`website/.generated/`. Restart the dev server after changing these inputs. The API
explorer uses the exact OpenAPI file from the Rust workspace. After a schema change,
regenerate the checked-in schemas with `just schema`.

## Match the reference to the guides

By default the reference comes from this checkout. These guides cover
`0.1.0-rc.2`. If the website branch is based on older code, select the matching
source and binary before building, testing or starting the live site.

```sh
export BERTH_SOURCE=/absolute/path/to/source
export BERTH_BIN="$BERTH_SOURCE/target/debug/berth"
"$BERTH_BIN" --version
npm --prefix website run build
npm --prefix website test
```

Use absolute paths. For an unpacked archive, keep build outputs outside the
archive and set `BERTH_BIN` to that location. Nix copies the entire source
directory for an archive input.

Only the contents of `website/dist/` go to the static host. The configured canonical
origin is `https://roostvm.org`. Confirm the domain, package names and release
status before a public deployment.
