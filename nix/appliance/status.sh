# Shows the state of the node on a console that nobody can log in to.
addresses() {
  ip -json address show scope global \
    | jq --raw-output '[.[].addr_info[].local // empty] | if . == [] then "none yet" else join(", ") end'
}

screen() {
  local unit
  if ! jq --raw-output --arg addresses "$(addresses)" '
    .fleet as $fleet | .address as $address | .node |
    "Node:       \(.metadata.name) (\(.status.id))",
    "Addresses:  \($addresses)",
    "Listening:  \(.status.hostConfig.listen // "no, reached through a relay")",
    "Fleet:      \($fleet.id), \(
      if $fleet.claimed then "joined" else "nobody has claimed this node" end)",
    "System:     \(.status.version), image \(.status.os.imageVersion // "unknown"), verity \(
      .status.os.verity // "unknown")",
    "Log in:     roost login --at \($address)"
  ' "$ANSWERS" 2> /dev/null; then
    echo "Addresses:  $(addresses)"
    echo "roostd:     $(systemctl show --property=ActiveState --value roostd.service)"
    for unit in roost-seed roostd; do
      if [[ $(systemctl show --property=Result --value "$unit.service") != success ]]; then
        # What the program itself said, and not systemd about it.
        journalctl _SYSTEMD_UNIT="$unit.service" --boot --lines=1 --output=cat
      fi
    done
  fi
}

last=
while :; do
  now=$(screen)
  # A serial console is often a log, so it only gets what is new.
  if [[ $now != "$last" ]]; then
    printf '\nroost appliance\n\n%s\n\n' "$now"
    last=$now
  fi
  sleep 5
done
