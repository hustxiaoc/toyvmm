# 阶段 5：virtio-mmio 块设备与 ext4 根文件系统

本阶段把 minivm 从“能启动内核的程序”补成一台最小但完整的 microVM：Linux 通过
virtio-mmio 发现块设备，把 guest RAM 中的请求描述符交给 VMM，VMM 读写宿主机上的
ext4 镜像，再用 GIC 中断通知完成。最终 `/init` 挂载 `/dev/vda` 并 `switch_root`，真正的
PID 1、程序和持久数据都来自块盘。

## 1. 从问题推导设备模型

### 1.1 为什么不能让 guest 直接 `read()` 宿主机文件

guest 内核看见的是 CPU、物理地址和设备寄存器，它不知道宿主机 fd 是什么。VMM 必须建立
一份双方都懂的契约：guest 把“读第几个扇区、数据放哪”写进自己的 RAM，再敲一下设备门铃；
VMM 取走请求、操作后端文件、写回完成状态。virtio 的价值不是“少模拟几个寄存器”，而是让
guest 主动提供批量 I/O 的内存布局，从而不必逐条模拟真实 IDE/SATA 控制器命令。

### 1.2 三层契约

1. **virtio-mmio transport**：`0x0a00_0000` 的寄存器页负责识别设备、feature 协商、队列地址、
   QueueNotify、InterruptStatus/ACK。`MagicValue=0x74726976`，`Version=2`，`DeviceID=2`。
2. **split virtqueue**：descriptor table 描述缓冲区，avail ring 由 driver 推进，used ring 由 device
   推进。两个 `idx` 都是会回绕的 `u16`，真正槽位是 `idx % queue_size`。
3. **virtio-blk request**：第一个 descriptor 是 16 字节 header（type、reserved、sector），中间是
   数据 buffer，最后一个是 device 写入的 1 字节 status。一个 sector 固定为 512 字节。

一次读请求的数据流如下：

```text
Linux virtio_blk
  │ 写 desc[] / avail.ring / avail.idx
  │ writel(0, QueueNotify)
  ▼
KVM_EXIT_MMIO ──> Bus ──> VirtioBlock::process_queue
                              │ 解析 descriptor chain
                              │ pread(rootfs.ext4)
                              │ 数据写回 guest RAM
                              │ used.ring + used.idx
                              ▼
                         KVM_IRQ_LINE(INTID 34, high)
                              │
Linux IRQ handler <───────────┘
  │ 写 InterruptACK
  └── KVM_IRQ_LINE(INTID 34, low)
```

### 1.3 为什么需要 Release/Acquire 顺序

driver 必须先写完整 descriptor，再推进 `avail.idx`；device 必须先写 used element，再推进
`used.idx`。另一方把 idx 当成“此前内容已经就绪”的发布标志。即使当前 minivm 只有一个 vCPU、
一个 VMM 线程，编译器和 CPU 仍可能重排普通内存访问，因此代码在消费 avail 前用 Acquire、发布
used.idx 前用 Release。生产实现还必须处理多队列、多线程和 EVENT_IDX。

## 2. 关键寄存器、调用和参数

### 2.1 transport 寄存器

| 偏移 | 方向 | 含义 | 本实现 |
|---:|---|---|---|
| `0x000/004/008` | R | magic/version/device id | `virt` / 2 / block(2) |
| `0x010/014` | R/W | device feature 页与选择器 | 只提供 bit 32 `VIRTIO_F_VERSION_1` |
| `0x020/024` | W | driver 接受的 feature | 保存供检查和日志使用 |
| `0x030..044` | R/W | queue 选择、大小、ready | 1 条队列，最大 128 项 |
| `0x050` | W | QueueNotify | 同步消费所有新增 avail 项 |
| `0x060/064` | R/W | interrupt status/ack | bit 0 表示 used buffer |
| `0x070` | R/W | device status | 写 0 时 reset transport/queue |
| `0x080..0xa4` | W | desc/avail/used 的 64 位 GPA | low/high 各写 32 位 |
| `0x100` | R | block config | 以 512 B sector 为单位的 capacity |

### 2.2 系统调用与 KVM 边界

- **KVM_RUN**（已有）：guest 对 MMIO 页执行 `readl/writel`，该 GPA 没注册为 RAM，KVM 以
  `KVM_EXIT_MMIO` 回到 `src/linux.rs` 的运行循环；`Bus` 再按地址分发给块设备。
- **pread64/pwrite64**：Rust `FileExt::read_at/write_at` 最终使用带 offset 的文件 I/O。参数分别是
  `fd`、用户 buffer、长度、文件偏移；不共享或修改文件游标，适合未来多队列并发。
