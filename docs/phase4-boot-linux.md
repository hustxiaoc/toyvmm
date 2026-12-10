# 阶段 4：引导真实 Linux —— FDT + kernel Image + initrd

> **延伸阅读**：想要从第一性原理系统理解整个启动链路（含三级地址转换、Guest 内核内部流程、100% CPU 排障实战与自测题），请阅读 [`docs/kvm-boot-linux-deep-dive.md`](kvm-boot-linux-deep-dive.md)。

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

# 启动（Linux 模式必须带 --irq 创建 vGICv3，否则 GIC/定时器初始化失败）
cd toyvmm
./target/debug/toyvmm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz --irq
```

预期：内核解压缩日志 → earlycon 启动日志 → GICv3 + arch_timer 就绪 → RAID6 测速
→ 挂载 initramfs → `/init` 打印欢迎横幅 → 10 秒后通过 PSCI `SYSTEM_OFF` 干净关机退出。

## 4. 实测记录（2026-12-10 复测通过）

> 注：2026-12-09 的初版记录曾写“卡在 time_init 等待 vtimer 中断，MMIO 归零（停在 WFI）”，
> 这是**错误定性**。2026-12-10 通过读取 `/proc/<pid>/mem` 中的 `__log_buf` 并用
> `ptrace` + `KVM_GET_ONE_REG` 抓取实时 vCPU PC，发现当时实际卡在
> `raid6_select_algo` 的 `while ((j1 = jiffies) == j0) cpu_relax();` 死循环
> （没带 `--irq` 导致 GIC 缺失、`jiffies` 冻结），并非停在 `WFI`。

修复以下四个问题后（详见 §4.1 调试档案 ⑪-⑭），本机（Lima 嵌套 KVM）可完整引导至
`/init` 并自动关机退出，全程约 15 秒，VMM 进程退出码为 0：

```
[    0.000000] psci: PSCIv1.3 detected in firmware.          ← 设置 KVM_ARM_VCPU_PSCI_0_2 后生效
[    0.020649] GICv3: 32 SPIs implemented
[    0.020649] arch_timer: cp15 timer running at 24.00MHz (virt).
[    0.927300] 9000000.uart: ttyAMA0 at MMIO 0x9000000 (irq = 13, base_baud = 0) is a PL011 rev0
[    0.945893] printk: console [ttyAMA0] enabled
[    4.092524] Run /init as init process

========================================
  Hello from toyvmm! Linux has booted.
  Linux 7.0.14 on aarch64
  Try: cat /proc/cpuinfo | head -5
  Try: echo wow, a real kernel
========================================

  [init] 演示完成，10 秒后通过 PSCI SYSTEM_OFF 自动关机。
[   14.335536] reboot: Power down

[toyvmm] guest system event (reason=1) —— Linux powered off
[toyvmm] === VM stopped ===
```

回归验证：`cargo test` 通过；阶段 2 裸机 guest（`./target/debug/toyvmm guest/guest.bin`）
输出与阶段 2 基线一致（`MMIO ops 47, TX chars 46`）；`fdtdump | dtc -I dtb -O dts` 正常反编译。

### 4.1 本阶段踩的新坑（调试档案续）

**⑩ 设备寄存器必须按访问宽度填充**：我们的 PL011 只处理了 1 字节访问
（`if data.len() == 1`），裸 guest 的 `ldrb` 从没暴露问题；Linux 驱动用
32 位 `readl(FR)` 读到的是 kvm_run 共享内存里的**旧数据**——恰好 TXFF 位为 1，
于是 `pl011_console_putchar` 在 `while (FR & TXFF)` 里死循环。
症状极其诡异：guest 活着（每秒 2.7 万次 MMIO），但 0 字符输出。
修复：`data.fill(0); data[0] = fr;`。
**教训：MMIO 设备要按访存宽度（1/2/4/8 字节）返回完整数据；调试时先统计
MMIO 地址分布**——13 万次/5 秒全部命中 0x09000018 的 FR，比任何猜测都快。

**⑪ Linux 模式漏传 `--irq` → `raid6_select_algo` 死等 `jiffies` 烧满 1 个核**：
`fdt.rs` 无条件声明了 `arm,gic-v3` 和 `arm,armv8-timer`，但 `linux.rs` 不加 `--irq`
就不创建 vGIC。内核读 GICD 全 0，放弃 GIC 与 arch_timer，`jiffies_64` 永远停在
`INITIAL_JIFFIES`。启动到 `subsys_initcall(raid6_select_algo)` 时，
`lib/raid6/algos.c` 中 `while ((j1 = jiffies) == j0) cpu_relax();` 变成关抢占、
屏蔽 IRQ 的 5 指令死循环（`ldr/cmp/b.ne/yield/b`）。因无 `WFI`、无 MMIO exit，
宿主机 `strace` 0 次系统调用，vCPU 在 `KVM_RUN` 内 100% 空转。
**教训：判断 VMM 高 CPU 先用 `strace -c` 分流；Guest 内死循环用 `System.map` +
`KVM_GET_ONE_REG` 定位 PC，不要只凭 MMIO 计数猜测停在 `WFI`。**

**⑫ `busybox --install -s` 生成绝对路径死链接 → `No working init found`**：
`tools/mkinitrd.sh` 原先用 `"$TMP/bin/busybox" --install -s "$TMP/bin"` 安装 applet
软链接。实测 busybox 会解析 `/proc/self/exe` 生成指向 `/tmp/tmp.xxx/bin/busybox`
的**绝对路径**软链接，打包后全部失效，导致 `/init`（`#!/bin/sh`）返回 `-ENOENT (-2)`。
修复：遍历 `busybox --list`，用 `ln -sf busybox "$TMP/bin/$applet"` 创建同目录相对软链接。
另外 `echo o > /proc/sysrq-trigger` 只是 `schedule_work_on` 异步关机，PID 1 紧接着退出
会触发 `Attempted to kill init!` panic；改用同步的 `poweroff -f`。

**⑬ `KVM_ARM_VCPU_INIT` 未开 `KVM_ARM_VCPU_PSCI_0_2` → PSCI 关机/重启无效**：
KVM 在 vCPU 未声明该 feature 位时只实现 PSCI v0.1（内核 `include/kvm/arm_psci.h`），
`PSCI_VERSION` / `SYSTEM_OFF` / `SYSTEM_RESET` 全部返回 `-1`，日志显示
`PSCIv65535.65535`；panic 重启失败后掉进 `machine_restart()` 的 `while (1);`
（单条 `b .` 指令）再次烧满 CPU。修复：`kvi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;`
（对照 firecracker `src/vmm/src/arch/aarch64/vcpu.rs` 的 `default_kvi`）。

**⑭ PL011 作为 AMBA PrimeCell 设备的三个匹配条件**：
`amba-pl011` 是 AMBA 总线驱动，仅注册驱动不会 probe 普通 platform_device：
1. FDT `compatible` 必须为 `"arm,pl011", "arm,primecell"`（`drivers/of/platform.c`
   据此创建 `amba_device`）；
2. FDT `clock-names` 必须为 `"apb_pclk"`（`drivers/amba/bus.c` 的
   `amba_get_enable_pclk` 按此名字取时钟）；
3. 设备模型必须实现 `0xfe0..0xffc` 的 PrimeCell ID 寄存器：`PeriphID = 0x00041011`
   （`[0x11, 0x10, 0x04, 0x00]`）与 `CellID = 0xb105f00d`（`[0x0d, 0xf0, 0x05, 0xb1]`），
   否则 `amba_read_periphid` 返回 `-ENODEV`。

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
