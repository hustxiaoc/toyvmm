# 用 KVM 启动 Linux 的完整过程：从第一性原理到源码与排障实战

> 适用项目：`minivm`（aarch64 KVM 教学 VMM）
> 环境基线：Linux aarch64（Lima 嵌套虚拟化，`/dev/kvm` 可用）、Rust 1.99、`kvm-ioctls 0.25` / `kvm-bindings 0.14`、Linux 7.0.14 Guest 内核。
> 阅读前置：了解基本的 C/Rust 与操作系统概念即可。本文不堆术语，从“CPU 上电只会取指执行”出发，一步步推导出启动 Linux 所需的每一块拼图。

---

## 目录

1. [全景图：一条命令背后发生了什么](#1-全景图一条命令背后发生了什么)
2. [第一性原理：启动 Linux 需要哪六块拼图](#2-第一性原理启动-linux-需要哪六块拼图)
3. [虚拟机物理地址空间与三级地址转换](#3-虚拟机物理地址空间与三级地址转换)
4. [VMM 侧逐段精讲：从 open("/dev/kvm") 到 KVM_RUN](#4-vmm-侧逐段精讲从-opendevkvm-到-kvm_run)
5. [Guest 侧精讲：Linux 拿到控制权后做了什么](#5-guest-侧精讲linux-拿到控制权后做了什么)
6. [真实排障复盘：两个 100% CPU 进程的定位全过程](#6-真实排障复盘两个-100-cpu-进程的定位全过程)
7. [构建、运行与预期输出](#7-构建运行与预期输出)
8. [动手改一改：四个破坏性实验](#8-动手改一改四个破坏性实验)
9. [与 firecracker 生产实现的对照](#9-与-firecracker-生产实现的对照)
10. [自测题与参考答案](#10-自测题与参考答案)

---

## 1. 全景图：一条命令背后发生了什么

我们在终端执行：

```bash
./target/debug/minivm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz --irq
```

这条命令在宿主机上启动了一个普通用户态进程 `minivm`。它没有自己模拟 CPU 指令，而是充当**硬件组装者 + 设备物业**的角色。整条链路如下：

```text
┌──────────────────────────────────────────────────────────────────────┐
│ 宿主机用户态：minivm 进程 (src/linux.rs)                              │
│  1. open /dev/kvm → 创建 VM → mmap 512MiB 内存 → 登记内存槽           │
│  2. 拷贝 kernel.img / initrd / FDT 到这块内存的约定位置                │
│  3. 创建 vCPU，设置入口 PC、栈 SP、x0=FDT 地址、PSTATE                │
│  4. 创建内核态 vGICv3（中断控制器）                                    │
│  5. loop { 检查键盘输入 → 注入串口中断 → ioctl(KVM_RUN) → 处理 MMIO }  │
└───────────────▲──────────────────────────────┬───────────────────────┘
                │ ioctl 返回（VM-exit）         │ ioctl 进入（切换 CPU 模式）
┌───────────────┴──────────────────────────────▼───────────────────────┐
│ 宿主机内核态：KVM 模块                                                │
│  - 维护 Stage-2 页表（GPA → HVA），把 guest 内存映射给物理 CPU        │
│  - 维护 vGIC 状态机，负责定时器 PPI / SPI 中断投递                     │
│  - 普通指令让物理 CPU 直接在 Guest 模式原生执行；                     │
│    遇到 MMIO、关机、异常等才退出（VM-exit）回到用户态 VMM             │
└───────────────▲──────────────────────────────┬───────────────────────┘
                │ MMIO 读写 / HVC / WFI         │ 原生执行 ARM64 指令
┌───────────────┴──────────────────────────────▼───────────────────────┐
│ Guest 虚拟机：Linux 7.0.14                                            │
│  Image 入口 → 解析 FDT 发现硬件 → 初始化 GICv3 + arch_timer           │
│  → RAID6 算法测速（依赖 jiffies）→ AMBA 总线探测 PL011 串口           │
│  → 解包 initramfs → 启动 PID 1 (/init) → 打印横幅 → poweroff -f       │
└──────────────────────────────────────────────────────────────────────┘
```

**一句话总结**：VMM 负责“造机器、装系统、当外设”，KVM 负责“让 CPU 安全地直接跑 Guest 代码”，Linux 内核负责“接管这台虚拟机器并启动用户态”。

---

## 2. 第一性原理：启动 Linux 需要哪六块拼图

假设你手上只有一颗 ARM64 CPU 和一块空内存，CPU 上电后只会做一件事：从某个地址开始取指、译码、执行。要让它把 Linux 跑起来，缺任何一块拼图都会卡住。我们逐一推导：

### 拼图 1：内存与初始执行上下文（否则第一条指令就无处取指）

- **内存**：内核镜像、initrd、设备树都必须先放进 Guest 能访问的物理内存（Guest Physical Address, GPA）。
- **初始寄存器状态**：ARM64 Linux 引导协议（内核文档 `Documentation/arch/arm64/booting.rst`）规定了“交钥匙”时的状态：
  - `PC` = 内核 `Image` 加载基址 + `text_offset`
  - `x0` = 设备树（FDT/DTB）的物理地址（其余 `x1~x3` 必须为 0）
  - `SP` = 一块可用的栈顶地址
  - `PSTATE` = EL1h（使用 EL1 栈指针），MMU 关闭，中断屏蔽（`DAIF` 置位）

### 拼图 2：设备树 FDT（否则通用内核不认识这台机器）

手写汇编 guest 是我们自己写的，知道串口在哪个地址、有几个核。但 **Linux 是通用二进制**，同一个 `Image` 要跑在树莓派、云服务器、QEMU、firecracker 上。它怎么知道串口地址是 `0x0900_0000` 还是 `0x3f20_1000`？

答案是由固件（这里就是 VMM）在内存里放一棵**扁平设备树（Flattened Device Tree, FDT）**，把 `x0` 指向它。内核启动时解析 FDT，才知道：
- 内存有多大（`/memory`）
- 有几个 CPU、怎么启动从核（`/cpus`）
- 中断控制器在哪（`/intc@8000000`）
- 串口是什么型号、在哪、用哪个中断号（`/uart@9000000`）
- 启动参数和 initrd 在哪（`/chosen`）

### 拼图 3：根文件系统 initramfs（否则内核启动完没有 init 进程可跑）

Linux 内核本身只是“管理者”，启动完成后必须启动一个用户态进程（PID 1，`/init`）来挂载文件系统、启动服务。

真实服务器从磁盘（virtio-blk / NVMe）挂载 rootfs，但那需要磁盘控制器和块设备驱动。教学 VM 最简单的办法是用 **initramfs（内存根文件系统）**：把静态编译的 `busybox` 和一个 `/init` 脚本用 `cpio + gzip` 打包，随内核一起加载进内存，内核启动时自己解包到 `rootfs`（内存文件系统），直接就有了 `/bin/sh` 和 `/init`。

### 拼图 4：串口控制台（否则内核是“哑巴”）

没有输出设备，内核打印的启动日志、panic 信息、shell 交互全都看不见，排查问题如同盲人摸象。我们模拟一颗经典的 ARM **PL011 UART** 串口：Guest 往它的数据寄存器写一个字符，触发一次 MMIO 退出，VMM 把这个字符打印到宿主机终端。

### 拼图 5：中断控制器 GICv3 + 通用定时器（否则时间静止，内核死等）

这是最容易被忽视、却最致命的一块拼图：
- 没有中断控制器（GIC），CPU 就收不到任何外部中断和核间中断。
- 没有定时器（ARM Generic Timer），就没有周期性的“滴答”（tick）中断。
- Linux 里的全局时间计数器 **`jiffies` 是在定时器中断里累加的**。如果 `jiffies` 永远不动，内核启动时 `lib/raid6/algos.c` 里的算法测速循环 `while ((j1 = jiffies) == j0) cpu_relax();` 会**永远死循环**，直接把 CPU 跑满 100%！

### 拼图 6：电源管理 PSCI（否则关不了机、退不出 VM）

Guest 里的 Linux 想关机或重启时，不能直接操作宿主机的电源，必须通过 ARM 定义的 **PSCI（Power State Coordination Interface）** 固件接口，执行 `hvc #0` 陷入 EL2（KVM）。KVM 拦截后转成 `KVM_EXIT_SYSTEM_EVENT` 通知 VMM：“Guest 关机了，你可以退出了”。

> 注意一个极易踩的坑：KVM 只有在 `KVM_ARM_VCPU_INIT` 时显式请求了 `KVM_ARM_VCPU_PSCI_0_2` 特性，才会提供 PSCI v0.2+ 服务；否则默认只提供老旧的 PSCI v0.1，所有 v0.2 调用一律返回 `NOT_SUPPORTED`。

---

## 3. 虚拟机物理地址空间与三级地址转换

### 3.1 minivm Linux 模式的物理内存地图

代码中定义的地址常量（见 `src/linux.rs:28-33`、`src/gic.rs:30-33`、`src/serial.rs:32-34`）：

| Guest 物理地址 (GPA) | 大小 | 用途 | 由谁处理访问 |
|---|---|---|---|
| `0x0800_0000` | 64 KiB | GICv3 Distributor (GICD) | KVM 内核 vGIC |
| `0x080A_0000` | 128 KiB | GICv3 Redistributor (GICR，每 vCPU 128 KiB) | KVM 内核 vGIC |
| `0x0900_0000` | 4 KiB | PL011 串口寄存器 | **退出到 VMM 用户态** (`bus.rs` / `serial.rs`) |
| `0x4000_0000` | 512 MiB 起始 | **RAM 起点**，存放 `kernel.img`（入口 = 基址 + `text_offset`） | Guest 直接读写物理内存 |
| `0x5F00_0000` | ≤16 MiB | **initrd** (`initrd.cpio.gz`) 存放区 | Guest 内核解包 |
| `0x5FE0_0000` | — | 初始栈顶 `LINUX_STACK_TOP` | Guest 内核启动栈 |
| `0x5FF0_0000` | — | **FDT (DTB)** 存放区 | Guest 内核解析 |

### 3.2 GVA → GPA → HVA：排查问题必须分清的三层地址

理解这三层地址，是读懂 `/proc/<pid>/mem` 和内核日志的前提：

1. **GVA（Guest Virtual Address）**：Guest 内核看到的虚拟地址。本例未启用 KASLR 时，内核线性映射满足 `GVA = GPA + 0xffff8000_8000_0000`。例如 `System.map` 里的 `__log_buf = 0xffff8000_8380_fe10`。
2. **GPA（Guest Physical Address）**：Guest 页表翻译后的“物理地址”。例如 `__log_buf` 对应 `GPA = 0x4380_fe10`。KVM 用 **Stage-2 页表**再把 GPA 翻译为宿主机物理地址。
3. **HVA（Host Virtual Address）**：宿主机进程里的虚拟地址，即 VMM 里 `mmap` 返回的 `host_mem + (GPA - 0x4000_0000)`。例如本次运行时 `host_mem = 0xfd6488_0000_0000`，则 `__log_buf` 在宿主机 `/proc/<pid>/mem` 中的偏移是 `0xfd6488_0000_0000 + 0x380_fe10`。

---

## 4. VMM 侧逐段精讲：从 open("/dev/kvm") 到 KVM_RUN

下面按 `src/linux.rs` 的执行顺序，拆解每一个关键步骤和底层 ioctl。

### 4.1 终端准备与输入泵（`src/linux.rs:66-68`，`src/term.rs`）

```rust
let _raw = RawModeGuard::new();       // tcsetattr 关闭终端规范模式/回显，按键直达 VMM
term::install_sigusr1()?;             // sigaction(SIGUSR1)，不带 SA_RESTART
let input = InputPump::start();       // 独立线程阻塞 read(stdin)
```

- **为什么 `RawModeGuard` 用 `Drop` 恢复终端**：无论 VMM 正常退出还是报错 `?` 返回，Rust 都会自动调用 `Drop`，把终端恢复原样，避免终端“失聪”。
- **为什么需要 `SIGUSR1`**：主线程绝大部分时间阻塞在 `ioctl(KVM_RUN)` 里。当用户敲键盘时，输入线程把字节放进队列，并用 `tgkill(pid, main_tid, SIGUSR1)` 给主线程发信号，使 `KVM_RUN` 返回 `EINTR`，主线程立刻把按键注入串口。
- **为什么 `sa_flags = 0`（不要 `SA_RESTART`）**：如果带了 `SA_RESTART`，信号处理完后内核会**自动重新执行被中断的 `KVM_RUN`**，主线程根本回不到用户态循环，输入就卡死了。
- **为什么主循环顶部还要 `input.drain()` 兜底**：标准信号不排队。如果信号到达时主线程恰好在 `println!` 而不在 `KVM_RUN` 里，信号会被“吞掉”。每次进 `KVM_RUN` 前都检查一次队列，保证输入绝不丢失。

### 4.2 打开 KVM 与创建 VM（`src/linux.rs:71-73`）

```rust
let kvm = Kvm::new()?;                // open("/dev/kvm", O_RDWR) → kvm fd
assert_eq!(kvm.get_api_version(), 12); // ioctl(kvm_fd, KVM_GET_API_VERSION, 0)
let vm = kvm.create_vm()?;            // ioctl(kvm_fd, KVM_CREATE_VM, 0) → vm fd
```

- `/dev/kvm` 是 KVM 子系统的总入口，返回的 fd 用于查询全局能力。
- `KVM_CREATE_VM` 在内核中创建一个 `struct kvm` 实例（包含独立的 Stage-2 页表、vCPU 列表、中断控制器等），返回 `vm fd`。后续所有“这台虚拟机级别”的操作都在 `vm fd` 上进行。

### 4.3 分配 Guest 内存并登记内存槽（`src/linux.rs:75-97`）

```rust
let host_mem = unsafe {
    libc::mmap(null_mut(), 512 * 1024 * 1024, PROT_READ | PROT_WRITE,
               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) as *mut u8
};
unsafe {
    vm.set_user_memory_region(kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr: 0x4000_0000,
        memory_size: 512 * 1024 * 1024,
        userspace_addr: host_mem as u64,
    })?; // ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region)
}
```

**本质**：Guest 物理内存没有任何神秘之处，**就是 VMM 进程里一块普通的匿名 `mmap`**！
- `KVM_SET_USER_MEMORY_REGION` 告诉 KVM：“当 Guest 访问 GPA `[0x4000_0000, 0x6000_0000)` 时，请通过 Stage-2 页表映射到这块 HVA 区域”。
- `slot: 0` 是内存槽编号，一台 VM 可以注册多个不重叠的槽（例如把 MMIO 空洞隔开）。
- 因为内存就是 VMM 自己的地址空间，所以 VMM 可以直接用 `memcpy` 把内核和 initrd 拷进去，也可以直接通过 `/proc/<pid>/mem` 查看 Guest 内存。

### 4.4 加载内核、initrd 与生成 FDT（`src/linux.rs:100-138`，`src/fdt.rs`）

1. **解析内核入口**（`src/linux.rs:103-111`）：
   ARM64 的 `arch/arm64/boot/Image` 前 64 字节是头部，偏移 `+0x08` 处是 64 位小端的 `text_offset`。入口地址 = `0x4000_0000 + text_offset`。
2. **放置 initrd**（`src/linux.rs:118-131`）：
   放在 RAM 顶部附近的 `0x5F00_0000`，远离内核自解压区域。
3. **生成 FDT**（`src/fdt.rs:170-305`）：
   DTB 二进制由四部分组成：`[40 字节头][保留内存表][结构块 token 流][字符串池]`，所有整数**大端**。
   `src/fdt.rs` 手写了 `FdtWriter`（`begin_node` / `property` / `finish`，见 `src/fdt.rs:52-154`），生成了内核必需的最小节点集：
   - `chosen`（`src/fdt.rs:190`）：`bootargs`、`stdout-path`、`linux,initrd-start/end`
   - `memory@40000000`：`reg = <起始 大小>`
   - `cpus/cpu@0`：`enable-method = "psci"`
   - `psci`（`src/fdt.rs:236`）：`compatible = "arm,psci-0.2"`, `method = "hvc"`
   - `intc@8000000`（`src/fdt.rs:244`）：`arm,gic-v3`，GICD + GICR 地址
   - `timer`（`src/fdt.rs:267`）：4 个 PPI（13, 14, 11, 10），电平低触发
   - `uart@9000000`（`src/fdt.rs:277`）：
     - `compatible = "arm,pl011", "arm,primecell"`（**必须有 `arm,primecell`**，否则内核不创建 AMBA 设备）
     - `clock-names = "apb_pclk"`（AMBA 总线按此名取时钟）
   - `uartclk`（`src/fdt.rs:297`）：24 MHz 固定时钟

### 4.5 创建并初始化 vCPU（`src/linux.rs:141-164`）

```rust
let mut vcpu = vm.create_vcpu(0)?;          // ioctl(vm_fd, KVM_CREATE_VCPU, 0) → vcpu fd
let mut kvi = kvm_vcpu_init::default();
vm.get_preferred_target(&mut kvi)?;         // ioctl(vm_fd, KVM_ARM_PREFERRED_TARGET, &mut kvi)
kvi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
vcpu.vcpu_init(&kvi)?;                      // ioctl(vcpu_fd, KVM_ARM_VCPU_INIT, &kvi)
```

**aarch64 与 x86 的关键差异**：
- x86 创建 vCPU 后开箱即用；aarch64 要求先 `KVM_ARM_PREFERRED_TARGET` 查询宿主机支持的 CPU 目标类型（如 `KVM_ARM_TARGET_GENERIC_V8`），再调用 `KVM_ARM_VCPU_INIT` 协商特性。
- **`KVM_ARM_VCPU_PSCI_0_2` 特性位（`src/linux.rs:149`）**：内核 `include/kvm/arm_psci.h` 中规定，未设置该位时 `kvm_psci_version()` 返回 `KVM_ARM_PSCI_0_1`，导致 `SYSTEM_OFF` / `SYSTEM_RESET` 全部失败！
- **vCPU fd 与 `kvm_run` 共享内存**：`KVM_CREATE_VCPU` 返回独立的 `vcpu fd`。`kvm-ioctls` 内部通过 `KVM_GET_VCPU_MMAP_SIZE` 获取大小并 `mmap(vcpu_fd)`，得到一块内核与用户态共享的 `struct kvm_run` 区域，用于传递退出原因和 MMIO 数据，避免每次拷贝大结构体。

**设置入口寄存器**（`src/linux.rs:157-164`）：
aarch64 没有 `KVM_SET_REGS` 一把梭，而是用 `ioctl(vcpu_fd, KVM_SET_ONE_REG, &one_reg)` 逐个设置：

```rust
fn arm64_core_reg_id(word_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (u64::from(KVM_REG_ARM_CORE)) | word_offset
}
// x0 = FDT 物理地址；PC(字偏移 64) = 入口；SP(字偏移 62) = 栈顶；PSTATE(字偏移 66) = 0x3c5
```

> 注意：寄存器 ID 低 16 位是 **32 位字偏移**（不是字节偏移），所以 `x0` 是 0，`PC` 是 `32 * 2 = 64`，`SP` 是 `31 * 2 = 62`，`PSTATE` 是 `33 * 2 = 66`。`0x3c5` 表示 `EL1h | DAIF 全屏蔽`（由内核自己决定何时开中断）。

### 4.6 创建内核态 vGICv3（`src/gic.rs:38-92`）

```rust
if irq_mode {
    gic::create_gicv3(&vm)?; // 对应 --irq 参数
}
```

四步初始化（全部在 `vm fd` 上操作）：
1. `KVM_CREATE_DEVICE` (`KVM_DEV_TYPE_ARM_VGIC_V3`) → 返回 `gic fd`
2. `KVM_SET_DEVICE_ATTR` × 2 (`KVM_DEV_ARM_VGIC_GRP_ADDR`)：设置 `GICD` (`0x0800_0000`) 和 `GICR` (`0x080A_0000`) 的 GPA
3. `KVM_SET_DEVICE_ATTR` (`KVM_DEV_ARM_VGIC_GRP_NR_IRQS`)：设置中断总数为 64
4. `KVM_SET_DEVICE_ATTR` (`KVM_DEV_ARM_VGIC_GRP_CTRL` + `KVM_DEV_ARM_VGIC_CTRL_INIT`)：校验并激活

**顺序是内核强制的**：必须先创建完所有 vCPU，再创建并 `INIT` vGIC，最后才能第一次 `KVM_RUN`。

### 4.7 运行循环：VMM 的“心脏”（`src/linux.rs:171-216`）

```rust
loop {
    let bytes = input.drain();                       // 兜底收取键盘输入
    if !bytes.is_empty() {
        serial_dev.borrow_mut().push_input(&bytes);  // 放入串口 RX 队列
    }
    serial::inject_pending_irqs(&vm, &serial_dev)?;  // 紧贴 KVM_RUN 前注入中断

    match vcpu.run()? { // ioctl(vcpu_fd, KVM_RUN, 0)
        Ok(VcpuExit::MmioWrite(addr, data)) => { bus.dispatch_write(addr, data); ... }
        Ok(VcpuExit::MmioRead(addr, data))  => { bus.dispatch_read(addr, data); ... }
        Ok(VcpuExit::SystemEvent(reason, _)) => break, // PSCI 关机 / 重启
        Err(e) if e.errno() == libc::EINTR => {}       // 被 SIGUSR1 踢醒，继续循环
        ...
    }
    serial::inject_pending_irqs(&vm, &serial_dev)?;  // MMIO 可能改变了中断电平
}
```

- **原生执行**：调用 `KVM_RUN` 后，物理 CPU 切到 Guest 模式直接执行 Guest 指令。Guest 普通计算**不会**退出到 VMM。
- **MMIO 退出**：Guest 读写 `0x0900_0000`（串口）时，因为该 GPA 没有注册为 RAM，KVM 填入 `kvm_run.mmio`（地址、读写方向、长度、数据），返回 `KVM_EXIT_MMIO`，由 `Bus` 按地址分发给 `Pl011`。
- **WFI 睡眠**：Guest 执行 `WFI` 等待中断时，KVM 在内核里把 vCPU 挂起，**不占用宿主机 CPU**，直到中断到来或信号打断。
- **电平触发串口中断**（`src/serial.rs:102-140`）：
  中断电平 = `RX 队列非空 && IMSC.RXIM == 1`。数据到达、被读走、改写掩码都会重算电平；电平翻转时调用 `ioctl(vm_fd, KVM_IRQ_LINE, ...)`。
  ARM 的 `KVM_IRQ_LINE` 编码为 `(type << 24) | intid`，SPI 的 `type = 1`，所以串口 SPI 33 要传 `(1 << 24) | 33`。
- **PrimeCell 身份证**（`src/serial.rs:43-50, 178-187`）：
  Guest 的 AMBA 总线驱动会读串口 `0xfe0..0xffc` 的 8 个识别寄存器。我们返回 `PeriphID = 0x00041011` 和 `CellID = 0xb105f00d`，驱动才能匹配成功。

---

## 5. Guest 侧精讲：Linux 拿到控制权后做了什么

当 VMM 第一次调用 `KVM_RUN` 时，Guest CPU 从 `PC = 0x4000_0000 + text_offset` 开始执行。理解内核内部的执行顺序，才能在出问题时知道“它走到哪一步了”。

### 5.1 汇编入口与 FDT 解析

- `arch/arm64/kernel/head.S`：关闭缓存/TLB 残留，建立临时页表，开启 MMU，跳转到 `start_kernel`。
- `setup_arch()`：解析 `x0` 传来的 FDT，完成：
  - 打印 `Machine model: minivm,toy-virt`
  - 解析 `chosen/bootargs` 得到 `console=ttyAMA0 earlycon=pl011,0x09000000 panic=10`
  - 根据 `linux,initrd-start/end` 为 initramfs 预留内存
  - 注册 PL011 `earlycon`（早期控制台，不等正式驱动就能打印日志）

### 5.2 中断控制器与定时器初始化（决定生死的一步）

- **GICv3 驱动**（`drivers/irqchip/irq-gic-v3.c`）：
  读写 GICD/GICR（由 KVM 内核 vGIC 直接模拟，不退出到 VMM），唤醒 Redistributor，配置 SPI/PPI，打印 `GICv3: 32 SPIs implemented`。
- **ARM 通用定时器**（`drivers/clocksource/arm_arch_timer.c`）：
  向 GIC 申请虚拟定时器中断 **PPI 27**（设备树里写的是 11，加上 16 的 PPI 基值 = 27），设置 `CNTV_CVAL_EL0` 和 `CNTV_CTL_EL0`（ENABLE=1, IMASK=0），打印 `arch_timer: cp15 timer running at 24.00MHz (virt)`。
- 此后，内核有了**时钟源（`arch_sys_counter`）**和**周期 tick**，`jiffies_64` 开始跳动！

### 5.3 为什么 RAID6 测速是“试金石”

内核启动执行到 `subsys_initcall(raid6_select_algo)`（`lib/raid6/algos.c:242`）时，会调用 `raid6_choose_gen()` 对多种 SIMD/标量算法测速：

```c
preempt_disable();
j0 = jiffies;
while ((j1 = jiffies) == j0)
    cpu_relax();
while (time_before(jiffies, j1 + (1 << RAID6_TIME_JIFFIES_LG2))) {
    (*algo)->gen_syndrome(disks, PAGE_SIZE, *dptrs);
    perf++;
}
preempt_enable();
```

- 定时器正常时：几毫秒内跳出循环，打印 `raid6: neonx4 gen() 40637 MB/s`。
- 定时器缺失时：`jiffies` 冻结，**第一个 `while` 就永远出不去**，且关着中断和抢占，无法被调度。

### 5.4 AMBA 总线探测 PL011 串口

`amba-pl011` 不是普通的 platform 驱动，而是 **AMBA PrimeCell 驱动**，匹配过程有三道关卡（`drivers/amba/bus.c` 与 `drivers/of/platform.c`）：

1. **总线类型**：FDT 节点必须有 `"arm,primecell"`，内核才会调用 `of_amba_device_create()` 创建 `amba_device`。
2. **时钟使能**：`amba_get_enable_pclk()` 调用 `clk_get(dev, "apb_pclk")`，所以 FDT 的 `clock-names` 必须叫 `"apb_pclk"`。
3. **读取身份证**：`amba_read_periphid()` 通过 MMIO 读取 `0xfe0..0xffc`（每次 MMIO 读都会退出到 VMM 的 `serial.rs`！），检查 `CellID == 0xb105f00d` 且 `PeriphID` 匹配 `pl011_ids` 中的 `0x00041011`。

全部通过后，打印：
`9000000.uart: ttyAMA0 at MMIO 0x9000000 (irq = 13, base_baud = 0) is a PL011 rev0`

### 5.5 启动用户态 `/init` 与 PSCI 关机

1. 内核解包 initramfs 到内存 `rootfs`，打印 `Unpacking initramfs...`。
2. `kernel_init` 尝试执行 `/init`。因为 `/init` 第一行是 `#!/bin/sh`，内核会去找 `/bin/sh` 解释器。
3. `/init` 挂载 `proc` / `sysfs` / `devtmpfs`，打印欢迎横幅，`sleep 10`（此时 Guest 进入 `WFI`，宿主机 CPU 占用降为 0）。
4. `/init` 执行 `poweroff -f` → 触发 `reboot(RB_POWER_OFF)` 系统调用 → `kernel_power_off()` → `machine_power_off()` → `pm_power_off()`（即 `psci_sys_poweroff`）→ 执行 `hvc #0`，`x0 = 0x84000008` (`PSCI_0_2_FN_SYSTEM_OFF`)。
5. KVM 拦截 `hvc`，调用 `kvm_psci_system_off()`，设置 `vcpu->run->exit_reason = KVM_EXIT_SYSTEM_EVENT`（类型 `KVM_SYSTEM_EVENT_SHUTDOWN = 1`），返回用户态。
6. VMM 的 `vcpu.run()` 返回 `Ok(VcpuExit::SystemEvent(1, _))`，打印 `Linux powered off`，跳出循环，进程退出。

---

## 6. 真实排障复盘：两个 100% CPU 进程的定位全过程

本节完整复盘 2026-12-10 在本机上排查两个高 CPU 进程（PID `489023` 和 `489878`）的过程。掌握这套方法，以后遇到任何 KVM 问题都能举一反三。

### 6.1 通用排障五步法

```bash
# 第 1 步：看进程与线程状态、启动参数
ps -p <PID> -o pid,ppid,stat,etime,time,%cpu,args
ps -T -p <PID> -o pid,tid,stat,time,%cpu,wchan:25,comm

# 第 2 步：用 strace 做关键分流（需要 root 或父进程权限）
#  - 海量 ioctl/MMIO → VMM 用户态或设备模拟问题
#  - 0 次系统调用   → Guest 内部在 KVM_RUN 里执行指令（死循环或计算密集）
sudo timeout 2 strace -p <PID> -c

# 第 3 步：找 Guest RAM 在宿主机的映射（HVA），直接读 Guest 内存中的 __log_buf
sudo grep -E 'rw-p 00000000 00:00 0' /proc/<PID>/maps
grep -E ' (__log_buf|linux_banner|jiffies_64)$' /tmp/linux-source-7.0.0/System.map

# 第 4 步：抓取运行中 vCPU 的实时寄存器（PC / PSTATE / SP / 系统寄存器）
#  注意：KVM 禁止跨 mm 用 pidfd_getfd 调 KVM_GET_ONE_REG（返回 EIO），
#  必须用 ptrace attach 后在目标进程内注入一次只读 ioctl。

# 第 5 步：用 System.map + objdump + 内存变量值交叉验证
aarch64-linux-gnu-objdump -dl --start-address=<ADDR> --stop-address=<END> /tmp/linux-source-7.0.0/vmlinux
```

### 6.2 案例一：PID 489023（没带 `--irq`）

- **现象**：运行 4 小时 20 分，CPU 99.9%，`strace` 2 秒 **0 次系统调用**。
- **推翻旧结论**：旧文档写“MMIO 归零，Guest 停在 `WFI` 等中断”。但如果真的停在 `WFI`，KVM 会把 vCPU 挂起，CPU 应该接近 0%，不可能 100%！
- **读 `__log_buf`**：`GICv3: /intc@8000000: no distributor detected, giving up`、`arch_timer: No interrupt available, giving up`、`timer_probe: no matching timers found`。原因是启动时**漏了 `--irq`**，`linux.rs` 没创建 vGIC，但 `fdt.rs` 却声明了 GIC。
- **抓实时 PC**：连续 6 次采样 PC 全部固定在 `0xffff800082e15ddc`，对应 `raid6_select_algo + 0x100`。
- **反汇编**：卡在 5 条指令的循环：
  ```asm
  ldr  x25, [x26]      ; 读 jiffies_64
  cmp  x0, x25         ; 和 j0 比较
  b.ne ...             ; 相等，不跳
  yield                ; cpu_relax()
  b    ...             ; 跳回开头
  ```
- **数据验证**：Guest 内存里的 `jiffies_64` 仍是初始值 `0xfffedb08`，一次没跳过。
- **结论**：无定时器 → `jiffies` 冻结 → RAID6 测速死循环。

### 6.3 案例二：PID 489878（带了 `--irq`）

- **现象**：运行 5 分 40 秒，CPU 99.9%，`strace` 2 秒 **0 次系统调用**。
- **读 `__log_buf`**：GICv3、arch_timer、RAID6 测速**全部通过**！证明本机嵌套 KVM 的 VGIC/定时器完全正常。但日志末尾是：
  ```text
  Failed to execute /init (error -2)
  Kernel panic - not syncing: No working init found.
  Rebooting in 10 seconds....
  Reboot failed -- System halted
  ```
- **抓实时 PC**：`0xffff80008004a8e4`，对应 `machine_restart + 0x40`，反汇编只有一条指令：`b .`（`0x14000000`，即 `while (1);`），且 `PSTATE = 0x614000c5`（中断全屏蔽）。
- **两个子问题**：
  1. **为什么 `/init` 返回 `-2 (-ENOENT)`**：检查 `cpio` 包发现 `bin/sh -> /tmp/tmp.metXl8l5CG/bin/busybox`。`mkinitrd.sh` 用了 `busybox --install -s`，它解析 `/proc/self/exe` 生成了构建机临时目录的**绝对路径死链接**！
  2. **为什么重启失败**：日志里 `PSCIv65535.65535` 暴露了 `KVM_ARM_VCPU_INIT` 时漏了 `KVM_ARM_VCPU_PSCI_0_2`，KVM 只提供 PSCI 0.1，关机/重启全部返回 `NOT_SUPPORTED`。
- **连带发现**：修好上述问题后，`ttyAMA0` 仍未注册，又追查出 PL011 缺少 `arm,primecell`、`apb_pclk` 时钟名和 `0xfe0..0xffc` 的 PrimeCell ID 寄存器；以及 `sysrq` 异步关机和 PID 1 退出之间存在 `Attempted to kill init!` 竞态。

**核心教训**：
1. **先分流再深入**：`strace -c` 一次就能分清是 VMM 忙还是 Guest 忙。
2. **用基本原理质疑经验结论**：`WFI` 不可能 100% CPU，`MMIO 归零` 不等于 `WFI`。
3. **Guest 日志 + 实时 PC + 内存数据三对照**：任何一层猜测都要在另外两层得到验证。

---

## 7. 构建、运行与预期输出

### 7.1 构建 VMM 与 Guest

```bash
cd /Users/bytedance/firecracker/learning/minivm

# 构建 Rust VMM
cargo build

# （可选）构建阶段 2/3 的裸机汇编 guest
make -C guest

# 重新生成 initramfs（修复后的脚本会生成相对路径软链接）
./tools/mkinitrd.sh assets/initrd.cpio.gz

# 验证 initramfs 内没有绝对路径软链接（应输出 0）
gzip -dc assets/initrd.cpio.gz | cpio -itv 2>/dev/null | grep -c -- '-> /'
```

### 7.2 启动 Linux 并观察自动关机

```bash
./target/debug/minivm --kernel assets/kernel.img --initrd assets/initrd.cpio.gz --irq
```

**预期输出（节选，实测约 15 秒退出，退出码 0）**：

```text
[minivm] guest RAM: 512 MiB at GPA 0x40000000
[minivm] kernel: assets/kernel.img (58669568 bytes), text_offset=0x..., entry=0x...
[minivm] initrd: assets/initrd.cpio.gz (1034407 bytes) at 0x5f000000
[minivm] FDT: ... bytes at 0x5ff00000
[minivm] vGICv3 device created
[minivm] vGIC: 64 interrupts, dist @0x08000000, redist @0x080a0000
[minivm] vGIC initialized
[minivm] booting Linux: x0(FDT)=0x5ff00000, PC=0x...
[minivm] === entering Linux ===
[    0.000000] Booting Linux on physical CPU 0x0000000000 [0x610f0000]
[    0.000000] psci: PSCIv1.3 detected in firmware.
[    0.000000] GICv3: 32 SPIs implemented
[    0.000000] arch_timer: cp15 timer running at 24.00MHz (virt).
[    0.927300] 9000000.uart: ttyAMA0 at MMIO 0x9000000 (irq = 13, base_baud = 0) is a PL011 rev0
[    0.945893] printk: console [ttyAMA0] enabled
[    4.092524] Run /init as init process

========================================
  Hello from minivm! Linux has booted.
  Linux 7.0.14 on aarch64
  Try: cat /proc/cpuinfo | head -5
  Try: echo wow, a real kernel
========================================

  [init] 演示完成，10 秒后通过 PSCI SYSTEM_OFF 自动关机。
[   14.335536] reboot: Power down

[minivm] guest system event (reason=1) —— Linux powered off
[minivm] === VM stopped ===
```

### 7.3 回归验证

```bash
# 1. Rust 测试
cargo test

# 2. 阶段 2 裸机 guest 回归（应打印 Hello 并以 MMIO ops 47 退出）
./target/debug/minivm guest/guest.bin

# 3. 设备树格式校验（应能正常反编译出 uart@9000000 节点）
cargo run --example fdtdump > /tmp/t.dtb && dtc -I dtb -O dts /tmp/t.dtb
```

---

## 8. 动手改一改：四个破坏性实验

学习 KVM 最有效的方法是**故意打破它，观察故障现象，再用本文的方法定位**。

### 实验 1：去掉 `KVM_ARM_VCPU_PSCI_0_2`，观察 PSCI 0.1 陷阱

- **改法**：注释掉 `src/linux.rs:149` 的 `kvi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;`，重新 `cargo build` 并启动。
- **预期现象**：
  - 启动日志出现 `psci: PSCIv65535.65535 detected in firmware.`
  - `/init` 跑完后 `poweroff -f` 无法关机，`/init` 退出触发 `Kernel panic - not syncing: Attempted to kill init!`
  - 10 秒后打印 `Reboot failed -- System halted`，进程 **100% CPU 不退出了**。
- **验证定位**：用 `ps` + `strace -c` 看到 0 次系统调用，用 `ptrace` 读 PC 发现停在 `machine_restart` 的 `b .`。

### 实验 2：破坏 PL011 的 PrimeCell 身份证或 `compatible`

- **改法 A**：把 `src/fdt.rs:282` 的 `b"arm,pl011\0arm,primecell\0"` 改回 `"arm,pl011"`。
- **改法 B**：把 `src/serial.rs:50` 的 `PL011_CELL_ID` 改成 `[0; 4]`。
- **预期现象**：`Serial: AMBA PL011 UART driver` 依然打印（驱动注册了），但没有 `9000000.uart: ttyAMA0 ...`，随后出现 `Warning: unable to open an initial console.` 和 `Attempted to kill init!` panic。
- **原理**：改法 A 导致内核创建 `platform_device` 而非 `amba_device`；改法 B 导致 `amba_read_periphid()` 返回 `-ENODEV`。

### 实验 3：恢复 busybox 绝对路径软链接，复现 `No working init found`

- **改法**：把 `tools/mkinitrd.sh` 中的 `for applet in ...` 循环改回 `"$TMP/bin/busybox" --install -s "$TMP/bin"`，重新打包并启动。
- **预期现象**：内核打印 `Failed to execute /init (error -2)`，随后 `/sbin/init`、`/bin/sh` 全部失败，触发 `Kernel panic - not syncing: No working init found.`，10 秒后自动重启退出 VMM。
- **观察技巧**：用 `gzip -dc assets/initrd.cpio.gz | cpio -itv | grep bin/sh` 检查链接指向。

### 实验 4：用异步 `sysrq` 关机，复现 PID 1 退出竞态

- **改法**：把 `tools/mkinitrd.sh` 中 `/init` 末尾的 `poweroff -f` 改成：
  ```sh
  echo o > /proc/sysrq-trigger
  ```
- **预期现象**：内核打印 `sysrq: Power Off`，但紧接着就是 `Kernel panic - not syncing: Attempted to kill init! exitcode=0x00000000`。
- **原理**：`drivers/tty/sysrq.c` 的关机处理只是 `schedule_work_on()` 把任务丢给内核工作队列就立即返回；PID 1 继续往下走直接退出，内核发现 PID 1 死了立刻 panic，工作队列还没来得及执行 `kernel_power_off()`。

---

## 9. 与 firecracker 生产实现的对照

生产级 microVM（firecracker，源码位于本项目的 `../..`，仅阅读参照）解决了同样的引导问题，但工程上更完备：

| 功能模块 | minivm 教学实现 | firecracker 生产实现 | 关键差异 |
|---|---|---|---|
| 启动编排 | `src/linux.rs:53-217` 单文件顺序执行 | `src/vmm/src/builder.rs` | 生产版区分 x86_64 / aarch64 引导管线，支持快照恢复 |
| vCPU 初始化 | `src/linux.rs:141-164` | `src/vmm/src/arch/aarch64/vcpu.rs` (`default_kvi`, `init_vcpu`) | 同样设置 `KVM_ARM_VCPU_PSCI_0_2`（`vcpu.rs:227`）；生产版还处理 SVE、PMU、guest debug 等 |
| 内存管理 | `libc::mmap` + 单内存槽 (`src/linux.rs:75-97`) | `vm-memory` crate + `GuestMemoryMmap` | 生产版用 `mmap(MAP_NORESERVE)`、支持 hugetlbfs、内存热插拔与多重 region |
| vGIC 创建 | `src/gic.rs:38-92`（VGICv3） | `src/vmm/src/arch/aarch64/gic/gicv3/mod.rs` | 顺序完全一致（create → addr → nr_irqs → init）；生产版还支持 GICv2 与 ITS |
| 设备树 FDT | `src/fdt.rs` 手写大端 token 流 | `src/vmm/src/arch/aarch64/fdt.rs`（`vm-memory` 的 `FdtWriter`） | 生产版额外生成 virtio-mmio、rng、vmgenid、RTC、GPIO 电源键等节点，并做 checksum/patch |
| PL011 / 串口 | `src/serial.rs`（含 PrimeCell ID） | `src/vmm/src/devices/legacy/serial.rs` + `gpio_pl061.rs:42-46` | firecracker 用 `serial.rs` 提供控制台，用 PL061 GPIO 实现电源键，其 PrimeCell ID 写法与本项目一致 |
| 中断注入 | `KVM_IRQ_LINE` 电平注入（`src/serial.rs:129`） | `KVM_IRQFD` + `eventfd` | 生产版把注入解耦到设备线程，无需信号踢醒主循环 |
| 退出处理 | 遇 `SystemEvent` 直接退出进程 | `src/vmm/src/vstate/vcpu.rs` + `builder.rs` | 生产版区分 Shutdown / Reset，Reset 会触发 VM 复位或重启流程 |

---

## 10. 自测题与参考答案

**Q1：为什么 Guest 执行普通算术指令时 VMM 的 CPU 占用不增加，而 Guest 访问一次串口 VMM 就会忙一下？**
> **答**：KVM 利用 ARM64 硬件虚拟化（EL2），让物理 CPU 直接以 Guest 身份原生执行指令，不需要 VMM 逐条模拟。而串口地址 `0x0900_0000` 没有注册在 Stage-2 内存槽中，Guest 访问它会产生 Stage-2 fault（MMIO trap），KVM 无法在内核直接处理这个自定义设备，于是把地址和数据写入 `kvm_run` 共享内存，以 `KVM_EXIT_MMIO` 退出到用户态 VMM，由 `serial.rs` 模拟硬件行为。

**Q2：为什么启动 Linux 必须创建 vGIC 和定时器，而阶段 2 的裸机汇编 guest 不需要？**
> **答**：裸机汇编只执行几十条顺序指令就主动写关机寄存器退出了，不依赖时间、不等待异步事件。而 Linux 是通用多任务操作系统：启动时需要定时器中断驱动 `jiffies`（否则 RAID6 测速死等），运行时需要时钟中断做进程调度、需要中断控制器接收串口输入和 IPI。没有它们，内核连初始化都走不完。

**Q3：为什么 `busybox --install -s "$TMP/bin"` 在宿主机上看着能跑，打进 initramfs 就坏了？**
> **答**：因为 `busybox --install -s` 会通过 `/proc/self/exe` 解析出 busybox 二进制的真实绝对路径（`/tmp/tmp.xxx/bin/busybox`），并以此为靶点创建绝对路径软链接。在宿主机打包瞬间这个路径确实存在，但打包完成后临时目录被清理，且 Guest 根文件系统的 `/` 是 initramfs，根本不存在 `/tmp/tmp.xxx/`。改用 `ln -sf busybox` 创建相对路径软链接后，无论 initramfs 挂载到哪里都能正确解析。

**Q4：为什么 `KVM_GET_ONE_REG` 在另一个进程里用 `pidfd_getfd` 复制 vCPU fd 后调用会返回 `EIO`？**
> **答**：KVM 在 `virt/kvm/kvm_main.c` 的 vCPU ioctl 入口有安全检查：`if (vcpu->kvm->mm != current->mm) return -EIO;`。VM 的 Stage-2 页表和 Guest 内存都与创建它的进程地址空间（`mm`）绑定，内核禁止其他进程跨地址空间操作该 VM 的 vCPU fd。要读取运行中 vCPU 的寄存器，需要通过 `ptrace` 让目标进程自己执行 ioctl。

**Q5：为什么 `echo o > /proc/sysrq-trigger` 之后不能让 `/init` 脚本直接结束？**
> **答**：Linux 的 sysrq 关机回调（`kernel/power/poweroff.c`）只是调用 `schedule_work_on()` 将 `kernel_power_off()` 放入系统工作队列，然后立即返回。如果 `/init`（PID 1）紧接着执行完最后一条命令并调用 `exit_group()`，内核会在 `do_exit()` 中检测到 PID 1 退出，立即触发 `Kernel panic - not syncing: Attempted to kill init!`，导致工作队列里的关机函数还没运行系统就 panic 了。使用 `poweroff -f` 直接同步执行关机系统调用可以避免这个竞态。

**Q6：如果 Guest 里的程序正常执行 `WFI` 等待中断，此时在宿主机执行 `top` 看 `minivm`，CPU 占用应该是多少？为什么？**
> **答**：应该接近 **0%**。Guest 执行 `WFI` 时，KVM 不会让它在物理 CPU 上空转，而是在内核中将该 vCPU 线程标记为睡眠（`kvm_vcpu_sleep`），主动让出物理 CPU 去运行其他宿主机任务。直到有中断注入（如定时器到期或串口输入）或宿主机信号到来时，vCPU 才会被唤醒继续运行。
