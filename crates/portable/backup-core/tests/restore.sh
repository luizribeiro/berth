#!/bin/sh
# Run with sh crates/portable/backup-core/tests/restore.sh [dash|bash|...].
set +x
set -eu
umask 077
shell=${1:-sh}
here=$(dirname -- "$0")
helper=$(realpath "$here/../src/restore.sh")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
cd "$work"

fail() { printf 'restore test: %s\n' "$*" >&2; exit 1; }
digest() { sha256sum < "$1" | cut -c1-64; }

age-keygen -pq -o recovery 2>/dev/null
age-keygen -pq -o identity 2>/dev/null
owner=$(age-keygen -y recovery)
recipient=$(age-keygen -y identity)
openssl ecparam -name prime256v1 -genkey -noout -out signing
openssl ec -in signing -pubout -conv_form compressed -outform DER -out public 2>/dev/null
signer=$(tail -c 33 public | base64 | tr -- '+/' '-_')
fleet=f_aibaeaqcaibaeaqcaibaeaqcai
node=n_2qjdrmtfwkx4hxehkmqpgkrpra
vm=01a2a126-bc00-7303-8303-030303030303
series=01a2a71c-9d00-7505-8505-050505050505
id=01a2ab08-d479-7101-8101-010101010101
series_path="fleet-$fleet/$node/vm-$vm/$series"
root="$work/owner's backups/$series_path"
backup="$root/20261225T023012Z-$id"
mkdir -p "$backup" 'private output'
{ printf '# %s test/db\n' "$series_path"; cat identity; } | age -r "$owner" > "$root/key.age"
truncate -s 1031 expected
printf first | dd of=expected conv=notrunc status=none
printf 'last!!!' | dd of=expected bs=512 seek=2 conv=notrunc status=none
list="$backup/root.list"
printf 'size 1031\nchunk 512\n' > "$list"
for i in 0 2; do
    dd if=expected bs=512 skip=$i count=1 status=none | zstd -cq | age -r "$recipient" > encrypted
    piece=$(digest encrypted)
    directory="$root/chunks/$(printf %s "$piece" | cut -c1-2)"
    mkdir -p "$directory"
    mv encrypted "$directory/$piece"
    printf '%s %s\n' "$i" "$piece" >> "$list"
done
last="$directory/$piece"
manifest="$backup/manifest.json"
sign() {
    { printf 'roost/backup/v1\0'; cat "$manifest"; } |
        openssl dgst -sha256 -sign signing > "$backup/manifest.sig"
}
jq -cn --arg fleet "$fleet" --arg node "$node" --arg signer "$signer" --arg vm "$vm" \
    --arg series "$series" --arg id "$id" --arg recipient "$recipient" \
    --arg key "$(digest "$root/key.age")" --arg list "$(digest "$list")" '
    {backup:$id, takenAt:1798165812345, fleet:$fleet, node:$node, signer:$signer, vm:$vm,
     series:{id:$series, recipient:$recipient, digest:$key},
     disks:{root:{size:1031}}, files:{"root.list":$list}}' > "$manifest"
sign
cp "$manifest" original
out="$work/private output/result"
recover() {
    "$shell" "$helper" "$work/recovery" "$signer" "$backup" root "$out" 2>log
}
clean() {
    for stage in 'private output'/.roost-recovery.*; do
        [ ! -e "$stage" ] || fail "left a temporary directory"
    done
}
refuse() {
    if recover; then fail "unexpected success: $1"; fi
    grep -qF "$1" log || fail "missing diagnostic: $1"
    [ ! -e "$out" ] || fail "published a failed recovery"
    clean
}

# The CLI pipes the helper to the shell. No helper reads from the backup drive.
"$shell" -s -- "$work/recovery" "$signer" "$backup" root "$out" < "$helper" 2>log ||
    fail "could not recover the signed image"
cmp expected "$out"
[ "$(stat -c %a "$out")" = 600 ] || fail "output permissions"
clean
if recover; then fail "overwrote existing output"; fi
cmp expected "$out"
rm "$out"
ln -s absent "$out"
refuse 'exists already'
[ -L "$out" ] || fail "removed existing link"
rm "$out"

mv recovery sheet
tr "[:upper:]" "[:lower:]" < sheet > recovery
recover || fail "could not recover with a lowercase key"
cmp expected "$out"
clean
rm "$out"
cp identity recovery
refuse "the recovery key does not open"
mv sheet recovery
printf ' ' >> "$manifest"
refuse 'did not sign'
for field in '.fleet' '.node' '.vm' '.series.id' '.backup'; do
    jq "$field = \"other\"" original > "$manifest"
    sign
    refuse 'belongs at'
done
jq '.takenAt -= 86400000' original > "$manifest"
sign
refuse 'belongs at'
cp original "$manifest"
sign
cp "$root/key.age" saved
{ printf '# another-series test/db\n'; cat identity; } | age -r "$owner" > alternate
mv alternate "$root/key.age"
jq --arg digest "$(digest "$root/key.age")" '.series.digest=$digest' original > "$manifest"
sign
refuse 'the key belongs to another series'
cp original "$manifest"
sign
printf ' ' >> "$root/key.age"
refuse 'key.age does not match'
mv saved "$root/key.age"
cp "$list" saved
printf ' ' >> "$list"
refuse 'root.list does not match'
mv saved "$list"
mv "$last" saved
refuse 'missing or invalid'
printf 'damaged' > "$last"
refuse 'piece 2 does not match'
mv saved "$last"

# A valid signature over a short list must not make a partial disk look complete.
cp "$list" saved
sed 's/^size 1031$/size 1032/' saved > "$list"
jq --arg list "$(digest "$list")" '.files["root.list"]=$list | .disks.root.size=1032' original > "$manifest"
sign
refuse 'wrong length of piece 2'
mv saved "$list"
cp original "$manifest"
sign

# Interrupt during the first write while the temporary directory holds decrypted data.
mkdir tools
cat > tools/dd <<'STUB'
#!/bin/sh
set -eu
case "$*" in
    *conv=notrunc*)
        case "$event" in
            race) printf untouched > "$result" ;;
            *) kill -s "$event" "$PPID"; exit 0 ;;
        esac
        ;;
esac
exec "$real_dd" "$@"
STUB
chmod +x tools/dd
real_dd=$(command -v dd)
result=$out
export event real_dd result
PATH=$work/tools:$PATH
for event in TERM INT HUP; do
    if recover; then fail "ignored $event"; fi
    [ ! -e "$out" ] || fail "published after $event"
    clean
done
event=race
if recover; then fail "replaced a concurrent output"; fi
[ "$(cat "$out")" = untouched ] || fail "damaged a concurrent output"
clean
printf 'offline restore passed with %s\n' "$shell"
