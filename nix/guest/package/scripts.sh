#!/bin/sh
# What the packages of all formats do around their files. default.nix adds the lines that choose from this.
#
# - Nothing here waits for a service: at the first boot, all of this runs before the services do.
# - Nothing here stops the agent, because the package manager may be running through it, in a
#   command or an SSH session. The agent makes room by itself once nobody uses it.

keys=/etc/ssh/sshd_config.d/50-berth.conf
usual_places='.ssh/authorized_keys .ssh/authorized_keys2'
# Whoever sets up a machine at its first boot leaves an agent alone that was here once.
installed_once=/var/lib/berth/agent-installed

runs_systemd() { [ -d /run/systemd/system ]; }
runs_openrc() { [ -d /run/openrc/started ]; }

add_group() {
  # Members may use the host's API with the rights of this machine.
  getent group berth-guest >/dev/null || groupadd --system berth-guest 2>/dev/null ||
    addgroup -S berth-guest
}

keys_line() { echo "AuthorizedKeysFile $1 /run/berth-guest/ssh/%u"; }

# sshd takes the first value that it reads, so this file replaces the value of everybody else. Who
# keeps keys in places of their own would be locked out.
let_sshd_read_keys() {
  [ ! -e "$keys" ] || return
  config=/etc/ssh/sshd_config
  [ -e "$config" ] || config=/usr/etc/ssh/sshd_config
  places=$(
    cat "$config" /etc/ssh/sshd_config.d/*.conf /usr/etc/ssh/sshd_config.d/*.conf 2>/dev/null |
      sed -n 's/^[[:space:]]*AuthorizedKeysFile[[:space:]=]*//Ip' | tr -s '[:blank:]' ' ' |
      sed 's/ $//' | sort -u
  )
  reads_directory='^[[:space:]]*Include[[:space:]].*/etc/ssh/sshd_config\.d/'
  case ${places:-$usual_places} in
  "$usual_places" | .ssh/authorized_keys)
    if [ ! -e "$config" ] || grep -qi "$reads_directory" "$config"; then
      mkdir -p "${keys%/*}"
      cat >"$keys" <<X
# Made by the package berth-agent, for the SSH keys that the host has for this
# machine. sshd uses the first value that it finds, so AuthorizedKeysFile has no
# effect in sshd_config or in files that come after this one.
$(keys_line "${places:-$usual_places}")
X
      return
    fi
    ;;
  esac
  echo 'berth-agent: to let the host add SSH keys, add /run/berth-guest/ssh/%u to AuthorizedKeysFile in sshd_config.'
}

# A file that somebody has changed stays, because it may name the places of their own keys.
forget_keys() {
  settings=$(grep -v -e '^[[:space:]]*#' -e '^[[:space:]]*$' "$keys" 2>/dev/null)
  case $settings in
  '' | "$(keys_line "$usual_places")" | "$(keys_line .ssh/authorized_keys)") rm -f "$keys" ;;
  *) echo "berth-agent: $keys stays, because somebody has changed it." ;;
  esac
}

reload_sshd() {
  if runs_systemd; then
    # Debian has `ssh`, the others `sshd`, and one unknown name spoils the whole command.
    for name in ssh sshd; do
      systemctl --no-block try-reload-or-restart $name.service 2>/dev/null
    done
  elif runs_openrc; then
    rc-service --ifstarted sshd reload
  fi
}

installed() {
  mkdir -p "${installed_once%/*}"
  : >"$installed_once"
  let_sshd_read_keys
  if command -v systemctl >/dev/null; then
    systemctl --quiet enable berth-agent.service
  elif command -v rc-update >/dev/null; then
    rc-update --quiet add berth-agent default
  else
    echo 'berth-agent: neither systemd nor OpenRC is here, so something else has to start /usr/bin/berth-agent.'
  fi
  if runs_systemd; then
    systemctl daemon-reload
    systemctl --no-block reload-or-restart berth-agent.service
  elif runs_openrc; then
    # OpenRC does not notice that a removal has ended the agent.
    pidof berth-agent >/dev/null || rc-service --quiet berth-agent zap
    rc-service berth-agent start
  fi
  reload_sshd
}

updated() {
  if runs_systemd; then
    systemctl daemon-reload
    systemctl --no-block try-reload-or-restart berth-agent.service
  elif runs_openrc; then
    rc-service --ifstarted berth-agent reload
  fi
}

removing() {
  if command -v systemctl >/dev/null; then
    systemctl --quiet --no-reload disable berth-agent.service
  elif command -v rc-update >/dev/null; then
    rc-update --quiet delete berth-agent default
  fi
}

# The agent finds that its program is gone and ends.
removed() {
  rm -rf /run/berth-guest
  forget_keys
  if runs_systemd; then
    agent=$(systemctl show --property=MainPID --value berth-agent.service)
    # systemd would start it again if it still knew the unit.
    systemctl daemon-reload
    [ "${agent:-0}" = 0 ] || kill -HUP "$agent"
  elif runs_openrc && agent=$(pidof berth-agent); then
    kill -HUP "$agent"
    # Its supervisor has to end as well, unless the package is there again by then.
    # shellcheck disable=SC2016
    setsid sh -c '
      while kill -0 "$1"; do sleep 0.2; done
      [ -e /usr/bin/berth-agent ] || kill "$2"
    ' - "$agent" "$(cat /run/supervise-berth-agent.pid)" </dev/null >/dev/null 2>&1 &
  fi
  reload_sshd
}
