# What only tests may do is not in the programs that people run.
{ pkgs, berth }:
pkgs.runCommand "berth-release-binaries"
  {
    # It knows both words, or the search would find nothing whatever it looked at.
    forTests = berth.packages.berth-failpoints;
    programs = [
      berth.packages.berth
      berth.packages.berth-agent
      berth.packages.berth-node
    ];
  }
  ''
    for word in BERTH_FAILPOINTS BERTH_CLOCK_OFFSET_MS; do
      grep --recursive --quiet --binary-files=text "$word" "$forTests"
      code=0
      grep --recursive --files-with-matches --binary-files=text "$word" $programs || code=$?
      if [ "$code" -ne 1 ]; then
        echo "these programs were built for tests, or nobody can tell: they know $word" >&2
        exit 1
      fi
    done
    touch $out
  ''
