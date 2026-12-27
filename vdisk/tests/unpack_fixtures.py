"""Offline test-only extractor. Source is a directory of the verified public fixtures."""
from __future__ import annotations

import gzip
import hashlib
from pathlib import Path
import re
import sys
import tarfile


GZIP = {
    "lvm": "35759d311d34a51c3b911ebfc518e48c2d5ce8c7bc8ee0b11dea6d5f713667b4",
    "lvm-mirror-1": "a031b1d83c9f69eae37fce849ab553ec18c58b09f9a05f2c0e4263b98790357d",
    "lvm-mirror-2": "c67254aa86288b97496160a08802e12fcbd417caf3fa279024f93bd1fcdb65ed",
    "lvm-thin": "bf1fa447d43f768e04b93ef60774424f5bec5e138179f967e5269c7343ecd08b",
    "md-raid6-1": "3db7572d547d287ae3bebd39403ba31d17eb37f806eda2969979435399a9fddc",
    "md-raid6-2": "efb1ba3dfa979418d366336c8f1bbc03cfe797e43a934e7e43a408d37109c61c",
    "md-raid6-3": "db7383e84295b4278a554e4d08c16ccdd50a7c5c3a99e1d2d0ed2d2cf593a990",
    "md-raid6-4": "4725afa7313a1ad6cd1a45590c59573336762b98b9c6c46ac491f1b42017d7fc",
}
LDM = "981e7e2c39baf7351faf44b88f0b17941cad3e0255f734ce255295e722d2d7d9"


def verify(path: Path, want: str):
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if digest != want:
        raise ValueError(f"Invalid reference hash on {path.name}")


def extract(stream, target: Path, limit: int):
    size = 0
    with target.open("xb") as out:
        while chunk := stream.read(1024 * 1024):
            size += len(chunk)
            if size > limit:
                raise ValueError(f"Fixture too large: {target.name}")
            if chunk.strip(b"\0"):
                out.write(chunk)
            else:
                out.seek(len(chunk), 1)
        out.truncate(size)


def main(source: Path, target: Path):
    tar = source / "ldm-data.tar.xz"
    paths = {name: source / f"{name}.bin.gz" for name in GZIP}
    verify(tar, LDM)
    for name, path in paths.items():
        verify(path, GZIP[name])
    target.mkdir(exist_ok=False)
    for name, path in paths.items():
        with gzip.open(path) as stream:
            extract(stream, target / f"{name}.bin", 32 << 20)
    with tarfile.open(tar, "r:xz") as samples:
        count = 0
        for member in samples:
            if not re.fullmatch(r"ldm-200[38]r2-(simple|spanned|mirrored|striped|raid5)-[123]\.img", member.name):
                raise ValueError("Unexpected LDM sample name")
            if not member.isfile() or member.size != 50 << 20:
                raise ValueError("Unexpected LDM sample type or length")
            with samples.extractfile(member) as stream:
                extract(stream, target / member.name, member.size)
            count += 1
        if count != 19:
            raise ValueError("Incomplete LDM sample archive")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
