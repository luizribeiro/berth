context@{ berth, ... }:
import ../guest/package/test.nix {
  image = berth.packages.debian-cloud-image;
  package = "deb";
  update = "apt-get install --yes";
  remove = "apt-get remove --yes berth-agent";
  installed = "test \"$(dpkg-query --show --showformat '\${db:Status-Abbrev}' berth-agent)\" = \"ii \" && dpkg --verify berth-agent";
} context
