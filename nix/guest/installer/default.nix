# Puts the package of the guest agent into a machine that berth did not install itself: from the
# disk that sets up a new VM, or from a release.
{
  lib,
  runCommand,
  shellcheck-minimal,
  version,
}:
let
  # The same program with another way to find the package. The checksums can only be filled in once
  # the packages exist.
  installer =
    name: source:
    builtins.toFile name ''
      #!/bin/sh
      # Installs the guest agent of berth in a virtual machine, or brings it up to date.
      version=${version}
      ${builtins.readFile source}
      ${builtins.readFile ./install.sh}'';
  derivation =
    name: script:
    runCommand "${name}-${version}" { nativeBuildInputs = [ shellcheck-minimal ]; } ''
      mkdir $out
      cd $out
      ${script}
    '';
in
{
  # What a seed carries besides the data of the user. ISO 9660 wants the names to differ in their
  # first eight letters.
  setup =
    packages:
    derivation "berth-guest-agent-setup" ''
      for package in ${packages}/*; do
        cp "$package" "agent.''${package#*/berth-agent-*.}"
      done
      cp ${./vendor-data} vendor-data
      cp ${installer "install.sh" ./from-disk.sh} install.sh
      shellcheck install.sh
      # cloud-init wants its own first line.
      tail --lines +2 vendor-data | shellcheck -
    '';

  # What is published, for all architectures.
  release =
    packages:
    derivation "berth-guest-agent-release" ''
      cp ${lib.concatMapStringsSep " " (package: "${package}/*") packages} .
      sha256sum -- * >SHA256SUMS
      substitute ${installer "install-agent.sh" ./from-release.sh} install-agent.sh \
        --replace-fail @sums@ "$(<SHA256SUMS)"
      shellcheck install-agent.sh
      sha256sum install-agent.sh >>SHA256SUMS
    '';
}
