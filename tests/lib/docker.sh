# shellcheck shell=bash
# Shared by every test script that mounts host directories. Source it before the
# first docker command.
#
# Some CI runners talk to a Docker daemon on the other side of a filesystem
# boundary: the daemon has the runner's workspace too, but at a different path.
# Such a runner sets both
#   PENGUIN_HOST_MOUNT_FROM   where the runner sees the workspace
#   PENGUIN_HOST_MOUNT_TO     where the daemon sees it
# (the names come from rehosting/penguin, which needed them first). With both set,
# the host side of every `docker run -v` is rewritten from one to the other.
#
# If FW2TAR_TEST_NAME is set, containers are named <FW2TAR_TEST_NAME>-<random>, so
# that a CI job can find and remove its own on a daemon it shares with others.
#
# With none of these set, docker is left alone.

fw2tar_test_map() {  # <host path>[:rest] -> the same as the daemon sees it
    local from="${PENGUIN_HOST_MOUNT_FROM%/}" to="${PENGUIN_HOST_MOUNT_TO%/}"
    case "$1" in
        "$from" | "$from"[/:]*) printf '%s' "$to${1#"$from"}" ;;
        *)                      printf '%s' "$1" ;;
    esac
}

# A function rather than a program on PATH, and exported, so that it also reaches
# the ./fw2tar wrapper that end_to_end.sh runs.
fw2tar_test_docker() {
    if [ "${1:-}" != run ]; then
        command docker "$@"
        return
    fi
    shift
    local args=(run)
    if [ -n "${FW2TAR_TEST_NAME:-}" ]; then
        args+=(--name "$FW2TAR_TEST_NAME-$BASHPID-$RANDOM$RANDOM")
    fi
    if [ -n "${PENGUIN_HOST_MOUNT_FROM:-}" ] && [ -n "${PENGUIN_HOST_MOUNT_TO:-}" ]; then
        while [ $# -gt 0 ]; do
            if [ "$1" = -v ] && [ $# -gt 1 ]; then
                args+=(-v "$(fw2tar_test_map "$2")")
                shift 2
            else
                args+=("$1")
                shift
            fi
        done
    fi
    command docker "${args[@]}" "$@"
}

fw2tar_test_vars() {  # set or not; the values may be private to the runner
    local from=unset to=unset
    [ -z "${PENGUIN_HOST_MOUNT_FROM:-}" ] || from=set
    [ -z "${PENGUIN_HOST_MOUNT_TO:-}" ] || to=set
    printf 'PENGUIN_HOST_MOUNT_FROM: %s, PENGUIN_HOST_MOUNT_TO: %s' "$from" "$to"
}

if [ -n "${PENGUIN_HOST_MOUNT_FROM:-}" ] && [ -n "${PENGUIN_HOST_MOUNT_TO:-}" ]; then
    echo "docker mounts: host paths rewritten ($(fw2tar_test_vars))"
else
    echo "docker mounts: host paths used as they are ($(fw2tar_test_vars))"
fi
if [ -n "${PENGUIN_HOST_MOUNT_FROM:-}${PENGUIN_HOST_MOUNT_TO:-}${FW2TAR_TEST_NAME:-}" ]; then
    docker() { fw2tar_test_docker "$@"; }
    export -f docker fw2tar_test_docker fw2tar_test_map
fi

# Exit with an explanation unless a container sees what is in the given
# directories, and what it writes there can be read and removed here. Docker
# creates a missing mount source as an empty directory, so without this check the
# first sign of trouble is "No such file or directory" from inside the container.
check_mounts() {  # <image> <dir>...
    local image="$1" dir probe out
    shift
    for dir in "$@"; do
        probe="$(mktemp -d "$dir/.mount-check.XXXXXX")" || exit 1
        echo hello > "$probe/in"
        out="$(docker run --rm -u "$(id -u):$(id -g)" -v "$dir:/probe" --entrypoint sh "$image" \
            -c 'cd "/probe/$1" && cat in > out' sh "$(basename "$probe")" 2>&1)"
        if [ "$(cat "$probe/out" 2>/dev/null)" = hello ] && rm -rf "$probe"; then
            continue
        fi
        rm -rf "$probe"
        {
            echo "ERROR: files in $dir do not get into a container and back."
            echo "  the container said: ${out:-nothing}"
            echo "  $(fw2tar_test_vars)"
            echo "  If the Docker daemon sees this directory at another path, set both (see tests/lib/docker.sh)."
        } >&2
        exit 1
    done
}
