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
    swiftc -module-name BerthVz -module-cache-path "$TMPDIR/modules" \
      -O *.swift -o berth-vz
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
