#!/usr/bin/env python3
"""Check what `--filesystems` and `--layout` left, for section [D] of run.sh.

  list <dir>     checks the list, and writes layout.json from its suggestions plus
                 other.json, which names a filesystem that is not in the image
  merged <dir>   checks the archives that were built from layout.json
"""
import hashlib
import json
import sys
import tarfile
from pathlib import Path

from check_contract import read_trailer_manifest


def read(archive: Path) -> dict:
    """{name: (type, mode, uid, gid, link, content hash)}, in the order of the archive."""
    with tarfile.open(archive) as tar:
        return {m.name: (m.type, m.mode, m.uid, m.gid, m.linkname,
                         hashlib.sha256(tar.extractfile(m).read()).hexdigest() if m.isfile() else "")
                for m in tar}


def by_content(fs: dict) -> dict:
    return {key: fs[key] for key in ("sha256", "type", "offset", "path")}


def check_list(work: Path) -> None:
    index = json.loads((work / "out/fw.filesystems/filesystems.json").read_text())
    root, opt, data = index["filesystems"]
    assert index["root"] == root["id"]
    assert [fs["type"] for fs in index["filesystems"]] == ["squashfs", "squashfs", "jffs2"]
    assert root["offset"] == 0 < opt["offset"] < data["offset"]
    places = [(fs["suggestions"][0]["at"], fs["suggestions"][0]["confident"]) for fs in (opt, data)]
    assert places == [("/opt", True), ("/mnt/data", True)], places
    assert (opt["writable"], data["writable"]) == (False, True)
    assert read(work / "plain/fw.rootfs.tar.gz") == read(work / "out/fw.rootfs.tar.gz")

    layout = {"version": 1, "extractor": "unblob", "root": by_content(root), "mounts": [
        {"at": "/data", "filesystem": by_content(data)},  # a link to /mnt/data
        {"at": "/out/opt", "filesystem": by_content(opt)}]}
    (work / "layout.json").write_text(json.dumps(layout))
    layout["mounts"][0]["filesystem"]["sha256"] = "0" * 64
    (work / "other.json").write_text(json.dumps(layout))

    a, b = json.loads((work / "ab/fw.filesystems/filesystems.json").read_text())["filesystems"]
    copy = (a.get("other_system") or b.get("other_system"))
    assert copy["copy_of_root"] and copy["changed"] + copy["only_here"] + copy["only_in_root"] <= 2
    assert not a.get("suggestions") and not b.get("suggestions")


def check_merged(work: Path) -> None:
    root = read(work / "plain/fw.rootfs.tar.gz")
    merged = read(work / "merged/fw.rootfs.tar.gz")
    again = read(work / "again/fw.rootfs.tar.gz")
    assert list(merged.items()) == list(again.items()), "a replay gives another archive"
    # The link that tries to leave the root leads to /work/outside in it.
    added = {"./work", "./work/outside", "./work/outside/opt", "./work/outside/opt/service",
             "./work/outside/opt/lib", "./work/outside/opt/lib/one.so",
             "./work/outside/opt/lib/two.so", "./mnt/data/settings", "./mnt/data/evil"}
    assert set(merged) - set(root) == added, set(merged) ^ set(root) ^ added
    assert all(merged[name] == root[name] for name in root if name != "./mnt/data")
    alone = read(work / "out/fw.filesystems/fs2.tar.gz")
    for name in ("service", "lib/one.so"):
        assert merged[f"./work/outside/opt/{name}"] == alone[f"./{name}"]
    _, mode, uid, gid, *_ = merged["./work/outside/opt/service"]
    assert (mode & 0o7777, uid, gid) == (0o4750, 12, 34)
    assert merged["./mnt/data/evil"][4] == "/etc/passwd"

    archive = work / "merged/fw.rootfs.tar.gz"
    manifest = json.loads(archive.with_name(archive.name + ".manifest.json").read_text())
    assert read_trailer_manifest(archive) == manifest
    mounts = [(m["at"], m["type"], m["writable"]) for m in manifest["mounts"]]
    assert mounts == [("/mnt/data", "jffs2", True), ("/work/outside/opt", "squashfs", False)], mounts
    plan = json.loads((work / "plan.json").read_text())
    assert [m["hides"] for m in plan["mounts"]] == [0, 0]
    refused = (work / "refused.log").read_text()
    assert "/data: jffs2 at" in refused and "is not in this image" in refused, refused
    assert "/out/opt:" not in refused, refused


if __name__ == "__main__":
    {"list": check_list, "merged": check_merged}[sys.argv[1]](Path(sys.argv[2]))