- **fdatasync**：`VIRTIO_BLK_T_FLUSH` 调 `File::sync_data()`，要求已经返回成功的写入落到稳定存储。
- **KVM_IRQ_LINE**：`vm.set_irq_line(irq, level)`；ARM 的 `irq` 不是裸数字，而是
  `(KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | 34`。`true` 拉高，guest ACK 后 `false` 拉低。
- **FDT 的 SPI 编号陷阱**：GIC binding 的第二个 cell 从 0 表示 INTID 32。因此实际 INTID 34
  必须写 `<0 2 4>`，末尾 4 是 `IRQ_TYPE_LEVEL_HIGH`。把 34 原样写入会让 Linux 等 INTID 66。

块设备本身不需要新的 KVM device fd：vGIC 仍由内核模拟，virtio-mmio 是普通用户态 MMIO
设备。这个切分正是 KVM 的设计——CPU/中断控制器走内核快路径，可替换设备模型留在用户态。

## 3. 代码逐段讲解

### 3.1 guest 内存与设备状态

- `src/virtio_blk.rs:17-20` 定义 MMIO 区间和实际 GIC INTID。
- `src/virtio_blk.rs:74-128` 的 `GuestMemory` 把 descriptor 中的 GPA 翻译为 host mmap 偏移。
  每次访问都做减法溢出和 RAM 上界检查，不能信任 guest 给出的地址。
- `src/virtio_blk.rs:162-223` 保存 feature selector、queue、interrupt status、统计和磁盘容量。
  镜像必须非零且按 512 字节对齐，否则 capacity 无法精确表达。

### 3.2 descriptor 到文件 I/O

- `src/virtio_blk.rs:261-282` 最多跟随 `queue.size` 个 `NEXT`，由此同时防止越界和环形链死循环；
  因为没有协商 `INDIRECT_DESC`，遇到它必须拒绝，不能猜测布局。
- `src/virtio_blk.rs:315-412` 检查 header/status 的读写方向，然后处理 `IN/OUT/FLUSH/GET_ID`。
  `IN` 是从 device 视角“数据进入 guest”，对应磁盘读；`OUT` 才是磁盘写，这是最容易写反的命名。
- `src/virtio_blk.rs:415-424` 先写 used element，再以 Release fence 发布 `used.idx`。
- `src/virtio_blk.rs:427-468` 从 `next_avail` 追到 driver 的 `avail.idx`，支持一次 notify 批量完成多项；
  若 driver 设置 `VIRTQ_AVAIL_F_NO_INTERRUPT`，则不产生中断。

### 3.3 transport、FDT 与运行循环

- `src/virtio_blk.rs:471-559` 实现寄存器读写和 reset；`QueueNotify` 是从 transport 进入 block
  数据面的门。
- `src/virtio_blk.rs:562-577` 接入通用 `MmioDevice`，只接受规范规定的 32 位对齐访问。
- `src/virtio_blk.rs:580-599` 把 interrupt status 的电平变化提交为 `KVM_IRQ_LINE`。
- `src/fdt.rs:266-294` 仅在传入 `--disk` 时发布 `virtio,mmio` 节点，避免声明不存在的硬件。
- `src/linux.rs:54-64` 解析 `--disk`；`src/linux.rs:201-229` 打开镜像、构造设备并注册总线；
  `src/linux.rs:235-268` 在每次 KVM exit 前后提交待注入中断。
- `tools/mkrootfs.sh:25-58` 生成 ext4 上的 busybox 用户态；`tools/mkrootfs.sh:60-81` 生成只负责
  mount + switch_root 的 initramfs；`tools/mkrootfs.sh:85-89` 用 `mkfs.ext4 -d` 无特权构建镜像。

### 3.4 防御边界

当前实现已经检查 GPA、descriptor index/链长、buffer 方向、镜像对齐和扇区乘法溢出，但仍是
教学设备：它同步阻塞 vCPU 线程，没有 rate limiter、异步 io_uring、I/O 合并、只读模式、discard、
write-zeroes、IOMMU 或恶意 guest 的资源配额。不要把它当作多租户安全边界。

## 4. 构建、运行与实测输出

```bash
# 生成 64 MiB ext4 和负责 switch_root 的 initramfs
./tools/mkrootfs.sh

# 构建并启动；--irq 是 timer、串口和 virtio-blk 完成通知的必要条件
cargo build
./target/debug/minivm \
  --kernel assets/kernel.img \
  --initrd assets/initrd-rootfs.cpio.gz \
  --disk assets/rootfs.ext4 \
  --irq
```

2026-12-10 在 Linux aarch64、`/dev/kvm` 环境实测的关键输出：

