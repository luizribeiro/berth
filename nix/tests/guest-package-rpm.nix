# shows agent.install agent.update agent.uninstall on any when direct-qemu
context@{ roost, ... }:
import ../guest/package/test.nix {
  image = roost.testPackages.fedora-cloud-image;
  package = "rpm";
  update = "rpm --upgrade --nosignature";
  remove = "dnf remove --assumeyes roost-agent";
  installed = "rpm --verify roost-agent && test $(getenforce) = Enforcing";
} context
