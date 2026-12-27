# Usage: roost-seed apply | done
# `apply` splits roost.seed into roostd's node.toml and the invite. `done` ends that for good, once
# the node is in a fleet. No message quotes the seed, because an invite is a secret until it is used.
refuse() {
  echo "roost.seed is refused: $1" >&2
  exit 1
}

work=$(mktemp -d)
cleanup() {
  if mountpoint --quiet "$work/medium"; then
    umount "$work/medium"
  fi
  rm -rf "$work"
}
trap cleanup EXIT

# Mounts the medium and prints the path of the seed on it.
seed_on_medium() {
  local link
  mkdir --parents "$work/medium"
  for link in /dev/disk/by-label/ROOST-SEED /dev/disk/by-partlabel/ROOST-SEED; do
    [[ -b $link ]] || continue
    if ! mount --types vfat --options "$1,nosuid,nodev,noexec" "$link" "$work/medium"; then
      touch "$work/unreadable"
      continue
    fi
    if [[ -f $work/medium/roost.seed ]]; then
      echo "$work/medium/roost.seed"
      return
    fi
    umount "$work/medium"
  done
  return 1
}

put() {
  install --mode="$2" "${@:3}" "$work/parts/$1" "$SEED_STATE/$1.new"
  sync "$SEED_STATE/$1.new"
  mv "$SEED_STATE/$1.new" "$SEED_STATE/$1"
}

apply() {
  local digest given reason
  given=${CREDENTIALS_DIRECTORY:-/nonexistent}/roost.seed
  if [[ ! -e $given ]]; then
    udevadm settle --timeout=10 || true
    # USB disks appear late.
    for _ in {1..10}; do
      given=$(seed_on_medium ro) && break
      sleep 0.5
    done
    if [[ -z $given ]]; then
      if [[ -e $work/unreadable ]]; then
        refuse "the medium ROOST-SEED has no FAT file system that can be read"
      fi
      echo "there is no roost.seed"
      return
    fi
  fi

  # One byte more than it may have, so that roost-os can tell.
  head --bytes=$((SEED_MAX + 1)) "$given" > "$work/seed"

  digest=$(sha256sum < "$work/seed")
  if [[ $digest == "$(cat "$SEED_STATE/digest" 2> /dev/null)" ]]; then
    echo "roost.seed was applied before"
    return
  fi

  mkdir "$work/parts"
  reason=$(roost-os seed "$work/seed" "$work/parts" 2>&1) || refuse "$reason"

  install --directory --mode=0755 "$SEED_STATE"
  if [[ -e $work/parts/join-token ]]; then
    put join-token 0440 --group="$SEED_GROUP"
  else
    rm -f "$SEED_STATE/join-token"
  fi
  put node.toml 0444
  # Last, because it says that the others are complete.
  echo "$digest" > "$work/parts/digest"
  put digest 0444
  echo "applied roost.seed"
}

# Whoever decides about the fleet of the node decides about its system too. That is settled once and
# here, and so is which node this is, because roostd must not be able to change it later. The seed is
# not asked: a second one, right after the first start, can name other administrators, and the fleet
# does not listen to it.
trust() {
  install --directory "$work/parts"
  install --directory --mode=0755 "$SEED_STATE"
  roost --output json fleet status | jq --raw-output '.authorities[].key' \
    | grep --extended-regexp --line-regexp '[A-Za-z0-9_-]{44}' > "$work/parts/keys"
  roost --output json whoami | jq --raw-output .node > "$work/parts/node"
  put node 0444
  put keys 0444
}

# An invite can still be refused by the fleet, so the medium keeps the seed until it worked.
finish() {
  local given said
  trust
  touch "$SEED_CLAIMED"
  if ! given=$(seed_on_medium rw); then
    said="there is no roost.seed on a medium that can be written"
  elif [[ $(sha256sum < "$given") != "$(cat "$SEED_STATE/digest" 2> /dev/null)" ]]; then
    said="the roost.seed on the medium is another one"
  elif shred --iterations=1 --zero --remove "$given" && sync --file-system "$work/medium"; then
    said="erased roost.seed from the medium"
  else
    said="the medium cannot be written, so it still holds roost.seed"
  fi
  # The unit drops what is less than a notice.
  echo "<5>$said"
}

case $1 in
  apply) apply ;;
  done) finish ;;
esac
