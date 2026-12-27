# Usage: roost-system change | settle | well | finish | late
# The system that runs is in one of two slots, and an update goes into the other one. systemd-boot
# starts a new system twice at most. If it does not get well until then, the one before runs again.
#
# roostd asks for a change with files in $REQUEST. Nothing in them is believed: the release has to be
# signed by a key that this node trusts, and the bytes are checked after they were written.
kernels=/boot/EFI/Linux
newest=$STATE/newest
wanted=$STATE/wanted
reachable=$STATE/reachable

# <true, false or null: whether the change succeeded> <message>
say() {
  echo "$2"
  jq --null-input --argjson succeeded "$1" --arg message "${2:0:1000}" \
    '{ at: (now * 1000 | floor), $succeeded, $message }' > "$STATE/last-change.new" \
    && mv "$STATE/last-change.new" "$STATE/last-change"
}

# What roostd knows. A look that goes on already may have missed the news.
show() {
  systemctl restart roost-os-status.service || true
}

# Empty as long as nobody has said how the change ends.
explained=''
failure="failed; the journal of the node says why"
refuse() {
  say false "refused: $1"
  explained=yes
  exit 1
}

# <running or other> <key of the entry>
entry() {
  local running=false
  if [[ $1 == running ]]; then
    running=true
  fi
  bootctl --json=short list | jq --raw-output --argjson running "$running" --arg key "$2" '
    [.[] | select(.type == "type2" and (.isSelected // false) == $running)] | .[0][$key] // empty'
}

# Of the systems that are not known to be broken, the boot loader starts this one.
prefer() {
  printf 'timeout 0\neditor no\npreferred %s\n' "$1" > /boot/loader/loader.conf.new
  sync --file-system /boot
  mv /boot/loader/loader.conf.new /boot/loader/loader.conf
  sync --file-system /boot
}

# The partition of the same type that is in the other slot.
other() {
  local disk type
  disk=$(lsblk --nodeps --noheadings --paths --output PKNAME "$1")
  type=$(lsblk --nodeps --noheadings --output PARTTYPE "$1")
  lsblk --list --noheadings --paths --output PATH,PARTTYPE "$disk" \
    | awk --assign type="$type" --assign used="$1" '$2 == type && $1 != used { print $1 }'
}

# <size> <partition>
fits() {
  (($1 <= $(blockdev --getsize64 "$2"))) || refuse "the system does not fit into its slot"
}

# <offset> <size> <partition>
copy() {
  dd if="$REQUEST/image" of="$3" bs=4M iflag=skip_bytes,count_bytes skip="$1" count="$2" \
    conv=fsync,nocreat status=none
  if (($2 < $(blockdev --getsize64 "$3"))); then
    blkdiscard --force --zeroout --offset "$2" "$3"
  fi
  # So that the check reads what is on the disk.
  blockdev --flushbufs "$3"
}

loops=()
# <offset> <size>: adds a part of the image to $loops, as a device
attach() {
  local device
  device=$(losetup --find --show --read-only --offset "$1" --sizelimit "$2" "$REQUEST/image")
  loops+=("$device")
}

# <partition> <32 digits of the root hash>
identify() {
  local disk
  disk=$(lsblk --nodeps --noheadings --paths --output PKNAME "$1")
  # The kernel keeps its table, because partitions of the disk are in use. Only the next start needs
  # the new one.
  sfdisk --quiet --no-reread --no-tell-kernel --part-uuid "$disk" \
    "$(lsblk --nodeps --noheadings --output PARTN "$1" | tr -d ' ')" \
    "${2:0:8}-${2:8:4}-${2:12:4}-${2:16:4}-${2:20:12}"
}

update() {
  local fields name value file store tree used_store used_tree tree_at store_at
  local version='' kernel_sha256='' kernel_size=0 tree_size=0 store_size=0 root_hash='' signed_at=0
  fields=$(roost-os release "$KEYS" "$newest" "$SOURCES" "$NODE" < "$REQUEST/release" 2>&1) \
    || refuse "$fields"
  while IFS='=' read -r name value; do
    case $name in
      version | kernel_sha256 | kernel_size | tree_size | store_size | root_hash | signed_at)
        printf -v "$name" %s "$value"
        ;;
    esac
  done <<< "$fields"
  if grep --quiet --word-regexp "usrhash=$root_hash" /proc/cmdline; then
    refuse "$version is what runs already"
  fi

  used_store=$(veritysetup status usr | awk '/^ *data device:/ { print $3 }')
  used_tree=$(veritysetup status usr | awk '/^ *hash device:/ { print $3 }')
  store=$(other "$used_store")
  tree=$(other "$used_tree")
  if ! [[ -b $store && -b $tree ]]; then
    refuse "there is no slot for it on the disk"
  fi

  tree_at=$(((kernel_size + 4095) / 4096 * 4096))
  store_at=$((tree_at + tree_size))
  (($(stat --format=%s "$REQUEST/image") >= store_at + store_size)) \
    || refuse "the image is not complete"
  fits "$tree_size" "$tree"
  fits "$store_size" "$store"
  # roostd can still change the file, so all of this is checked again where it ends up. What is wrong
  # by accident is found here, while there is another system to go back to.
  [[ $(head --bytes="$kernel_size" "$REQUEST/image" | sha256sum) == "$kernel_sha256  -" ]] \
    || refuse "the image is not the system that was signed"
  attach "$store_at" "$store_size"
  attach "$tree_at" "$tree_size"
  veritysetup verify "${loops[@]}" "$root_hash" \
    || refuse "the image is not the system that was signed"

  # From here on the other system is gone, so nothing may start it.
  file=$(entry running path)
  [[ -f $file ]] || refuse "the kernel image that runs is not where it should be"
  : > "$STATUS/other"
  prefer "$(entry running id)"
  find "$kernels" -type f ! -name "${file##*/}" -delete
  sync --file-system /boot

  copy "$tree_at" "$tree_size" "$tree"
  copy "$store_at" "$store_size" "$store"
  veritysetup verify "$store" "$tree" "$root_hash" \
    || refuse "the image is not the system that was signed"
  identify "$store" "${root_hash:0:32}"
  identify "$tree" "${root_hash:32}"

  name=roost-${root_hash:0:16}
  # The boot loader takes only names that end in `.efi`.
  dd if="$REQUEST/image" of="$kernels/$name.new" bs=4M iflag=count_bytes count="$kernel_size" \
    conv=fsync status=none
  sync --file-system /boot
  [[ $(sha256sum < "$kernels/$name.new") == "$kernel_sha256  -" ]] \
    || refuse "the image is not the system that was signed"
  mv "$kernels/$name.new" "$kernels/$name+2.efi"

  echo "$signed_at" > "$newest.new"
  mv "$newest.new" "$newest"
  start "$version" "$name.efi"
}

rollback() {
  local file name version
  file=$(entry other path)
  [[ $file ]] || refuse "there is no other system on this node"
  version=$(entry other version)
  name=${file##*/}
  name=${name%.efi}
  if [[ $name == *+* ]]; then
    refuse "$version did not work here"
  fi
  # So that it has to get well too.
  mv "$file" "$kernels/$name+2.efi"
  start "$version" "$name.efi"
}

# <version> <id of its entry>
start() {
  rm --force "${reachable:?}"
  if has_address; then
    touch "$reachable"
  fi
  echo "$1" > "$wanted"
  prefer "$2"
  say null "starting $1"
  # From now on roostd refuses another change. The next start would drop it.
  touch "$STATUS/trial"
  show
  forget
  sync --file-system "$STATE"
  explained=yes
  # Stops this unit too, maybe with a signal to this very command.
  systemctl reboot || (($? > 128)) || {
    explained=''
    failure="cannot restart the node; $1 starts with the next restart"
    exit 1
  }
}

forgotten=''
forget() {
  # The request goes last, because roostd writes the files of the next one as soon as it is gone.
  rm --force "${REQUEST:?}/image" "${REQUEST:?}/release" "${REQUEST:?}/request"
  forgotten=yes
}

# Whatever happens, the same request must not start this again. It stays until roostd can see what
# became of it, because roostd accepts the next one as soon as it is gone.
end() {
  local code=$?
  if ((${#loops[@]} > 0)); then
    # Or the space of the image stays taken until the next start.
    losetup --detach "${loops[@]}" || true
  fi
  if ((code != 0)) && [[ ! $explained ]]; then
    rm --force "${STATUS:?}/trial"
    say false "$failure" || true
  fi
  show
  # By now there can be another one.
  [[ $forgotten ]] || forget
}

change() {
  local action
  trap end EXIT
  # roostd looks too, but a request can be older than this start. The other system is the only one that
  # is known to work. What the node says is about the change that is on trial.
  if [[ -e $STATUS/trial ]]; then
    echo "refused: $RUNNING is still on trial"
    explained=yes
    exit 1
  fi
  # Or a change that is stopped would look like one that went well.
  trap 'exit 143' TERM
  action=$(head --bytes=16 "$REQUEST/request")
  case $action in
    update) update ;;
    rollback) rollback ;;
    *) refuse "roostd asks for something that this system does not know" ;;
  esac
}

# Every start: what became of the last change.
settle() {
  local version
  if [[ -e $TRIAL ]]; then
    touch "$STATUS/trial"
  elif [[ -e $wanted ]]; then
    # Without a trial this is the system from before.
    version=$(< "$wanted")
    say false "$version did not get well, so $RUNNING runs again"
    rm "${wanted:?}"
  fi
  entry other version > "$STATUS/other"
}

has_address() {
  grep --quiet --extended-regexp --line-regexp 'ONLINE_STATE=(online|partial)' \
    /run/systemd/netif/state
}

# Succeeds when the node does what it is for. That includes the network if there was one before:
# without it nobody could even give the node a better system.
well() {
  until roost fleet status > /dev/null && roost vm list > /dev/null; do
    sleep 5
  done
  until [[ ! -e $reachable ]] || has_address; do
    sleep 5
  done
}

finish() {
  touch "$STATUS/well"
  rm --force "${STATUS:?}/trial" "${wanted:?}"
  say true "$RUNNING works"
}

# Whatever a new system waits for, it does not wait for ever.
late() {
  [[ -e $STATUS/well ]] || systemctl reboot
}

case $1 in
  change | settle | well | finish | late) "$1" ;;
esac
