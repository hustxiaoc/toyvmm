# 阶段 6：SMP 多 vCPU

> 完成日期：2026-12-15。目标平台仍是 Linux aarch64 KVM。
>
> 里程碑：`--smp N` 创建 N 个 vCPU，每个 vCPU 在独立宿主线程执行 `KVM_RUN`；
> Linux 通过 PSCI 在线、下线并重新在线次要 CPU；PL011 与 virtio-blk 可被多个
> vCPU 线程安全共享。教学版支持 `1..=32` 个 vCPU，实际还受宿主 KVM 上限约束。

## 1. 从问题推导：多了几个 vCPU，为什么原代码不能直接跑

阶段 5 的 VM 只有一个执行上下文：一个 vCPU fd、一个 `KVM_RUN` 循环、一个宿主线程。
SMP（Symmetric Multi-Processing，对称多处理）要求 guest 看到多颗可以并行执行指令的
CPU。单纯把 FDT 中的 `cpu@0` 复制成 `cpu@0..3` 不够，因为那会只“宣传硬件”，却没有
对应的执行上下文；单纯创建 4 个 vCPU fd 也不够，因为 Linux 还需要知道它们的身份、
启动方法和每颗 CPU 对应的中断控制器资源。

把问题拆开后，需要同时回答五件事：

1. **执行**：KVM 中每个 vCPU 都是独立对象，谁对它执行 `KVM_RUN`？答案是每个 vCPU
   一个宿主线程。多个线程共用一个 vCPU fd 会让寄存器、`kvm_run` 和退出处理互相覆盖。
2. **身份**：Linux 如何区分 CPU？ARM64 使用 MPIDR_EL1 中的 affinity 字段。FDT 的
   `cpu@N/reg`、KVM 的 vCPU 和 vGIC redistributor 必须用同一份 MPIDR 信息关联。
3. **启动**：为什么不能让所有 vCPU 从 Linux Image 入口一起跑？ARM64 Linux 引导协议只
   让 bootloader 直接启动 CPU0；其余 CPU 先处于 `POWER_OFF`，由 Linux 通过 PSCI
   `CPU_ON` 唤醒。否则多颗 CPU 会同时执行本应由 CPU0 单独完成的早期初始化。
4. **中断**：每颗 GICv3 CPU 都需要自己的 redistributor。每个 vCPU 占 128 KiB，所以
   FDT 中 GICR 区域长度必须是 `N × 0x20000`，不能继续写死单 CPU 的 128 KiB。
5. **设备**：两个 vCPU 可以同时退出到用户态。原来的 `Rc<RefCell<_>>` 只适用于单线程，
   virtqueue 的 `next_avail/next_used`、串口 RX 队列和中断状态都必须串行化访问。

因此本阶段的数据流变成：

```text
                 Linux CPU0                    Linux CPU1..N
                     │ PSCI CPU_ON                    │
                     ▼                                ▼
宿主主线程：KVM_RUN(vcpu0)          工作线程：KVM_RUN(vcpuN)
                     │ MMIO exit                       │ MMIO exit
                     └──────────────┬──────────────────┘
                                    ▼
                         共享 Bus（注册后只读）
                          ┌─────────┴─────────┐
                          ▼                   ▼
                   Mutex<Pl011>        Mutex<VirtioBlock>
                          │                   │
                    KVM_IRQ_LINE        同一 split virtqueue
```

锁只保护用户态设备状态，不包住 `KVM_RUN`。普通 guest 指令和 RAM 访问仍在各 vCPU
上并行执行；只有访问同一块用户态设备时才排队。

## 2. 启动协议：CPU0 先启动，其余 CPU 等待 PSCI

### 2.1 为什么次要 vCPU 必须带 POWER_OFF

`KVM_ARM_VCPU_INIT` 的 `features[0]` 是位图：

- `1 << KVM_ARM_VCPU_PSCI_0_2`：要求 KVM 提供 PSCI v0.2+，包括 `CPU_ON`、
  `CPU_OFF`、`SYSTEM_OFF` 等服务；所有 vCPU 都要设置。
