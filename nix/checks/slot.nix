# scripts/slot: a command in a slot may ask for another one, and everybody else waits.
{ pkgs, ... }:
pkgs.runCommand "berth-slot" { nativeBuildInputs = [ pkgs.util-linux ]; } ''
  export BERTH_SLOTS=$PWD/slots
  slot="bash ${../../scripts/slot} build 1"
  [[ $(timeout 20 $slot $slot echo inside) == inside ]]
  code=0; $slot $slot bash -c 'exit 7' || code=$?
  (( code == 7 ))

  $slot bash -c 'touch taken; until [[ -e done ]]; do sleep 0.1; done' &
  until [[ -e taken ]]; do sleep 0.1; done
  if timeout 3 $slot true; then
    echo 'two commands had one slot'
    exit 1
  fi
  if BERTH_SLOT_build=$(bash -c 'echo $$') timeout 3 $slot true; then
    echo 'a command had the slot of one that is over'
    exit 1
  fi
  touch done
  wait
  timeout 20 $slot touch $out
''
