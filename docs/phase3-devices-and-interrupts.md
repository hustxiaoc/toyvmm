# 阶段 3：设备模型 + GICv3 中断 —— 以及一份完整的调试档案

> 前置：阶段 2。本阶段产出物：
> - `src/bus.rs`（MMIO 总线）、`src/serial.rs`（PL011 状态机）、`src/gic.rs`（vGICv3 初始化）
> - `guest/guest_poll.bin`（轮询回显，**完全工作**）、`guest/guest_irq.bin`（中断回显，代码正确）、`guest/guest_timer.bin`（定时器中断，代码正确）
> - `examples/gicstate.rs`、`examples/irqsolo.rs`（VGIC 寄存器观测/注入实验工具）
>
> 运行方式：`./target/debug/toyvmm guest/guest_poll.bin`（轮询）、`... --irq`（中断模式）

---

## 1. 本阶段要回答的问题

阶段 2 的"串口"只有一个寄存器，guest 只能单向输出。真实设备比这复杂：

1. **双向**：guest 能读状态位（"有数据吗？"）并从设备取数据（键盘输入怎么进 guest）
2. **中断**：轮询的代价是什么？（量化：轮询循环 0.5 秒产生 8000+ 次 vm-exit）设备如何"敲 CPU 的门"？
3. **总线**：多个设备时，MMIO exit 怎么路由到正确的设备？

## 2. 原理

### 2.1 MMIO 总线（`src/bus.rs`）

数据结构与 firecracker 的 `vstate/bus.rs` 同构：`(基址, 长度, 设备)` 三元组列表。`KVM_EXIT_MMIO` 到达时按地址区间匹配，把**相对偏移**转交设备。注册时检查区间重叠。设备的全部知识 = "偏移 → 语义"，这就是硬件寄存器手册的本质。

### 2.2 PL011 串口（`src/serial.rs`）

实现了真实 PL011（ARM DDI0183）寄存器的一个诚实子集：

| 偏移 | 寄存器 | 行为 |
|---|---|---|
| 0x00 | UARTDR | 读弹 RX 队列，写转发宿主机终端 |
| 0x04 | UARTRSR | 常 0（无错误状态） |
| 0x18 | UARTFR | bit4 RXFE（队列空）bit7 TXFE（恒 1） |
| 0x24-0x30 | 波特率/线控/控制 | 只存不解释 |
| 0x38 | UARTIMSC | 中断掩码 bit4 RXIM |
| 0x3C/0x40 | UARTRIS/UARTMIS | RIS = 队列非空（状态派生）；MIS = RIS & IMSC |
| 0x10 | 【扩展】关机 | 写 0x1 请求停机（真实串口无此寄存器） |

**中断模型（电平触发，与真实 PL011 一致）**：电平 = RX 队列非空 && RXIM 允许。任何改变该状态的操作（数据到达 / guest 读走数据 / guest 改 IMSC）后重算电平，变化则产生"注入意图"，由主循环统一 `KVM_IRQ_LINE` 下发——设备算意图、VMM 执行注入，与 firecracker 的分层一致。

### 2.3 GICv3 初始化（`src/gic.rs`）

内核态 VGIC（GICv3 有硬件虚拟化扩展，KVM 在内核维护中断状态机，快）。用户态职责 = 物业交付：

```
KVM_CREATE_DEVICE(KVM_DEV_TYPE_ARM_VGIC_V3)     ← 创建
  └ KVM_SET_DEVICE_ATTR × 2  (GRP_ADDR: DIST/REDIST 的 GPA)
  └ KVM_SET_DEVICE_ATTR      (GRP_NR_IRQS: ≥32 且 32 的倍数)
  └ KVM_SET_DEVICE_ATTR      (GRP_CTRL + CTRL_INIT ← 内核校验并激活)
```

顺序是内核强制的：**所有 vCPU 创建之后**才能做，最后才能 KVM_RUN。guest 启动后自己编程 distributor（使能/优先级/分组/路由）和 CPU interface（PMR/IGRPEN），KVM 拦截并模拟这些 MMIO 访问。

### 2.4 guest 侧的中断世界（`guest/guest_irq.s`）

一个 OS 内核启动中断子系统要做的事，guest 一样不落：

1. `VBAR_EL1` 指向 2KiB 对齐的向量表（EL1h 的 IRQ 入口在 0x280）
2. 唤醒 redistributor（GICR_WAKER，轮询 ChildrenAsleep 位）
3. distributor 配置 SPI33：IGROUPR（分组）/IPRIORITYR（优先级）/ICFGR（电平）/ITARGETSR 或 **IROUTER**（路由，ARE=1 时只看 IROUTER）/ISENABLER（使能）
4. CPU interface：ICC_PMR=0xff、ICC_IGRPEN1=1（S3_0_C12_C12_7 等系统寄存器，KVM 模拟）
5. 写 UARTIMSC 开 RX 中断，`daifclr #2` 开 IRQ，`wfe` 睡
6. ISR：ICC_IAR1 应答 → 读 DR 取字符 → 回显 → `q` 则关机 → ICC_EOIR1 结束

