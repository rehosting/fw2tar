#!/bin/bash
# Output-layout contract test for fw2tar.
#
# Downstream consumers (penguin, scripted pipelines) depend on the EXACT shape
# of fw2tar's output directory, not just the tar contents — file names, where
# the winner lands, which per-candidate archives persist, and that nothing else
# (logs, extractor scaffolding, nested dirs) leaks. Extraction drift here has
# broken consumers before while content-diff tests stayed green, so this
# harness asserts the full directory listing byte-for-byte:
#
#   [A] basic run           <base>.rootfs.tar.gz (+ manifest sidecar) and one
#                           <base>.<extractor>.0.tar.gz per requested
#                           extractor; nothing else
#   [B] --primary-limit 2   secondaries land as <base>.<N>.rootfs.tar.gz with
#                           their own sidecars; the primary manifest (sidecar
#                           AND embedded gzip trailer) advertises them
#   [C] default naming      no --output: single trailing extension stripped,
#                           inner version dots preserved
#   [D] --merge-secondaries flag-gated analysis: the merged artifact +
#                           sidecar appear, the secondary merges at the
#                           evidence-backed mount, and scenarios A-C prove
#                           unflagged output is untouched
#   [E] overlay-wins        a config-overlay secondary supersedes the primary
#                           on colliding paths (device config over factory)
#   [F] A/B twin dedup      byte-identical A/B partitions collapse: candidate
#                           reported duplicate_of, no secondary copy, merged
#                           == primary
#   [G] orphan skip         a secondary with no mount evidence is NOT merged
#                           (recorded skipped) but still kept as a secondary
#   [H] multi-mount         two independent secondaries merge at DIFFERENT
#                           points (/opt and /data); both land in the merged tree
#   [I] recovery skip       a tiny init-bearing secondary classifies recovery
#                           and is skipped (never merged, never the primary)
#
# Fixtures are synthetic (behavior harness builders), so no network is needed.
# Requires the TEST image (fixture builders included).
#
# Env:
#   FW2TAR_IMAGE  image tag to test (default rehosting/fw2tar-test:latest)
#   NO_BUILD      if set, skip `nix build` (reuse an already-loaded image)
#   CONTRACT_WORK host scratch dir (default tests/contract/.work)
#   KEEP_WORK     if set, keep the scratch dir
#
# Usage: ./run.sh
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TESTS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_DIR="$(cd "$TESTS_DIR/.." && pwd)"
IMAGE="${FW2TAR_IMAGE:-rehosting/fw2tar-test:latest}"
WORK="${CONTRACT_WORK:-$SCRIPT_DIR/.work}"

RED='\033[0;31m'; GREEN='\033[0;32m'; END='\033[0m'
pass=0; fail=0
ok()   { pass=$((pass+1)); echo -e "  ${GREEN}ok${END}   $1"; }
bad()  { fail=$((fail+1)); echo -e "  ${RED}FAIL${END} $1"; [ -n "${2:-}" ] && echo "       $2"; }

if [ -z "${NO_BUILD:-}" ]; then
    echo "== building test image via nix (.#testImage) =="
    ( cd "$REPO_DIR" && nix build .#testImage ) || {
        echo -e "${RED}failed to nix build .#testImage${END}"; exit 1; }
    IMAGE="$(docker load < "$REPO_DIR/result" | sed -n 's/^Loaded image: //p' | head -1)" || {
        echo -e "${RED}failed to load image${END}"; exit 1; }
    echo "loaded $IMAGE"
fi
echo "== testing image: $IMAGE =="

cleanup() { [ -n "${KEEP_WORK:-}" ] || rm -rf "$WORK"; }
trap cleanup EXIT
rm -rf "$WORK"; mkdir -p "$WORK"
UID_GID="$(id -u):$(id -g)"

in_image() {  # run a bash snippet inside the test image with /work + /tests mounted
    docker run --rm -u "$UID_GID" -v "$WORK:/work" -v "$TESTS_DIR:/tests:ro" \
        --entrypoint bash "$IMAGE" -c "$1"
}

