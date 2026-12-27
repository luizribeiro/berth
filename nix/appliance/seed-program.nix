{
  roost,
  roost-os,
  coreutils,
  gnugrep,
  jq,
  systemd,
  util-linux,
  writeShellApplication,
}:
writeShellApplication {
  name = "roost-seed";
  runtimeInputs = [
    roost
    roost-os
    coreutils
    gnugrep
    jq
    systemd
    util-linux
  ];
  # As roost_service::config::MAX_LEN.
  runtimeEnv.SEED_MAX = toString (64 * 1024);
  text = builtins.readFile ./seed.sh;
}
