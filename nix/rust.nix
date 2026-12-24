{ inputs, ... }:
{
  perSystem =
    { lib, pkgs, ... }:
    let
      rustBin = inputs.rust-overlay.lib.mkRustBin { } pkgs;
      rustToolchain = rustBin.fromRustupToolchainFile ../rust-toolchain.toml;
      craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;

      cargoSources = lib.fileset.unions [
        (craneLib.fileset.cargoTomlAndLock ../.)
        (craneLib.fileset.rust ../crates)
        (lib.fileset.maybeMissing ../.cargo)
      ];
      sourceWith =
        extraFiles:
        lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions ([ cargoSources ] ++ extraFiles);
        };

      commonArgs = {
        pname = "berth";
        inherit (craneLib.crateNameFromCargoToml { cargoToml = ../Cargo.toml; }) version;
        src = sourceWith [ ];
        strictDeps = true;
      };
      cargoArtifacts = craneLib.buildDepsOnly commonArgs;
      withArtifacts = args: commonArgs // { inherit cargoArtifacts; } // args;

      berth = craneLib.buildPackage (withArtifacts {
        cargoExtraArgs = "--locked --package berth";
        doCheck = false;
        meta.mainProgram = "berth";
      });
    in
    {
      _module.args = { inherit rustToolchain; };

      packages = {
        inherit berth;
        default = berth;
      };

      checks = {
        inherit berth;
        # Keep the flags in sync with `just lint`.
        clippy = craneLib.cargoClippy (withArtifacts {
          src = sourceWith [ ../clippy.toml ];
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        });
        nextest = craneLib.cargoNextest (withArtifacts { });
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
