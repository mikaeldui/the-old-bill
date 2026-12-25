#!/bin/sh
set -eu

found_render_device=false
for device in /dev/dri/renderD*; do
    [ -c "$device" ] || continue
    found_render_device=true
    gid=$(stat -c '%g' "$device")
    if group_entry=$(getent group "$gid"); then
        group=${group_entry%%:*}
    else
        status=$?
        if [ "$status" -ne 2 ]; then
            echo "Failed to look up render-device group $gid." >&2
            exit "$status"
        fi
        group="gpu-render-$gid"
        groupadd --gid "$gid" "$group"
    fi
    usermod --append --groups "$group" vscode
done

if [ "$found_render_device" = false ]; then
    echo "No DRM render device found in /dev/dri; GPU acceleration is unavailable." >&2
    exit 1
fi

exec "$@"
