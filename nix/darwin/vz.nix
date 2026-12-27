{
  lib,
  stdenv,
  swift,
  darwinMinVersionHook,
  rcodesign,
}:
stdenv.mkDerivation {
  pname = "berth-vz";
  inherit ((lib.importTOML ../../Cargo.toml).workspace.package) version;
  # A multi-file Swift build recognizes its entry point by the basename main.swift.
  src = lib.fileset.toSource {
    root = ../../macos;
    fileset = lib.fileset.fileFilter (file: file.hasExt "swift") ../../macos;
  };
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
        flags+=(-D BERTH_VZ_NESTED)
      fi
    ''}
    swiftc -target arm64-apple-macos13 -module-name BerthVz -module-cache-path "$TMPDIR/modules" \
      "''${flags[@]}" -O *.swift -o berth-vz
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 berth-vz "$out/bin/berth-vz"
    runHook postInstall
  '';
  # Stripping or changing load commands invalidates a Mach-O signature.
  postFixup = ''
    rcodesign sign --entitlements-xml-file ${../../macos/virtualization.plist} "$out/bin/berth-vz"
  '';
  meta = {
    mainProgram = "berth-vz";
    platforms = [ "aarch64-darwin" ];
  };
}
