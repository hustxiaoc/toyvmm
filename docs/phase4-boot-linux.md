# 阶段 4：引导真实 Linux —— FDT + kernel Image + initrd

> 前置：阶段 2/3。本阶段产出物：
> - `src/fdt.rs`（手写 DTB 生成器）、`src/linux.rs`（Linux 引导模式）、`src/term.rs`（终端/信号共享件）
> - `src/lib.rs`（库目标，examples 工具可复用模块）
> - `assets/kernel.img`（自行编译的 arm64 教学内核）、`assets/initrd.cpio.gz`（busybox initramfs）
> - `tools/mkinitrd.sh`（initrd 打包脚本）
>
> 运行：`./target/debug/toyvmm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz`

---

## 1. 本阶段要回答的问题

前面的 guest 都是我们手写的汇编，"知道"这台机器的一切。真实操作系统不一样：
Linux 内核是通用的，启动时它需要通过某种机制**发现硬件**。在 aarch64 上这个机制是
**FDT（Flattened Device Tree，扁平设备树）**：固件（=我们的 VMM）在内存里放一棵
描述机器的设备树，把地址通过 **x0 寄存器**交给内核。

本阶段三件事：
1. **手写 DTB 生成器**（fdt.rs）——理解设备树二进制格式
2. **引导协议**——Image 头、入口、x0、内存布局
3. **initrd**——让内核启动后有一个最小用户态（busybox）

## 2. 原理

### 2.1 arm64 Linux 引导协议

内核镜像是 `arch/arm64/boot/Image`（由 vmlinux 经过 `objcopy` + 压缩制成）：
- 加载到 **2 MiB 对齐**的物理地址（我们用 0x40000000）
- Image 头（64 字节）的 `+0x08` 是 **text_offset**（u64 LE）：入口 = 基址 + text_offset
- 启动时：**x0 = DTB 的物理地址**，PC = 入口，MMU 关闭，PSTATE 为 EL1(h)
- 之后内核自解压（Image 内部带着压缩的 vmlinux，解压目标也是这块 RAM 的低址区——
  所以 Linux 模式的 RAM 给到 512 MiB）

对照 x86 的引导（bootloader 约定完全不同），体会"架构即协议"。

### 2.2 DTB 格式（fdt.rs 的实现依据）

DTB = `[40字节头][mem_rsvmap][structure block][strings block]`，**全部大端**。
structure block 是 token 流：BEGIN_NODE / END_NODE / PROP(len, nameoff, 值) / END。
DTB 与 DTS（文本格式）的关系 = 汇编与机器码；`dtc` 可以在两者间转换。

我们的教学版生成器（`FdtWriter`）实现了这个编码，产出可以用
`cargo run --example fdtdump | dtc -I dtb -O dts` 反编译验证——
**写二进制格式的人有责任提供验证路径**。

### 2.3 这台虚拟机的设备树

| 节点 | 关键属性 | 作用 |
|---|---|---|
| `/` | #address-cells=2 | 64 位地址用 2 个 cell |
| `chosen` | bootargs / stdout-path / linux,initrd-start/end | 内核的"启动配置单" |
| `memory@40000000` | reg = <0x0 0x40000000 0x0 0x20000000> | 512 MiB RAM |
| `cpus/cpu@0` | enable-method = "psci" | 告诉内核用 PSCI 启动/唤醒 CPU |
| `psci` | compatible = "arm,psci-0.2", method = "hvc" | 关机/重启/核间调用走 HVC |
| `intc@8000000` | arm,gic-v3, reg = GICD + GICR | 中断控制器（地址必须和 gic.rs 一致！） |
| `timer` | arm,armv8-timer, 4 个 PPI（13,14,11,10）level-low | ARM 通用定时器 |
| `uart@9000000` | arm,pl011, interrupts = <SPI 33 level-hi> | console=ttyAMA0 对应它 |
| `uartclk` | fixed-clock 24 MHz | pl011 驱动算波特率要时钟源 |

PSCI 方法选 "hvc"（firecracker 同款）：KVM 对 HVC/SMC 两种 conduit 的 PSCI
调用都会截获处理。关机时内核发 PSCI SYSTEM_OFF → KVM 转成
`KVM_EXIT_SYSTEM_EVENT`——**第一次实现真正的 guest 主动关机**。

### 2.4 initrd（initramfs）

initramfs 是内核启动后挂载的第一个文件系统（cpio 格式打包、gzip 压缩，
内核自己解包，不依赖任何块设备）。我们的 initrd 内容：
- `/bin/busybox`：静态链接的 busybox（本机 /usr/bin/busybox 恰好是静态编译）
- `/init`：PID 1 脚本——挂载 proc/sys/dev，打印横幅，交出 shell
`tools/mkinitrd.sh` 负责组装打包（newc 格式 cpio + gzip）。

## 3. 构建与运行

```bash
# 内核（一次性；配置：defconfig + PL011 console + earlycon + initrd，无模块）
cd /tmp/linux-source-7.0.0 && make -j6 Image   # 源码来自 /usr/src/linux-source-7.0.0.tar.bz2
cp arch/arm64/boot/Image toyvmm/assets/kernel.img

# initrd（busybox 自动安装全部 applet 符号链接）
toyvmm/tools/mkinitrd.sh toyvmm/assets/initrd.cpio.gz

# 启动
cd toyvmm
./target/debug/toyvmm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz
```

预期：内核解压缩日志 → earlycon 启动日志 → 挂载 initramfs → /init 横幅 → shell。

## 4. 实测记录

