# 从键盘到 Guest：PL011 电平中断全链路详解

本文专门解释 minivm 中“用户按下一个键，Linux guest 如何通过中断收到它”的完整过程。重点不是背寄存器，而是分清三个问题：

1. **字节在哪里？** 从宿主机 stdin 进入 VMM 的 PL011 RX 队列。
2. **如何通知？** 宿主机信号负责唤醒 VMM，vGIC 中断负责通知 guest。
3. **如何取走？** guest 读取 `UARTDR`，通过 `KVM_EXIT_MMIO` 从 RX 队列弹出字节。

阅读前建议先了解 `KVM_RUN` 和 MMIO exit；相关基础见 `docs/phase2-minimal-vm.md`，设备模型总览见 `docs/phase3-devices-and-interrupts.md`。

## 1. 先分清两种“中断”

这条链路里有两种完全不同、容易混淆的通知机制：

| 通知 | 发送者 → 接收者 | 作用 | 是否携带键盘字节 |
|---|---|---|---|
| 宿主机 `SIGUSR1` | stdin 输入线程 → VMM 主线程 | 打断阻塞中的 `KVM_RUN`，让 VMM 处理输入 | 否 |
| guest SPI33 | VMM → KVM vGIC → guest vCPU | 通知 guest：PL011 有接收数据 | 否 |

键盘字节保存在 VMM 的 `Pl011.rx` 队列里。guest 最后读取 `UARTDR` 时才取走它：

```text
用户按下 'a'
    │
    ▼
宿主机 stdin = 0x61
    │
    ▼
InputPump 的共享队列 = [0x61]
    │  SIGUSR1 只负责唤醒 VMM 主线程
    ▼
Pl011.rx = [0x61]
    │
    ▼
KVM_IRQ_LINE(SPI33, level=1)
    │
    ▼
KVM vGIC → Linux IRQ 异常 → PL011 驱动
    │
    ▼
guest readl(UARTDR)
    │
    ▼
KVM_EXIT_MMIO，VMM 执行 rx.pop_front() = 0x61
    │
    ▼
data[0] = 0x61，KVM 完成 guest 的 MMIO 读指令
    │
    ▼
Linux PL011 驱动 → TTY → shell 的 stdin
```

因此，**`KVM_IRQ_LINE` 传递的是“有数据”这个状态，`KVM_EXIT_MMIO` 才传递实际字符。**

## 2. VMM 与 guest 的硬件契约

### 2.1 PL011 地址和寄存器

minivm 把 PL011 放在 guest 物理地址 `0x0900_0000`，中断为 GIC INTID 33：

```rust
pub const PL011_MMIO_BASE: u64 = 0x0900_0000;
pub const PL011_SPI: u32 = 33;
```

见 `src/serial.rs:29-35`。输入相关寄存器如下：

| 偏移 | 寄存器 | 本实验中的作用 |
|---:|---|---|
| `0x00` | `UARTDR` | 读：弹出 RX 队首字节；写：向宿主机终端输出字符 |
| `0x18` | `UARTFR` | bit4 `RXFE`：1 表示 RX 队列为空 |
| `0x38` | `UARTIMSC` | bit4 `RXIM`：1 表示允许 RX 中断 |
| `0x3c` | `UARTRIS` | bit4 表示原始 RX 事件；minivm 派生为“RX 队列非空” |
| `0x40` | `UARTMIS` | `RIS & IMSC`，驱动据此判断是否为未屏蔽 RX 中断 |

这些偏移来自 ARM PrimeCell PL011 文档 DDI0183，定义和说明见 `src/serial.rs:37-66`。

### 2.2 电平中断的核心公式

minivm 使用高电平触发：

```text
RXRIS = RX 队列非空
RXMIS = RXRIS && RXIM
中断线电平 = RXMIS
```

换成 Rust 就是 `src/serial.rs:154-163`：

```rust
let ris_rx = !self.rx.is_empty();
let level = ris_rx && (self.imsc & RXIM) != 0;
if self.notified_level != Some(level) {
    self.pending_level = Some(level);
}
```

由此得到四个重要结论：

- RX 有数据但 `RXIM=0`：`RIS=1`，中断线仍为低；
- 打开 `RXIM` 时若 RX 已有数据：中断线立即需要拉高；
- 高电平期间又收到多个字节：状态仍为高，不产生新的边沿；
- guest 只读走一部分字节：队列仍非空，中断线继续保持高；
- 只有读空队列或关闭 `RXIM`，中断线才拉低。

