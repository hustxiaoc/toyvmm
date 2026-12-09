#!/bin/bash
# 构建 initramfs：busybox 静态二进制 + /init 脚本，打成 gzip 压缩的 newc cpio。
# 用法：./tools/mkinitrd.sh <输出路径.cpio.gz>
set -e

OUT="${1:-assets/initrd.cpio.gz}"
BUSYBOX=/usr/bin/busybox

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP"/{bin,sbin,etc,proc,sys,dev,tmp}
cp "$BUSYBOX" "$TMP/bin/busybox"
# 生成全部 applet 的符号链接（sh、ls、mount、echo...）
"$TMP/bin/busybox" --install -s "$TMP/bin"

# /init：PID 1。挂载伪文件系统，打个招呼，交出 shell。
cat > "$TMP/init" <<'INIT'
#!/bin/sh
# toyvmm 教学 initramfs 的 PID 1
mount -t proc     proc  /proc
mount -t sysfs    sysfs /sys
mount -t devtmpfs dev   /dev 2>/dev/null || true
echo ""
echo "========================================"
echo "  Hello from toyvmm! Linux has booted."
echo "  $(uname -sr) on $(uname -m)"
echo "  Try: cat /proc/cpuinfo | head -5"
echo "  Try: echo wow, a real kernel"
echo "  (键盘输入在本环境可能无响应——VGIC 限制，见文档)"
echo "========================================"
echo ""
# panic=10 会在 poweroff 失败时兜底；这里正常路径是挂起
echo "  [init] 没有输入中断，演示到此。10 秒后内核 panic 退出（panic=10）。"
sleep 10
echo o > /proc/sysrq-trigger
INIT
chmod +x "$TMP/init"

(cd "$TMP" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$OUT"
echo "initrd: $OUT ($(stat -c%s "$OUT") bytes)"
