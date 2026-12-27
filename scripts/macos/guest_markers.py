"""Guest disk and firmware evidence for the disposable EFI shell fixture."""
import hashlib
import os

from macos_test import console, require, wait_for, wait_running


def digest(fd):
    value = hashlib.sha256()
    while chunk := os.read(fd, 1 << 20):
        value.update(chunk)
    return value.hexdigest()


def status_of(machine, uid, backend, phase):
    status = machine["status"]
    require(machine["metadata"]["id"] == uid and status["abi"]["backend"] == backend
            and machine["spec"]["runStrategy"] == "manual" and not machine["spec"].get("nics")
            and not status["lock"] and not status.get("nics") and not status.get("pendingRestart")
            and status["phase"] == phase, machine)
    return status


def boot_shell(vm, uid, backend, serial):
    started = vm("start", uid)
    machine = wait_running(uid, lambda: vm("show", uid), started)
    status = status_of(machine, uid, backend, "running")
    require(status["disks"][0]["serial"] == serial, status)
    incarnation = status["incarnation"]

    def ready():
        log = vm("log", uid, optional=True)
        return log and log["incarnation"] == incarnation and (
            f"BERTH READY arch=aarch64 serial={serial} mac=none ip=none" in log["text"])

    wait_for(ready)
    return incarnation


def markers(env, prior, save, name="arm"):
    # Leave the first 97 MiB to the EFI system partition and its partition table.
    commands = [
        "mount -t efivarfs efivarfs /sys/firmware/efi/efivars",
        "cd /sys/firmware/efi/efivars",
        "v=Berth-910a1156-49d4-42e7-b02b-75229bc19b13",
        "later=Later-910a1156-49d4-42e7-b02b-75229bc19b13",
        "disk() { dd if=/dev/vda bs=1M skip=128 count=1 2>/dev/null | head -c 32; }",
        "efi() { dd if=\"$1\" bs=1 skip=4 2>/dev/null; }",
        "test ! -e $later",
    ]
    if prior:
        commands += [f'test "$(disk)" = {prior}', f'test "$(efi $v)" = {prior}']
    else:
        commands += ["test ! -e $v"]
    if save:
        variable = "$later" if prior else "$v"
        commands += [
            f"printf '\\007\\000\\000\\000{save}' >{variable}",
            f"echo {save} | dd of=/dev/vda bs=1M seek=128 conv=notrunc",
            "sync",
            f'test "$(disk)" = {save}', f'test "$(efi {variable})" = {save}',
        ]
    commands.append('echo CHECKED-$(disk)')
    with console(env, name) as send:
        send(" && ".join(commands), f"CHECKED-{save or prior}")