所以它不是“每收到一个字节就打一个脉冲”，而是“只要还有未处理数据，就一直请求服务”。

## 3. 中断能够到达 Linux 的前提

`KVM_IRQ_LINE` 只是链路的中间一环。VMM、设备树、GIC、UART 和 CPU 必须全部配置正确。

### 3.1 VMM 创建内核 vGICv3

`src/gic.rs:38-81` 按以下顺序初始化：

1. `KVM_CREATE_DEVICE`：在 VM fd 上创建 `KVM_DEV_TYPE_ARM_VGIC_V3`，得到 vGIC 设备 fd；
2. `KVM_SET_DEVICE_ATTR`：设置 GICD 地址 `0x0800_0000`；
3. `KVM_SET_DEVICE_ATTR`：设置 GICR 地址 `0x080a_0000`；
4. `KVM_DEV_ARM_VGIC_GRP_NR_IRQS`：声明 64 个中断；
5. `KVM_DEV_ARM_VGIC_CTRL_INIT`：让内核校验并激活 vGIC。

`kvm_device_attr` 的关键字段：

- `group`：正在配置地址、数量还是控制命令；
- `attr`：组内属性编号；
- `addr`：指向宿主机用户态数据的指针，不是 guest 物理地址；
- `flags`：本路径为 0。

所有 vCPU 必须先创建，再初始化 vGIC，最后才能 `KVM_RUN`。Linux 启动路径在 `src/linux.rs:160-176` 遵守这个顺序。

串口使用 `Pl011::new(Some(PL011_SPI))` 连接中断控制器，见 `src/linux.rs:194-204`。轮询模式传 `None`，设备不会尝试调用 `KVM_IRQ_LINE`。

### 3.2 FDT 告诉 Linux 中断如何连接

GIC 节点声明 `#interrupt-cells = 3`，见 `src/fdt.rs:244-264`。UART 节点在 `src/fdt.rs:307-326` 声明：

```text
interrupts = <0 1 4>;
```

三个 cell 的含义：

| 值 | 含义 |
|---:|---|
| `0` | SPI（Shared Peripheral Interrupt） |
| `1` | SPI 编号 1；GIC INTID = 32 + 1 = 33 |
| `4` | 高电平触发（`IRQ_TYPE_LEVEL_HIGH`） |

这里同时存在两种编号：

```text
FDT SPI 编号 1  ↔  GIC INTID 33  ↔  KVM_IRQ_LINE 编码 0x01000021
```

Linux `/proc/interrupts` 第一列还可能显示另一个动态分配的 Linux IRQ 号，例如实测为 13。这个 13 是 Linux 软件编号，不应写进 FDT 或 `KVM_IRQ_LINE`；同一行中的 `GICv3 33` 才对应硬件 INTID。

### 3.3 guest 自己也要打开各级开关

Linux 驱动和 GIC 驱动会完成这些工作；手写裸机 guest 则必须自己完成：

1. GICD/GICR 初始化并使能 SPI33；
2. 配置 SPI33 的分组、优先级、路由和电平触发方式；
3. 使能 CPU interface 和对应中断组；
4. 清除 `DAIF.I`，允许 CPU 接收 IRQ；
5. 写 `UARTIMSC.RXIM=1`，允许 PL011 发出 RX 中断；
6. 安装异常向量表或注册 Linux 中断处理函数。

手写版本可对照 `guest/guest_irq.s:21-73`。当前该手写 guest 的 SPI/PPI 投递仍有 guest 侧初始化问题；Linux guest 的同一 vGIC 链路已经实际运行验证。

## 4. 全链路逐步拆解

下面假设 Linux 已完成初始化，RX 队列为空，`RXIM=1`，vCPU 正阻塞在 `KVM_RUN`。

### 第 1 步：终端进入 raw 模式

`RawModeGuard::new()` 在 stdin 是 TTY 时调用 `cfmakeraw`，见 `src/term.rs:20-31`。这样按键可以立即按字节读取，无需等待宿主机终端的一行输入结束。

使用管道自动喂输入时，stdin 不是 TTY，因此不会修改终端属性。

### 第 2 步：stdin 线程读取字节

`InputPump::start()` 创建 `Arc<Mutex<VecDeque<u8>>>` 并启动输入线程，见 `src/term.rs:63-87`：

```rust
let n = libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), 64);
q2.lock().unwrap().extend(&buf[..n as usize]);
libc::tgkill(libc::getpid(), main_tid, libc::SIGUSR1);
```

参数含义：

