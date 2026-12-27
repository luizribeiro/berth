{
  lib,
  stdenv,
  swift,
  darwinMinVersionHook,
  rcodesign,
}:
stdenv.mkDerivation {
  pname = "roost-vz";
  inherit ((lib.importTOML ../../Cargo.toml).workspace.package) version;
  src = ../../crates/backends/vz/helper;
  strictDeps = true;
  nativeBuildInputs = [
    swift
    rcodesign
  ];
  buildInputs = [ (darwinMinVersionHook "13.0") ];
  buildPhase = ''
    runHook preBuild
    # Swift can propagate a newer SDK than the default one in stdenv.
    flags=()
    ${lib.optionalString (lib.versionAtLeast (swift.version or "0") "6.0") ''
      if [ "''${NIX_APPLE_SDK_VERSION:-0}" -ge 150000 ]; then
        flags+=(-D ROOST_VZ_NESTED)
      fi
    ''}
    swiftc -target arm64-apple-macos13 -module-name RoostVz -module-cache-path "$TMPDIR/modules" \
      "''${flags[@]}" -O main.swift Vsock.swift -o roost-vz
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 roost-vz "$out/bin/roost-vz"
    runHook postInstall
  '';
  # Stripping or changing load commands invalidates a Mach-O signature.
  postFixup = ''
    rcodesign sign --entitlements-xml-file ${../../crates/backends/vz/helper/virtualization.plist} "$out/bin/roost-vz"
  '';
  meta = {
    mainProgram = "roost-vz";
    platforms = [ "aarch64-darwin" ];
  };
}
