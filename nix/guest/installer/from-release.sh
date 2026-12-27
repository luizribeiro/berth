# Another place for the same files, as for machines without the internet.
releases=${ROOST_RELEASES:-${BERTH_RELEASES:-https://github.com/luizribeiro/berth/releases/download/v$version}}
sums='
@sums@'
# Seconds.
patience=120

# The packages belong to a release. Their checksums are in here, so they are what this script was
# made with, wherever they come from.
get() {
  file=berth-agent-$(uname -m).$1
  sum=$(echo "$sums" | sed -n "s/  $file\$//p")
  [ "$sum" ] || {
    why="there is no $file"
    return 1
  }
  directory=$(mktemp -d) || return
  trap 'rm -rf "$directory"' EXIT
  package=$directory/$file
  from=$(dirname "$0")/$file
  # A script that comes through a pipe is beside nothing.
  if [ -f "$0" ] && [ -e "$from" ]; then
    # Others may be able to write there, and must not exchange what was checked.
    cp "$from" "$package"
  else
    from=$releases/$file
    download
  fi || return
  echo "$sum  $package" | sha256sum -c >/dev/null 2>&1 || {
    why="$from is not what it should be"
    return 1
  }
}

download() {
  if command -v curl >/dev/null; then
    why=$(curl --fail --silent --show-error --location --output "$package" "$from" 2>&1)
  else
    why=$(wget -q -O "$package" "$from" 2>&1)
  fi || {
    why="$from: ${why:-cannot be downloaded}
$file can also be beside this script, or in another place that ROOST_RELEASES names."
    return 1
  }
}

say() { echo "berth: $*"; }
