# Helpers for the tests of a configuration that declares objects.
import re
import shlex


def cursor(machine):
    shown = machine.succeed("journalctl --lines 0 --show-cursor")
    return shown.split("cursor: ")[1].strip()


def report(machine, since):
    """The outcome of each entry in the last run of the service since then."""
    # What a service printed last can reach the journal after systemd says that it is done.
    machine.succeed("journalctl --sync")
    said = machine.succeed(
        f"journalctl --unit berth-converge --output cat --after-cursor {shlex.quote(since)}"
    )
    print(said)
    headers = list(re.finditer(r"^ENTRY +PROJECT +(?=OUTCOME)", said, re.MULTILINE))
    if not headers:
        return {}
    # Many entries are in no project, so the column is what counts.
    start, end = headers[-1].span()
    column = end - start
    rows = said[start:].splitlines()[1:]
    table = [row for row in rows if re.match(r"\w+(\.\S+)? ", row) and row[column - 1 : column] == " "]
    return {row.split()[0]: row[column:].strip() for row in table}


def switch(machine, base, name, works=True):
    """Switches to a configuration and returns what the service said."""
    since = cursor(machine)
    command = f"{base}/specialisation/{name}/bin/switch-to-configuration test"
    if works:
        machine.succeed(command, timeout=900)
        machine.succeed("systemctl is-active berth-converge")
    else:
        machine.fail(command, timeout=900)
    return report(machine, since)
