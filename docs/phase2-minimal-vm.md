# 阶段 2：最小可运行的 VM —— guest 打印 "Hello, KVM!"

> 前置：阶段 1（第一性原理）。本阶段产出物：
> - `src/main.rs`（VMM，约 200 行）
> - `guest/guest.s` + `guest/guest.bin`（guest 程序，96 字节）
> - 运行效果：guest 在虚拟机内向宿主机终端打印一行字符后主动关机

---

## 1. 本阶段要回答的问题

阶段 1 说"VMM = 反复 KVM_RUN + 处理 exit"。这句话听起来抽象，本阶段让它落地：
**写一个 VMM，让一段我们手写的、运行在 EL1 的裸机代码，以为自己是一台真机，通过"串口"向外说话。**

跑通之后，你应该能指着每一行输出说清楚：这是哪个 ioctl 的效果、这是哪次 vm-exit。

## 2. 全链路心智模型

```
宿主机用户态（我们的 toyvmm）          内核（KVM）                 guest 世界
────────────────────────────  ─────────────────────  ─────────────────────────
Kvm::new()  ───────────────▶  open /dev/kvm
                              KVM_GET_API_VERSION=12
create_vm() ───────────────▶  KVM_CREATE_VM ──────▶  一个空 VM 对象（还没内存/CPU）
mmap(128MiB)                │
set_user_memory_region() ──▶  KVM_SET_USER_MEMORY_REGION
                             guest 物理地址 0x40000000
                             ≡ 这块 mmap                        guest 眼里的"RAM"
create_vcpu(0) ────────────▶  KVM_CREATE_VCPU ─────▶  一个冻结的 vCPU（寄存器全 0）
get_preferred_target()      │  KVM_ARM_PREFERRED_TARGET
vcpu_init() ───────────────▶  KVM_ARM_VCPU_INIT ───▶  vCPU 有了合法的基础状态
set_one_reg(PC/SP) ────────▶  KVM_SET_ONE_REG ─────▶  入口就绪
        ╭───────────────────── KVM_RUN ────────────▶  guest 开始跑（EL1）
        │                                                  strb → 0x09000000
        │                                             （未注册 GPA，硬件陷入）
        │  ◀──────────────── KVM_EXIT_MMIO ──────────
 handle_mmio()：把字节写到宿主机终端
        ╰───────────────────── KVM_RUN ────────────▶  guest 继续跑下一条
                              ……直到 guest 写"关机寄存器" → 我们 break
```

两个要点贯穿全程：

1. **guest 物理内存 = host 匿名 mmap**。KVM 只是登记映射关系；guest 访存由硬件（ stage-2 页表）直接翻译，零 exit、近原生速度。
2. **未注册的 GPA = 设备**。guest 访问 `0x0900_0000`（我们没有登记为内存）会立即触发 `KVM_EXIT_MMIO` 退回用户态。串口、关机、以后的 virtio，全是这一个机制。

## 3. 代码逐步讲解

### 3.1 常量区（main.rs 顶部）

| 常量 | 值 | 为什么是它的说明 |
|---|---|---|
| `GUEST_RAM_START` | `0x4000_0000` | ARM 惯例：RAM 从 1 GiB 开始，低地址留给设备。firecracker 的 aarch64 布局同（`src/vmm/src/arch/aarch64/layout.rs`） |
| `GUEST_IMAGE_OFFSET` | `0x8_0000` | 镜像放 RAM+512KiB，给阶段 4 的 kernel/FDT 让出 RAM 起始位置 |
| `GUEST_STACK_TOP` | RAM+16MiB | **必须在已注册内存内**，否则 guest 一压栈就触发 MMIO exit（经典翻车点） |
| `UART_BASE` | `0x0900_0000` | 借 QEMU virt 的 PL011 地址致敬惯例；KVM 不关心数值 |
| `UART_DR_OFFSET` / `UART_SHUTDOWN_OFFSET` | `0x0` / `0x10` | VMM 与 guest.s 之间的私有契约；真实串口没有"关机寄存器"，这是教学简化（阶段 4 换 PSCI） |

### 3.2 aarch64 寄存器 ID 编码（本节是本阶段最重要的知识）

x86 用 `KVM_SET_REGS` 一次传整个结构体；aarch64 用 `KVM_SET_ONE_REG` 逐个设置，每个寄存器一个 64 位 ID（内核 `arch/arm64/include/uapi/asm/kvm.h`）：