- `1 << KVM_ARM_VCPU_POWER_OFF`：让该 vCPU 初始处于断电状态；只给 `id > 0`
  的次要 vCPU 设置。

CPU0 的 PC、SP、PSTATE 和 x0 仍按阶段 4 设置：PC 为 Image 入口，x0 为 DTB GPA。
次要 vCPU 不设置这些入口寄存器，而是先阻塞在 KVM 内。Linux 完成早期初始化后发出
PSCI `CPU_ON(target_mpidr, entry_point, context_id)`，**KVM 在内核中完成目标 vCPU
的上下文设置与唤醒**，不需要 minivm 自己解析 HVC 参数或伪造启动入口。

这与阶段 4 的 `SYSTEM_OFF` 不同：关机由 KVM 转成 `KVM_EXIT_SYSTEM_EVENT` 告知用户态；
正常的 `CPU_ON/CPU_OFF` 由 KVM 在内核处理，VMM 不需要新增一种退出分支。

### 2.2 MPIDR_EL1 与 FDT reg 的关系

KVM 创建 vCPU 时会分配 MPIDR_EL1。本机实测值为：

```text
vCPU0: 0x0000000080000000
vCPU1: 0x0000000080000001
vCPU2: 0x0000000080000002
vCPU3: 0x0000000080000003
```

低 24 位是 Aff0/Aff1/Aff2，bit31 是多核标志，不属于 FDT 中的 CPU 编号。因此生成的
`reg` 分别为 `<0>`、`<1>`、`<2>`、`<3>`。代码通过 `KVM_GET_ONE_REG` 读取真实值，
而不是假设所有宿主都恰好采用“0x80000000 + vCPU id”的分配方式。

`MPIDR_EL1` 的系统寄存器编码来自 ARM 的 `op0=3, op1=0, CRn=0, CRm=0, op2=5`；
KVM 寄存器 ID 的拼位规则来自 `arch/arm64/include/uapi/asm/kvm.h` 的
`ARM64_SYS_REG`。这与普通 `user_pt_regs` 的“32 位字偏移”编码是两套布局。

## 3. 关键 KVM API 与宿主机制

| 机制 | 本阶段作用 | 关键参数与约束 |
|---|---|---|
| `KVM_CHECK_EXTENSION(KVM_CAP_MAX_VCPUS)` | 查询宿主允许的 vCPU 上限 | minivm 另设教学上限 32；两者取较小约束 |
| `KVM_CREATE_VCPU` | 创建一个独立执行上下文 | `id = 0..N-1`；必须在 vGIC 初始化前全部创建 |
| `KVM_ARM_PREFERRED_TARGET` | 取得宿主推荐的 vCPU 目标模板 | 写入 `kvm_vcpu_init` |
| `KVM_ARM_VCPU_INIT` | 初始化每个 vCPU | 所有核开 PSCI_0_2；次要核额外开 POWER_OFF |
| `KVM_GET_ONE_REG` | 读取每个 vCPU 的 MPIDR_EL1 | 8 字节小端值；FDT 只使用低 24 位 affinity |
| `KVM_SET_ONE_REG` | 设置启动寄存器 | 只设置 CPU0 的 x0/PC/SP/PSTATE |
| `KVM_CREATE_DEVICE` + `KVM_SET_DEVICE_ATTR` | 创建并配置 vGICv3 | 所有 vCPU 创建后、首次 `KVM_RUN` 前执行 |
| `KVM_RUN` | 运行一个 vCPU 直到退出 | 每个 fd 只由所属线程调用 |
| `KVM_IRQ_LINE` | 注入 PL011/virtio SPI 电平 | VM fd 可共享；设备侧先计算并串行化电平状态 |
| `kvm_run.immediate_exit` | 让即将进入或正在执行 KVM_RUN 的 vCPU 尽快退出 | 每核私有共享内存，使用原子写；不是 ioctl |
| `tgkill(SIGUSR1)` | 打断阻塞中的 `KVM_RUN`，使其以 `EINTR` 返回 | 目标是具体 vCPU 宿主线程 TID，不能发 `pthread_t` |
| `KVM_EXIT_SYSTEM_EVENT` | 接收 PSCI 关机/重启事件 | 任一核触发后都要停止并 join 全部 vCPU 线程 |

