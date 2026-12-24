#!/usr/bin/env python3
"""Load a `docker save` archive under a tag of your choice.

Usage: load_image.py <archive> <name:tag>

`docker load` uses the tag written in the archive, which is the same for every
build. On a daemon that several CI jobs share, a second job can move that tag
between the first job's load and its tests. So change the tag before loading.
"""
import io
import json
import subprocess
import sys
import tarfile


def main():
    archive, tag = sys.argv[1:]
    load = subprocess.Popen(["docker", "load"], stdin=subprocess.PIPE)
    found = False
    with tarfile.open(archive, "r|*") as src, \
            tarfile.open(fileobj=load.stdin, mode="w|") as dst:
        for member in src:
            if member.name == "repositories":  # the tag again, in the old format
                continue
            data = src.extractfile(member) if member.isreg() else None
            if member.name == "manifest.json":
                (image,) = json.load(data)
                image["RepoTags"] = [tag]
                raw = json.dumps([image]).encode()
                member.size = len(raw)
                data = io.BytesIO(raw)
                found = True
            dst.addfile(member, data)
    load.stdin.close()
    if load.wait() != 0 or not found:
        sys.exit(f"failed to load {archive} as {tag}")


if __name__ == "__main__":
    main()
