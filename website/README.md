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
Add the guide to its section in `website/src/sections.mjs`. Follow the Next links from
`/docs/`, `/docs/fleets/` or `/docs/reference/`. Check direct links from the installation
selector too.

Assume readers know VMs, SSH and ordinary shell commands. Explain Roost-specific
behavior where it changes a decision. Keep the VM examples usable on one host
without fleet setup. Fleet guides can assume experience with VMs. Reference pages
should draw on the implementation wherever possible.

The home page, installation selector and project pages are under `website/src/pages/`.

The build reads the structured Clap command tree, manifest schema and evaluated NixOS module into
`website/.generated/`. Restart the dev server after changing these inputs. The API
explorer uses the exact OpenAPI file from the Rust workspace. After a schema change,
regenerate the checked-in schemas with `just schema`.

## Match the reference to the guides

By default the reference comes from this checkout. These guides cover
`0.1.0-rc.2`. If the website branch is based on older code, select the matching
source and reference generator before building, testing or starting the live site.
The selected revision must include the `cli-reference` example.

```sh
export ROOST_SOURCE=/absolute/path/to/source
cargo build --manifest-path "$ROOST_SOURCE/Cargo.toml" -p roost --example cli-reference
export ROOST_CLI_REFERENCE="$ROOST_SOURCE/target/debug/examples/cli-reference"
npm --prefix website run build
ROOST_DOCS_RELEASE=1 npm --prefix website test
```

The release check ensures the generated reference uses the current command,
environment and NixOS option names.

Use absolute paths. For an unpacked archive, keep build outputs outside the
archive and set `ROOST_CLI_REFERENCE` to that location. Nix copies the entire source
directory for an archive input.

Only the contents of `website/dist/` go to the static host. The configured canonical
origin is `https://roostvm.org`. Confirm the domain, package names and release
status before a public deployment.