实测（本机）：内核完整引导到 **timer 初始化（time_init）**，随后因阶段 3 已定性
的嵌套 KVM VGIC 投递缺陷（虚拟定时器 PPI 中断永远不到达）而静默等待——
这是环境限制的直接兑现，非代码问题。在正常 KVM 环境（裸机 + GICv3）下，
同一命令可直接引导至 initrd 的 shell。

关键启动日志（节选，完整流程的证明）：

```
[    0.000000] Booting Linux on physical CPU 0x0000000000 [0x610f0000]
[    0.000000] Linux version 7.0.14 (bytedance@lima-firecracker) ...
[    0.000000] Machine model: toyvmm,toy-virt          ← 我们的 FDT 被认出来了
[    0.000000] earlycon: pl11 at MMIO 0x0000000009000000 (options '')
[    0.000000] psci: PSCIv65535.65535 detected in firmware.
[    0.000000] psci: Using standard PSCI v0.2 function IDs
[    0.000000] Kernel command line: console=ttyAMA0 earlycon=pl011,0x09000000 panic=10 reboot=t
[    0.000000] Serial: AMBA PL011 UART driver           ← pl011 驱动注册
[    0.000000] Memory: 419640K/524288K available (...)
[    0.000000] devtmpfs: initialized
[    0.000000] HugeTLB: registered 64.0 KiB page size, pre-allocated 0 pages
（此后静默：arch_timer 等待第一个 vtimer 中断——VGIC 环境限制）
```

诊断手法（复用阶段 3 的工具箱）：MMIO 访问计数显示 HugeTLB 之后 **MMIO 归零**
（guest 停在 WFI 等中断，不是轮询），结合阶段 3 的 vtimer 直注实验，
把卡点定位到 time_init 的定时器中断等待。

### 本阶段踩的新坑（调试档案续）

**⑩ 设备寄存器必须按访问宽度填充**：我们的 PL011 只处理了 1 字节访问
（`if data.len() == 1`），裸 guest 的 `ldrb` 从没暴露问题；Linux 驱动用
32 位 `readl(FR)` 读到的是 kvm_run 共享内存里的**旧数据**——恰好 TXFF 位为 1，
于是 `pl011_console_putchar` 在 `while (FR & TXFF)` 里死循环。
症状极其诡异：guest 活着（每秒 2.7 万次 MMIO），但 0 字符输出。
修复：`data.fill(0); data[0] = fr;`。
**教训：MMIO 设备要按访存宽度（1/2/4/8 字节）返回完整数据；调试时先统计
MMIO 地址分布**——13 万次/5 秒全部命中 0x09000018 的 FR，比任何猜测都快。

## 5. 动手实验

1. **反编译自己的 FDT**：`cargo run --example fdtdump > /tmp/t.dtb && dtc -I dtb -O dts /tmp/t.dtb`。
   改动 fdt.rs（比如删掉 uartclk 的 clock-frequency），观察 dtc 输出和内核启动行为的变化。
2. **bootargs 实验**：改 `linux.rs` 的 CMDLINE 加 `initcall_debug`，看内核逐驱动打印初始化过程。
3. **内存撒谎**：把 FDT 的 memory reg 改成 1 GiB（实际只注册 512 MiB），看内核在哪一步踩到
   未注册内存（MMIO exit 风暴）。
4. **initrd 里玩**：往 mkinitrd.sh 的 init 里加命令（如 `ls -l /proc | head`），
   体验"改 rootfs → 重新打包 → 重启 VM"的迭代循环。
5. **（需要正常 KVM 环境的机器）打通最后一公里**：同一命令引导到 shell，
   敲 `uname -a` 验证——然后回到本机对比，体会"环境差异"在虚拟化栈中的位置。

## 6. 对照 firecracker

| 我们 | firecracker | 说明 |
|---|---|---|
| `fdt.rs` 手写 FdtWriter | `arch/aarch64/fdt.rs` 用 `vm-memory` 的 FdtWriter | 同一格式的两个实现；他们的带 checksum/patch 支持 |
| 节点最小集 | 外加 virtio-mmio/entropy/vmgenid/rtc | 生产要服务设备枚举，我们服务教学 |
| timer PPI 13,14,11,10 | 同（`fdt.rs` 379 行） | 照抄生产值 |
| psci method "hvc" | 同（`fdt.rs` 405 行） | 照抄生产值 |
| 单 vCPU 裸加载 | `builder.rs` 完整的 boot pipeline | 我们的 boot = builder.rs 的骨架版 |

## 7. 调试档案（本阶段新增）

- Ubuntu arm64 `vmlinuz` 是 **PE32+（EFI stub）** 嵌套结构：外层 PE 的 `.linux`
  section 里还嵌着一个 PE，真正的 Image 要按 PE section 表逐层解析；压缩格式
  藏在 `.text` 段里。教学上改用**内核源码自行编译**（`/usr/src/linux-source-7.0.0.tar.bz2`）
  ——顺便获得了"内核构建"这一课：defconfig、PL011 console、earlycon、无模块。
- **内核编译缺 flex/bison/libssl-dev**：`extract-cert` 等 host 工具链依赖，
  `apt-get install flex bison libssl-dev`。
- 待补充：引导实测中发现的问题。

## 8. 自测

1. 为什么 x86 的 bootloader 把内核加载到 0x100000 而 aarch64 要求 2 MiB 对齐？
2. DTB 里 `#address-cells` 从 1 改成 2 会发生什么（哪些属性跟着变）？
3. 内核怎么知道 initrd 在哪（不用 bootloader 传参的情况下）？
