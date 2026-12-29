# shows agent.install agent.update agent.uninstall on any when direct-qemu
context@{ roost, ... }:
import ../guest/package/test.nix {
  image = roost.testPackages.arch-cloud-image;
  package = "pkg.tar.zst";
  update = "pacman --upgrade --noconfirm";
  remove = "pacman --remove --noconfirm roost-agent";
  installed = "pacman --query --check --check roost-agent";
} context
