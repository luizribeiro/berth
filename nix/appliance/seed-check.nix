# What berth-seed does with a seed, without a VM. Which seeds are good is up to `berth-os seed`.
{
  pkgs,
  berth,
  berth-os,
}:
let
  inherit (pkgs) lib;
  seed = pkgs.callPackage ./seed-program.nix { inherit berth berth-os; };
in
pkgs.runCommand "berth-seed-check" { nativeBuildInputs = [ pkgs.yj ]; } ''
  secret=i_supersecret
  mkdir credentials state
  fail() {
    echo "$1" >&2
    cat said >&2
    exit 1
  }

  # Runs berth-seed with what is in standard input as the credential.
  apply() {
    cat > credentials/berth.seed
    SEED_STATE=$PWD/state/seed SEED_GROUP=$(id -g) CREDENTIALS_DIRECTORY=$PWD/credentials \
      ${lib.getExe seed} apply > said 2>&1
  }

  refused() {
    if apply; then
      fail "$1 was applied"
    fi
    grep --quiet "berth.seed is refused: ." said || fail "nobody hears why $1 is refused"
    if grep --quiet "$secret" said; then
      fail "the message about $1 quotes the invite"
    fi
    [[ -z $(ls state) ]] || fail "$1 left files behind"
  }

  refused "an unknown setting" <<< "joinToken = \"$secret\""$'\nnodes = 1'
  refused "an open string" <<< "joinToken = \"$secret"
  refused "a damaged invite" <<< "joinToken = \"$secret\""
  { head --bytes=65536 /dev/zero | tr '\0' '#'; echo; } > long
  refused "a long seed" < long

  apply < /dev/null || fail "an empty seed is refused"
  [[ $(yj -tj < state/seed/node.toml) == '{}' ]] || fail "it says something about the node"

  authority=A2sX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKW
  seed="node.fleet.admins.alice.authority = \"$authority\""
  apply <<< "$seed" || fail "administrators are refused"
  grep --quiet "$authority" state/seed/node.toml || fail "berthd does not hear of them"
  [[ $(stat --format=%a state/seed/node.toml) == 444 ]] || fail "modes"
  [[ ! -e state/seed/keys ]] || fail "somebody may update a node that belongs to nobody"
  # Such as after a crash: the same seed is no reason to write anything.
  apply <<< "$seed" || fail "the same seed is refused"
  grep --quiet "applied before" said || fail "the same seed is applied twice"

  touch $out
''