- `STDIN_FILENO`：宿主机标准输入 fd 0；
- `buf`：一次最多读取 64 字节；
- `main_tid`：启动输入泵时记录的 VMM 主线程 TID；
- `tgkill(pid, tid, sig)`：向指定进程中的指定线程发信号，避免老版本 glibc 的 `pthread_kill` 用法差异。

输入线程只写共享队列，不直接碰 `Pl011`。这避免了它修改设备状态的同时，主线程正在处理 MMIO 所产生的数据竞争。

### 第 3 步：SIGUSR1 让 KVM_RUN 返回 EINTR

信号处理函数故意为空，见 `src/term.rs:45-57`。安装 handler 时没有设置 `SA_RESTART`，所以阻塞中的 `KVM_RUN` 会被打断，而不是自动重启。

主循环处理：

```rust
Err(e) if e.errno() == libc::EINTR => {}
```

见 `src/linux.rs:266`。这次返回只表示“该回到 VMM 处理事件了”，不是虚拟机异常，也不是键盘数据。

标准信号不排队，而且信号可能在主线程不处于 `KVM_RUN` 时到达。因此正确性依赖共享队列：每轮主循环都会主动 `input.drain()`，信号只是降低延迟的唤醒优化。

### 第 4 步：主循环把字节放进 PL011 RX 队列

Linux 主循环 `src/linux.rs:235-240`：

```rust
let bytes = input.drain();
if !bytes.is_empty() {
    serial_dev.borrow_mut().push_input(&bytes);
}
serial::inject_pending_irqs(&vm, &serial_dev)?;
```

`push_input` 将字节追加到设备队列并重算电平，见 `src/serial.rs:140-144`。

设备不直接调用 KVM，而是记录 `pending_level`。这种分层让设备模型只负责硬件状态，主循环统一掌握注入时机。

### 第 5 步：VMM 拉高 SPI33

`inject_pending_irqs` 取出电平变化，见 `src/serial.rs:181-197`：

```rust
let irq = u32::from(KVM_ARM_IRQ_TYPE_SPI)
    << KVM_ARM_IRQ_TYPE_SHIFT
    | spi;
vm.set_irq_line(irq, level)?;
```

其底层是 VM fd 上的 `KVM_IRQ_LINE` ioctl。ARM 的 `irq` 字段不是裸 INTID：

```text
irq = type << 24 | INTID
    = 1    << 24 | 33
    = 0x01000021
```

`level=true` 表示拉高，`false` 表示拉低。裸传 33 会被解码成其他中断类型，实测会返回 `ENXIO`。

ioctl 成功只表示 KVM 接受了电平状态，不等于 guest 已经执行完中断处理函数。

### 第 6 步：vGIC 和 CPU 处理 IRQ

再次进入 `KVM_RUN` 后，若 SPI33 已使能、路由到当前 vCPU、优先级允许且 `DAIF.I=0`，vCPU 进入 IRQ 异常。

在 Linux 中，概念路径是：

```text
GIC 异常分发
  → 应答中断（读取 ICC_IAR）
  → 找到注册的 PL011 handler
  → PL011 读取 UARTMIS，确认 RX 中断
  → 读取 UARTDR，把字符交给 TTY
  → 写 ICC_EOIR 结束中断
```

GIC 的 pending/active 与 CPU 的应答/EOI 是中断生命周期；PL011 的 RX 队列非空是外设请求服务的持续原因。两层状态相关但不相同。

手写 guest 的对应 ISR 位于 `guest/guest_irq.s:79-91`：读 `ICC_IAR1_EL1`、检查 INTID 33、读 `UARTDR`、最后写 `ICC_EOIR1_EL1`。

### 第 7 步：guest 读 UARTDR，KVM 退出到 VMM

Linux 或裸机 guest 读取 `0x0900_0000` 时，该 GPA 没有登记为 RAM，而是 PL011 MMIO：

1. KVM 以 `VcpuExit::MmioRead(addr, data)` 返回；
2. `src/linux.rs:251-255` 调用 `bus.dispatch_read(addr, data)`；
3. `src/bus.rs:46-50` 找到 `[0x0900_0000, 0x0900_1000)` 对应的设备；
4. Bus 把绝对地址转成偏移 `0x00`，调用 `Pl011::read`；
5. `src/serial.rs:202-209` 弹出队首字节：

```rust
let b = self.rx.pop_front().unwrap_or(0);
data.fill(0);
data[0] = b;
self.update_irq_level();
```

