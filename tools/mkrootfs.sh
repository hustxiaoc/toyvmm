#!/bin/bash
# 构建阶段 5 的两个 guest 产物：
#   1. ext4 根文件系统（真正经 virtio-blk 读写）
#   2. 极小 initramfs（只负责发现 /dev/vda、挂载并 switch_root）
#
# 用法：./tools/mkrootfs.sh [rootfs.ext4] [initrd-rootfs.cpio.gz]
set -euo pipefail

ROOTFS_OUT="${1:-assets/rootfs.ext4}"
INITRD_OUT="${2:-assets/initrd-rootfs.cpio.gz}"
BUSYBOX=/usr/bin/busybox

if [ ! -x "$BUSYBOX" ]; then
    echo "缺少 $BUSYBOX；请先安装 busybox-static" >&2
    exit 1
fi

WORK_DIR=$(mktemp -d)
trap 'rm -rf "$WORK_DIR"' EXIT
ROOT="$WORK_DIR/root"
RAMFS="$WORK_DIR/ramfs"
mkdir -p "$ROOT"/{bin,sbin,etc,proc,sys,dev,tmp,root}
mkdir -p "$RAMFS"/{bin,proc,sys,dev,newroot}

# 两边各放一份静态 busybox。符号链接必须用相对目标 busybox，否则临时目录删除后
# guest 里会留下指向 host /tmp 的死链接（阶段 4 已踩过这个坑）。
cp "$BUSYBOX" "$ROOT/bin/busybox"
cp "$BUSYBOX" "$RAMFS/bin/busybox"
for applet in $("$BUSYBOX" --list); do
    [ "$applet" = busybox ] && continue
    ln -sf busybox "$ROOT/bin/$applet"
    ln -sf busybox "$RAMFS/bin/$applet"
done

# ext4 上的真正 PID 1：证明已切根、做一次持久写，然后通过 PSCI 关机。
ln -sf ../bin/busybox "$ROOT/sbin/init"
mkdir -p "$ROOT/etc/init.d"
touch "$ROOT/etc/fstab"
cat > "$ROOT/etc/inittab" <<'INITTAB'
::sysinit:/etc/init.d/rcS
::askfirst:-/bin/sh
::ctrlaltdel:/bin/umount -a -r
INITTAB
cat > "$ROOT/etc/init.d/rcS" <<'RCS'
#!/bin/sh
echo ""
echo "=============================================="
echo "  Phase 5 OK: root switched to virtio-blk ext4"
echo "  root=$(findmnt -n -o SOURCE / 2>/dev/null || echo /dev/vda)"
echo "  $(uname -sr) on $(uname -m)"
echo "=============================================="
date > /phase5-write.txt
sync
echo "  Wrote /phase5-write.txt; PSCI poweroff in 3 seconds."
sleep 3
poweroff -f
RCS
chmod +x "$ROOT/etc/init.d/rcS"

# initramfs 的 PID 1 只做“过桥”：devtmpfs 创建设备节点，挂载 /dev/vda，移动三个
# 虚拟文件系统后 switch_root。这样后续 /sbin/init 和文件访问都来自 ext4 块盘。
cat > "$RAMFS/init" <<'INIT'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs dev /dev
exec </dev/console >/dev/console 2>&1
echo "[initramfs] waiting for virtio-blk /dev/vda ..."
for _ in 1 2 3 4 5; do
    [ -b /dev/vda ] && break
    sleep 1
done
mount -t ext4 -o rw /dev/vda /newroot || {
    echo "[initramfs] failed to mount /dev/vda"
    poweroff -f
}
mount --move /proc /newroot/proc
mount --move /sys /newroot/sys
mount --move /dev /newroot/dev
echo "[initramfs] /dev/vda mounted; executing switch_root"
exec switch_root -c /dev/console /newroot /sbin/init
INIT
chmod +x "$RAMFS/init"

# 64 MiB 方便观察又足够装 busybox；mkfs.ext4 -d 无需 loop mount/root 权限。
mkdir -p "$(dirname "$ROOTFS_OUT")" "$(dirname "$INITRD_OUT")"
truncate -s 64M "$ROOTFS_OUT"
mkfs.ext4 -F -q -L toyvmm-root -d "$ROOT" "$ROOTFS_OUT"
(cd "$RAMFS" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$INITRD_OUT"

echo "rootfs: $ROOTFS_OUT ($(stat -c%s "$ROOTFS_OUT") bytes)"
echo "initrd: $INITRD_OUT ($(stat -c%s "$INITRD_OUT") bytes)"