```text
[minivm] virtio-blk: assets/rootfs.ext4 (64 MiB) at MMIO 0x0a000000, SPI34
[minivm][virtio-blk] queue ready: size=128, desc=..., avail=..., used=...
virtio_blk virtio0: [vda] 131072 512-byte logical blocks (67.1 MB/64.0 MiB)
[initramfs] /dev/vda mounted; executing switch_root
  Phase 5 OK: root switched to virtio-blk ext4
  root=/dev/vda
  Interactive shell is ready. Try: uname -a; ls /
  Run 'poweroff -f' when you want to stop the VM.
~ #
[用户可以在这里持续执行命令]
~ # poweroff -f
[minivm] guest system event (reason=1) —— Linux powered off
[minivm] virtio-blk stats: requests=..., read=... KiB, written=... KiB
```

`rcS` 返回后 BusyBox init 根据 `/etc/inittab` 启动
`getty -L -n -l /sbin/interactive-shell 115200 ttyAMA0 dumb`。getty 打开 `ttyAMA0`、建立
controlling TTY，并用 `-n -l` 跳过用户名/密码直接启动包装脚本；因此不会出现
`can't access tty`，job control 和终端输入也走正确的串口设备。包装脚本在 controlling TTY
建立后用 `stty` 预设 80×24 窗口，再 `exec /bin/sh -i`，使行编辑获得稳定的终端布局。ash
首次显示提示符时仍可能发送 `ESC[6n` 查询光标位置，正常终端模拟器会自动应答；无终端的
自动化管道测试需要模拟一次应答。这里不用 `askfirst`，所以无需先按回车激活控制台。

inittab 的 `respawn` 表示输入 `exit` 只会结束当前 getty/shell，PID 1 会再次拉起一个新实例。
VM 不再自动退出，完成实验后请显式运行：

```sh
poweroff -f
```

它调用 `reboot(RB_POWER_OFF)`，arm64 Linux 最终发起 PSCI `SYSTEM_OFF`，VMM 收到
`KVM_EXIT_SYSTEM_EVENT` 后干净退出。若只想强制中止 VMM，也可以在宿主终端按 `Ctrl-C`，但这
不会给 guest 文件系统正常同步和卸载的机会。

关机后从 host 侧验证写回确实进入 ext4，而不是留在 initramfs 内存中：

```bash
debugfs -R 'cat /phase5-write.txt' assets/rootfs.ext4 2>/dev/null
# 实测：Thu Jan  1 00:00:03 UTC 1970（guest 未配置 RTC，所以时间从 epoch 起算）
```

自动验证：

```bash
cargo check --all-targets
cargo test --all-targets
# split_queue_reads_a_sector_and_updates_used_ring ... ok
```

单元测试在 `src/virtio_blk.rs:622-703` 人工构造三段 descriptor chain，读取镜像第 1 个 sector，
同时断言数据、status、used element、used.idx 和 interrupt status。

## 5. 调试复盘

1. **旧二进制假阴性**：`cargo check` 不更新 `target/debug/minivm`，第一次运行仍是阶段 4 二进制，
   FDT 中没有 virtio 节点。实机验证前必须 `cargo build`。
2. **触发类型错误**：最初声明 edge-rising，vGIC 报 `Setting trigger mode 1 ... failed`。设备的
   interrupt status 保持到 ACK，本质是 level-high，FDT 必须写 4。
3. **SPI 相对号与 INTID 淆乱**：请求已经完成、used ring 已更新，但 Linux 永远收不到通知。
   FDT `<0 34 4>` 指的是 INTID 66；改为 `<0 2 4>` 才与 `KVM_IRQ_LINE` 的 INTID 34 对上。
4. **shell 能输出却不能输入**：宿主输入已进入 PL011 队列，但 `IMSC=0`，所以没有 RX 中断。
   Linux PL011 驱动用 16 位 `writew()` 写 IMSC，旧代码却只接受恰好 4 字节，转换失败后静默写 0。
   `src/serial.rs` 现在把 1/2/4 字节小端 MMIO 值统一零扩展为 `u32`，并用单元测试锁定三种宽度。

这三个现象分别卡在“硬件是否存在”“中断电气语义”“编号命名空间”，也说明排查 virtio 时应按
transport 探测 → queue notify → used 更新 → IRQ 注入 → guest ACK 的顺序逐段放日志。

### 5.1 交互 shell 实测（2026-12-11）

自动化验收向串口输入以下命令（普通终端可直接键入，不需要脚本）：

```sh
echo INTERACTIVE_OK
uname -m
pwd
echo persisted-from-shell > /shell-proof.txt
cat /shell-proof.txt
poweroff -f
```

实测看到 `INTERACTIVE_OK`、`aarch64`、`/` 和 `persisted-from-shell`，随后 PSCI 正常关机；host 再用
`debugfs -R 'cat /shell-proof.txt' assets/rootfs.ext4` 读回 `persisted-from-shell`。这同时验证了宿主
stdin → InputPump → PL011 RX → SPI33 → ttyAMA0 → ash，以及 shell → ext4 → virtio-blk OUT 两条链。