VMM 返回 `KVM_RUN` 后，KVM 用 `data` 完成 guest 原来的加载指令。到这一刻，字符才真正进入 guest 寄存器。

### 第 8 步：读空后拉低电平

如果刚才读走了最后一个字节，`update_irq_level()` 算出 `level=false`。主循环处理完 MMIO 后，在再次进入 guest 前调用：

```rust
serial::inject_pending_irqs(&vm, &serial_dev)?;
```

见 `src/linux.rs:271`。这执行 `KVM_IRQ_LINE(SPI33, 0)`，撤销外设中断请求，然后才恢复 guest 执行 ISR 后续指令和 EOI。

如果队列里还有字符，电平保持高，驱动通常会继续读，直到 FIFO 为空。若电平该拉低却没有拉低，EOI 后可能再次进入中断，形成“中断风暴”。

## 5. 一次输入的状态变化

以 RX 已有 A/B、随后 C 到达为例：

| 动作 | RX 队列 | `RIS` | `MIS`（RXIM=1） | 电平事件 |
|---|---|---:|---:|---|
| 初始收到 A/B，打开 RXIM | `[A,B]` | `0x10` | `0x10` | `true` 一次 |
| 高电平期间收到 C | `[A,B,C]` | `0x10` | `0x10` | 无变化 |
| guest 读走 A | `[B,C]` | `0x10` | `0x10` | 无变化 |
| guest 读走 B | `[C]` | `0x10` | `0x10` | 无变化 |
| guest 读走 C | `[]` | `0x00` | `0x00` | `false` 一次 |

`irq_injections` 统计的是 VMM 下发的**电平变化次数**，不是键盘字节数，也不严格等于 Linux `/proc/interrupts` 的计数。

如果输入线程一次读到 `abc\n` 四个字节，它们可能一起进入 RX 队列，只产生一次拉高；PL011 驱动一次中断处理中可以取走多个字节。因此不能要求“输入四个字符，中断计数恰好增加四”。

## 6. 为什么注入点的位置很重要

Linux 主循环有两次串口电平下发：

```text
循环顶部：
    drain(stdin 队列)
    push_input
    inject_pending_irqs   ← 新输入的高电平必须在 KVM_RUN 前注入
    KVM_RUN

MMIO exit 后：
    dispatch_read/write
    inject_pending_irqs   ← guest 读空后的低电平必须在恢复 guest 前注入
```

对应 `src/linux.rs:235-245` 和 `src/linux.rs:271`。

若把新输入的高电平注入移到 `KVM_RUN` 后面，guest 睡眠时 `KVM_RUN` 可能一直不返回：VMM 手里已有字节和拉高意图，却永远没有机会下发。若读空后忘记拉低，则 vGIC 看到的仍然是持续请求。

## 7. 运行实验

所有命令在项目根目录执行。准备：

```bash
cargo build --examples
make -C guest
```

### 7.1 实验一：观察 IMSC 如何屏蔽中断

```bash
cargo run --example pl011_imsc
```

该实验不启动 KVM，直接操作真实 `Pl011` 模型。关键预期输出：

```text
[状态] 收到 A，但 RXIM=0: RIS=0x10, MIS=0x00
[注入] 屏蔽时不通知 CPU: 无电平变化
[状态] 打开 RXIM 后: RIS=0x10, MIS=0x10
[注入] 事件变为未屏蔽: INTID=33, level=true
[状态] 再次关闭 RXIM: RIS=0x10, MIS=0x00
[注入] 撤销中断线: INTID=33, level=false
```

观察重点：收到数据后，`RIS` 不随屏蔽位消失；只有 `MIS` 和中断线被 `IMSC` 控制。

### 7.2 实验二：观察电平保持与撤销

```bash
cargo run --example pl011_irq_level
```

关键预期输出：

```text
[电平] RX 队列有 A/B，打开 RXIM: INTID=33, level=true
[电平] 高电平期间又收到 C: 无变化
[电平] 读走 A 后仍为高电平: 无变化
[电平] 最后一个字节被读走: INTID=33, level=false
[状态] FR=0x90，bit4 RXFE=1 表示 RX 已空
```

这个实验直接验证第 5 节的状态表。

### 7.3 实验三：检查 FDT 中断三元组

```bash
cargo run --example fdtdump > /tmp/minivm.dtb
dtc -I dtb -O dts /tmp/minivm.dtb -o /tmp/minivm.dts
```

在 `/tmp/minivm.dts` 的 `uart@9000000` 节点中应看到：