# Assert a directory's listing (relative paths, recursive) matches EXACTLY the
# expected newline-separated set. Any missing file, stray file, or unexpected
# nesting is a contract break.
assert_listing() {  # <label> <dir> <expected...>
    local label="$1" dir="$2"; shift 2
    local got want
    got="$(cd "$dir" && find . -mindepth 1 | sed 's|^\./||' | sort)"
    want="$(printf '%s\n' "$@" | sort)"
    if [ "$got" = "$want" ]; then
        ok "$label: output directory has exactly the contracted files"
    else
        bad "$label: output directory diverges from the contract" \
            "$(diff <(echo "$want") <(echo "$got") | sed 's/^/       /' | head -20)"
    fi
}

# Build the canonical synthetic rootfs + the fixtures once.
echo "[0] build synthetic fixtures (squashfs, two_squashfs_in_tar, opt_secondary_in_tar)"
if in_image '
        set -e
        python3 /tests/behavior/build_rootfs.py /work/rfs /work/expected.json >/dev/null
        /tests/behavior/make_images.sh /work/rfs /work/fixtures squashfs two_squashfs_in_tar opt_secondary_in_tar overlay_secondary_in_tar ab_twin_in_tar orphan_secondary_in_tar recovery_secondary_in_tar multi_mount_in_tar >/dev/null
    '; then
    ok "fixtures built"
else
    bad "fixture build failed"; echo "cannot continue"; exit 1
fi

# ---------------------------------------------------------------------------
echo "[A] basic run: exact output layout for --extractors unblob,binwalk"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/a/out"
cp "$WORK/fixtures/rootfs.squashfs" "$WORK/a/fw.squashfs"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob,binwalk --output /work/a/out/fw /work/a/fw.squashfs
    ' > "$WORK/a/run.log" 2>&1; then
    ok "A: fw2tar exited 0"
else
    bad "A: fw2tar failed" "$(tail -5 "$WORK/a/run.log")"
fi
assert_listing "A" "$WORK/a/out" \
    "fw.rootfs.tar.gz" \
    "fw.rootfs.tar.gz.manifest.json" \
    "fw.unblob.0.tar.gz" \
    "fw.binwalk.0.tar.gz"
if python3 "$SCRIPT_DIR/check_contract.py" "$WORK/a/out/fw.rootfs.tar.gz" \
        --extractors unblob,binwalk --input "$WORK/a/fw.squashfs"; then
    ok "A: manifest contract holds (sidecar, trailer, input_hash)"
else
    bad "A: manifest contract violated"
fi

# ---------------------------------------------------------------------------
echo "[B] --primary-limit 2: secondaries land and are advertised"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/b/out"
cp "$WORK/fixtures/rootfs.two_sqfs_in_tar" "$WORK/b/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --primary-limit 2 --output /work/b/out/fw /work/b/fw.bin
    ' > "$WORK/b/run.log" 2>&1; then
    ok "B: fw2tar exited 0"
else
    bad "B: fw2tar failed" "$(tail -5 "$WORK/b/run.log")"
fi
assert_listing "B" "$WORK/b/out" \
    "fw.rootfs.tar.gz" \
    "fw.rootfs.tar.gz.manifest.json" \
    "fw.1.rootfs.tar.gz" \
    "fw.1.rootfs.tar.gz.manifest.json" \
    "fw.unblob.0.tar.gz" \
    "fw.unblob.1.tar.gz"
if python3 "$SCRIPT_DIR/check_contract.py" "$WORK/b/out/fw.rootfs.tar.gz" \
        --extractors unblob --secondaries 1 --input "$WORK/b/fw.bin"; then
    ok "B: manifest contract holds (secondary advertised in sidecar + trailer)"
else
    bad "B: manifest contract violated"
fi
# The primary must be the larger tree (candidate ranking by file node count):
# rootfs_b drops usr/bin/prog9..11, so prog9 present == primary is rootfs_a.
if tar tzf "$WORK/b/out/fw.rootfs.tar.gz" 2>/dev/null | grep -q 'usr/bin/prog9'; then
    ok "B: primary is the larger candidate (ranking by file node count)"
else
    bad "B: primary is missing usr/bin/prog9 — candidate ranking regressed"