### 2.5 信号踢醒（生产 VMM 机制）

主线程阻塞在 KVM_RUN 时 stdin 来了输入，如何注入？**SIGUSR1 打断 KVM_RUN（EINTR）**。两个要点：

- sigaction **不能带 SA_RESTART**（否则被中断的 syscall 自动重启，KVM_RUN 永远回不来）
- **标准信号不排队会丢**：不能把正确性寄托在信号送达上——主循环每次进 KVM_RUN 前都检查一次输入队列做兜底（轮询模式下 guest 高频 MMIO exit，自愈瞬时完成）

## 3. 构建与运行

```bash
cargo build && make -C guest
./target/debug/toyvmm guest/guest_poll.bin        # 轮询回显（完全可用）
./target/debug/toyvmm guest/guest.bin             # 阶段 2 回归
printf 'hiq' | ./target/debug/toyvmm guest/guest_poll.bin   # 管道喂输入
./target/debug/toyvmm guest/guest_irq.bin --irq   # 中断模式（见 §5 环境限制）
```

轮询模式实测：banner 后输入 `hiq` → 回显 `hi` → 干净退出，统计 `MMIO ops 8098, TX chars 52`。

### 3.1 独立观测实验入口

这些入口把“改主程序、加临时打印、跑完再恢复”变成可重复实验。所有命令均在项目根目录执行；
`examples/common/mod.rs` 是前三个入口共用的最小 KVM 运行器，不是独立实验。

| 入口 | 直接运行命令 | 主要观察点 |
|---|---|---|
| 轮询统计 | `(sleep 1; printf 'hiq') \| cargo run --example mmio_poll` | `UARTFR` 的读取次数、总 MMIO 数 |
| MMIO 跟踪 | `(sleep 0.2; printf 'aq') \| cargo run --example pl011_trace` | DR 读写、关机寄存器写入及访问宽度 |
| ioctl 汇总 | `(sleep 1; printf 'hiq') \| cargo run --example kvm_ioctl` | `KVM_RUN` 等 ioctl 次数；需安装 strace |
| IMSC 屏蔽 | `cargo run --example pl011_imsc` | `RIS`、`MIS` 与中断线的区别 |
| 电平状态机 | `cargo run --example pl011_irq_level` | 高电平保持、读空 RX 后拉低 |
| Linux 中断 | `cargo run --example linux_irq` | guest 的 `/proc/interrupts`、`ttyAMA0` |
| vGIC 状态 | `cargo run --example gicstate` | pending/active、使能、路由和触发方式 |
| FDT 反编译 | `cargo run --example fdtdump > /tmp/toyvmm.dtb && dtc -I dtb -O dts /tmp/toyvmm.dtb` | `reg`、`<0 1 4>` 中断三元组 |

`mmio_poll` 使用真实 KVM 和 `guest/guest_poll.bin`。延迟一秒输入时，guest 会在
`guest/guest_poll.s:22-24` 空轮询 `UARTFR`；退出时按方向和偏移打印计数，因此能看到
等待输入如何转化成大量 `KVM_EXIT_MMIO`。次数与机器速度有关，关注数量级而非固定值。

`pl011_trace` 复用同一个真实 VM，但打印每次非 `UARTFR` 的 MMIO 访问。过滤 `0x18`
是为了避免空轮询淹没关键事件。将 stderr 存文件可以把 VMM 跟踪与 guest 串口输出分开：

```bash
(sleep 0.2; printf 'aq') | cargo run --example pl011_trace 2>/tmp/pl011.trace
cat /tmp/pl011.trace
```

预期看到读 `DR(0x00)` 取走 `a`、写 `DR` 回显、最后写教学关机偏移 `0x10`。

`kvm_ioctl` 的父进程通过 `strace -f -e trace=ioctl` 启动自身子进程；只有带
`TOYVMM_IOCTL_CHILD=1` 的子进程运行 VM，避免递归。退出后分别统计 `KVM_RUN`、内存注册、
vCPU 初始化等调用次数，完整跟踪保存在 `/tmp/toyvmm-ioctl-full.txt`。把它与
`examples/common/mod.rs` 的 KVM 调用点逐行对照。

`pl011_imsc` 和 `pl011_irq_level` 直接调用 `src/serial.rs` 的同一个 `Pl011` 类型，
不启动 KVM，因此输出完全确定。前者应依次看到：

