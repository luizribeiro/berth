#!/bin/sh
set +x
set -eu
umask 077
export LC_ALL=C
fail() { printf 'restore.sh: %s\n' "$*" >&2; exit 1; }
if [ $# -ne 5 ]; then
    cat >&2 <<'USAGE'
usage: restore.sh KEY NODE BACKUP DISK OUTPUT
  KEY     a file with the recovery key, such as the recovery sheet
  NODE    the public key of the original node from the trusted sheet
  BACKUP  the full path ending in fleet-*/n_*/vm-*/*/<time>-<backup-id>
  DISK    a disk name such as root, or the firmware entry from the manifest
          (uefi.vars, uefi.arm-virt-pflash or uefi.vz-efi)
  OUTPUT  a new file in a private directory outside the backups
Needs age 1.3 or newer, zstd, OpenSSL, jq and GNU coreutils.
USAGE
    exit 2
fi
key=$1 node=$2 backup=${3%/} disk=$4 out=$5
case $disk in
    uefi.vars | uefi.arm-virt-pflash | uefi.vz-efi) ;;
    '' | -* | *- | *[!a-z0-9-]*) fail "invalid disk name" ;;
esac
case $out in
    '' | */) fail "name an output file" ;;
    /*) ;;
    *) out=./$out ;;
esac
[ ! -e "$out" ] && [ ! -L "$out" ] || fail "$out exists already"
for tool in age zstd openssl jq; do
    command -v "$tool" >/dev/null || fail "$tool is required"
done
case $(age --version) in
    v1.[012] | v1.[012].* | 1.[012] | 1.[012].*) fail "age 1.3 or newer is required" ;;
esac

# The final link must stay on one filesystem, even if /tmp is elsewhere.
tmp=$(mktemp -d -- "${out%/*}/.roost-recovery.XXXXXXXXXX")
trap 'trap "" HUP INT TERM; rm -rf -- "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
series=$(dirname -- "$backup")

# The backup drive can change while the helper runs. Only use the checked private copy.
copy() {
    [ -f "$1" ] && [ ! -L "$1" ] || fail "missing or invalid file: $1"
    dd if="$1" of="$2" bs=1M iflag=nofollow,nonblock,count_bytes count=$(( $3 + 1 )) status=none
    [ "$(stat -c %s -- "$2")" -le "$3" ] || fail "file is too large: $1"
}
check() {
    sum=$(sha256sum < "$1")
    [ "${sum%% *}" = "$2" ] || fail "$3 does not match the signed backup"
}

# OpenSSL expects a compressed P-256 point inside a SubjectPublicKeyInfo.
{
    printf '\060\071\060\023\006\007\052\206\110\316\075\002\001\006\010\052\206\110\316\075\003\001\007\003\042\000'
    printf %s "$node" | tr -- '-_' '+/' | base64 -d
} > "$tmp/node.der"
copy "$backup/manifest.json" "$tmp/manifest" 16777216
copy "$backup/manifest.sig" "$tmp/signature" 1024
{ printf 'roost/backup/v1\0'; cat "$tmp/manifest"; } > "$tmp/signed"
openssl dgst -sha256 -verify "$tmp/node.der" -keyform DER -signature "$tmp/signature" \
    "$tmp/signed" > "$tmp/verdict" 2>&1 || fail "the original node did not sign this manifest"

# A valid signature alone cannot distinguish two backups by the same node.
expected=$(jq -ser --arg node "$node" '
    select(length == 1) | .[0] | select(.signer == $node)
    | (.takenAt / 1000 | floor | strftime("%Y%m%dT%H%M%SZ")) as $time
    | "fleet-\(.fleet)/\(.node)/vm-\(.vm)/\(.series.id)/\($time)-\(.backup)"
' "$tmp/manifest") || fail "invalid manifest or wrong node key"
case $backup in
    "$expected" | */"$expected") ;;
    *) fail "the signed backup belongs at $expected" ;;
esac
printf 'Restoring %s\n' "$expected" >&2
copy "$series/key.age" "$tmp/key.age" 16777216
check "$tmp/key.age" "$(jq -er '.series.digest' "$tmp/manifest")" key.age

# age reads identities on stdin. Neither the recovery key nor the series key needs a file here.
unset identity
identity=$(tr "[:lower:]" "[:upper:]" < "$key" |
    grep -o 'AGE-SECRET-KEY-PQ-1[0-9A-Z]*' |
    age -d -i - "$tmp/key.age" 2>/dev/null) || fail "the recovery key does not open this backup"
case $identity in
    "# ${expected%/*} "*) ;;
    *) fail "the key belongs to another series" ;;
esac
decrypt() {
    printf '%s\n' "$identity" | age -d -i - "$1" 2>/dev/null || fail "cannot decrypt $2"
}

disk_image() {
    digest=$(jq -er --arg disk "$disk" '.files[$disk + ".list"]' "$tmp/manifest") ||
        fail "no such disk in the signed backup"
    bytes=$(jq -er --arg disk "$disk" '.disks[$disk].size' "$tmp/manifest") ||
        fail "missing disk size"
    copy "$backup/$disk.list" "$tmp/list" 1073741824
    check "$tmp/list" "$digest" "$disk.list"
    {
        read -r label size && [ "$label" = size ] && [ "$size" = "$bytes" ] ||
            fail "wrong disk size"
        read -r label chunk && [ "$label" = chunk ] || fail "missing piece size"
        # Reject leading zeroes and non-decimal input before shell arithmetic.
        decimal "$size" || fail "invalid disk size"
        decimal "$chunk" || fail "invalid piece size"
        [ "$chunk" -ge 512 ] && [ "$chunk" -le 67108864 ] &&
            [ $((chunk & (chunk - 1))) -eq 0 ] || fail "invalid piece size"
        truncate -s "$size" "$tmp/output"
        last=-1
        while read -r part piece || [ -n "$part$piece" ]; do
            decimal "$part" && [ "$part" -gt "$last" ] &&
                [ "$part" -lt $(((size + chunk - 1) / chunk)) ] || fail "invalid piece position"
            last=$part
            case $piece in
                *[!0-9a-f]*) fail "invalid piece digest" ;;
            esac
            [ "${#piece}" -eq 64 ] || fail "invalid piece digest"
            prefix=$(printf %s "$piece" | cut -c1-2)
            copy "$series/chunks/$prefix/$piece" "$tmp/piece" 8388608
            check "$tmp/piece" "$piece" "piece $part"
            decrypt "$tmp/piece" "piece $part" > "$tmp/packed"
            length=$((size - part * chunk))
            if [ "$length" -gt "$chunk" ]; then length=$chunk; fi
            (ulimit -f $(((length + 511) / 512)); zstd -dcq < "$tmp/packed" > "$tmp/content")
            [ "$(stat -c %s -- "$tmp/content")" -eq "$length" ] || fail "wrong length of piece $part"
            dd if="$tmp/content" of="$tmp/output" bs="$chunk" seek="$part" conv=notrunc status=none
        done
    } < "$tmp/list"
}
decimal() {
    case $1 in
        '' | 0?* | *[!0-9]*) return 1 ;;
    esac
    [ "${#1}" -le 18 ]
}

disk_image
sync "$tmp/output"
# An output created by someone else during recovery must survive.
ln -T -- "$tmp/output" "$out"
printf '%s has the content of %s\n' "$out" "$disk" >&2
