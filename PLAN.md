# KVM 学习路线图：从第一性原理到 Rust microVM

环境基线（2026-12-09 确认）：
- 机器：Linux aarch64（lima-firecracker 虚拟机），内核 7.0
- `/dev/kvm` 存在且当前用户在 `kvm` 组 → 可直接运行
- Rust 1.99.1（rustup 装在 ~/.cargo），gcc 可用
- firecracker 源码：`/Users/bytedance/firecracker`（位于本项目的 `../..`，仅作阅读参照）
- crates.io 网络可达，使用 firecracker 同款 kvm-ioctls 0.25 / kvm-bindings 0.14

注意：本机是 ARM64 host，所有代码针对 **aarch64 KVM**。与 x86 的差异在每个阶段单独标注。

## 教学法

每个阶段四步：
1. 原理（从问题推导，不背书）
2. 动手（在本仓库 `src/` 里写代码，逐阶段叠加）
3. 读码（对照 firecracker 生产实现）
4. 自测（能回答自测问题才算过）

## 阶段总览

| 阶段 | 主题 | 里程碑产出 | firecracker 源码对照 |
|---|---|---|---|
| 1 | 虚拟化第一性原理 + KVM API 模型 | 画出 fd/ioctl 模型图，答出自测题 | `src/vmm/src/vstate/kvm.rs` `vm.rs` `vcpu.rs` |
| 2 | 最小 VM：内存 + vCPU + MMIO 出口 | guest 汇编打印 "Hello, KVM!" | `vstate/vcpu.rs` 的 run 循环；`devices/legacy/serial.rs` |
| 3 | 设备模型：PL011 串口 + GICv3 | 双向交互串口、中断注入实验 | `arch/aarch64/gic/` `vstate/bus.rs` |
| 4 | 引导真实 Linux：FDT + kernel + initrd | **boot 出 Linux shell（最终目标核心）** | `arch/aarch64/fdt.rs` `layout.rs` `builder.rs` |
| 5 | virtio-mmio 块设备 + 收官 | 可挂载 rootfs 的完整 microVM + 架构总结 | `devices/virtio/` |
| 6 | SMP 多 vCPU | `--smp N` + 每核一线程 + PSCI CPU 上下线 + 并发安全设备 | `arch/aarch64/vcpu.rs` `fdt.rs` `vstate/vcpu.rs` |
| 7 | virtio-net + 事件驱动设备线程 | TAP 双向 ICMP/TCP + ioeventfd/irqfd + epoll worker | `devices/virtio/net/` `device_manager/mmio.rs` |

## 阶段 1：第一性原理（理论，不动手）

要点：
- 虚拟化 = 截获（trap）+ 模拟（emulate）；性能铁律：普通指令直跑，敏感操作才付出代价
- 历史脉络：x86 敏感指令不陷入（Popek & Goldberg 1974）→ 二进制翻译/半虚拟化 → VT-x/AMD-V、ARM EL2 → GIC/timer 硬件虚拟化
- KVM 的架构切分：内核只做 CPU+内存+中断控制器（快路径），设备全在用户态（慢路径、可替换）
- 三个 fd：`/dev/kvm`（系统能力）→ VM fd（内存槽、中断控制器、注入中断）→ vCPU fd（寄存器、KVM_RUN、kvm_run 共享内存）
- 运行模型：KVM_RUN 阻塞到 exit_reason；VMM = `loop { KVM_RUN; match exit }`
- aarch64 三差异：协商式 vCPU 初始化（PREFERRED_TARGET/VCPU_INIT）、KVM_SET_ONE_REG 单寄存器设置、无 IO 空间（纯 MMIO + GICv3）

自测：
1. 为什么普通进程模拟不了"机器"？差在哪四样东西？
2. 三个 fd 各管什么？为什么 vCPU 要独立 fd？
3. KVM_EXIT_MMIO 如何产生？为什么访问未注册 GPA 会退到用户态？
4. x86 的 KVM_SET_REGS 一把梭 vs aarch64 KVM_SET_ONE_REG，反映两套架构什么不同？

## 阶段 2：最小 VM（Hello, KVM!）✅ 已完成（2026-12-09）

产出：`src/main.rs` + `guest/`、`docs/phase2-minimal-vm.md`（含踩坑记录：KVM_REG_ARM_CORE 的 ID 低 16 位是"字偏移"不是字节偏移）。
验证：guest 打印 47 次 MMIO 写后通过自定义关机寄存器停机。

目标：~150 行 Rust + 20 行 aarch64 汇编，guest 通过 MMIO 写字符到"串口"。

步骤：
1. `toyvmm` cargo 项目；依赖 kvm-ioctls、kvm-bindings、libc
2. open /dev/kvm → KVM_GET_API_VERSION(=12)
3. KVM_CREATE_VM；KVM_SET_USER_MEMORY_REGION（guest 物理内存 = host mmap 块）
4. KVM_CREATE_VCPU；aarch64: KVM_ARM_PREFERRED_TARGET → KVM_ARM_VCPU_INIT
5. KVM_SET_ONE_REG 设 SP_EL1？（裸 guest 用 PC + SP 即可）
6. guest 二进制：汇编写字符到 MMIO 地址（如 0x0900_0000）→ 写小工具转成字节数组嵌入 Rust，或直接 objcopy
7. mmap kvm_run（KVM_GET_VCPU_MMAP_SIZE）；KVM_RUN 循环；KVM_EXIT_MMIO → 取字符打印
8. 处理 KVM_EXIT_SYSTEM_EVENT（guest 停机）

