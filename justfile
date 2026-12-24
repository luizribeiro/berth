default:
    @just --list

check:
    nix flake check

test:
    cargo nextest run --workspace

lint:
    cargo clippy --workspace --all-targets -- --deny warnings

fmt:
    nix fmt

watch:
    bacon
