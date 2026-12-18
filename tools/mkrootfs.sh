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

# ext4 上的真正 PID 1。BusyBox init 先执行 rcS 初始化，再立刻在控制台启动 shell。
# shell 使用 respawn：即使用户输入 exit，init 也会重新拉起它，VM 会一直可交互，
# 直到用户明确执行 poweroff -f（reboot syscall -> PSCI SYSTEM_OFF）。
ln -sf ../bin/busybox "$ROOT/sbin/init"
mkdir -p "$ROOT/etc/init.d"
touch "$ROOT/etc/fstab"
cat > "$ROOT/etc/inittab" <<'INITTAB'
::sysinit:/etc/init.d/rcS
# getty 打开 ttyAMA0 并把它设为 controlling TTY，再免登录启动包装脚本。
# 直接 respawn /bin/sh 只会继承 /dev/console，ash 会报告 can't access tty，job control 也不可用。
ttyAMA0::respawn:/bin/getty -L -n -l /sbin/interactive-shell 115200 ttyAMA0 dumb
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
echo "  Interactive shell is ready. Try: uname -a; ls /"
echo "  Run 'poweroff -f' when you want to stop the VM."
RCS
chmod +x "$ROOT/etc/init.d/rcS"

# 必须在 getty 已经建立 controlling TTY 之后设置窗口尺寸；在 rcS 中对设备节点设置，
# 会被 getty 随后的 termios 初始化覆盖。这样 shell 至少能获得稳定的 80x24 布局；ash 首次
# 行编辑仍可能发送 ESC[6n 查询光标位置，正常终端模拟器会自动回复。
cat > "$ROOT/sbin/interactive-shell" <<'SHELL'
#!/bin/sh
stty rows 24 cols 80
export TERM=dumb
exec /bin/sh -i
SHELL
chmod +x "$ROOT/sbin/interactive-shell"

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
mkfs.ext4 -F -q -L minivm-root -d "$ROOT" "$ROOTFS_OUT"
(cd "$RAMFS" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$INITRD_OUT"

echo "rootfs: $ROOTFS_OUT ($(stat -c%s "$ROOTFS_OUT") bytes)"
echo "initrd: $INITRD_OUT ($(stat -c%s "$INITRD_OUT") bytes)"
