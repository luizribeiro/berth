# What only tests may do is not in the programs that people run.
{ pkgs, berth }:
pkgs.runCommand "berth-release-binaries"
  {
    programs = [
      berth.packages.berth
      berth.packages.berth-agent
      berth.packages.berth-node
    ];
  }
  ''
    for word in BERTH_FAILPOINTS BERTH_CLOCK_OFFSET_MS; do
      if grep --recursive --files-with-matches --binary-files=text "$word" $programs; then
        echo "these programs were built for tests: they know $word" >&2
        exit 1
      fi
    done
    touch $out
  ''
