# Never hand builds to another machine.
nix := 'nix --option builders ""'

default:
    @just --list

# Everything that must pass before a batch of commits is handed off.
check: wasm
    {{ nix }} flake check

test:
    cargo nextest run --workspace

lint:
    cargo clippy --workspace --all-targets -- --deny warnings

fmt:
    nix fmt

watch:
    bacon

# Check which crates may depend on which.
deps:
    cargo xtask deps

# Build the portable crates for WebAssembly.
wasm:
    cargo xtask wasm

# Regenerate the files that come from the API's types.
schema:
    cargo xtask schema

schema-check:
    cargo xtask schema --check

# Accept the current output of every golden test.
bless:
    INSTA_UPDATE=always cargo nextest run --workspace

# Run the VMM case catalogue against fake, qemu or ch.
conformance backend *filter:
    cargo build --workspace --bins
    BERTH_BUNDLE="$({{ nix }} build --no-link --print-out-paths .#berth-bundle)" \
    BERTH_BIN_DIR="{{ justfile_directory() }}/target/debug" \
        target/debug/berth-conformance {{ backend }} {{ filter }}

# Run crates/berth-e2e/tests/<file>.rs. Its `//! fixtures:` line names the flake packages it needs.
e2e file *args:
    #!/usr/bin/env bash
    set -euo pipefail
    source="crates/berth-e2e/tests/{{ file }}.rs"
    [[ -f $source ]] || { echo "no such test: $source" >&2; exit 2; }
    cargo build --workspace --bins
    export BERTH_BIN_DIR="$PWD/target/debug" BERTH_FIXTURES="$PWD/target/fixtures"
    BERTH_BUNDLE="$({{ nix }} build --no-link --print-out-paths .#berth-bundle)"
    export BERTH_BUNDLE
    mkdir -p "$BERTH_FIXTURES"
    for name in $(sed -n 's|^//! fixtures: *||p' "$source"); do
        {{ nix }} build --out-link "$BERTH_FIXTURES/$name" ".#$name"
    done
    cargo nextest run --profile e2e -p berth-e2e --test "{{ file }}" --run-ignored only {{ args }}

# Run nix/tests/<name>.nix in virtual machines.
vm name:
    {{ nix }} build --no-link --print-build-logs ".#vmTests.{{ name }}"