`immediate_exit` 和信号要同时保留：只发信号存在“信号已经处理完，但线程还没进入
`KVM_RUN`”的丢失窗口；只写 `immediate_exit` 又不如信号语义直观。当前实现先清
`immediate_exit`，再检查共享停止标志；停机者置标志、写 1 并发送信号，覆盖两个方向
的竞态。每个控制块还用 Mutex 保护 `active/tid`，保证 vCPU fd 销毁后不再访问其
`kvm_run` 映射。

## 4. 代码逐段讲解

### 4.1 参数与上限：`src/linux.rs:232-341`

`--smp N` 默认为 1，因此原命令行为不变。0、非数字和大于 32 的请求直接报错；
`N > 1` 时必须带 `--irq`，因为次要 CPU 的 timer 和处理器间中断都依赖 vGIC。
`kvm.get_max_vcpus()` 对应 `KVM_CHECK_EXTENSION(KVM_CAP_MAX_VCPUS)`，把宿主能力
不足的错误提前到创建资源之前。

### 4.2 创建全部 vCPU：`src/linux.rs:342-363`

循环中的 `vm.create_vcpu(id as u64)` 对应 `KVM_CREATE_VCPU`。每个 vCPU 都独立执行
`KVM_ARM_PREFERRED_TARGET` 和 `KVM_ARM_VCPU_INIT`，并设置 PSCI v0.2。`id > 0`
时加入 `KVM_ARM_VCPU_POWER_OFF`。

随后 `vcpu.get_one_reg(MPIDR_EL1, ...)` 对应 `KVM_GET_ONE_REG`，把真实 MPIDR 收集到
`mpidrs`。这里先创建全部 vCPU，再生成 FDT、初始化 vGIC，顺序是后续正确性的前提。

### 4.3 CPU 与 GIC 节点：`src/fdt.rs:170-181`、`src/fdt.rs:224-243`

`build_fdt` 新增 `vcpu_mpidrs: &[u64]` 参数，并拒绝空列表。每个 MPIDR 生成一个
`cpu@<affinity>` 节点，包含：

- `device_type = "cpu"`；
- `compatible = "arm,armv8"`；
- `reg = <affinity>`；
- `enable-method = "psci"`。

`src/fdt.rs:244-276` 将 GICR 长度改为 `vcpu_mpidrs.len() × 0x20000`。例如 4 vCPU
时长度是 `0x80000`，每个 redistributor 的基址依次相隔 `0x20000`。

`src/linux.rs:366-401` 把这份 FDT 写入 guest RAM，然后创建 vGIC，最后只给
`vcpus[0]` 设置 Linux 入口寄存器。`_gic` 持有设备 fd 到 VM 停止，生命周期更清晰。

### 4.4 每核一个运行循环：`src/linux.rs:153-229`、`src/linux.rs:451-516`

`Machine` 把 VM fd、Bus、PL011 和可选 virtio-blk 放在一起，由 `Arc` 共享。
`run_vcpu(id, ...)` 是每核自己的退出处理循环。只有 vCPU0 接收 `Option<&InputPump>`，
所以终端输入仍由主线程统一送入串口；其他线程传 `None`。

`src/linux.rs:459-493` 为次要 vCPU 创建命名线程 `minivm-vcpuN`。线程返回错误、
收到系统事件或 panic 时都会请求整机停止。主线程运行 vCPU0，之后 join 所有工作线程，
收集第一个错误；不会在某个次要线程失败后仍让 VM 永远运行。

### 4.5 设备并发：`src/bus.rs:9-65`

`MmioDevice` 新增 `Send` 约束，设备句柄由 `Rc<RefCell<dyn MmioDevice>>` 改为
`Arc<Mutex<dyn MmioDevice>>`。Bus 在启动前完成注册，运行期间路由表只读，因此不需要
一整把 Bus 锁；命中设备后才锁该设备。这样同一 virtqueue 不会并发修改，但串口与块设备
仍可并行处理。

