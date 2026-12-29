# shows agent.install agent.update agent.uninstall on any when direct-qemu
context@{ roost, ... }:
import ../guest/package/test.nix {
  image = roost.testPackages.debian-cloud-image;
  package = "deb";
  update = "apt-get install --yes";
  remove = "apt-get remove --yes roost-agent";
  installed = "test \"$(dpkg-query --show --showformat '\${db:Status-Abbrev}' roost-agent)\" = \"ii \" && dpkg --verify roost-agent";
} context