概念锚点：guest 物理地址空间 = 已注册的内存槽 ∪ 未注册区域（MMIO 出口）。

## 阶段 3：设备与中断 ✅ 已完成（2026-12-09；2026-12-10 修正环境定性）

产出：`src/{bus,serial,gic}.rs`、`guest/guest_{poll,irq,timer}.bin`、`docs/phase3-devices-and-interrupts.md`（九坑调试档案）、`examples/{gicstate,irqsolo}.rs`（VGIC 观测/注入实验工具）、`examples/{mmio_poll,pl011_trace,kvm_ioctl,pl011_imsc,pl011_irq_level,linux_irq}.rs`（独立学习实验入口，共享代码在 `examples/common/mod.rs`）。
验证：轮询回显全链路工作（实测 MMIO ops 8098 / TX 52）；中断代码路径经 VGIC 寄存器读回逐字节验证正确。回归：阶段 2 guest 结果与阶段 2 完全一致（47 MMIO ops）。
定性修正（2026-12-10）：阶段 4 真实 Linux 证明本机嵌套 KVM 的 vGICv3 + arch_timer PPI 中断**可正常工作**；手写汇编 guest 中断未投递的原因需从 guest 侧 GIC 配置细节复查，非环境缺陷（见阶段 3 文档 §5）。

原始步骤记录：
1. MMIO 总线抽象：[(addr, len, handler)]，MMIO exit 时路由（firecracker 的 bus.rs 就是这个）
2. PL011 寄存器：DR(0x0), FR(0x18), RSR, CR, IMSC, MIS 等；guest 轮询 RX 可行，中断版放阶段 3 后半
3. GICv3：vm fd 上 KVM_CREATE_DEVICE(KVM_DEV_TYPE_ARM_VGIC_V3)；KVM_SET_DEVICE_ATTR 设 DIST/REDIST 地址、NR_IRQS；最后 CTRL INIT
4. 注入：KVM_IRQ_LINE {irq, level}；观察 guest 侧中断处理（汇编里建异常向量表）
5. 对比实验：ARM 通用 timer(PPI 27) 由内核直接注入 vs PL011 SPI 由用户态注入（已实现为 guest_timer.bin）

## 阶段 4：boot Linux ✅ 已完成（2026-12-09 初版；2026-12-10 打通全流程）

产出：`src/fdt.rs`（手写 DTB 生成器）、`src/linux.rs`（引导模式）、`src/term.rs`（共享件）、
`src/lib.rs`（库目标）、`tools/mkinitrd.sh`、`assets/kernel.img`（源码自编译，56 MiB）、
`assets/initrd.cpio.gz`、`docs/phase4-boot-linux.md`。
验证（2026-12-10）：`./target/debug/toyvmm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz --irq`
完整引导 Linux 7.0.14（GICv3、arch_timer、PL011 `ttyAMA0` 控制台、RAID6 测速全通过），
执行 initramfs `/init` 打印欢迎横幅，10 秒后通过 PSCI `SYSTEM_OFF` 触发 `KVM_EXIT_SYSTEM_EVENT` 干净退出（退出码 0）。
调试档案续（文档 §4.1 ⑩-⑭）：MMIO 按宽度填充、`--irq` 缺失导致 RAID6 死等 `jiffies`、
busybox 绝对路径死链接、`KVM_ARM_VCPU_PSCI_0_2` 特性位、PL011 的 `arm,primecell` / `apb_pclk` / PrimeCell ID 寄存器。

步骤：
1. arm64 Linux 引导协议：Image 放于 RAM 起始（2MB 对齐），x0 = DTB 物理地址，PC = Image 基址
2. FDT 最小节点：/chosen(bootargs, initrd-start/end)、/memory、cpus、pl011 串口、timer、psci
3. 参考 firecracker `arch/aarch64/fdt.rs`（生产级 DTB 生成器）手写简化版
4. initrd：busybox 静态链接 + /init 脚本打包 cpio
5. cmdline: `console=ttyAMA0 panic=1 reboot=t` 之类
6. 收尾：guest 关机（KVM_EXIT_SYSTEM_EVENT）干净退出

## 阶段 5：virtio-mmio + 总结 ✅ 已完成（2026-12-10）

目标：给 toyvmm 加 virtio-blk（MMIO 传输），guest 挂载 ext4 rootfs；写一页纸架构总结，对比 toyvmm 与 firecracker 的差距清单（seccomp/jailer/snapshot/热插拔等）。

