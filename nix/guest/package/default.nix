# The guest agent as a package for the families of Debian, Fedora, Arch and Alpine.
{
  lib,
  runCommand,
  writeText,
  writeTextFile,
  shellcheck-minimal,
  nfpm,
  zstd,
  agent,
  # Of the machines that the agent was built for, as `uname -m` prints it.
  arch,
  version,
}:
let
  maintainer = "berth <https://github.com/luizribeiro/berth>";

  # Nix has no octal numbers.
  executable.mode = 493;
  readable.mode = 420;

  unit = {
    src = ./berth-agent.service;
    dst = "/usr/lib/systemd/system/berth-agent.service";
    file_info = readable;
  };
  initScript = {
    src = ./berth-agent.initd;
    dst = "/etc/init.d/berth-agent";
    file_info = executable;
  };
  needrestart = {
    src = ./needrestart.conf;
    dst = "/etc/needrestart/conf.d/berth-agent.conf";
    type = "config";
    file_info = readable;
  };

  extensions.archlinux = "pkg.tar.zst";

  # A step that fails must not leave the package half installed, which only somebody who knows the
  # package manager can repair.
  script =
    call:
    writeTextFile {
      name = "script";
      text = ''
        ${builtins.readFile ./scripts.sh}
        ${call}
        exit 0
      '';
      # A format does not use every function.
      checkPhase = "${lib.getExe shellcheck-minimal} --severity warning $target";
    };
  withoutArguments = {
    scripts = {
      preinstall = script "add_group";
      postinstall = script "installed";
      preremove = script "removing";
      postremove = script "removed";
    };
  };
  scriptsForUpdates.scripts.postupgrade = script "updated";

  # nFPM drops the prerelease from Arch's pkgver and leaves an extra dot in Alpine's rc suffix.
  candidate = builtins.match "([0-9]+[.][0-9]+[.][0-9]+)-rc[.]([0-9]+)" version;
  candidateVersion =
    suffix:
    lib.optionalAttrs (candidate != null) {
      version_schema = "none";
      version = builtins.head candidate + suffix + builtins.elemAt candidate 1;
    };

  formats = {
    deb = {
      files = [
        unit
        needrestart
      ];
      # `configure` comes with an old version also after a removal, so only `install` tells the two
      # apart.
      scripts = {
        preinstall = script ''
          [ "$1" != install ] || : >/run/berth-agent.new
          add_group
        '';
        postinstall = script ''
          [ "$1" = configure ] || exit 0
          if [ -z "$2" ] || [ -e /run/berth-agent.new ]; then installed; else updated; fi
          rm -f /run/berth-agent.new
        '';
        preremove = script ''[ "$1" != remove ] || removing'';
        postremove = script ''[ "$1" != remove ] || removed'';
      };
    };
    rpm = {
      files = [ unit ];
      # The argument is how many versions there will be afterwards.
      scripts = {
        preinstall = script "add_group";
        postinstall = script ''if [ "$1" = 1 ]; then installed; else updated; fi'';
        preremove = script ''[ "$1" != 0 ] || removing'';
        postremove = script ''[ "$1" != 0 ] || removed'';
      };
    };
    archlinux = {
      files = [ unit ];
      archlinux = scriptsForUpdates // {
        packager = maintainer;
      };
    }
    // withoutArguments
    // candidateVersion "rc";
    apk = {
      files = [ initScript ];
      apk = scriptsForUpdates;
    }
    // withoutArguments
    // candidateVersion "_rc";
  };

  description =
    format:
    {
      name = "berth-agent";
      platform = "linux";
      arch =
        {
          x86_64 = "amd64";
          aarch64 = "arm64";
        }
        .${arch};
      inherit version;
      inherit maintainer;
      homepage = "https://github.com/luizribeiro/berth";
      license = "MIT OR Apache-2.0";
      section = "admin";
      description = "Roost guest agent for shutdown, commands and ports";
      contents = [
        {
          src = lib.getExe' agent "berth-agent";
          dst = "/usr/bin/berth-agent";
          file_info = executable;
        }
        {
          src = ../../../crates/bin/agent/agent.toml;
          dst = "/etc/berth/agent.toml";
          type = "config|noreplace";
          file_info = readable;
        }
      ]
      ++ format.files
      ++
        map
          (name: {
            src = ../../.. + "/${name}";
            dst = "/usr/share/licenses/berth-agent/${name}";
            file_info = readable;
          })
          [
            "LICENSE-APACHE"
            "LICENSE-MIT"
          ];
    }
    // removeAttrs format [ "files" ];
in
runCommand "berth-agent-packages-${arch}-${version}"
  {
    nativeBuildInputs = [ nfpm ] ++ lib.optional (candidate != null) zstd;
    passthru = { inherit agent; };
  }
  ''
    mkdir $out
    ${lib.concatStrings (
      lib.mapAttrsToList (packager: format: ''
        nfpm package --packager ${packager} \
          --config ${writeText "${packager}.json" (builtins.toJSON (description format))} \
          --target $out/berth-agent-${arch}.${extensions.${packager} or packager}
      '') formats
    )}
    ${lib.optionalString (candidate != null) ''
      tar --zstd -xOf "$out/berth-agent-${arch}.pkg.tar.zst" .PKGINFO |
        grep -Fx 'pkgver = ${formats.archlinux.version}-1'
      tar --warning=no-unknown-keyword -xzOf "$out/berth-agent-${arch}.apk" .PKGINFO |
        grep -Fx 'pkgver = ${formats.apk.version}'
    ''}
  ''
