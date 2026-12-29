# The guest agent as a package for the families of Debian, Fedora, Arch and Alpine.
#
# feature agent.install: Installing the package starts the agent.
# feature agent.update: An update lets the agent finish its work and then runs the new one.
# feature agent.uninstall: Removing the package ends the agent.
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
  maintainer = "roost <https://github.com/luizribeiro/roost>";

  # Nix has no octal numbers.
  executable.mode = 493;
  readable.mode = 420;

  unit = {
    src = ./roost-agent.service;
    dst = "/usr/lib/systemd/system/roost-agent.service";
    file_info = readable;
  };
  initScript = {
    src = ./roost-agent.initd;
    dst = "/etc/init.d/roost-agent";
    file_info = executable;
  };
  needrestart = {
    src = ./needrestart.conf;
    dst = "/etc/needrestart/conf.d/roost-agent.conf";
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
          [ "$1" != install ] || : >/run/roost-agent.new
          add_group
        '';
        postinstall = script ''
          [ "$1" = configure ] || exit 0
          if [ -z "$2" ] || [ -e /run/roost-agent.new ]; then installed; else updated; fi
          rm -f /run/roost-agent.new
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
      name = "roost-agent";
      platform = "linux";
      arch =
        {
          x86_64 = "amd64";
          aarch64 = "arm64";
        }
        .${arch};
      inherit version;
      inherit maintainer;
      homepage = "https://github.com/luizribeiro/roost";
      license = "MIT OR Apache-2.0";
      section = "admin";
      description = "Roost guest agent for shutdown, commands and ports";
      contents = [
        {
          src = lib.getExe' agent "roost-agent";
          dst = "/usr/bin/roost-agent";
          file_info = executable;
        }
        {
          src = ../../../crates/bin/agent/agent.toml;
          dst = "/etc/roost/agent.toml";
          type = "config|noreplace";
          file_info = readable;
        }
      ]
      ++ format.files
      ++
        map
          (name: {
            src = ../../.. + "/${name}";
            dst = "/usr/share/licenses/roost-agent/${name}";
            file_info = readable;
          })
          [
            "LICENSE-APACHE"
            "LICENSE-MIT"
          ];
    }
    // removeAttrs format [ "files" ];
in
runCommand "roost-agent-packages-${arch}-${version}"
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
          --target $out/roost-agent-${arch}.${extensions.${packager} or packager}
      '') formats
    )}
    ${lib.optionalString (candidate != null) ''
      tar --zstd -xOf "$out/roost-agent-${arch}.pkg.tar.zst" .PKGINFO |
        grep -Fx 'pkgver = ${formats.archlinux.version}-1'
      tar --warning=no-unknown-keyword -xzOf "$out/roost-agent-${arch}.apk" .PKGINFO |
        grep -Fx 'pkgver = ${formats.apk.version}'
    ''}
  ''
