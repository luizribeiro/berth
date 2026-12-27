# Never hand builds to another machine, and never queue them for upload.
export NIXFLAGS := env('NIXFLAGS', '--option builders "" --option post-build-hook "" --max-jobs 2 --cores 6')
export CARGO_BUILD_JOBS := env('CARGO_BUILD_JOBS', '6')
export CARGO_INCREMENTAL := env('CARGO_INCREMENTAL', '0')

nix := 'nix ' + NIXFLAGS
fixture_dir := justfile_directory() / 'target/fixtures'

# Many worktrees share this machine, so heavy commands wait for one of a few slots.
build_slot := justfile_directory() / 'scripts/slot build 4'
vm_slot := justfile_directory() / 'scripts/slot vm 2'
image_slot := justfile_directory() / 'scripts/slot image 1'

default:
    @just --list

# Everything that must pass before a batch of commits is handed off.
check: wasm
    {{ build_slot }} {{ nix }} flake check

test:
    {{ build_slot }} cargo nextest run --workspace

lint:
    {{ build_slot }} cargo clippy --workspace --all-targets -- --deny warnings

fmt *args:
    nix fmt -- {{ args }}

watch:
    bacon

# Check which crates may depend on which, and which files may name what.
deps:
    {{ build_slot }} cargo xtask deps

# Build the portable crates for WebAssembly.
wasm:
    {{ build_slot }} cargo xtask wasm

# Build the packages for people to install and check them. This is slow, so `check` leaves it out.
dist-check:
    {{ build_slot }} {{ nix }} build --no-link --print-build-logs .#distChecks.no-foreign-hosts

# Regenerate the files that come from the API's types.
schema:
    {{ build_slot }} cargo xtask schema

schema-check:
    {{ build_slot }} cargo xtask schema --check

[private]
docs-inputs:
    {{ build_slot }} cargo build --locked -p berth --bin berth
    test -x website/node_modules/.bin/astro || npm --prefix website ci --ignore-scripts --no-audit --no-fund

[doc("Build the website and searchable documentation.")]
docs: docs-inputs
    npm --prefix website run build

[doc("Preview local edits. Pass --host 0.0.0.0 to share on the LAN.")]
docs-serve *args: docs-inputs
    npm --prefix website run dev -- {{ args }}

[doc("Validate the reference and links in the rendered site.")]
docs-check: docs
    npm --prefix website test

# Accept the current output of every golden test.
bless:
    INSTA_UPDATE=always {{ build_slot }} cargo nextest run --workspace

# Tests use these by path. The links are garbage collector roots, so the paths outlive the test.
[private]
fixtures +names:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p "{{ fixture_dir }}"
    for name in {{ names }}; do
        case $name in
            *-image) slot='{{ image_slot }}' ;;
            *) slot='{{ build_slot }}' ;;
        esac
        $slot {{ nix }} build --out-link "{{ fixture_dir }}/$name" ".#$name"
    done

[private]
test-bins *flags:
    {{ build_slot }} cargo build --workspace --bins {{ flags }}

# Run the VMM case catalogue against fake, qemu or ch.
conformance backend *filter: test-bins (fixtures 'berth-bundle')
    BERTH_BUNDLE="$(readlink -f "{{ fixture_dir }}/berth-bundle")" \
    BERTH_BIN_DIR="{{ justfile_directory() }}/target/debug" \
        {{ if backend == 'fake' { '' } else { vm_slot } }} "{{ justfile_directory() }}/target/debug/berth-conformance" {{ backend }} {{ filter }}

# Run crates/berth-e2e/tests/<file>.rs. Its `//! fixtures:` line names the flake packages it needs.
e2e file *args: (test-bins '--features' 'berthd/failpoints,berth/failpoints')
    #!/usr/bin/env bash
    set -euo pipefail
    source="crates/berth-e2e/tests/{{ file }}.rs"
    [[ -f $source ]] || { echo "no such test: $source" >&2; exit 2; }
    export BERTH_BIN_DIR="$PWD/target/debug" BERTH_FIXTURES="{{ fixture_dir }}"
    "{{ just_executable() }}" fixtures berth-bundle $(sed -n 's|^//! fixtures: *||p' "$source")
    BERTH_BUNDLE="$(readlink -f "$BERTH_FIXTURES/berth-bundle")"
    export BERTH_BUNDLE
    run=(cargo nextest run --profile e2e -p berth-e2e --test "{{ file }}" --run-ignored only)
    # Compile before taking a VM slot, which must not wait for a compiler.
    {{ build_slot }} "${run[@]}" --no-run
    {{ vm_slot }} "${run[@]}" {{ args }}

# Remove instances of end-to-end tests that were killed before they could clean up.
e2e-gc:
    scripts/e2e-gc

# Run nix/tests/<name>.nix in virtual machines.
vm name:
    {{ vm_slot }} {{ nix }} build --no-link --print-build-logs ".#vmTests.{{ name }}"
