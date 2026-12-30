{ inputs, ... }:
{
  perSystem =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    let
      rustBin = inputs.rust-overlay.lib.mkRustBin { } pkgs;
      rustToolchain = rustBin.fromRustupToolchainFile ../rust-toolchain.toml;
      craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;

      cargoSources = lib.fileset.unions [
        (craneLib.fileset.cargoTomlAndLock ../.)
        # Whole directories, because tests read goldens and generated files next to the code.
        (lib.fileset.difference ../crates ../crates/backends/vz/helper)
        ../xtask
        (lib.fileset.maybeMissing ../.cargo)
        (lib.fileset.maybeMissing ../nix/generated)
      ];
      sourceWith =
        extraFiles:
        lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions ([ cargoSources ] ++ extraFiles);
        };

      commonArgs = {
        pname = "roost";
        inherit (craneLib.crateNameFromCargoToml { cargoToml = ../Cargo.toml; }) version;
        src = sourceWith [ ];
        strictDeps = true;
      };
      depsOf = profile: craneLib.buildDepsOnly (commonArgs // { CARGO_PROFILE = profile; });
      cargoArtifacts = depsOf "release";
      withArtifacts = args: commonArgs // { inherit cargoArtifacts; } // args;

      # The binaries of `crates`, the first of which names the package. `override` changes these
      # arguments, for example the cargo profile.
      roostBuild = lib.makeOverridable (
        {
          crates,
          features ? [ ],
          profile ? "release",
          ...
        }@args:
        craneLib.buildPackage (
          withArtifacts (
            {
              pname = lib.head crates;
              cargoExtraArgs = lib.concatStringsSep " " (
                [ "--locked" ]
                ++ map (name: "--package ${name}") crates
                ++ lib.optional (features != [ ]) "--features ${lib.concatStringsSep "," features}"
              );
              CARGO_PROFILE = profile;
              cargoArtifacts = depsOf profile;
              doCheck = false;
            }
            // removeAttrs args [
              "crates"
              "features"
              "profile"
            ]
          )
        )
      );
    in
    {
      _module.args = { inherit rustToolchain roostBuild; };

      checks = {
        # Keep the flags in sync with `just lint`.
        clippy = craneLib.cargoClippy (withArtifacts {
          src = sourceWith [ ../clippy.toml ];
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        });
        nextest = craneLib.cargoNextest (withArtifacts {
          nativeBuildInputs = [ pkgs.openssh ];
          src = sourceWith [ ../docs/guide/backend-support.md ];
          # Those read the Nix files. `checks.xtask` runs them, so that a change there does not run
          # every test again.
          cargoNextestExtraArgs = "-E 'not (package(xtask) and test(/^features::/))'";
          postCheck = ''
            cargo nextest list ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} \
              --run-ignored all --message-format json > $out/tests.json
          '';
        });
        doc = craneLib.cargoDoc (withArtifacts {
          env.RUSTDOCFLAGS = "--deny warnings";
        });
        deny = craneLib.cargoDeny (
          commonArgs
          // {
            src = sourceWith [ ../deny.toml ];
            cargoDenyChecks = "bans licenses sources";
          }
        );
        # Dependency rules, generated files and the feature catalogue.
        xtask = craneLib.mkCargoDerivation (withArtifacts {
          pnameSuffix = "-xtask";
          src = sourceWith [
            (lib.fileset.fileFilter (file: file.hasExt "nix") ../nix)
            ../docs/feature-index.json
            ../docs/feature-index.md
            ../docs/permissions.md
          ];
          buildPhaseCargoCommand = ''
            cargo xtask deps
            cargo test --package xtask features::
          ''
          # The tests for macOS are in no list, and a list from there lacks those for Linux.
          + lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            cargo xtask features --compiled ${config.checks.nextest}/tests.json > /dev/null
          '';
          installPhaseCommand = "touch $out";
          doInstallCargoArtifacts = false;
        });
        audit = craneLib.cargoAudit (commonArgs // { inherit (inputs) advisory-db; });
        rust-version =
          let
            inherit ((lib.importTOML ../Cargo.toml).workspace.package) rust-version;
            inherit ((lib.importTOML ../rust-toolchain.toml).toolchain) channel;
          in
          lib.throwIfNot (rust-version == channel)
            "Cargo.toml rust-version ${rust-version} must equal the rust-toolchain.toml channel ${channel}"
            pkgs.emptyFile;
      };
    };
}
