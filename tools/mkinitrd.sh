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
# 生成全部 applet 的相对路径符号链接（bin/sh -> busybox、bin/ls -> busybox...）。
# 为什么不用 busybox --install -s：它会通过 /proc/self/exe 解析 busybox 的真实路径，
# 无论传相对还是绝对目录，生成的都是指向构建机 /tmp/tmp.xxx/bin/busybox 的绝对软链接。
# 脚本退出清理 $TMP 后（且 VM 内本无此路径），所有命令都会变成死链接，
# 导致内核执行 /init（#!/bin/sh）时返回 -ENOENT，最终 panic: No working init found。
# 因此遍历 applet 列表，在同目录下手动创建指向 busybox 的相对软链接。
for applet in $("$TMP/bin/busybox" --list); do
    [ "$applet" = "busybox" ] && continue
    ln -sf busybox "$TMP/bin/$applet"
done

# 内核在运行 /init 之前就会打开 /dev/console（此时 /init 还没来得及挂载 devtmpfs）。
# 若 initramfs 里没有静态的 /dev/console（字符设备 5:1），会打印
# "Warning: unable to open an initial console."。有 root/CAP_MKNOD 权限时顺手补上；
# 普通用户无 mknod 权限时跳过即可（/init 挂载 devtmpfs 后依然可用）。
mknod "$TMP/dev/console" c 5 1 2>/dev/null || true

# /init：PID 1。挂载伪文件系统，打印横幅，10 秒后通过 sysrq 走 PSCI SYSTEM_OFF 关机。
cat > "$TMP/init" <<'INIT'
#!/bin/sh
# minivm 教学 initramfs 的 PID 1
mount -t proc     proc  /proc
mount -t sysfs    sysfs /sys
mount -t devtmpfs dev   /dev 2>/dev/null || true
# 若打包时无 root 权限未能预建 /dev/console，内核启动 PID 1 时打不开标准输入输出
# （会打印 unable to open an initial console）。挂载 devtmpfs 后手动把标准流接到控制台。
# 注意先判断存在再 exec：ash 中 exec 重定向失败会直接终止非交互式 shell（|| true 也拦不住）。
if [ -e /dev/console ]; then
    exec </dev/console >/dev/console 2>&1
fi
echo ""
echo "========================================"
echo "  Hello from minivm! Linux has booted."
echo "  $(uname -sr) on $(uname -m)"
echo "  Try: cat /proc/cpuinfo | head -5"
echo "  Try: echo wow, a real kernel"
echo "========================================"
echo ""
# 用 poweroff -f 同步发起关机（reboot(RB_POWER_OFF) -> PSCI SYSTEM_OFF -> KVM_EXIT_SYSTEM_EVENT）。
# 不用 echo o > /proc/sysrq-trigger：sysrq 只是把关机丢进工作队列就立即返回，
# PID 1 若紧接着退出会触发 "Attempted to kill init!" panic，抢在真正关机之前。
echo "  [init] 演示完成，10 秒后通过 PSCI SYSTEM_OFF 自动关机。"
sleep 10
poweroff -f
INIT
chmod +x "$TMP/init"

(cd "$TMP" && find . -print0 | cpio --null -o --format=newc 2>/dev/null | gzip -9) > "$OUT"
echo "initrd: $OUT ($(stat -c%s "$OUT") bytes)"