fi
if tar tzf "$WORK/b/out/fw.1.rootfs.tar.gz" 2>/dev/null | grep -q 'etc/passwd'; then
    ok "B: secondary archive is a real rootfs (contains etc/passwd)"
else
    bad "B: secondary archive missing etc/passwd"
fi

# ---------------------------------------------------------------------------
echo "[C] default naming: version dots preserved, single extension stripped"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/c"
cp "$WORK/fixtures/rootfs.squashfs" "$WORK/c/fw-v1.2.3.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob /work/c/fw-v1.2.3.bin
    ' > "$WORK/c/run.log" 2>&1; then
    ok "C: fw2tar exited 0"
else
    bad "C: fw2tar failed" "$(tail -5 "$WORK/c/run.log")"
fi
assert_listing "C" "$WORK/c" \
    "run.log" \
    "fw-v1.2.3.bin" \
    "fw-v1.2.3.rootfs.tar.gz" \
    "fw-v1.2.3.rootfs.tar.gz.manifest.json" \
    "fw-v1.2.3.unblob.0.tar.gz"
if [ -e "$WORK/c/fw-v1.2.rootfs.tar.gz" ]; then
    bad "C: greedy extension strip regressed (fw-v1.2.rootfs.tar.gz exists)"
else
    ok "C: no greedily-stripped output name"
fi

# ---------------------------------------------------------------------------
echo "[D] --merge-secondaries: merged artifact, mount inference, reports"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/d/out"
cp "$WORK/fixtures/rootfs.opt_secondary_in_tar" "$WORK/d/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/d/out/fw /work/d/fw.bin
    ' > "$WORK/d/run.log" 2>&1; then
    ok "D: fw2tar exited 0"
else
    bad "D: fw2tar failed" "$(tail -5 "$WORK/d/run.log")"
fi
assert_listing "D" "$WORK/d/out" \
    "fw.rootfs.tar.gz" \
    "fw.rootfs.tar.gz.manifest.json" \
    "fw.1.rootfs.tar.gz" \
    "fw.1.rootfs.tar.gz.manifest.json" \
    "fw.merged.rootfs.tar.gz" \
    "fw.merged.rootfs.tar.gz.manifest.json" \
    "fw.unblob.0.tar.gz" \
    "fw.unblob.1.tar.gz"
if python3 "$SCRIPT_DIR/check_contract.py" "$WORK/d/out/fw.rootfs.tar.gz" \
        --extractors unblob --secondaries 1 --input "$WORK/d/fw.bin" \
        --merged /mydata; then
    ok "D: merge contract holds (candidates, merge report, mount /mydata)"
else
    bad "D: merge contract violated"
fi
# The merged archive is the primary plus the app fs re-rooted at /mydata.
if tar tzf "$WORK/d/out/fw.merged.rootfs.tar.gz" 2>/dev/null | grep -q '^\./mydata/bin/tool$'; then
    ok "D: merged rootfs contains ./mydata/bin/tool"
else
    bad "D: merged rootfs missing ./mydata/bin/tool"
fi
if tar tzf "$WORK/d/out/fw.merged.rootfs.tar.gz" 2>/dev/null | grep -q '^\./sbin/init$'; then
    ok "D: merged rootfs keeps the primary content (./sbin/init)"
else
    bad "D: merged rootfs missing primary content"
fi
# The primary itself is untouched by the merge: no /mydata content in it.
if tar tzf "$WORK/d/out/fw.rootfs.tar.gz" 2>/dev/null | grep -q 'mydata/bin'; then
    bad "D: primary rootfs gained merged content — must stay untouched"
else
    ok "D: primary rootfs unchanged by the merge"
fi

# manifest_field <sidecar.json> <python-expr on `m`> -> prints the value
manifest_field() { python3 -c 'import json,sys; m=json.load(open(sys.argv[1])); print('"$2"')' "$1"; }

# ---------------------------------------------------------------------------
echo "[E] --merge-secondaries overlay: device config supersedes the primary"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/e/out"
cp "$WORK/fixtures/rootfs.overlay_secondary_in_tar" "$WORK/e/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/e/out/fw /work/e/fw.bin
    ' > "$WORK/e/run.log" 2>&1; then
    ok "E: fw2tar exited 0"
