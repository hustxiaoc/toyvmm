# toyvmm

一个**教学用**的极简 VMM（虚拟机监控器）：从第一性原理学习 KVM，逐阶段用 Rust 实现一个基于 KVM 的 microVM。目标平台 aarch64（ARM64 KVM）。

生产级参照实现：firecracker（位于本项目的 `../..`，仅阅读对照，见 `PLAN.md` 各阶段的对照读码指引）。

## 当前进度

- [x] 阶段 1：KVM 第一性原理（理论课）— 见 `docs/phase2-minimal-vm.md` 附录自测答案
- [x] 阶段 2：最小可运行 VM — guest 通过 MMIO 串口打印 Hello，见 `docs/phase2-minimal-vm.md`
- [x] 阶段 3：设备模型 + GICv3 中断注入 —— 见 `docs/phase3-devices-and-interrupts.md`（九坑调试档案）
- [x] 阶段 4：引导真实 Linux —— 见 `docs/phase4-boot-linux.md`（手写 FDT + 引导协议 + initrd；完整引导至 `/init` 并经 PSCI `SYSTEM_OFF` 干净退出）
  - 深度学习长文：`docs/kvm-boot-linux-deep-dive.md`（原理推导 + ioctl 逐段精讲 + Guest 内核流程 + 100% CPU 排障复盘 + 破坏性实验 + 自测题）
- [x] 阶段 5：virtio-mmio 块设备 + 收官 —— 见 `docs/phase5-virtio-mmio.md` 与 `docs/architecture-summary.md`
- [x] 阶段 6：SMP 多 vCPU —— 每核一个宿主线程、PSCI CPU_ON/CPU_OFF、共享设备并发安全，见 `docs/phase6-smp.md`

总路线图：`PLAN.md`。各阶段详细文档：`docs/`。

## 快速开始

要求：Linux aarch64 + `/dev/kvm` 可访问 + Rust 工具链。

```bash
cargo build            # 构建 VMM
make -C guest          # 用 gas 汇编 guest 程序
./target/debug/toyvmm guest/guest.bin

# 引导真实 Linux（--irq 创建 vGICv3，必须开启）
./target/debug/toyvmm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz --irq

# 阶段 5：生成 ext4，挂载 /dev/vda 并 switch_root
./tools/mkrootfs.sh
./target/debug/toyvmm --kernel assets/kernel.img \
  --initrd assets/initrd-rootfs.cpio.gz --disk assets/rootfs.ext4 --irq

# 阶段 6：启动 4 个 vCPU（SMP 需要 --irq；默认 --smp 1）
./target/debug/toyvmm --kernel assets/kernel.img \
  --initrd assets/initrd-rootfs.cpio.gz --disk assets/rootfs.ext4 --irq --smp 4
```

裸机 guest 预期打印：`Hello, KVM! I am a guest running inside a VM.`
Linux 模式预期看到 `ttyAMA0` 控制台就绪、`/init` 打印 `Hello from toyvmm! Linux has booted.`，10 秒后自动关机退出。
阶段 5 模式预期看到 `virtio_blk ... [vda]`、`root=/dev/vda`，随后直接进入持久的交互式 shell。
可执行 `uname -a`、`ls /`、读写文件等命令；完成后运行 `poweroff -f`，经 PSCI 干净关机。
阶段 6 模式预期看到 `smp: Brought up 1 node, 4 CPUs`，shell 中 `nproc` 输出 4；
可用 `taskset -c <CPU编号> <命令>` 验证 CPU 亲和性。

## 独立学习实验

所有命令都在项目根目录执行，详细原理和预期输出见 `docs/phase3-devices-and-interrupts.md` §3.1。

```bash
# 真实 KVM：轮询统计、PL011 MMIO 跟踪、ioctl 汇总
(sleep 1; printf 'hiq') | cargo run --example mmio_poll
(sleep 0.2; printf 'aq') | cargo run --example pl011_trace
(sleep 1; printf 'hiq') | cargo run --example kvm_ioctl

# 确定性设备状态实验：无需逐行加日志
cargo run --example pl011_imsc
cargo run --example pl011_irq_level

# Linux / GIC / FDT 观察入口
cargo run --example linux_irq
cargo run --example gicstate
cargo run --example fdtdump > /tmp/toyvmm.dtb
cargo run --example fdtdump -- --smp 4 > /tmp/toyvmm-smp4.dtb
dtc -I dtb -O dts /tmp/toyvmm-smp4.dtb
```

## 目录结构

```
src/main.rs    VMM（逐阶段叠加功能）
guest/         guest 侧程序（aarch64 汇编 + Makefile → guest.bin）
docs/          各阶段学习文档（原理 / 步骤 / 实验 / firecracker 对照）
PLAN.md        学习路线图与进度
AGENTS.md      本项目的学习与编码约束
```

## 依赖

`kvm-ioctls`、`kvm-bindings`（与 firecracker 同版本）、`libc`。注释中标注了每个调用对应的底层 KVM ioctl，配合内核文档 `Documentation/virt/kvm/api.rst` 阅读最佳。
