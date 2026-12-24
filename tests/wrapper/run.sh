#!/bin/bash
# Tests how the host wrapper (./fw2tar) maps paths into the container.
#
# Uses a stand-in for docker that prints its arguments one per line, so neither
# docker nor the image is needed.
#
# Usage: ./run.sh
set -u

WRAPPER="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/fw2tar"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
fail=0

mkdir -p "$WORK/bin" "$WORK/a/x" "$WORK/b/x" "$WORK/real" "$WORK/links"
printf '#!/bin/bash\nprintf "%%s\\n" "$@"\n' > "$WORK/bin/docker"
chmod +x "$WORK/bin/docker"
echo fw > "$WORK/a/x/fw.bin"
echo fw > "$WORK/a/x/my fw.bin"
echo fw > "$WORK/a/x/60"
echo fw > "$WORK/real/fw-1.0.bin"
ln -s ../real/fw-1.0.bin "$WORK/links/latest.bin"
WORK="$(realpath "$WORK")"
cd "$WORK" || exit 1

check() {  # <label> <expected mounts, sorted> <expected fw2tar arguments> <wrapper args...>
    local label="$1" want="$2"$'\n--\n'"$3" out got
    shift 3
    out="$(PATH="$WORK/bin:$PATH" bash "$WRAPPER" "$@" 2>&1)"
    got="$(grep -A1 -x -e -v <<<"$out" | grep : | sort)"$'\n--\n'"$(sed '1,/^fakeroot_fw2tar$/d' <<<"$out")"
    if [ "$got" = "$want" ]; then
        echo "  ok   $label"
    else
        echo "  FAIL $label"; diff <(echo "$want") <(echo "$got") | sed 's/^/       /'
        fail=1
    fi
}

check "plain file" "$WORK/a/x:/host_fw" "/host_fw/fw.bin" a/x/fw.bin
check "name with a space" "$WORK/a/x:/host_fw" "/host_fw/my fw.bin" "a/x/my fw.bin"
check "symlink to another name" "$WORK/real:/host_fw" "/host_fw/fw-1.0.bin" links/latest.bin
check "--output with a space" "$WORK/a/x:/host_fw
$WORK/b/res:/host_out" "--output
/host_out/res
/host_fw/fw.bin" --output b/res a/x/fw.bin
check "--output=" "$WORK/a/x:/host_fw
$WORK/b/res:/host_out" "--output
/host_out/res
/host_fw/fw.bin" --output=b/res a/x/fw.bin
check "--scratch-dir=" "$WORK/a/x:/host_fw
$WORK/s:/scratch" "--scratch-dir
/scratch
/host_fw/fw.bin" --scratch-dir=s a/x/fw.bin
check "output and firmware directories of the same name" "$WORK/a/x:/host_fw
$WORK/b/x:/host_out" "--output
/host_out/x
/host_fw/fw.bin" --output b/x a/x/fw.bin
mkdir -p a/x/fw.filesystems; echo '{}' > a/x/fw.filesystems/filesystems.json; echo '{}' > b/layout.json
check "a list of filesystems and a layout" "$WORK/a/x:/host_fw
$WORK/b:/host_layout" "--layout
/host_layout/layout.json
/host_fw/fw.filesystems" --layout b/layout.json a/x/fw.filesystems/
cd a/x || exit 1
check "option value that is also a file" "$WORK/a/x:/host_fw" "--force
--timeout
60
/host_fw/fw.bin" --force --timeout 60 fw.bin

exit "$fail"
