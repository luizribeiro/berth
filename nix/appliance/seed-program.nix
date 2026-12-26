{
  berth,
  berth-os,
  coreutils,
  gnugrep,
  jq,
  systemd,
  util-linux,
  writeShellApplication,
}:
writeShellApplication {
  name = "berth-seed";
  runtimeInputs = [
    berth
    berth-os
    coreutils
    gnugrep
    jq
    systemd
    util-linux
  ];
  # As berth_service::config::MAX_LEN.
  runtimeEnv.SEED_MAX = toString (64 * 1024);
  text = builtins.readFile ./seed.sh;
}