## 6. 动手改一改

### 实验 A：故意写错 SPI cell

把 `src/fdt.rs` 的 `VIRTIO_BLK_SPI - 32` 改成 `VIRTIO_BLK_SPI`，重建运行。你会看到 `vda` 容量，
VMM 也会完成首个 sector 请求，但 Linux 卡住：生产者和消费者使用了两个不同的中断命名空间。
恢复后应看见高、低电平各一次以及后续请求。

### 实验 B：颠倒 used ring 发布顺序

在 `add_used()` 中先写 `used.idx`，再写 element，并暂时删除 Release fence。单 vCPU 上它可能仍
“偶然成功”，这正是实验重点：协议正确性不能由一次运行证明。再把 VMM 改成工作线程或在两次写
之间插入延迟，guest 可能读到旧 id/len。恢复正确顺序并解释为什么 idx 是发布点。

### 实验 C：只读或越界后端

把镜像以只读方式打开，或者把 config capacity 临时扩大一倍。启动仍可能完成读路径，但写回
`/phase5-write.txt` 会收到 `VIRTIO_BLK_S_IOERR`；扩大容量还会让 guest 合法地请求宿主文件 EOF。
观察 ext4 如何报 I/O error，并思考 capacity 为什么属于安全边界而不只是显示信息。

## 7. 与 Firecracker 生产实现对照

| 关注点 | minivm | Firecracker |
|---|---|---|
| MMIO transport | `src/virtio_blk.rs:471-559` 同模块直接匹配寄存器 | `src/vmm/src/devices/virtio/transport/mmio.rs` 的 `MmioTransport`，独立于具体设备 |
| 队列 | 一个 `Queue`，手写 GPA 访问 | `src/vmm/src/devices/virtio/queue.rs`，完整校验、EVENT_IDX、状态持久化 |
| block 请求 | 同步 `pread/pwrite` | `src/vmm/src/devices/virtio/block/virtio/request.rs` 解析，`worker.rs` 执行 |
| 事件模型 | QueueNotify 当场阻塞 vCPU | `event_handler.rs` + eventfd，worker 独立处理，支持异步 I/O engine |
| 中断 | 用户态 `KVM_IRQ_LINE` | irqfd/eventfd 触发，减少 vCPU exit 与用户态往返 |
| 功能 | IN/OUT/FLUSH/GET_ID | rate limiter、metrics、read-only、cache、discard/write-zeroes、多队列等 |
| 快照 | 无 | `devices/virtio/persist.rs` 和 block persist 状态恢复 queue/transport |

建议按这个顺序阅读：

1. `src/vmm/src/devices/virtio/transport/mmio.rs:53`：transport 保存什么状态；
2. 同文件 `:256`：寄存器读写怎样路由；
3. `src/vmm/src/devices/virtio/queue.rs:238` 与 `:643`：pop/add_used 的生产实现；
4. `src/vmm/src/devices/virtio/block/virtio/worker.rs:128`：批量处理请求和通知抑制；
5. `src/vmm/src/devices/virtio/block/virtio/request.rs`：完整请求校验。

## 8. 自测题与参考答案

1. **为什么 QueueNotify 只写队列号，不携带 sector 和 buffer 地址？** 这些可变信息已经在共享
   guest RAM 的 descriptor/avail 中。MMIO 只作门铃，既减少 exit 数据量，也允许一次通知批处理。
2. **为什么 `VIRTIO_BLK_T_IN` 是磁盘读？** 名称从 device 视角定义：数据从 device 进入 driver
   可写 buffer；`OUT` 是数据从 driver 流向 device。
3. **used.idx 为什么最后写？** guest 把 idx 的变化当作 element 已完成的承诺；先发布 idx 会允许
   guest 观察到未初始化或上一轮的 element。Release/Acquire 建立 happens-before。
4. **为什么完成请求后还需要中断？** used ring 在共享 RAM 中不会主动唤醒睡眠的 driver；中断只
   通知“有完成项”，具体完成了谁仍由 driver 读取 used ring 判断。
5. **FDT 为什么写 SPI 2，KVM 却注入 34？** GIC binding 的 SPI cell 以 INTID 32 为零点；
   `KVM_IRQ_LINE` 的 SPI 编码中低位是实际 INTID。二者描述同一根线但编号空间不同。
6. **为什么教学实现不能直接用于不可信租户？** 同步 I/O 可阻塞 vCPU，feature/status 状态机校验
   不完整，缺资源限额、rate limit、seccomp/jailer 和完善的恶意 descriptor 防护，也没有独立
   worker 生命周期与快照一致性协议。
