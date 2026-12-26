"""Usage: update.py IMAGE LAYOUT KERNEL ROOT_HASH DIRECTORY"""

import hashlib
import json
import os
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import BinaryIO

BLOCK = 4096
STEP = 1024 * BLOCK


def used(image: BinaryIO, start: int, size: int) -> int:
    """How much of a partition is left without the zeros at its end, in whole blocks."""
    end = size
    while end > 0:
        length = min(STEP, end)
        image.seek(start + end - length)
        content = image.read(length).rstrip(b"\0")
        if content:
            return -(-(end - length + len(content)) // BLOCK) * BLOCK
        end -= length
    return 0


def read(image: BinaryIO, start: int, size: int) -> Iterator[bytes]:
    image.seek(start)
    while size > 0:
        content = image.read(min(STEP, size))
        size -= len(content)
        yield content


def main() -> None:
    image_path, layout, kernel_path, root_hash, directory = sys.argv[1:]
    kernel = Path(kernel_path).read_bytes()
    parts = {part["label"]: part for part in json.loads(Path(layout).read_text())}
    sizes = {}
    with open(image_path, "rb") as image, open(Path(directory, "system.raw"), "wb") as system:
        system.write(kernel.ljust(-(-len(kernel) // BLOCK) * BLOCK, b"\0"))
        for label in ["store-verity", "store"]:
            offset = parts[label]["offset"]
            sizes[label] = used(image, offset, parts[label]["raw_size"])
            for content in read(image, offset, sizes[label]):
                system.write(content)
    build = {
        "version": os.environ["VERSION"],
        "arch": os.environ["ARCH"],
        "kernelSha256": hashlib.sha256(kernel).hexdigest(),
        "kernelSize": len(kernel),
        "treeSize": sizes["store-verity"],
        "storeSize": sizes["store"],
        "rootHash": root_hash,
        "sources": json.loads(os.environ["SOURCES"]),
    }
    Path(directory, "system.json").write_text(json.dumps(build, indent=2) + "\n")


if __name__ == "__main__":
    main()
