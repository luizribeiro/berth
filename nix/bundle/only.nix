# Copies programs, and the libraries that they are linked with, out of packages that bring much more
# along.
{
  lib,
  stdenv,
  runCommand,
  nukeReferences,
  aliases ? { },
}:
name: package: names:
let
  programs = map (lib.getExe' package) names;
in
runCommand "${name}-${lib.getVersion package}"
  {
    nativeBuildInputs = [
      nukeReferences
      (lib.getBin stdenv.cc.libc)
    ];
    inherit programs;
    inherit (stdenv.cc) libc;
    allowedReferences = [
      "out"
      stdenv.cc.libc
    ];
    meta.mainProgram = lib.head (lib.attrNames aliases ++ names);
  }
  ''
    mkdir --parents $out/bin $out/lib
    install --mode=755 $programs $out/bin
    # Everybody has to use the libc that the loader belongs to.
    ldd $programs | awk -v libc=$libc/ '$3 ~ "^/" && index($3, libc) != 1 { print $3 }' | sort --unique > libraries
    xargs --no-run-if-empty install --target-directory=$out/lib < libraries
    rmdir --ignore-fail-on-non-empty $out/lib
    for file in $(find $out -type f); do
      patchelf --set-rpath $out/lib:$libc/lib $file
    done
    nuke-refs -e $out -e $libc $(find $out -type f)
    # What tells a scanner for advisories which versions these are, now that the references are gone.
    printf '%s\n' $programs | cat - libraries |
      sed --regexp-extended "s|^$NIX_STORE/[^-]*-([^/]*)/.*|\1|" | sort --unique > $out/made-from
    if ldd $out/bin/* | grep 'not found'; then exit 1; fi
    ${lib.concatStrings (
      lib.mapAttrsToList (alias: program: "ln -s ${program} $out/bin/${alias}\n") aliases
    )}
  ''
