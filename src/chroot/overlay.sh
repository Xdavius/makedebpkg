#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later

lower=$1
session=$2
last_used=$3
architecture=$4
archive_owner=$5
cache=$6
repositories=$7
exported_lists=$8
exported_usage=$9
shift 9
freshness=$1
inputs=$2
output=$3
mode=$4
root=$session/root
archives=$cache/archives

copy_tree() {
    mkdir -p -- "$2"
    find "$1" -mindepth 1 -maxdepth 1 \
        -exec cp -a --no-preserve=ownership --reflink=auto -t "$2" -- {} +
}

copy_indexes() {
    mkdir -p -- "$2"
    for index_file in "$1"/*; do
        [ -f "$index_file" ] || continue
        [ "${index_file##*/}" != lock ] || continue
        cp --reflink=auto -- "$index_file" "$2/"
    done
}

mkdir -- "$root" "$session/upper" "$session/work"
mount_options="lowerdir=$lower,upperdir=$session/upper,workdir=$session/work,userxattr"
mount_mode=standard
if [ "$mode" = disk ] && mount -t overlay overlay -o "$mount_options,volatile" "$root"; then
    mount_mode=volatile
else
    mount -t overlay overlay -o "$mount_options" "$root"
fi
touch -- "$last_used"
mount -t proc -o nosuid,nodev,noexec proc "$root/proc"
mount -t tmpfs -o mode=0755,nosuid tmpfs "$root/dev"
for device in null zero random urandom tty full; do
    [ -c "/dev/$device" ] || continue
    touch -- "$root/dev/$device"
    mount --bind "/dev/$device" "$root/dev/$device"
done
mkdir -- "$root/dev/pts" "$root/dev/shm"
mount -t devpts -o newinstance,nosuid,noexec,ptmxmode=0666,mode=0620 devpts "$root/dev/pts"
mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs "$root/dev/shm"
ln -s pts/ptmx "$root/dev/ptmx"
ln -s /proc/self/fd "$root/dev/fd"
ln -s /proc/self/fd/0 "$root/dev/stdin"
ln -s /proc/self/fd/1 "$root/dev/stdout"
ln -s /proc/self/fd/2 "$root/dev/stderr"
if mount --bind /sys "$root/sys"; then
    mount -o remount,bind,ro "$root/sys" || umount "$root/sys"
fi
mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs "$root/run"

# Below this point, a failure is a build error, even if the worker has not run yet.
touch -- "$session/mounted"
printf 'OverlayFS chroot: %s (%s)\n' "$root" "$mount_mode" >&2
rm -f -- "$root/etc/resolv.conf" "$root/usr/sbin/policy-rc.d" "$root/usr/sbin/start-stop-daemon"
cp -L -- /etc/resolv.conf "$root/etc/resolv.conf"
printf '#!/bin/sh\nexit 101\n' > "$root/usr/sbin/policy-rc.d"
printf '#!/bin/sh\nexit 0\n' > "$root/usr/sbin/start-stop-daemon"
chmod 0755 "$root/usr/sbin/policy-rc.d" "$root/usr/sbin/start-stop-daemon"
printf 'APT::Keep-Downloaded-Packages "true";\nBinary::apt::APT::Keep-Downloaded-Packages "true";\n' \
    > "$root/etc/apt/apt.conf.d/99makedebpkg-cache"
setup_archive_usage "$root"

test "$(chroot "$root" /usr/bin/dpkg --print-architecture)" = "$architecture"
test ! -e "$root/tmp/makedebpkg-rs-session-check"
touch -- "$root/tmp/makedebpkg-rs-session-check"
mkdir -m 0700 -- "$root/output"
copy_tree "$inputs" "$root/build"
copy_tree "$repositories" "$root"
copy_tree "$cache/cargo" "$root/cargo-cache"
copy_tree "$cache/sources" "$root/sources-cache"
rm -rf -- "$root/var/lib/apt/lists"
mkdir -p -- "$root/var/lib/apt/lists" "$root/var/cache/apt/archives"
for archive in "$archives"/*.deb; do
    [ -f "$archive" ] || continue
    cp --reflink=auto -- "$archive" "$root/var/cache/apt/archives/"
done
if [ "$freshness" = fresh ]; then
    copy_indexes "$cache/lists" "$root/var/lib/apt/lists"
else
    chroot "$root" /usr/bin/apt-get -o APT::Update::Error-Mode=any update
fi

"$root/build/control" --session-worker "$root" "$root/build/work.json"

finish() {
    copy_tree "$root/output" "$output"
    chown -Rh -- "$archive_owner" "$output"
    copy_tree "$root/cargo-cache" "$cache/cargo"
    copy_tree "$root/sources-cache" "$cache/sources"
    chown -Rh -- "$archive_owner" "$cache/cargo" "$cache/sources"
    copy_indexes "$root/var/lib/apt/lists" "$exported_lists"
    chown -Rh -- "$archive_owner" "$exported_lists"
    cp -- "$root/var/lib/makedebpkg-apt-usage/selected" "$exported_usage/selected"
    chown -- "$archive_owner" "$exported_usage/selected"
    test ! -f "$root/build/failed"
}