```text
收到 A，但 RXIM=0: RIS=0x10, MIS=0x00
打开 RXIM 后:      RIS=0x10, MIS=0x10
再次关闭 RXIM:     RIS=0x10, MIS=0x00
```

后者应看到：RX 中有 A/B 时只产生一次拉高；高电平期间收到 C 不产生新事件；读走 A
后仍无变化；读空 B/C 后才产生 `INTID=33, level=false`。这说明电平表示持续状态。

`linux_irq` 使用阶段 5 的交互式 rootfs。进入 shell 后执行：

```sh
cat /proc/interrupts
dmesg | grep -Ei 'pl011|ttyAMA|gic'
readlink -f /sys/class/tty/ttyAMA0/device
poweroff -f
```

多输入几个字符后再次读取 `/proc/interrupts`，比较 `ttyAMA0` 对应计数，并与 VMM 的
`push_input → RX 队列 → INTID 33 → UARTDR` 路径对照。

#### 两个故意改坏的实验

1. **IMSC 永久屏蔽**：临时把 `src/serial.rs` 的 `UARTIMSC_OFFSET` 写分支改为
   `self.imsc = 0; self.update_irq_level();`，再运行 `pl011_imsc`。预期打开 RXIM 后
   `MIS` 仍为 0，且没有拉高事件。手工恢复原赋值后再验证一次。
2. **遗漏电平重算**：临时删除 `src/serial.rs` 的 `UARTDR_OFFSET` 读分支末尾的
   `self.update_irq_level();`，再运行 `pl011_irq_level`。预期最后队列虽已空，仍没有
   拉低事件，VMM/Guest 若继续运行就会看到中断线卡在高位。手工恢复该行后回归。

## 4. 调试档案：九个真实的坑

按发现顺序排列，每个都是通用工程能力：

**① aarch64 gas 注释**：`#` 是立即数前缀，注释必须用 `//`。

**② KVM_REG_ARM_CORE 的字偏移**（阶段 2 已记录）：略。

**③ ICC_IAR0 vs IAR1 编码**：`S3_0_C12_C8_0` 是 IAR0（group0 应答），group1 是 `S3_0_C12_C12_0`。用错会在 guest 里读到伪中断 1023。objdump 反汇编核验指令（`mrs x4, icc_iar1_el1`）救了场。

**④ glibc < 2.36 的 pthread_kill 段错误**：`pthread_kill(pthread_t)` 在老 glibc 期待的是**线程描述符指针**（不是 TID）。传 TID → 解引用小整数 → SIGSEGV（struct pthread.tid 字段偏移处）。修复：改用 `tgkill(getpid(), tid, sig)`——语义显式、不依赖 glibc 版本。

**⑤ 信号丢失竞态**：输入到达 → tgkill，但若主线程此刻不在 KVM_RUN（在 println 的系统调用里），信号被"吃掉"，数据滞留。修复：主循环顶部兜底检查输入队列，信号只作低延迟优化。

**⑥ 注入与 KVM_RUN 的时序**：电平意图产生在循环顶部，但下发点若隔着一次 KVM_RUN——guest 睡 `wfe` 时 KVM_RUN 不返回，意图永远卡着。修复：收输入和注入必须相邻，注入点紧贴在进入 KVM_RUN 之前。

**⑦ 未建 vGIC 时 KVM_IRQ_LINE 会 EINVAL**：轮询模式下设备也算了电平变化。修复：设备持有 `Option<SPI 号>`，`None` 短路（"未接中断控制器"）。

**⑧ ARM 的 KVM_IRQ_LINE 编码**：裸中断号（33）返回 **ENXIO**！ARM KVM 的 irq 字段编码为 `type << 24 | intid`（type：0=CPU、1=SPI、2=PPI；内核头文件 `KVM_ARM_IRQ_SPI()` 宏）。裸 33 被解码成"type=CPU, intid=33 越界"。编码后 `(1<<24)|33` 调用成功。kvm-ioctls 文档示例里的 `0x01_00_0020` 正是 `SPI(32)` 的编码——当时以为是随手写的值。

**⑨ guest 的 UARTIMSC 忘了写**：bring-up 全套 GIC 配置都做了，唯独没开串口自己的中断掩码——电平模型里 `电平 = 非空 && 允许`，允许位是 0 时一切白搭。教训：**检查清单最后一步永远应该是"设备自身的使能位"**。

## 5. 环境限制：VGIC 投递在本机不可用（最终定性）

完成上述全部修复后，中断依然不投递。做了系统性实验：