```text
reg = <0x00 0x9000000 0x00 0x1000>;
interrupts = <0x00 0x01 0x04>;
```

需要安装 `dtc`，通常来自 `device-tree-compiler` 软件包。

### 7.4 实验四：在 Linux 中观察真实计数

```bash
cargo run --example linux_irq
```

进入 shell 后执行：

```sh
cat /proc/interrupts
dmesg | grep -Ei 'pl011|ttyAMA|gic'
readlink -f /sys/class/tty/ttyAMA0/device
```

实测关键输出形如：

```text
9000000.uart: ttyAMA0 at MMIO 0x9000000 (irq = 13, ...) is a PL011 rev0
13:  1  GICv3  33 Level  uart-pl011
```

再输入一些字符并重新执行 `cat /proc/interrupts`，观察 `uart-pl011` 行。计数可能按批增长，不要求等于字符数。完成后执行：

```sh
poweroff -f
```

VMM 预期打印 `Linux powered off` 并正常退出。

## 8. 动手改一改

以下实验会临时修改 `src/serial.rs`。修改前先保存原内容，实验后恢复并重跑对应入口。

### 8.1 让 RXIM 永远无法打开

把 `UARTIMSC_OFFSET` 写分支中的：

```rust
self.imsc = mmio_le_u32(data);
self.update_irq_level();
```

临时改成：

```rust
self.imsc = 0;
self.update_irq_level();
```

再运行：

```bash
cargo run --example pl011_imsc
```

预期：即使 guest 试图打开 RXIM，`MIS` 仍为 0，始终没有 `level=true`。这模拟“GIC 全部配置正确，但外设自己的中断开关没开”。

### 8.2 读空队列后忘记重算电平

临时删除 `UARTDR_OFFSET` 读分支末尾的：

```rust
self.update_irq_level();
```

再运行：

```bash
cargo run --example pl011_irq_level
```

预期：最后一个字节已经被读走，最后的 `level=false` 消失。若放到真实中断路径中，vGIC 会继续看到高电平，guest 可能反复进入已经没有数据可读的 ISR。

### 8.3 把输入中断伪装成边沿触发

把 `src/fdt.rs:321` 的第三个 cell 从 `4` 改为 `1`（上升沿），重新运行 FDT 实验确认描述发生变化，再尝试 `linux_irq`。

观察重点：VMM 实际实现的是持续电平，而 FDT 描述的是边沿，二者语义不再一致。该配置可能被 vGIC/Linux 拒绝，也可能表现为输入中断异常；具体结果取决于内核配置检查。实验后恢复为 `4`。

## 9. 排查问题时应看哪一层

| 现象 | 优先检查 |
|---|---|
| 按键后 VMM 完全不处理输入 | stdin 是否读到、共享队列是否有数据、主循环是否从 `KVM_RUN` 返回 |
| `RIS=0x10` 但没有中断 | `UARTIMSC.RXIM` 是否为 1 |
| `KVM_IRQ_LINE` 返回 `ENXIO` | ARM irq 字段是否使用 `type << 24 | INTID` 编码 |
| `KVM_IRQ_LINE` 返回 `EINVAL` | 是否创建并 INIT vGIC，是否给轮询模式错误传入了 SPI |
| Linux 没有 `ttyAMA0` | FDT `compatible/reg`、PL011 PrimeCell ID 和时钟 |
| Linux 有串口但没有 RX 中断 | FDT `<0 1 4>`、GIC 使能/路由、CPU `DAIF.I`、UARTIMSC |
| 中断反复进入但读不到数据 | 读空后是否调用 `update_irq_level` 并下发 `level=false` |
| 中断数不等于按键数 | 是否把电平状态误理解成每字节一个脉冲；检查是否批量读取 |

推荐按以下顺序定位，避免一开始就怀疑 KVM：

```text
共享输入队列
  → Pl011.rx
  → RIS/MIS
  → pending_level
  → KVM_IRQ_LINE 返回值
  → vGIC pending/active/enable/route
  → guest 异常入口
  → UARTDR MMIO read
  → Linux TTY
```

`examples/gicstate.rs` 可观察 vGIC 寄存器；`examples/pl011_trace.rs` 可观察 UARTDR 的 MMIO 访问。

## 10. 与 firecracker 生产实现的对照

以下路径相对于本项目根目录，firecracker 仓库位于 `../..`，仅作阅读参考。

