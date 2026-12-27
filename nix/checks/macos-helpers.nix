{ pkgs, ... }:
pkgs.runCommand "berth-macos-helpers" { nativeBuildInputs = [ pkgs.python3 ]; } ''
  python3 -B ${../../scripts/macos}/test-helpers
  touch $out
''