`src/serial.rs:181-197` 和 `src/virtio_blk.rs:591-616` 的中断注入函数也改用
`Arc<Mutex<_>>`。virtio 只在取出待注入电平时持锁，执行 `KVM_IRQ_LINE` 时释放锁。

`src/virtio_blk.rs:73-141` 把 guest RAM 的宿主地址保存为 `usize`，使设备可以移动到
工作线程。它不拥有映射；`linux::run` 的 `host_mem` 在所有线程 join 前一直有效。
`src/bus.rs:67-110` 的单元测试用 4 线程各写 1000 次，验证最终计数严格为 4000。

裸 guest 和实验工具仍只有一个线程，但也统一使用新的 Bus 接口：
`src/main.rs:9-12`、`src/main.rs:132-140`、`examples/common/mod.rs:7-11`。

### 4.6 整机停止：`src/linux.rs:73-151`

`VcpuControl` 保存每核 `kvm_run.immediate_exit` 的地址及 `active/tid` 状态。
`request_stop` 用 `AtomicBool` 保证只有第一个停止请求负责踢醒所有核。工作线程退出前
调用 `deactivate`，与 `kick` 使用同一把状态锁，避免对已经销毁的 `kvm_run` 映射写内存。
所有线程 join 后才读取 virtio 统计并返回。

## 5. 构建、运行与预期输出

### 5.1 构建与单元测试

```bash
cargo build
cargo test --all-targets
```

预期 3 个单元测试全部通过，其中新增：

```text
test bus::tests::bus_serializes_writes_from_multiple_vcpu_threads ... ok
test result: ok. 3 passed; 0 failed
```

### 5.2 反编译 4 vCPU 的 FDT

```bash
cargo run --example fdtdump -- --smp 4 > /tmp/minivm-smp4.dtb
dtc -I dtb -O dts /tmp/minivm-smp4.dtb > /tmp/minivm-smp4.dts
less /tmp/minivm-smp4.dts
```

应看到 `cpu@0` 到 `cpu@3`，`reg` 分别为 0 到 3；GIC 节点为：

```dts
reg = <0x00 0x8000000 0x00 0x10000
       0x00 0x80a0000 0x00 0x80000>;
```

最后一个 `0x80000` 就是 4 × 128 KiB 的 GICR 区域。

### 5.3 启动 4 vCPU 的真实 Linux

```bash
./target/debug/minivm \
  --kernel assets/kernel.img \
  --initrd assets/initrd-rootfs.cpio.gz \
  --disk assets/rootfs.ext4 --irq --smp 4
```

启动日志应包含：

```text
[minivm] vCPU0: MPIDR_EL1=0x0000000080000000
[minivm] vCPU1: MPIDR_EL1=0x0000000080000001
[minivm] vCPU2: MPIDR_EL1=0x0000000080000002
[minivm] vCPU3: MPIDR_EL1=0x0000000080000003
GICv3: CPU1: found redistributor 1 region 0:0x00000000080c0000
CPU3: Booted secondary processor 0x0000000003 [0x610f0000]
smp: Brought up 1 node, 4 CPUs
```

进入 shell 后执行：

```sh
nproc                         # 4
grep -c '^processor' /proc/cpuinfo  # 4
taskset -c 1 sh -c 'dd if=/dev/vda of=/dev/null bs=1M count=64'
taskset -c 2 sh -c 'echo phase6-cpu2 > /phase6-cpu2.txt'
sync
poweroff -f
```

多个 CPU 的串口输出可能按字符交错，这是并发控制台的真实现象；设备寄存器状态仍由
Mutex 保护。生产 VMM 可以用独立输出缓冲或结构化日志改善可读性。

### 5.4 CPU 下线与重新上线

以 `--smp 2` 启动后执行：

```sh
echo 0 > /sys/devices/system/cpu/cpu1/online
nproc   # 1
echo 1 > /sys/devices/system/cpu/cpu1/online
nproc   # 2
poweroff -f
```

