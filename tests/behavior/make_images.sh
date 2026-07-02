#!/bin/bash
# Build synthetic filesystem images from the canonical rootfs, unprivileged.
#
# Usage: make_images.sh <rootfs_dir> <out_dir> [fstype ...]
#   fstype defaults to all supported types.
#
# Each tool here populates an image directly from a directory tree without
# mounting or root, preserving the source mode bits where the filesystem can.
# Types map 1:1 onto an unblob filesystem handler (see tests/BEHAVIOR.md).
set -eu

ROOT="${1:?rootfs dir required}"
OUT="${2:?output dir required}"
shift 2
TYPES=("$@")
if [ ${#TYPES[@]} -eq 0 ]; then
    TYPES=(ext2 ext3 ext4 squashfs cramfs jffs2 ubifs iso9660 fat romfs yaffs cpio tar zip)
fi

mkdir -p "$OUT"
TMP="$OUT/.tmp"; mkdir -p "$TMP"

build_extfs() {  # $1 = ext2|ext3|ext4
    local t="$1"
    rm -f "$OUT/rootfs.$t"
    mke2fs -q -F -t "$t" -b 1024 -d "$ROOT" "$OUT/rootfs.$t" 16384
    echo "built $OUT/rootfs.$t"
}

build_squashfs() {
    rm -f "$OUT/rootfs.squashfs"
    # keep source perms/owners (do NOT use -all-root)
    mksquashfs "$ROOT" "$OUT/rootfs.squashfs" -noappend -no-progress >/dev/null
    echo "built $OUT/rootfs.squashfs"
}

build_cramfs() {
    rm -f "$OUT/rootfs.cramfs"
    # Host-endian (little-endian) only. Big-endian (issue #5) needs a cross-endian
    # builder and is tracked as a known gap.
    mkfs.cramfs "$ROOT" "$OUT/rootfs.cramfs" 2>/dev/null
    echo "built $OUT/rootfs.cramfs"
}

build_jffs2() {
    rm -f "$OUT/rootfs.jffs2"
    # little-endian, 128KiB eraseblock, padded so the carver sees a full image.
    mkfs.jffs2 -r "$ROOT" -o "$OUT/rootfs.jffs2" -l -e 0x20000 -p >/dev/null 2>&1
    echo "built $OUT/rootfs.jffs2"
}

build_ubifs() {
    rm -f "$OUT/rootfs.ubifs"
    # min I/O 2048, PEB 128KiB => LEB 129024, then wrap in a UBI image via ubinize.
    mkfs.ubifs -r "$ROOT" -m 2048 -e 0x1f800 -c 2047 -o "$TMP/ubifs.img" >/dev/null 2>&1
    cat >"$TMP/ubinize.cfg" <<EOF
[rootfs]
mode=ubi
image=$TMP/ubifs.img
vol_id=0
vol_type=dynamic
vol_name=rootfs
vol_flags=autoresize
EOF
    ubinize -o "$OUT/rootfs.ubifs" -m 2048 -p 0x20000 "$TMP/ubinize.cfg" >/dev/null 2>&1
    echo "built $OUT/rootfs.ubifs"
}

build_iso9660() {
    rm -f "$OUT/rootfs.iso"
    # -R = Rock Ridge: carries unix modes, ownership and symlinks on iso9660.
    genisoimage -R -quiet -o "$OUT/rootfs.iso" "$ROOT"
    echo "built $OUT/rootfs.iso"
}

build_romfs() {
    rm -f "$OUT/rootfs.romfs"
    # romfs is read-only and stores only file type + the executable bit, not full
    # rwx modes — this characterizes that limitation.
    genromfs -d "$ROOT" -f "$OUT/rootfs.romfs"
    echo "built $OUT/rootfs.romfs"
}

build_yaffs() {
    if ! command -v mkyaffs2image >/dev/null 2>&1; then
        echo "skip yaffs: mkyaffs2image not available in this image"
        return 0
    fi
    rm -f "$OUT/rootfs.yaffs2"
    mkyaffs2image "$ROOT" "$OUT/rootfs.yaffs2" >/dev/null 2>&1
    echo "built $OUT/rootfs.yaffs2"
}

build_cpio() {
    rm -f "$OUT/rootfs.cpio"
    # newc format carries unix modes, special bits and symlinks.
    ( cd "$ROOT" && find . -mindepth 1 -print0 | LC_ALL=C sort -z \
        | cpio --null -o -H newc --quiet ) >"$OUT/rootfs.cpio"
    echo "built $OUT/rootfs.cpio"
}

build_tar() {
    rm -f "$OUT/rootfs.tar"
    # tar preserves modes, special bits and symlinks.
    tar --numeric-owner -C "$ROOT" -cf "$OUT/rootfs.tar" .
    echo "built $OUT/rootfs.tar"
}

build_zip() {
    rm -f "$OUT/rootfs.zip"
    # zip stores unix modes (external attrs) and symlinks (-y); whether they
    # survive depends on the extractor (unblob uses 7z for zip).
    ( cd "$ROOT" && zip -qry -X "$OUT/rootfs.zip" . )
    echo "built $OUT/rootfs.zip"
}

build_fat() {
    rm -f "$OUT/rootfs.fat"
    # FAT has no unix permissions or symlinks; this characterizes the *limitation*.
    # mcopy can't follow symlinks, so copy only the real files/dirs.
    truncate -s 16M "$OUT/rootfs.fat"
    mkfs.vfat -F 16 "$OUT/rootfs.fat" >/dev/null
    ( cd "$ROOT" && mcopy -s -i "$OUT/rootfs.fat" -- * :: ) >/dev/null 2>&1 || true
    echo "built $OUT/rootfs.fat"
}

# --- nested fixtures: a real filesystem carried INSIDE another container ---
# These mirror how firmware actually ships (a rootfs image embedded in a boot
# filesystem / disk image) and exercise fw2tar's job of recursing through the
# outer layer, selecting the inner Linux rootfs, and emitting it cleanly without
# the extractor's nesting scaffolding.

build_squashfs_in_ext4() {  # inner squashfs, wrapped in an outer ext4
    rm -f "$OUT/rootfs.sqfs_in_ext4"
    local stage="$TMP/sqfs_in_ext4"
    rm -rf "$stage"; mkdir -p "$stage"
    mksquashfs "$ROOT" "$stage/rootfs.squashfs" -noappend -no-progress >/dev/null
    mke2fs -q -F -t ext4 -b 1024 -d "$stage" "$OUT/rootfs.sqfs_in_ext4" 16384
    echo "built $OUT/rootfs.sqfs_in_ext4"
}

build_two_squashfs_in_tar() {  # TWO inner squashfs rootfs, wrapped in an outer tar
    # Exercises --primary-limit > 1: firmware that splits its rootfs across
    # several filesystem images (e.g. a main image plus an /opt image). The
    # second tree drops a few executables so the candidate ranking (file node
    # count) is deterministic: rootfs_a wins as primary, rootfs_b is the
    # secondary. Used by tests/contract/run.sh, not the behavior matrix.
    rm -f "$OUT/rootfs.two_sqfs_in_tar"
    local stage="$TMP/two_sqfs_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"
    mksquashfs "$ROOT" "$stage/rootfs_a.squashfs" -noappend -no-progress >/dev/null
    local root_b="$TMP/two_sqfs_root_b"
    rm -rf "$root_b"
    cp -a "$ROOT" "$root_b"
    rm -f "$root_b"/usr/bin/prog9 "$root_b"/usr/bin/prog10 "$root_b"/usr/bin/prog11
    mksquashfs "$root_b" "$stage/rootfs_b.squashfs" -noappend -no-progress >/dev/null
    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.two_sqfs_in_tar" .
    echo "built $OUT/rootfs.two_sqfs_in_tar"
}

build_opt_secondary_in_tar() {  # primary rootfs + an app-fs secondary, in a tar
    # Exercises --merge-secondaries mount inference: the primary carries three
    # independent pieces of evidence that the secondary mounts at /mydata —
    # an fstab declaration, an empty /mydata dir, and a dangling symlink into
    # it — and the secondary is an app-shaped tree (bin/lib/etc, >=10
    # executables so find_linux_filesystems accepts it, but no init/libc so it
    # can never outrank the primary). Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.opt_secondary_in_tar"
    local stage="$TMP/opt_secondary_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"

    local prim="$TMP/opt_secondary_primary"
    rm -rf "$prim"
    cp -a "$ROOT" "$prim"
    mkdir -p "$prim/mydata"
    printf '/dev/mtdblock5 /mydata jffs2 defaults 0 0\n' >> "$prim/etc/fstab"
    ln -sf /mydata/bin/tool "$prim/usr/bin/tool"
    mksquashfs "$prim" "$stage/rootfs_primary.squashfs" -noappend -no-progress >/dev/null

    local sec="$TMP/opt_secondary_appfs"
    rm -rf "$sec"; mkdir -p "$sec/bin" "$sec/etc" "$sec/lib"
    printf 'key=value\n' > "$sec/etc/app.conf"
    printf '\x7fELF libapp\n' > "$sec/lib/libapp.so"
    for i in $(seq 0 10); do
        printf '#!/bin/sh\necho app%s\n' "$i" > "$sec/bin/app$i"
        chmod 0755 "$sec/bin/app$i"
    done
    printf '\x7fELF tool\n' > "$sec/bin/tool"
    chmod 0755 "$sec/bin/tool"
    mksquashfs "$sec" "$stage/appfs.squashfs" -noappend -no-progress >/dev/null

    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.opt_secondary_in_tar" .
    echo "built $OUT/rootfs.opt_secondary_in_tar"
}

build_overlay_secondary_in_tar() {  # primary rootfs + a config-overlay secondary
    # Exercises --merge-secondaries overlay semantics: the secondary is a
    # config partition (etc/var-shaped, config-heavy, no init/libc) whose
    # files overlay the root — on collision the OVERLAY side must win
    # (device-written config supersedes factory defaults). To pass
    # find_linux_filesystems it still needs >=10 executables and >=3 key
    # markers, so it carries a bin/ of small config scripts; overlay
    # classification requires exec*10 < config_files, so it also carries a
    # large etc/config tree. Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.overlay_secondary_in_tar"
    local stage="$TMP/overlay_secondary_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"

    # Primary references config-partition tools via symlinks that only resolve
    # once the overlay is present — the dangling-reference evidence that lifts a
    # root overlay over the merge threshold (structural fit alone is deliberately
    # below it).
    local prim="$TMP/overlay_primary"
    rm -rf "$prim"; cp -a "$ROOT" "$prim"
    for i in 0 1 2; do
        ln -sf "/usr/sbin/cfg$i" "$prim/sbin/uci-cfg$i"
    done
    mksquashfs "$prim" "$stage/rootfs_primary.squashfs" -noappend -no-progress >/dev/null

    local sec="$TMP/overlay_sec_root"
    rm -rf "$sec"; mkdir -p "$sec/etc/config" "$sec/var/state" "$sec/usr/sbin"
    # The collision: same path as the primary's etc/passwd, different content
    # AND mode — the merged tree must carry THIS one.
    printf 'root:x:0:0:root:/root:/bin/ash\nadmin:x:1000:1000::/:/bin/ash\n' > "$sec/etc/passwd"
    chmod 0600 "$sec/etc/passwd"
    for i in $(seq 0 119); do
        printf 'option value_%s\n' "$i" > "$sec/etc/config/setting$i.conf"
    done
    printf 'state=1\n' > "$sec/var/state/current"
    # Executables live under usr/ (an overlay-shaped top level) so the tree
    # both clears find_linux_filesystems' >=10-exec bar and stays >=80%
    # overlay-shaped for classification.
    for i in $(seq 0 10); do
        printf '#!/bin/sh\nuci get %s\n' "$i" > "$sec/usr/sbin/cfg$i"
        chmod 0755 "$sec/usr/sbin/cfg$i"
    done
    mksquashfs "$sec" "$stage/config.squashfs" -noappend -no-progress >/dev/null

    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.overlay_secondary_in_tar" .
    echo "built $OUT/rootfs.overlay_secondary_in_tar"
}

build_ab_twin_in_tar() {  # the SAME rootfs twice (A/B update partitions)
    # Exercises --merge-secondaries dedup: two byte-identical root
    # filesystems, as A/B-update devices ship. The twin must collapse
    # (duplicate_of in the candidate reports, no secondary copy on disk) and
    # the merged tree must equal the primary's. Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.ab_twin_in_tar"
    local stage="$TMP/ab_twin_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"
    mksquashfs "$ROOT" "$stage/rootfs_a.squashfs" -noappend -no-progress >/dev/null
    cp "$stage/rootfs_a.squashfs" "$stage/rootfs_b.squashfs"
    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.ab_twin_in_tar" .
    echo "built $OUT/rootfs.ab_twin_in_tar"
}

build_orphan_secondary_in_tar() {  # a secondary with NO mount evidence
    # Exercises --merge-secondaries conservatism: an app-shaped secondary the
    # primary never references (no fstab line, no matching empty dir, no
    # dangling symlinks into it). Mount inference must stay below the
    # confidence threshold, the merge must SKIP it (recorded with a
    # best-guess mount), and it still lands as a plain .1.rootfs.tar.gz
    # secondary. Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.orphan_secondary_in_tar"
    local stage="$TMP/orphan_secondary_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"

    mksquashfs "$ROOT" "$stage/rootfs_primary.squashfs" -noappend -no-progress >/dev/null

    local sec="$TMP/orphan_sec_root"
    rm -rf "$sec"; mkdir -p "$sec/bin" "$sec/etc" "$sec/lib"
    printf 'unreferenced\n' > "$sec/etc/orphan.conf"
    printf '\x7fELF liborphan\n' > "$sec/lib/liborphan.so"
    for i in $(seq 0 10); do
        printf '\x7fELF orphan%s\n' "$i" > "$sec/bin/orphan$i"
        chmod 0755 "$sec/bin/orphan$i"
    done
    mksquashfs "$sec" "$stage/orphanfs.squashfs" -noappend -no-progress >/dev/null

    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.orphan_secondary_in_tar" .
    echo "built $OUT/rootfs.orphan_secondary_in_tar"
}

build_recovery_secondary_in_tar() {  # primary + a tiny init-bearing recovery fs
    # Exercises --merge-secondaries recovery classification end to end: the
    # secondary is init-bearing (looks bootable) but tiny relative to the
    # primary, so it must classify `recovery` and be SKIPPED with that reason —
    # never merged, and never chosen as primary. Mirrors real ChromeOS/A-B
    # recovery images. Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.recovery_secondary_in_tar"
    local stage="$TMP/recovery_secondary_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"

    # Bulk the primary up well past the recovery file-count floor so it is
    # unambiguously the real root.
    local prim="$TMP/recovery_primary"
    rm -rf "$prim"; cp -a "$ROOT" "$prim"
    mkdir -p "$prim/usr/lib"
    for i in $(seq 0 79); do
        printf 'data %s\n' "$i" > "$prim/usr/lib/asset$i.dat"
    done
    mksquashfs "$prim" "$stage/rootfs_primary.squashfs" -noappend -no-progress >/dev/null

    # Tiny recovery: init + libc + a handful of executables, well under the
    # primary's file count.
    local rec="$TMP/recovery_root"
    rm -rf "$rec"; mkdir -p "$rec/bin" "$rec/etc" "$rec/lib" "$rec/sbin"
    printf '#!/bin/sh\n' > "$rec/bin/sh"; chmod 0755 "$rec/bin/sh"
    printf '\x7fELF init\n' > "$rec/sbin/init"; chmod 0755 "$rec/sbin/init"
    printf 'root:x:0:0::/:/bin/sh\n' > "$rec/etc/passwd"
    printf '\x7fELF libc\n' > "$rec/lib/libc.so.0"
    for i in $(seq 0 10); do
        printf '\x7fELF recov%s\n' "$i" > "$rec/bin/recov$i"; chmod 0755 "$rec/bin/recov$i"
    done
    mksquashfs "$rec" "$stage/recovery.squashfs" -noappend -no-progress >/dev/null

    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.recovery_secondary_in_tar" .
    echo "built $OUT/rootfs.recovery_secondary_in_tar"
}

build_multi_mount_in_tar() {  # primary + TWO app secondaries at DISTINCT mounts
    # Exercises --merge-secondaries with more than one merged secondary at
    # different points: the primary declares /storage and /data mounts (fstab)
    # as fresh empty dirs (NOT the canonical rootfs's pre-populated /opt), and
    # two independent app filesystems slot in — one at /storage, one at /data,
    # each pinned by its own dangling reference. Both merge; the merged tree
    # carries both trees at their own mounts. Used by tests/contract/run.sh.
    rm -f "$OUT/rootfs.multi_mount_in_tar"
    local stage="$TMP/multi_mount_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"

    local prim="$TMP/multi_mount_primary"
    rm -rf "$prim"; cp -a "$ROOT" "$prim"
    mkdir -p "$prim/storage" "$prim/data"
    printf '/dev/mtdblock5 /storage jffs2 defaults 0 0\n' >> "$prim/etc/fstab"
    printf '/dev/mtdblock6 /data jffs2 defaults 0 0\n' >> "$prim/etc/fstab"
    # Distinguishing dangling references so each app fs resolves at its OWN
    # mount (the two are otherwise structurally identical): the /storage app
    # provides bin/stor0, the /data app provides bin/data0.
    ln -sf /storage/bin/stor0 "$prim/usr/bin/stortool"
    ln -sf /data/bin/data0 "$prim/usr/bin/datatool"
    mksquashfs "$prim" "$stage/rootfs_primary.squashfs" -noappend -no-progress >/dev/null

    build_appfs() {  # $1=dir $2=tag
        # bin + etc + lib => 3 key-dir markers, clearing find_linux_filesystems'
        # MIN_REQUIRED so the app fs is detected as a candidate at all.
        local d="$1" tag="$2"
        rm -rf "$d"; mkdir -p "$d/bin" "$d/etc" "$d/lib"
        for i in $(seq 0 10); do
            printf '#!/bin/sh\necho %s%s\n' "$tag" "$i" > "$d/bin/${tag}$i"
            chmod 0755 "$d/bin/${tag}$i"
        done
        printf '%s=1\n' "$tag" > "$d/etc/${tag}.conf"
        printf '\x7fELF lib%s\n' "$tag" > "$d/lib/lib${tag}.so"
    }
    build_appfs "$TMP/mm_storfs" stor
    build_appfs "$TMP/mm_datafs" data
    mksquashfs "$TMP/mm_storfs" "$stage/storfs.squashfs" -noappend -no-progress >/dev/null
    mksquashfs "$TMP/mm_datafs" "$stage/datafs.squashfs" -noappend -no-progress >/dev/null

    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.multi_mount_in_tar" .
    echo "built $OUT/rootfs.multi_mount_in_tar"
}

build_ext4_in_tar() {  # inner ext4, wrapped in an outer tar
    rm -f "$OUT/rootfs.ext4_in_tar"
    local stage="$TMP/ext4_in_tar"
    rm -rf "$stage"; mkdir -p "$stage"
    mke2fs -q -F -t ext4 -b 1024 -d "$ROOT" "$stage/rootfs.ext4" 16384
    tar --numeric-owner -C "$stage" -cf "$OUT/rootfs.ext4_in_tar" .
    echo "built $OUT/rootfs.ext4_in_tar"
}

for t in "${TYPES[@]}"; do
    case "$t" in
        ext2|ext3|ext4) build_extfs "$t" ;;
        squashfs_in_ext4) build_squashfs_in_ext4 ;;
        two_squashfs_in_tar) build_two_squashfs_in_tar ;;
        opt_secondary_in_tar) build_opt_secondary_in_tar ;;
        overlay_secondary_in_tar) build_overlay_secondary_in_tar ;;
        ab_twin_in_tar) build_ab_twin_in_tar ;;
        orphan_secondary_in_tar) build_orphan_secondary_in_tar ;;
        recovery_secondary_in_tar) build_recovery_secondary_in_tar ;;
        multi_mount_in_tar) build_multi_mount_in_tar ;;
        ext4_in_tar)      build_ext4_in_tar ;;
        squashfs) build_squashfs ;;
        cramfs)   build_cramfs ;;
        jffs2)    build_jffs2 ;;
        ubifs)    build_ubifs ;;
        iso9660)  build_iso9660 ;;
        fat)      build_fat ;;
        romfs)    build_romfs ;;
        yaffs)    build_yaffs ;;
        cpio)     build_cpio ;;
        tar)      build_tar ;;
        zip)      build_zip ;;
        *) echo "unknown fstype: $t" >&2; exit 2 ;;
    esac
done

rm -rf "$TMP"
