#!/bin/sh
set -eu

root=$(mktemp -d)
mounted=false
cleanup() {
    if "$mounted"; then
        umount "$root"
    fi
    rmdir "$root"
}
trap cleanup EXIT

mount_share() {
    mount -t nfs -o vers=4.1,hard,retry=0 127.0.0.1:/boxlite "$root"
    mounted=true
}

mount_share
dir=$(mktemp -d "$root/smoke.XXXXXXXX")
chmod 0777 "$dir"
printf 'box' > "$dir/tmp"
printf 'lite\n' >> "$dir/tmp"
mv "$dir/tmp" "$dir/data"
umount "$root"
mounted=false

mount_share
printf 'boxlite\n' | cmp - "$dir/data"
rm "$dir/data"
rmdir "$dir"
umount "$root"
mounted=false
printf 'NFSv4.1 read/write and remount passed\n'