本机实测出现 `psci: CPU1 killed`，随后再次 `CPU1: Booted secondary processor`。
这验证了同一 vCPU 的 PSCI `CPU_OFF → CPU_ON` 循环，而不仅是首次启动。

## 6. 本机验收记录

2026-12-15 在 Linux 7.0、aarch64、嵌套 KVM 环境完成：

- `--smp 1`：`nproc=1`，virtio rootfs 与 PSCI 关机正常；阶段 5 行为保持。
- `--smp 2`：CPU1 上线，`nproc=2`；CPU1 下线后 `nproc=1`，重新上线后恢复 2。
- `--smp 4`：4 个 CPU 和 4 个 redistributor 全部识别；绑定 CPU0 执行 200 次循环、
  CPU1 读取完整 64 MiB 块盘、CPU2/CPU3 分别写文件，全部完成。
- 4 vCPU 测试最终统计：702 requests、读取 67441 KiB、写入 288 KiB；PSCI 关机退出码 0。
- host 用 `debugfs -R 'cat /phase6-smp4.txt' <测试镜像>` 读回
  `phase6-smp4-persistent`，也读回了 CPU2/CPU3 写入的文件。测试使用 `/tmp` 中的
  rootfs 副本，避免污染交互实验镜像。
- 裸 guest 回归仍打印同一句话，保持 `MMIO ops 47, TX chars 46, IRQ injections 0`。

Linux 的 reboot 路径会把关机迁移到 boot CPU，因此即使从 `taskset -c 1 poweroff -f`
发起命令，本机仍记录 `vCPU0 system event`；这是 guest 内核行为，不是 vCPU 绑定失效。

## 7. 动手改一改

### 实验 1：把 GICR 长度改回单 CPU，观察“有 CPU 节点却启动不了”

修改 `src/fdt.rs:261`：

```rust
let redist_size = 0x2_0000u64;
```

重新构建并以 `--smp 2` 启动。预期 FDT 仍宣传两个 CPU，但 GICR 只覆盖 CPU0；
Linux 无法为 CPU1 找到有效 redistributor，次要 CPU 启动失败或超时。用 §5.2 的
`dtc` 命令可以先确认区域长度已从 `0x40000` 缩成 `0x20000`。实验后恢复乘以
`vcpu_mpidrs.len()`。

### 实验 2：去掉 POWER_OFF，观察 ARM64 启动契约为什么存在

删除 `src/linux.rs:351-355` 中设置 `KVM_ARM_VCPU_POWER_OFF` 的代码，但保留只初始化
CPU0 入口寄存器的逻辑。重新构建并运行 `--smp 2`。次要 vCPU 不再等待 PSCI，而会从
未按 Linux 协议准备的上下文运行，常见结果是未处理退出、异常或内核启动失败；具体表现
取决于初始寄存器状态。这个实验的重点是区分“FDT 声明了一颗 CPU”和“固件按协议让
它休眠等待 CPU_ON”。实验后恢复该特性位。

### 实验 3：把设备句柄换回 Rc<RefCell<_>>，让编译器指出线程边界

把 `src/bus.rs` 的设备列表临时换回：

```rust
Vec<(u64, u64, Rc<RefCell<dyn MmioDevice>>)>
```

运行 `cargo check --all-targets`。编译器会在 vCPU 的 `thread::spawn` 边界报告
`Rc`/`RefCell` 不能安全跨线程共享。这不是靠注释约定的限制，而是 Rust 类型系统直接
阻止把单线程设备模型带进 SMP。实验后恢复 `Arc<Mutex<_>>`。

## 8. 与 Firecracker 生产实现的对照

以下路径均相对于 `/Users/bytedance/firecracker`：

