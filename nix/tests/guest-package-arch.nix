context@{ berth, ... }:
import ../guest/package/test.nix {
  image = berth.packages.arch-cloud-image;
  package = "pkg.tar.zst";
  update = "pacman --upgrade --noconfirm";
  remove = "pacman --remove --noconfirm berth-agent";
  installed = "pacman --query --check --check berth-agent";
} context
