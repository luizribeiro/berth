# The guest agent

`berth-agent` runs as root in a virtual machine and does what the host asks:
shut down in order, run commands, reach ports on `127.0.0.1`, report addresses,
and apply the host name and the SSH keys that the host has for the machine. It
talks to the host over vsock, so it needs no network and opens no port on one.

A machine without it works, but the host can then only press its power button.

## What it changes for the security of a machine

Whoever administers the host can read and change a guest's disk and memory
anyway. The agent gives them nothing new, but it makes it easy, and it does so
for more people: everybody who may use `vm.exec` on a machine is root in it.

The administrator of the guest can limit that in `/etc/berth/agent.toml`, or
remove the package. The file names every limit; without it the host may do
everything above. It keeps out users of berth, not whoever has the host's disks,
and it counts for what comes through the agent: a port that berth forwards to
the machine's network is open to them as before.

Inside the guest nobody gains anything: the agent answers to nobody but the
host. The socket in `/run/berth` is for members of the group `berth`, which has
none at first.

## Packages

There is one static binary, and a package of it for each family:

| Package       | For                                                                  |
| ------------- | -------------------------------------------------------------------- |
| `deb`         | Debian, Ubuntu and what descends from them                           |
| `rpm`         | Fedora, RHEL, AlmaLinux, Rocky, CentOS Stream, Amazon Linux, openSUSE |
| `pkg.tar.zst` | Arch and what descends from it                                       |
| `apk`         | Alpine                                                               |

NixOS has the module `nixosModules.berth-guest` instead.

Nothing is published yet, so build them. `nix build .#guest-agent-packages`
makes those for the architecture of your machine, and `.#guest-agent-release`
those for x86_64 and aarch64 with their checksums and an installer. They have no
signature. Copy the one that fits into the guest and install it as root:

```sh
apt install ./berth-agent-x86_64.deb                              # Debian
dnf install ./berth-agent-x86_64.rpm                              # Fedora
zypper install --allow-unsigned-rpm ./berth-agent-x86_64.rpm      # openSUSE
pacman -U berth-agent-x86_64.pkg.tar.zst                          # Arch
apk add --allow-untrusted ./berth-agent-x86_64.apk                # Alpine
```

Or copy all of `.#guest-agent-release` and run `sh install-agent.sh`. It finds
out which package fits, takes it from its own directory or else from the
published release, compares the checksum, and installs it if the machine has
none or an older one. `BERTH_RELEASES` names another place to download from.

- **The service starts at once**, and again whenever it ends. If its package is
  updated, the new program takes over when nobody uses the old one, so an update
  may run through the agent itself. The same holds for removing it.
- **SSH**: the package adds `/run/berth/ssh/%u` to the places where sshd looks
  for keys, in `/etc/ssh/sshd_config.d/50-berth.conf`. If somebody has set
  `AuthorizedKeysFile` to places of their own, it changes nothing and says what
  to add.
- **What stays after a removal** is the group `berth`, settings that somebody has
  changed (on Debian all of them, until `apt purge`), and the empty file
  `/var/lib/berth/agent-installed`. It keeps an agent that somebody has removed
  from being installed again by the disk that sets up a machine.
- **Systems that change only as a whole**, such as Fedora CoreOS, need the
  package in their image.
