os_release=/etc/os-release

# Not by the tools that exist: Fedora, Arch and Alpine have a package `dpkg` as well.
format() {
  # shellcheck disable=SC1090
  case " $(. "$os_release" && echo "$ID $ID_LIKE") " in
  *" debian "* | *" ubuntu "*) echo deb ;;
  *" fedora "* | *" rhel "* | *" suse "* | *" opensuse "*) echo rpm ;;
  *" arch "*) echo pkg.tar.zst ;;
  *" alpine "*) echo apk ;;
  *) return 1 ;;
  esac
}

is_newer() {
  # A `~` sorts before everything, as a test release does before the release.
  newest=$(printf '%s\n' "$1" "$2" | sed 's/-/~/' | sort -V | tail -n 1)
  [ "$1" != "$2" ] && [ "$newest" = "$(echo "$1" | sed 's/-/~/')" ]
}

install_package() {
  if [ -e /run/ostree-booted ]; then
    why='this system changes only as a whole, so the package belongs into its image'
    return 1
  fi
  format=$(format) || {
    why='there is no package for this distribution'
    return 1
  }
  get "$format" || return
  until why=$(run_package_manager </dev/null 2>&1); do
    # Another one may be at work, as the daily update is soon after a boot.
    [ "$patience" -gt 0 ] && echo "$why" | grep -q ' lock ' || return 1
    patience=$((patience - 2))
    sleep 2
  done
}

run_package_manager() {
  export LC_ALL=C
  case $format in
  deb) dpkg --force-confold --install "$package" ;;
  rpm) rpm --upgrade --nosignature "$package" ;;
  pkg.tar.zst) pacman --upgrade --noconfirm "$package" ;;
  apk) apk add --no-network --allow-untrusted "$package" ;;
  esac
}

# --if-never        only if this machine has no agent and never had one
# --unless-removed  the same, or if it has an older one
main() {
  if old=$(berth-agent --version 2>/dev/null); then
    old=${old#berth-agent }
    if [ "$1" = --if-never ] || ! is_newer "$version" "$old"; then
      [ "$1" ] || say "the guest agent $old is installed already"
      return 0
    fi
  elif [ "$1" ] && [ -e /var/lib/berth/agent-installed ]; then
    return 0
  fi
  if [ "$(id -u)" != 0 ]; then
    say 'only root can install the guest agent'
    return 1
  fi
  if command -v systemd-detect-virt >/dev/null && ! systemd-detect-virt --quiet --vm; then
    say 'this is not a virtual machine, so there is no host that the guest agent could talk to'
    return 1
  fi
  if install_package; then
    say "installed the guest agent $version"
  else
    say "could not install the guest agent: $(echo "$why" | tail -n 3)"
    return 1
  fi
}

# The last line, so that a download that breaks off does nothing.
main "$@"