| minivm | Firecracker | 对照重点 |
|---|---|---|
| `src/linux.rs:342-363` | `src/vmm/src/arch/aarch64/vcpu.rs` 的 `KvmVcpu::new/default_kvi` | 生产实现同样给次要 vCPU 加 `KVM_ARM_VCPU_POWER_OFF`，并统一启用 PSCI v0.2 |
| `src/linux.rs:357-361` | 同文件的 `get_mpidr` | 都通过 `KVM_GET_ONE_REG` 读取真实 MPIDR |
| `src/fdt.rs:224-243` | `src/vmm/src/arch/aarch64/fdt.rs` 的 `create_cpu_nodes` | 都按 MPIDR affinity 生成 CPU 节点；Firecracker 还生成 cache 拓扑 |
| `src/linux.rs:459-516` | `src/vmm/src/vstate/vcpu.rs` 的 `start_threaded/run_emulation` | 都是每 vCPU 一个线程；生产版还有事件/响应 channel、pause/resume、seccomp 和指标 |
| `src/linux.rs:73-151` | 同文件的 kick signal、`set_kvm_immediate_exit` 与 `VcpuHandle` | 都结合信号和 `immediate_exit`；生产版还有受控状态机与 join 超时 |
| `src/bus.rs:15-65` | `src/vmm/src/vstate/bus.rs` | 都以 `Arc<Mutex<dyn Device>>` 共享设备；生产版用 `RwLock + BTreeMap` 支持动态插拔 |
| `src/linux.rs:342-388` | `src/vmm/src/vstate/vm.rs`、`src/vmm/src/arch/aarch64/vm.rs` | 都先创建全部 vCPU，再配置 vGIC；生产版把能力校验和生命周期拆成多层错误类型 |

## 9. 当前边界

本阶段解决的是 SMP 的正确性，不是设备性能：virtio-blk 仍是一条 split queue 和同步
文件 I/O，同一设备的请求由 Mutex 串行处理。多队列、独立设备 worker、io_uring、
irqfd/ioeventfd 是后续性能主题。教学上限 32、无 CPU 热插拔 API、无 vCPU 快照和
拓扑模板也仍属于简化。

## 10. 自测题参考答案

**1. 为什么不能把 4 个 vCPU 都设置为 Linux Image 入口后同时运行？**
ARM64 引导协议要求 bootloader 只直接启动 CPU0。早期内核初始化假设由单核完成；
其他核必须由 Linux 通过 PSCI `CPU_ON` 在适当时机、以合适上下文启动。

**2. `KVM_ARM_VCPU_POWER_OFF` 与 PSCI `CPU_ON` 如何配合？**
前者是 VMM 初始化次要 vCPU 时设置的初始电源状态；后者是 guest 运行时向 KVM 发出的
唤醒请求。KVM 在内核中改变目标 vCPU 状态并设置启动上下文，用户态无需模拟该调用。

**3. 为什么 FDT 的 `cpu@N/reg` 不能直接写 `0x80000000 + N`？**
该值包含 MPIDR 的控制/标志位。CPU 节点需要的是 Aff0/Aff1/Aff2 等 affinity 字段，
所以当前实现读取真实 MPIDR 后取低 24 位。

**4. 为什么 GICR 要随 vCPU 数增长，而 GICD 不需要？**
Distributor 是所有 CPU 共享的全局 SPI 配置区；redistributor 含每核私有的 SGI/PPI
和唤醒状态。GICv3 每核 redistributor 固定占两个 64 KiB 帧，所以总长为 N × 128 KiB。

**5. 为什么不在整个 `run_vcpu` 外套一把大锁？**
那会连 `KVM_RUN` 也串行化，所有 vCPU 无法并行执行 guest，SMP 只剩名字。当前只在
访问同一用户态设备时持锁，普通指令、RAM 和不同设备仍可并行。

**6. 为什么停止时既设置 `immediate_exit` 又发送 SIGUSR1？**
信号可打断已经阻塞的 `KVM_RUN`，但可能在线程真正进入 ioctl 前就被处理完；
`immediate_exit` 能覆盖这个入口窗口。共享停止标志则让被唤醒的线程检查后退出。

**7. virtio-blk 的 Mutex 是否让多个 vCPU 的文件系统访问失去意义？**
guest 的调度、页缓存、普通计算和 RAM 访问仍并行。锁只串行化当前单队列设备的一次
MMIO/请求处理，保证描述符与 used/avail 索引一致；提高设备吞吐需要后续多队列或
独立 I/O worker，而不是放弃一致性。