```
[63:56] 架构      = KVM_REG_ARM64     = 0x60…
[55:52] 位宽      = KVM_REG_SIZE_U64  = 0x0030…
[31:16] 寄存器组  = KVM_REG_ARM_CORE  = 0x0010 << 16（"通用核心寄存器组"）
[15:0]  组内偏移  = 以 4 字节"字"为单位的偏移 ←── 坑在这里
```

`user_pt_regs`（ptrace.h）布局：`{ u64 regs[31]; u64 sp; u64 pc; u64 pstate; }`。
PC 的**字节**偏移是 256，但 ID 低 16 位要的是 **字**偏移：256/4 = 64。这是 32 位 ARM 时代留下的单位（firecracker `src/vmm/src/arch/aarch64/regs.rs` 的宏里 `$offset / size_of::<u32>()` 就是证据；其注释里的例子 `0x6030 0000 0010 0040 PC` 中 `0x40 = 64` 可反推）。

**实际踩坑记录**：第一版代码把字节偏移 256 直接塞进 ID，KVM_SET_ONE_REG 返回 `ENOENT`（寄存器不存在）。修正除以 4 后通过。

### 3.3 八个步骤（对应 main.rs 注释里的"第 N 步"）

1. **打开 /dev/kvm**：`Kvm::new()` = `open("/dev/kvm")` + `KVM_GET_API_VERSION`。版本号固定 12（内核 ABI 版本，不是软件版本）。
2. **KVM_CREATE_VM**：得到 VM fd。"一台虚拟机"的内核对象诞生，但此时它既没有内存也没有 CPU。
3. **mmap 128 MiB**：guest RAM 就是一块普通匿名映射。KVM 不分配内存，只记映射。
4. **KVM_SET_USER_MEMORY_REGION**：向内核登记 `{slot:0, guest_phys_addr:0x40000000, userspace_addr:mmap 地址}`。此后 guest 读写这段物理地址由 stage-2 页表硬件直译，无 exit。
5. **KVM_CREATE_VCPU**：得到 vCPU fd 0。多核 = 多次调用（阶段 3）。
6. **协商式初始化**：`KVM_ARM_PREFERRED_TARGET` 问内核要推荐配置（本机返回 target=5，即 generic v8），`KVM_ARM_VCPU_INIT` 提交生效。x86 没有这两步。
7. **KVM_SET_ONE_REG 设 PC/SP**：guest 上电看到的机器状态完全由这里决定。"造一台机器"的字面意思。
8. **KVM_RUN 循环**：`vcpu.run()` 内部完成 kvm_run 共享内存的 mmap（大小由 `KVM_GET_VCPU_MMAP_SIZE` 决定）和退出原因解析。本阶段处理两种 exit：
   - `MmioWrite(0x0900_0000, data)` → 打印 `data[0]`
   - `MmioWrite(0x0900_0010, [0x1])` → 打印停机信息并 break
   - 其它（`MmioRead`、未知地址、`SystemEvent`）都留了分支并打印告警——**设备模型的第一步就是"不静默吞掉未知访问"**。

### 3.4 guest 程序（guest.s）

- 位置相关代码，加载地址即入口地址（`GUEST_IMAGE_GPA`），所以可用绝对地址。
- 打印循环：每次 `strb` 写串口 = 一次 vm-exit = 宿主机打印一个字符。47 个字符 = 47 次 exit（外加一次没走到——NUL 不打印），与运行日志 `total MMIO writes: 47` 吻合（46 字符 + 1 关机）。
- 打印完向 offset 0x10 写魔数 0x1，随后 `wfe` 兜底（万一 VMM 没停住也不空转烧 CPU）。
- 注释用 `//` 而不是 `#`：aarch64 gas 里 `#` 是立即数前缀（踩过的坑）。

## 4. 构建与运行

```bash
# 在 toyvmm 项目根目录（本文件所在仓库）下：
cargo build                      # 构建 VMM（首次会拉 kvm-ioctls/kvm-bindings/libc）
make -C guest                    # 汇编 guest.s → guest.bin
./target/debug/toyvmm guest/guest.bin
```

预期输出：

