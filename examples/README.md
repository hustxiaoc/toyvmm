# examples 实验指南

本目录提供可独立运行的小型实验，用来观察正式 VMM 中的关键环节：串口 MMIO、PL011 中断状态、KVM ioctl、vGIC 注入和 FDT 生成。实验入口直接复用 `src/` 中的设备模型或 KVM 封装，便于修改单个变量后对比结果。

## 1. 运行前准备

所有命令都在 **toyvmm 项目根目录**执行，不要在 `examples/` 目录内执行。

基础环境：

- Linux aarch64，Rust 工具链可用；
- 需要启动 VM 的实验要求当前用户可读写 `/dev/kvm`；
- `make`、GNU `as` 和 `objcopy` 用于构建裸机 guest；
- `kvm_ioctl` 额外需要 `strace`；
- 反编译 `fdtdump` 的输出额外需要 `dtc`（通常由 `device-tree-compiler` 软件包提供）。

先构建全部实验和裸机 guest：

```bash
cargo build --examples
make -C guest
```

`linux_irq` 还依赖以下文件：

```text
assets/kernel.img
assets/initrd-rootfs.cpio.gz
assets/rootfs.ext4
```

仓库已提供这些文件。若重新生成 rootfs，执行 `./tools/mkrootfs.sh`。

## 2. 实验总览

| 实验入口 | 是否运行 guest | 主要用途 |
|---|---:|---|
| `mmio_poll` | 是 | 统计轮询串口产生的 MMIO exit |
| `pl011_trace` | 是 | 跟踪 PL011 的关键 MMIO 读写 |
| `kvm_ioctl` | 是 | 用 `strace` 统计 VMM 发起的 KVM ioctl |
| `pl011_imsc` | 否 | 对比 `RIS`、`MIS` 与中断屏蔽位 |
| `pl011_irq_level` | 否 | 观察电平中断的拉高、保持和拉低 |
| `linux_irq` | 是 | 从真实 Linux guest 内观察串口中断 |
| `gicstate` | 是 | 读回 vGIC 寄存器并尝试 SPI、irqfd、SGI 注入 |
| `irqtest` | 否 | 快速检查 vGIC 初始化及注入 API 的返回值 |
| `irqsolo` | 是 | 在 vCPU 运行期间注入 SPI33 和 PPI27 |
| `fdtdump` | 否 | 将 toyvmm 生成的 DTB 写到标准输出 |

`common/mod.rs` 是 `mmio_poll`、`pl011_trace`、`kvm_ioctl` 共用的最小 KVM 运行器，不是独立实验入口。

## 3. 串口 MMIO 与 ioctl 实验

### 3.1 `mmio_poll`：量化轮询代价

运行 `guest/guest_poll.bin`，按读写方向和 PL011 寄存器偏移统计 MMIO 访问。重点观察 guest 等待输入时反复读取 `UARTFR`（偏移 `0x18`）产生的大量 `KVM_EXIT_MMIO`。

```bash
(sleep 1; printf 'hiq') | cargo run --example mmio_poll
```

其中 `h`、`i` 会被 guest 回显，`q` 触发教学用关机路径。退出时打印各寄存器访问次数、总 MMIO 数和串口发送字符数。具体次数随机器速度和输入延迟变化，应关注数量级。

也可以直接运行并手工输入，输入 `q` 退出：

```bash
cargo run --example mmio_poll
```

实现：`mmio_poll.rs` 调用 `common/mod.rs` 中的 `run_poll_guest`，统计逻辑位于共用运行器内。

### 3.2 `pl011_trace`：跟踪关键串口访问

复用同一个轮询 guest，但逐次打印 PL011 的 MMIO 读写；高频 `UARTFR` 轮询会被过滤，避免淹没关键事件。

```bash
(sleep 0.2; printf 'aq') | cargo run --example pl011_trace
```

预期看到：

1. 从 `DR`（偏移 `0x00`）读走字符 `a`；
2. 向 `DR` 写入回显字符；
3. 最后向教学关机偏移 `0x10` 写入数据。

日志写到 stderr，可单独保存后查看：

```bash
(sleep 0.2; printf 'aq') | cargo run --example pl011_trace 2>/tmp/pl011.trace
cat /tmp/pl011.trace
```

跟踪记录包含访问方向、guest 物理地址、访问宽度和数据，可用来检查 MMIO 字节序及访问宽度。

### 3.3 `kvm_ioctl`：统计 KVM 系统调用

父进程通过 `strace -f -e trace=ioctl` 启动自身子进程，子进程运行与 `mmio_poll` 相同的 VM。退出后汇总 `KVM_CREATE_VM`、`KVM_SET_USER_MEMORY_REGION`、`KVM_CREATE_VCPU`、`KVM_ARM_VCPU_INIT`、`KVM_SET_ONE_REG`、`KVM_RUN` 等调用次数。

```bash
(sleep 1; printf 'hiq') | cargo run --example kvm_ioctl
```

完整跟踪保存在：

```text
/tmp/toyvmm-ioctl-full.txt
```

可将汇总次数与 `common/mod.rs` 中的 KVM 调用点逐项对照。`KVM_RUN` 次数会随轮询退出次数变化，初始化类 ioctl 的次数相对固定。

## 4. PL011 设备状态实验

下面两个实验直接调用 `src/serial.rs` 中的真实 `Pl011` 模型，不启动 KVM，也不读取 guest 镜像，输出是确定的，适合优先运行。

### 4.1 `pl011_imsc`：原始状态与屏蔽后状态

```bash
cargo run --example pl011_imsc
```

实验依次执行“RX 收到字符 → 打开 RXIM → 再关闭 RXIM”，并读取 `RIS` 和 `MIS`。关键输出为：