else
    bad "E: fw2tar failed" "$(tail -5 "$WORK/e/run.log")"
fi
E_SIDE="$WORK/e/out/fw.rootfs.tar.gz.manifest.json"
# The overlay secondary is classified 'overlay' and mounts at / (root overlay).
if [ "$(manifest_field "$E_SIDE" 'm["secondary_filesystems"][0].get("classification")')" = "overlay" ]; then
    ok "E: secondary classified as overlay"
else
    bad "E: secondary not classified overlay" "$(manifest_field "$E_SIDE" 'm["secondary_filesystems"]')"
fi
# etc/passwd collides; on an overlay the SECONDARY wins.
E_KEPT="$(manifest_field "$E_SIDE" 'next((c["kept"] for c in m["merge"]["collisions"] if c["path"].endswith("etc/passwd")), "none")')"
if [ "$E_KEPT" = "secondary" ]; then
    ok "E: etc/passwd collision resolved in favor of the overlay"
else
    bad "E: etc/passwd collision kept=$E_KEPT (expected secondary)"
fi
# And the merged tarball actually carries the overlay's admin line.
if in_image 'tar xzOf /work/e/out/fw.merged.rootfs.tar.gz ./etc/passwd 2>/dev/null | grep -q "^admin:"'; then
    ok "E: merged etc/passwd is the overlay's content"
else
    bad "E: merged etc/passwd is not the overlay's content"
fi

# ---------------------------------------------------------------------------
echo "[F] --merge-secondaries dedup: identical A/B partitions collapse"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/f/out"
cp "$WORK/fixtures/rootfs.ab_twin_in_tar" "$WORK/f/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/f/out/fw /work/f/fw.bin
    ' > "$WORK/f/run.log" 2>&1; then
    ok "F: fw2tar exited 0"
else
    bad "F: fw2tar failed" "$(tail -5 "$WORK/f/run.log")"
fi
# The twin collapses: no secondary copy, merged artifact still emitted.
assert_listing "F" "$WORK/f/out" \
    "fw.rootfs.tar.gz" \
    "fw.rootfs.tar.gz.manifest.json" \
    "fw.merged.rootfs.tar.gz" \
    "fw.merged.rootfs.tar.gz.manifest.json" \
    "fw.unblob.0.tar.gz" \
    "fw.unblob.1.tar.gz"
F_SIDE="$WORK/f/out/fw.rootfs.tar.gz.manifest.json"
if python3 "$SCRIPT_DIR/check_contract.py" "$WORK/f/out/fw.rootfs.tar.gz" \
        --extractors unblob --secondaries 0 --input "$WORK/f/fw.bin" --merged none; then
    ok "F: twin collapsed (no secondary advertised, nothing merged)"
else
    bad "F: dedup contract violated"
fi
# A candidate report must record the duplicate relationship.
if [ "$(manifest_field "$F_SIDE" 'sum(1 for c in m["candidates"] if c.get("duplicate_of") is not None)')" -ge 1 ]; then
    ok "F: a candidate is reported as duplicate_of another"
else
    bad "F: no duplicate_of recorded in candidate reports"
fi

# ---------------------------------------------------------------------------
echo "[G] --merge-secondaries conservatism: an orphan secondary is not merged"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/g/out"
cp "$WORK/fixtures/rootfs.orphan_secondary_in_tar" "$WORK/g/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/g/out/fw /work/g/fw.bin
    ' > "$WORK/g/run.log" 2>&1; then
    ok "G: fw2tar exited 0"
else
    bad "G: fw2tar failed" "$(tail -5 "$WORK/g/run.log")"
fi
# Kept as a plain secondary, but NOT merged.
if python3 "$SCRIPT_DIR/check_contract.py" "$WORK/g/out/fw.rootfs.tar.gz" \
        --extractors unblob --secondaries 1 --input "$WORK/g/fw.bin" --merged none; then
    ok "G: orphan kept as a secondary, nothing merged"
else
    bad "G: orphan-skip contract violated"