| minivm | firecracker | 对照点 |
|---|---|---|
| `src/term.rs`：stdin 专用线程 + 共享队列 | `../../src/vmm/src/devices/legacy/serial.rs`：event manager 处理 stdin fd | 都把宿主机输入与 vCPU/MMIO 执行解耦 |
| `Pl011::push_input`：`src/serial.rs:140-144` | `raw_input` / `enqueue_raw_bytes`：`../../src/vmm/src/devices/legacy/serial.rs:76-89` | 都是把字节送入串口 RX 缓冲；生产实现检查 FIFO 容量 |
| 设备记录 `pending_level`，主循环显式 `KVM_IRQ_LINE` | `EventFdTrigger::trigger` 写 eventfd：`../../src/vmm/src/devices/legacy/mod.rs:31-42` | 都是“设备产生通知，KVM 完成虚拟中断注入” |
| 每次电平变化调用 `vm.set_irq_line` | 串口注册时 `vm.register_irq`：`../../src/vmm/src/device_manager/mmio.rs:416-442` | firecracker 预先绑定 eventfd 与 GSI，设备触发时无需经过 minivm 这种主循环轮询 |
| `src/gic.rs` | `../../src/vmm/src/arch/aarch64/gic/gicv3/mod.rs` | 都使用内核 vGICv3，管理 Distributor/Redistributor 和初始化顺序 |
| 简化 `VecDeque<u8>`，无容量上限 | `vm_superio::Serial` + 有界 FIFO + buffer-ready eventfd | 生产实现还处理背压、流控、指标和事件重新注册 |

firecracker 的 `register_irq` 在 `../../src/vmm/src/vstate/vm.rs:713-726` 调用 `register_irqfd` 并设置 IRQ routing。串口设备之后写 eventfd，KVM 根据已注册路由注入中断。minivm 显式写出 `level=true/false`，更适合观察电平语义；firecracker 的 irqfd 更适合事件驱动的多线程设备模型。

## 11. 自测题与参考答案

### 题 1：能不能在 stdin 线程里直接调用 `KVM_IRQ_LINE`，省去主循环？

**答案：** 当前结构不适合这样做。stdin 线程与主线程会并发访问 `Pl011` 的 RX 队列、`IMSC` 和电平状态，需要重新设计同步与注入时序。当前方案让 stdin 线程只写加锁的输入队列，设备状态和 KVM 注入都留在主线程，模型更简单。

### 题 2：`SIGUSR1` 丢失了，键盘字节一定丢失吗？

**答案：** 不一定。字节已经保存在 `Arc<Mutex<VecDeque<u8>>>` 中，主循环每轮都会主动检查。信号只负责及时唤醒；真正的数据可靠性由持久队列保证。

### 题 3：为什么 `KVM_IRQ_LINE` 成功后，guest 仍可能收不到字符？

**答案：** 成功只说明 KVM 接受电平请求。后续还要求 GIC 中断已使能并正确路由、CPU 中断未屏蔽、PL011 `RXIM=1`、guest 有正确处理函数，并且处理函数实际读取 `UARTDR`。

### 题 4：guest 读走一个字符后，为什么中断线不一定拉低？

**答案：** 电平由“RX 队列非空且 RXIM 已使能”决定。只要队列里还有字符，就继续保持高电平；读空后才拉低。

### 题 5：FDT 中为什么写 `<0 1 4>`，而 KVM 注入使用 33？

**答案：** FDT 的 SPI 编号从 0 对应 INTID 32，所以 SPI 1 就是 INTID 33；4 表示高电平。`KVM_IRQ_LINE` 使用实际 INTID，并额外加入类型编码，因此 SPI33 对应 `0x01000021`。

### 题 6：键盘字节是在 `KVM_IRQ_LINE` 中传给 guest 的吗？

**答案：** 不是。该 ioctl 只设置中断线电平。字节在 guest 读取 `UARTDR` 时，由 VMM 在 `VcpuExit::MmioRead` 的 `data` 缓冲区中填入，再由 KVM 完成 guest 的读指令。

## 12. 一句话总结

minivm 的键盘输入中断可以压缩为：

```text
stdin 字节入队
→ SIGUSR1 唤醒 VMM
→ PL011 RX 非空
→ RXIM 允许后拉高 SPI33
→ vGIC 让 guest 进入 IRQ
→ guest 读 UARTDR 触发 MMIO exit
→ VMM 弹出并返回字符
→ 读空后拉低 SPI33
→ guest EOI，TTY 把字符交给 shell
```

其中，**队列保证数据不丢，电平保证未处理数据持续请求服务，MMIO 读完成真正的数据交付。**