```text
收到 A，但 RXIM=0: RIS=0x10, MIS=0x00
打开 RXIM 后: RIS=0x10, MIS=0x10
再次关闭 RXIM: RIS=0x10, MIS=0x00
```

结论是 `RIS` 表示设备原始事件，`MIS = RIS & IMSC`；只有未屏蔽状态会驱动中断线。

### 4.2 `pl011_irq_level`：电平反映持续状态

```bash
cargo run --example pl011_irq_level
```

实验先放入 A/B，再打开 RXIM，随后在高电平期间加入 C，并逐个读走三个字符。预期行为：

- 队列非空且 RXIM 已使能时，只产生一次 `level=true`；
- 高电平期间再收到 C，不产生新的边沿事件；
- 读走 A 后队列仍有 B/C，电平保持；
- 读空 B/C 后才产生 `INTID=33, level=false`，`UARTFR` 的 RXFE 位随之置 1。

## 5. vGIC 寄存器与注入实验

这些入口是阶段 3 的排障工具。当前已知 Linux guest 的 vGICv3 和虚拟定时器可以正常工作，而手写 `guest_irq.bin` 的 SPI/PPI 投递仍有 guest 侧初始化问题。因此，`ioctl` 返回成功只说明内核接受了请求，不代表手写 guest 已进入中断处理函数。详细背景见 `docs/phase3-devices-and-interrupts.md` 第 5 节。

### 5.1 `gicstate`：读回配置并比较注入方式

```bash
cargo run --example gicstate
```

该实验加载 `guest/guest_irq.bin`，自动完成以下步骤，无需输入：

1. 打印 vGIC 复位后的 `GICD_CTLR`、使能、优先级、触发方式、路由和 pending 状态；
2. 让 guest 运行约 500 ms，暂停后再次读回相同寄存器；
3. 读取 `MPIDR_EL1`，写入 `IROUTER33`，通过 `KVM_IRQ_LINE` 注入 SPI33；
4. 注册并触发 irqfd(33)，恢复 vCPU 后读取 pending/active；
5. 继续尝试 SGI9，用于区分 CPU interface 与 distributor 路径。

重点比较“复位后”和“guest bring-up 并暂停后”的寄存器值，以及注入前后的 `ISPENDR`、`ISACTIVER`。实验会自动结束。

当前实现最后再次调用 `create_vcpu(0)` 时可能因原 vCPU 尚未销毁而报 `Error(16)`（`EBUSY`）并 panic。panic 出现在 SGI9 状态打印之后，此前的寄存器观测结果仍可用于分析。

### 5.2 `irqtest`：最小 vGIC API 返回值检查

```bash
cargo run --example irqtest
```

该实验创建并初始化 vGICv3，但不加载或运行 guest。它依次用多个 `irq` 编码调用 `KVM_IRQ_LINE`，再注册并触发 irqfd(33)，最后打印每次调用的返回值。

它适合检查 API 编码和内核返回错误，不用于验证中断是否真正投递给 guest。

### 5.3 `irqsolo`：vCPU 运行期间注入

```bash
cargo run --example irqsolo
```

该实验加载 `guest/guest_irq.bin`，让 vCPU 持续运行，然后分别注入 SPI33 和 PPI27，最后暂停 vCPU 并读取 distributor/redistributor 的 pending、active 状态。输出中的 `ret` 和 `errno` 表示 ioctl 结果，寄存器值用于判断后续状态。实验会自动结束。

## 6. Linux 与 FDT 实验

### 6.1 `linux_irq`：从 guest 内观察真实中断

```bash
cargo run --example linux_irq
```

该入口使用阶段 5 的 kernel、initrd 和 ext4 rootfs，以 `--irq` 启动交互式 Linux。进入 shell 后执行：

```sh
cat /proc/interrupts
dmesg | grep -Ei 'pl011|ttyAMA|gic'
readlink -f /sys/class/tty/ttyAMA0/device
```

多输入几个字符，再次执行 `cat /proc/interrupts`，比较 `ttyAMA0` 对应中断计数。观察完成后关机：

```sh
poweroff -f
```

这条路径把 Linux 的中断计数与 VMM 侧的“输入进入 RX 队列 → INTID 33 拉高 → guest 读取 UARTDR → 读空后拉低”过程对应起来。

### 6.2 `fdtdump`：生成并反编译 DTB

`fdtdump` 向 stdout 写入二进制 DTB，不要在终端直接打印。先重定向到文件：

```bash
cargo run --example fdtdump > /tmp/toyvmm.dtb
```

检查文件类型并用 `dtc` 反编译：

```bash
file /tmp/toyvmm.dtb
dtc -I dtb -O dts /tmp/toyvmm.dtb
```

重点查看内存节点、PL011 的 `reg`、GICv3 节点以及串口中断三元组 `<0 1 4>`。也可将反编译结果保存下来：

```bash
dtc -I dtb -O dts /tmp/toyvmm.dtb -o /tmp/toyvmm.dts
```

## 7. 推荐实验顺序

1. 先运行无需 KVM 的 `pl011_imsc`、`pl011_irq_level` 和 `fdtdump`，理解设备状态与输出形式。
2. 再运行 `mmio_poll`、`pl011_trace`、`kvm_ioctl`，把 guest 行为、MMIO exit 和 host ioctl 串起来。
3. 运行 `linux_irq`，确认真实 Linux 的中断链路。
4. 最后运行 `irqtest`、`gicstate`、`irqsolo`，结合阶段 3 文档分析手写 guest 的 vGIC 初始化问题。

更多原理、破坏性实验和预期现象见 `docs/phase3-devices-and-interrupts.md` 第 3.1 节；FDT 细节见 `docs/phase4-boot-linux.md`。
