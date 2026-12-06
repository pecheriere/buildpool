"""Choose a publishing path for the verified Buildpool crate archive."""

import json
import sys
from urllib.error import HTTPError
from urllib.request import urlopen

INDEX = "https://index.crates.io/bu/il/buildpool"


def registry_status(index: bytes | None, version: str, checksum: str) -> str:
    if index is None:
        return "bootstrap"
    for line in index.splitlines():
        entry = json.loads(line)
        if entry["vers"] != version:
            continue
        if entry["cksum"] != checksum or entry["yanked"]:
            raise ValueError(f"crates.io already has a different or yanked Buildpool {version}")
        return "published"
    return "trusted"


def read_index() -> bytes | None:
    try:
        with urlopen(INDEX, timeout=15) as response:
            return response.read()
    except HTTPError as error:
        if error.code == 404:
            return None
        raise


if __name__ == "__main__":
    print(registry_status(read_index(), sys.argv[1], sys.argv[2]))