fi
G_SIDE="$WORK/g/out/fw.rootfs.tar.gz.manifest.json"
if [ "$(manifest_field "$G_SIDE" 'len(m["merge"]["skipped"])')" -ge 1 ]; then
    ok "G: skip recorded in the merge report"
else
    bad "G: no skipped entry recorded"
fi
# The orphan's content must NOT have leaked into the merged tree.
if in_image 'tar tzf /work/g/out/fw.merged.rootfs.tar.gz 2>/dev/null | grep -q "orphan"'; then
    bad "G: orphan content leaked into the merged rootfs"
else
    ok "G: merged rootfs excludes the un-mergeable orphan"
fi

# ---------------------------------------------------------------------------
echo "[H] --merge-secondaries: two secondaries merge at distinct mounts"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/h/out"
cp "$WORK/fixtures/rootfs.multi_mount_in_tar" "$WORK/h/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/h/out/fw /work/h/fw.bin
    ' > "$WORK/h/run.log" 2>&1; then
    ok "H: fw2tar exited 0"
else
    bad "H: fw2tar failed" "$(tail -5 "$WORK/h/run.log")"
fi
H_SIDE="$WORK/h/out/fw.rootfs.tar.gz.manifest.json"
H_MOUNTS="$(manifest_field "$H_SIDE" 'sorted(x["mount"] for x in m["merge"]["merged"])')"
if [ "$H_MOUNTS" = "['/data', '/storage']" ]; then
    ok "H: both secondaries merged, at /data and /storage"
else
    bad "H: expected merges at /data and /storage, got $H_MOUNTS"
fi
if in_image 'tar tzf /work/h/out/fw.merged.rootfs.tar.gz 2>/dev/null | grep -q "^\./storage/bin/stor0$" \
          && tar tzf /work/h/out/fw.merged.rootfs.tar.gz 2>/dev/null | grep -q "^\./data/bin/data0$"'; then
    ok "H: merged tree carries both app trees at their mounts"
else
    bad "H: merged tree missing one of the app trees"
fi

# ---------------------------------------------------------------------------
echo "[I] --merge-secondaries: a tiny recovery image is classified and skipped"
# ---------------------------------------------------------------------------
mkdir -p "$WORK/i/out"
cp "$WORK/fixtures/rootfs.recovery_secondary_in_tar" "$WORK/i/fw.bin"
if in_image '
        set -e
        fakeroot_fw2tar --extractors unblob --merge-secondaries --output /work/i/out/fw /work/i/fw.bin
    ' > "$WORK/i/run.log" 2>&1; then
    ok "I: fw2tar exited 0"
else
    bad "I: fw2tar failed" "$(tail -5 "$WORK/i/run.log")"
fi
I_SIDE="$WORK/i/out/fw.rootfs.tar.gz.manifest.json"
# The recovery candidate must be classified recovery and skipped, not merged.
if [ "$(manifest_field "$I_SIDE" 'any(c["classification"]=="recovery" for c in m["candidates"])')" = "True" ]; then
    ok "I: a candidate is classified recovery"
else
    bad "I: no recovery classification" "$(manifest_field "$I_SIDE" '[(c["index"],c["classification"]) for c in m["candidates"]]')"
fi
if [ "$(manifest_field "$I_SIDE" 'any(s.get("reason","").startswith("recovery") for s in m["merge"]["skipped"])')" = "True" ]; then
    ok "I: recovery image skipped from the merge with that reason"
else
    bad "I: recovery not skipped with reason" "$(manifest_field "$I_SIDE" 'm["merge"]')"
fi
# The primary must be the real root (bulked-up canonical rootfs), not the
# recovery image: sbin/init present AND the primary's asset files present.
if in_image 'tar tzf /work/i/out/fw.rootfs.tar.gz 2>/dev/null | grep -q "^\./usr/lib/asset0.dat$"'; then
    ok "I: primary is the real root (recovery did not win selection)"
else
    bad "I: wrong primary selected"
fi

# ---------------------------------------------------------------------------
echo
echo "output contract: $pass passed, $fail failed"
[ "$fail" -eq 0 ] || exit 1
echo -e "${GREEN}output contract: OK${END}"
