# Never hand builds to another machine, and never queue them for upload.
export NIXFLAGS := env('NIXFLAGS', '--option builders "" --option post-build-hook "" --max-jobs 2 --cores 6')
export CARGO_BUILD_JOBS := env('CARGO_BUILD_JOBS', '6')
export CARGO_INCREMENTAL := env('CARGO_INCREMENTAL', '0')
export NEXTEST_PROFILE := env('NEXTEST_PROFILE', 'local')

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

[doc("Run the workspace or one package with optional nextest filters")]
[positional-arguments]
test *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if (( $# )); then
        package=$1
        shift
        exec {{ build_slot }} cargo nextest run --package "$package" "$@"
    fi
    exec {{ build_slot }} cargo nextest run --workspace

[doc("Reuse the workspace build to test changed packages or pass nextest filters")]
[positional-arguments]
fast *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if (( ! $# )) || [[ $1 == --dependents ]]; then
        filter=$(scripts/changed-tests "${1:-}")
        if (( $# )); then shift; fi
        if [[ -z $filter ]]; then
            echo "No changed packages. Use just fast -E 'test(name)' or just test." >&2
            exit 2
        fi
        echo "Testing changed packages: $filter" >&2
        set -- -E "$filter" "$@"
    fi
    exec {{ build_slot }} cargo nextest run --workspace "$@"

[doc("Test the Mac guest harness on any host without starting launchd jobs")]
test-macos-helpers:
    {{ build_slot }} cargo nextest run -p roost-e2e --lib --test macos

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
    #!/usr/bin/env bash
    set -euo pipefail
    work=$(mktemp -d)
    trap 'rm -f "$work/checked"; rmdir "$work"' EXIT
    {{ build_slot }} {{ nix }} build --out-link "$work/checked" --print-build-logs .#distChecks.no-foreign-hosts
    if [[ $(uname -s) == Darwin ]]; then
        read -r client node version < "$work/checked"
        scripts/check-macos-dist "$client" "$node" "$version"
    fi

# Regenerate all files that come from types: those of the API, the commands and the feature catalogue.
schema: matrix
    {{ build_slot }} cargo xtask schema

schema-check:
    {{ build_slot }} cargo xtask schema --check

[private]
docs-inputs:
    {{ build_slot }} cargo build --locked -p roost --example cli-reference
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
        $slot {{ nix }} build --out-link "{{ fixture_dir }}/$name" ".#testPackages.$name"
    done

# Inspect features, reference offers and behavioral tests without starting guests.
[positional-arguments]
features *args:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ build_slot }} cargo build --quiet -p xtask
    exec "{{ justfile_directory() }}/target/debug/xtask" features "$@"

# Regenerate the capability guide, the conformance catalogue, backends.json, commands.json and the schema of node.toml.
matrix:
    ROOST_UPDATE_MATRIX=1 {{ build_slot }} cargo test -p roost-conformance --test matrix
    ROOST_UPDATE_MATRIX=1 {{ build_slot }} cargo test -p roost -p roostd -p roostop --lib --bins catalogue_commands
    ROOST_UPDATE_MATRIX=1 {{ build_slot }} cargo test -p roost-service --lib catalogue_settings

# Run VMM cases by target ID or backend. Pass --list to inspect cases without a host.
[positional-arguments]
conformance target *args:
    #!/usr/bin/env bash
    set -euo pipefail
    for arg in "$@"; do
        if [[ $arg == -h || $arg == --help ]]; then
            exec {{ build_slot }} cargo run --quiet -p roost-conformance -- "$arg"
        fi
    done
    # Reject a missing bench before paying for a bundle or a build.
    selected=$(jq -er --arg key "$1" '
        (.shorthands[$key] // $key) as $id |
        [.targets[] | select(.no_cases == null)] as $available |
        (first($available[] | select(.id == $id)) //
         error("no conformance bench for \($key), available targets are \($available | map(.id) | join(", "))")) |
        [.id, .execution, .bench_os, .arch] | @tsv
    ' crates/tests/conformance/catalogue.json)
    read -r target execution os arch <<< "$selected"
    shift
    packages=(-p roost-conformance)
    runner=()
    if [[ $execution != simulation && " $* " != *" --list "* ]]; then
        host=$(uname -sm)
        case "$host" in
            'Darwin arm64') host='macos aarch64' ;;
            'Linux '*) host="linux ${host#Linux }" ;;
        esac
        [[ $host == "$os $arch" ]] || { echo "$target needs $os/$arch" >&2; exit 2; }
        if [[ -z ${ROOST_BUNDLE:-} || -z ${ROOST_BIN_DIR:-} ]]; then
            just fixtures roost-bundle
            export ROOST_BUNDLE="$(readlink -f "{{ fixture_dir }}/roost-bundle")"
            export ROOST_BIN_DIR="{{ justfile_directory() }}/target/debug"
            packages+=(-p roost-launch)
        fi
        runner=({{ vm_slot }})
    fi
    {{ build_slot }} cargo build --bins "${packages[@]}"
    exec "${runner[@]}" "{{ justfile_directory() }}/target/debug/roost-conformance" "$target" "$@"

[private]
[positional-arguments]
e2e-prepare products *files:
    #!/usr/bin/env bash
    set -euo pipefail
    products=$1
    shift
    declare -A inputs=()
    for file; do
        if [[ $file == +* ]]; then
            inputs[${file#+}]=1
            continue
        fi
        source="crates/tests/e2e/tests/$file.rs"
        [[ -f $source ]] || { echo "no such test: $source" >&2; exit 2; }
        fixtures=$(sed -n 's|^//! fixtures: *||p' "$source")
        if [[ $fixtures != none ]]; then
            for name in roost-bundle $fixtures; do inputs[$name]=1; done
        fi
    done
    # Private destinations prevent concurrent workspace builds from replacing test binaries.
    build=$(cargo metadata --format-version=1 --no-deps | jq -er .build_directory)
    CARGO_BUILD_BUILD_DIR="$build" {{ build_slot }} cargo build --workspace --bins \
        --exclude xtask --exclude roost-conformance \
        --target-dir "$products" --features roostd/failpoints,roost/failpoints
    if (( ${#inputs[@]} )); then
        "{{ just_executable() }}" fixtures "${!inputs[@]}"
    fi

# Run an end-to-end suite. Linux tests declare their flake inputs on a `//! fixtures:` line.
[positional-arguments]
e2e file *args:
    #!/usr/bin/env bash
    set -euo pipefail
    file=$1
    shift
    if [[ $file == macos ]]; then
        [[ $(uname -sm) == 'Darwin arm64' ]] || { echo "macos tests need Apple Silicon" >&2; exit 2; }
        for key in ROOST_BIN_DIR ROOST_FIXTURES ROOST_BUNDLE; do
            [[ ${!key:-} == /* ]] || { echo "Set $key to an absolute path (docs/experiments/macos-lab.md)" >&2; exit 2; }
        done
    elif [[ $file != physical && ( -z ${ROOST_BIN_DIR:-} || -z ${ROOST_FIXTURES:-} ) ]]; then
        products=${ROOST_E2E_PRODUCTS:-}
        if [[ -z $products ]]; then
            mkdir -p "{{ justfile_directory() }}/target"
            products=$(mktemp -d "{{ justfile_directory() }}/target/e2e-bin.XXXXXX")
            trap 'rm -rf "$products"' EXIT
            "{{ just_executable() }}" e2e-prepare "$products" "$file"
        fi
        export ROOST_BIN_DIR="$products/debug" ROOST_FIXTURES="{{ fixture_dir }}"
        unset ROOST_BUNDLE
    fi
    if [[ $file != physical && -z ${ROOST_BUNDLE:-} && -e $ROOST_FIXTURES/roost-bundle ]]; then
        ROOST_BUNDLE="$(readlink -f "$ROOST_FIXTURES/roost-bundle")"
        export ROOST_BUNDLE
    fi
    run=(cargo nextest run --profile e2e -p roost-e2e --test "$file" --run-ignored only)
    # Compile before taking a VM slot, which must not wait for a compiler.
    args=("${run[@]}" "$@")
    build_args=("${run[@]}" --no-run)
    while (( $# )); do
        case $1 in
            --) break ;;
            --features) build_args+=("$1" "$2"); shift ;;
            --features=*|--all-features|--no-default-features) build_args+=("$1") ;;
        esac
        shift
    done
    {{ build_slot }} "${build_args[@]}"
    {{ vm_slot }} "${args[@]}"

# Remove instances of end-to-end tests that were killed before they could clean up.
e2e-gc:
    scripts/e2e-gc

# Run nix/tests/<name>.nix in virtual machines.
vm name:
    {{ vm_slot }} {{ nix }} build --no-link --print-build-logs ".#vmTests.{{ name }}"