产出：`src/virtio_blk.rs`（modern virtio-mmio transport、split virtqueue、同步文件后端、
level-high SPI 完成中断）、`tools/mkrootfs.sh`（ext4 + switch_root initramfs）、
`docs/phase5-virtio-mmio.md`、`docs/architecture-summary.md`。
初版自动关机验收：Linux 识别 `/dev/vda`（64 MiB），initramfs 挂载 ext4 并 `switch_root`；
块盘 PID 1 写入 `/phase5-write.txt` 后 PSCI 关机。汇总 571 requests、读取 2177 KiB、写入 108 KiB；
host 侧 `debugfs` 已读回持久文件。`cargo check/test --all-targets` 通过。

关键踩坑：FDT GIC SPI cell 是相对 INTID 32 的编号（INTID 34 要写 2），而 `KVM_IRQ_LINE`
使用实际 INTID；virtio interrupt status 保持到 ACK，所以应声明 level-high 而不是 edge-rising。

交互模式更新（2026-12-11）：块盘 BusyBox init 的 inittab 使用 getty 在 `ttyAMA0` 建立
controlling TTY，并免登录启动设置 80×24 窗口的 `/sbin/interactive-shell`；`rcS`
初始化完成后不再定时关机，而是立即进入控制台 shell。用户执行 `exit` 后 shell 会被 PID 1
重新拉起，只有显式运行 `poweroff -f` 才通过 PSCI `SYSTEM_OFF` 停止 VM。
实测串口命令 `echo`、`uname -m`、`pwd`、文件写入/读回均成功，host 侧 `debugfs` 也能读回
`/shell-proof.txt`；同时修复 Linux 以 16 位 `writew()` 写 PL011 IMSC 时被旧代码误清零的问题。

## 阶段 6：SMP 多 vCPU ✅ 已完成（2026-12-15）

目标：把单 vCPU Linux microVM 扩展为 SMP，并保持 PL011、virtio-blk 与 PSCI 关机正确。

产出：`src/linux.rs`（`--smp 1..=32`、每 vCPU 一个宿主线程、PSCI 初始化、
`immediate_exit + tgkill` 整机停止）、`src/fdt.rs`（按真实 MPIDR 生成 CPU 节点、
按 vCPU 数扩展 GICR）、`src/bus.rs`（`Arc<Mutex<_>>` 设备共享与并发单元测试）、
`docs/phase6-smp.md`。`examples/fdtdump.rs` 支持 `--smp N` 观测设备树。

关键结论：次要 vCPU 在 `KVM_ARM_VCPU_INIT` 时设置 `KVM_ARM_VCPU_POWER_OFF`；
Linux 的 PSCI `CPU_ON/CPU_OFF` 由 KVM 在内核处理，只有 CPU0 由 VMM 设置 Image 入口。
每核 GIC redistributor 占 128 KiB，FDT GICR 长度必须为 `N × 0x20000`。

验证：`cargo test --all-targets` 3 项测试通过；真实 Linux `--smp 4` 报告
`smp: Brought up 1 node, 4 CPUs`，`nproc` 与 `/proc/cpuinfo` 均为 4。
绑定 4 个 CPU 并行执行循环、64 MiB 裸盘读取与文件写入全部成功，host `debugfs`
读回持久文件。CPU1 下线/重新上线后 `nproc` 依次从 2 → 1 → 2。
`--smp 1` 与裸 guest 回归通过（仍为 47 MMIO ops / 46 TX chars）。

## 阶段 7：virtio-net + TAP + 事件驱动设备线程 ✅ 已完成（2026-12-15）

目标：增加单 RX/TX queue 的 modern virtio-net，以 TAP 连接 host；把 QueueNotify 从 vCPU
MMIO exit 快路径移到 KVM ioeventfd，并用独立 epoll worker 同时等待 guest kick、host frame
与停止事件，完成后经 KVM irqfd 注入边沿 SPI。

产出：`src/virtio.rs`（block/net 共用 GPA 边界、descriptor chain 与 split queue）、
`src/virtio_net.rs`（MAC feature、12 字节 modern header、RX/TX、TAP、eventfd/epoll worker）、
`src/linux.rs` 的 `--tap` 接线、`src/fdt.rs` 网卡节点、`tools/setup-tap.sh`、
`docs/phase7-virtio-net.md`。

验证：`cargo test --all-targets` 5 项通过；真实 Linux 7.0.14 `--smp 4` 识别 eth0，
guest→host 与 host→guest ping 均 3/3，host curl guest BusyBox HTTP 返回 `phase7-http-ok`；
virtio1 显示 `GICv3 35 Edge`。关机汇总 RX 14 帧/1155 bytes、TX 22 帧/1949 bytes，
virtio-blk 同时完成 504 个请求。

关键踩坑：aarch64 `KVM_IRQFD` 使用相对 SPI GSI（INTID35 传 3），不同于
`KVM_IRQ_LINE` 的实际 INTID；普通 irqfd 必须在 FDT 声明 edge-rising；modern
`virtio_net_hdr_v1` 是 12 字节，误用 legacy 10 字节会让 Ethernet MAC 错移而导致 ARP 失败。

## 资源

- 内核 API 文档：Documentation/virt/kvm/api.rst（可在线读 linux 源码）
- kvm-ioctls crate 文档（我们代码里直接用的封装）
- firecracker SPECIFICATION.md（父目录）— 架构意图