| 注入方式 | 结果 |
|---|---|
| KVM_IRQ_LINE (SPI33, 编码正确) | ioctl 成功，无投递 |
| KVM_IRQ_LINE (PPI27, type=2) | ioctl 成功，无投递 |
| KVM_IRQ_LINE (SGI9, type=0) | **ENXIO** |
| KVM_IRQFD（firecracker 生产方案，裸号） | 注册+写入成功，无投递 |
| **ARM 虚拟定时器（KVM 内核直接注入，不经任何 ioctl）** | **也不工作** |

同时用 `KVM_GET_DEVICE_ATTR`（`KVM_DEV_ARM_VGIC_GRP_DIST_REGS`，attr = `mpidr<<32 | offset`）从 VMM 侧读回 guest 的全部配置，**逐字节验证正确**（ISENABLER=0x2、IPRIORITYR=0xa0、IGROUPR=0x2、ICFGR=0、IROUTER=0=MPIDR affinity）。

**结论（⚠️ 2026-12-10 阶段 4 复测修正）**：当时手写汇编 guest（`guest_irq.bin` / `guest_timer.bin`）的 SPI/PPI 中断均未投递，曾据此定性为“本机嵌套 KVM VGIC 投递缺陷”。**阶段 4 用 `--irq` 引导未修改的 Linux 7.0.14 时，vGICv3 + arch_timer PPI 中断完全正常**（GIC 初始化通过、`jiffies` 正常跳动、RAID6 测速正常完成），证明**本机嵌套 KVM 的 VGIC 与虚拟定时器硬件链路是通的**。手写汇编 guest 不触发中断的原因应在 guest 侧 GICv3 初始化细节（如 GICD/GICR 使能顺序、ICC 系统寄存器配置或异常向量表），而非环境限制，留待后续复查。调试工具保留在 `examples/gicstate.rs`（寄存器观测）和 `examples/irqsolo.rs`（注入实验）。

**工程启示**：排障时"用户态三种注入方式 + 内核内建注入"四方对照 + 状态寄存器读回，是把"我的 bug"和"环境 bug"分开的经典手法。这份档案比一帆风顺更有价值。

## 6. 动手实验

1. **量化轮询代价**：轮询模式下输入 `hiq`，看统计 `MMIO ops`（约 8000/半秒）。对比中断模式的理想值（wfe 零 exit，只有注入和串口访问）。这就是操作系统发明中断的理由的虚拟机版。
2. **破环 ICFGR 偏移**：`guest_irq.s` 里 ICFGR2 的偏移 0xC08 是第一版写错的（写成了 0x508，落在优先级区，无害但无效）。把它改成别的错值，用 `examples/gicstate.rs` 读回 ICFGR2 观察。
3. **观测你自己的配置**：在 `gicstate.rs` 里加读 GICD_TYPER（0x004），看内核报告的 SPI 数；改 NR_IRQS 为 32 看 INIT 是否拒绝 SPI33 的存在。
4. **（有 KVM 全虚拟化支持的机器）跑通中断模式**：`--irq` + `guest_irq.bin`，输入字符观察 `IRQ SPI33 -> true/false` 日志和回显。

## 7. 对照 firecracker

| 我们 | firecracker | 说明 |
|---|---|---|
| `bus.rs` 线性 Vec | `vstate/bus.rs` | 同构，生产版多了区间树/中断冲突检查 |
| `serial.rs` | `devices/legacy/serial.rs` | 生产版完整 PL011（DMA/环形缓冲/EventFd），我们的是诚实子集 |
| 电平模型 + `KVM_IRQ_LINE` | **KVM_IRQFD + eventfd** | 见下 |
| 信号踢醒 | 信号踢醒（vcpu 线程） | 同款机制，firecracker 还多一层 EventFd 聚合 |
| `gic.rs` 初始化 | `arch/aarch64/gic/gicv3.rs` | 顺序完全一致（create → addr ×2 → nr_irqs → init），他们还管理 ITS |

**为什么 firecracker 用 IRQFD 而非 KVM_IRQ_LINE**：irqfd 把"注入"变成一次 eventfd write（设备线程自己就能触发，无需 VMM 主循环参与），天然适配多线程设备模型；缺点是失去电平语义的显式 deassert（用 resample 或边缘语义补足）。我们的电平模型用 KVM_IRQ_LINE 更直观，教学上先理解电平，生产上理解 irqfd 的动机。

## 8. 自测参考答案（阶段 2 遗留 + 本阶段）

阶段 2 自测 4 的延伸：**为什么中断模式下 guest 的 wfe 能睡而轮询模式不能？** WFE/WFI 在 guest 里是"等待事件"的低功耗指令，KVM/硬件保证有 pending 中断时唤醒——这是"睡眠-唤醒"契约，轮询则没有这个机制，只能靠持续烧 exit 检查状态。
