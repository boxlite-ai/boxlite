#!/bin/sh
set -eu

root=$(mktemp -d)
cleanup() {
    if mountpoint -q "$root"; then
        umount "$root"
    fi
    rmdir "$root"
}
trap cleanup EXIT

mount_share() {
    mount -t nfs -o vers=4.1,hard,retry=0 127.0.0.1:/boxlite "$root"
}

mount_share
dir=$(mktemp -d "$root/smoke.XXXXXXXX")
chmod 0777 "$dir"
printf 'box' > "$dir/tmp"
printf 'lite\n' >> "$dir/tmp"
mv "$dir/tmp" "$dir/data"
umount "$root"

mount_share
printf 'boxlite\n' | cmp - "$dir/data"
rm "$dir/data"
rmdir "$dir"
printf 'NFSv4.1 read/write and remount passed\n'
