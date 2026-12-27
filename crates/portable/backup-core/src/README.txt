This directory holds backups of virtual machines, made by berth.

Everything about them is encrypted except when they were made, how large the
disks are, and the ids of the machines. Only a recovery key opens them. Whoever
made the backups has it, printed or in a password manager: it begins with
AGE-SECRET-KEY-PQ-1. Without it, nobody can get anything out of this directory,
berth included.

Never run a script from this directory. On a trusted machine, inspect
the backups with the installed client.

    berth backup open /path/to/backups
    berth backup open /path/to/backups ID

Compare the node ID and public key with your trusted recovery sheet. The
client prints commands that use its own helper to write a disk to a file.
Work in a new private directory away from the backups. You need age 1.3
or newer, jq, zstd, OpenSSL and GNU coreutils.

Without berth, use a helper saved separately from a trusted client.
Check its SHA-256 with sha256sum against your independent recovery sheet.
Stop if you cannot verify it. After a match, run the verified copy with
no arguments for instructions.

Do not change or delete single files here. Unchanged parts of a disk are stored
once and used by later backups of the same machine.