```
[toyvmm] /dev/kvm opened, API version 12
[toyvmm] VM created
[toyvmm] guest RAM: 128 MiB at GPA 0x40000000
[toyvmm] loaded guest/guest.bin (96 bytes) at GPA 0x40080000
[toyvmm] vCPU 0 created
[toyvmm] vCPU initialized (target = 5)
[toyvmm] entry: PC = 0x40080000, SP = 0x41000000
[toyvmm] === entering guest ===
Hello, KVM! I am a guest running inside a VM.
[toyvmm] guest requested shutdown (magic value)
[toyvmm] === guest exited, total MMIO writes: 47 ===
```

环境备注：本机 `~/.cargo/config.toml` 把 target-dir 全局重定向到 `build/cargo_target`（firecracker 主仓库用），toyvmm 内已用 `.cargo/config.toml` 覆盖回项目内 `target/`。

## 5. 动手实验（至少做两个）

1. **改字符串**：编辑 `guest.s` 里的 `msg`，重新 `make -C guest` 再跑。体会"VMM 与 guest 的契约只在地址，不在内容"。
2. **把 SP 设进未注册区域**：把 `GUEST_STACK_TOP` 改成 `0x0900_0000` 附近（未注册 GPA），重新运行——guest 第一条压栈指令就会触发 MMIO exit，观察 VMM 的告警输出。这就是"栈指针配置错误"在虚拟化里的表现形式。
3. **统计 exit 开销**：在 MMIO 分支里记录每次 exit 的耗时（`Instant::now()`），看看每次"输出一个字符"的往返成本。对照第 1 课"性能铁律"理解为什么设备 I/O 是虚拟机的主要开销之一。
4. **让 guest 读串口**：在 guest.s 里加一条 `ldrb w3, [x1]`，VMM 侧观察 `MmioRead` 分支触发（当前实现返回全 0）。

## 6. 对照 firecracker

| 我们的 toyvmm | firecracker 对应物 | 差异说明 |
|---|---|---|
| `main.rs` 第 0–4 步 | `src/vmm/src/vstate/vm.rs`（`Vm::new`） | 生产版多了 dirty-page tracking、内存快照协作 |
| 第 6–7 步设寄存器 | `src/vmm/src/arch/aarch64/regs.rs` | 生产版把 regs/pstate/sp 封装成 `setup_boot_regs`，还有 SVE/特性探测 |
| `vcpu.run()` 循环 | `src/vmm/src/vstate/vcpu.rs` 的 `Vcpu::run()` | 生产版处理十几种 exit（含 x86 的 HLT/IRQ_WINDOW），并做信号/seccomp 协同 |
| 串口（1 个寄存器） | `src/vmm/src/devices/legacy/serial.rs` | 完整 PL011 状态机 + `EventFd` 中断注入（阶段 3 我们的目标） |
| 无总线，写死地址匹配 | `src/vmm/src/vstate/bus.rs`（`Bus`） | 生产版用 (addr, len, handler) 区间树做 MMIO 路由（阶段 3 引入） |

读码建议顺序：`vstate/vcpu.rs` 找 `run()` 里的 `match` → `arch/aarch64/regs.rs` 看寄存器 ID 宏 → `devices/legacy/serial.rs` 看设备怎么接。

## 7. 附录：阶段 1 自测参考答案

1. **进程差哪四样？** 独立地址空间（guest 要建自己的页表）、特权操作截获（SIGSEGV ≠ 可处理的 trap）、虚拟中断注入、独占的硬件视图。
2. **三个 fd？** `/dev/kvm`=系统能力；VM fd=整机全局状态（内存槽、中断控制器、IRQ 注入）；vCPU fd=单个 CPU 状态（寄存器、运行队列、kvm_run 通信区）。vCPU 独立成 fd 是因为多核下每个 vCPU 状态独立、可并行 KVM_RUN。
3. **KVM_EXIT_MMIO 怎么产生？** stage-2 页表里这段 GPA 没有映射 → guest 访存触发 stage-2 fault → KVM 发现该地址不属于任何内存槽 → 填写 kvm_run（地址/数据/方向）→ 返回用户态。内核"处理不了"的标准：不是内存槽里的内容。
4. **SET_REGS vs SET_ONE_REG 反映什么？** x86 把 CPU 状态建模成单一结构（eflags/eip/通用寄存器，历史包袱少）；ARM 寄存器空间是"按架构编号编址"的无限空间（含协处理器/系统寄存器/扩展特性），一次性结构体装不下，所以用 (ID, value) 的键值模型。也反映 ARM 更强调"按架构演进扩展"。
