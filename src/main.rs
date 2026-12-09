//! toyvmm —— 教学用极简 VMM（阶段 2：最小可运行的 VM）
//!
//! 做的事：打开 /dev/kvm → 创建 VM → 注册 guest 物理内存 → 创建 vCPU →
//! 把一段手写汇编的 guest 程序放进内存 → 反复 KVM_RUN，把 guest 的
//! MMIO 访问翻译成本地串口输出，直到 guest 主动"关机"。
//!
//! 建议对照阅读：linux 内核文档 Documentation/virt/kvm/api.rst
//! 以及 firecracker 的 src/vmm/src/vstate/{kvm,vm,vcpu}.rs。

use std::error::Error;
use std::fs;

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_REG_ARM64, KVM_REG_ARM_CORE,
    KVM_REG_SIZE_U64,
};
use kvm_ioctls::{Kvm, VcpuExit};

// ============================================================================
// guest 物理内存布局 —— VMM 与 guest 程序之间的"契约"
// ============================================================================
// 物理内存从 0x4000_0000（1 GiB）开始：这是 ARM 服务器世界的惯例
// （低地址留给设备），firecracker 的 aarch64 布局也是这么做的
// （见 firecracker src/vmm/src/arch/aarch64/layout.rs）。
const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_RAM_SIZE: usize = 128 * 1024 * 1024; // 128 MiB，对本阶段是天文数字

// guest 程序镜像加载点：RAM 起始 + 512 KiB。
// 不从 RAM 起始加载的原因：把起始位置留给以后阶段的 kernel/FDT（阶段 4）。
const GUEST_IMAGE_OFFSET: u64 = 0x8_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + GUEST_IMAGE_OFFSET;

// guest 栈顶：放在镜像上方 16 MiB 处，随意但必须在已注册的内存范围内，
// 否则 guest 一压栈就触发 MMIO exit（这是个经典翻车点）。
const GUEST_STACK_TOP: u64 = GUEST_RAM_START + 16 * 1024 * 1024;

// ============================================================================
// 设备契约 —— 我们"伪造"的串口（地址必须与 guest.s 中的约定一致）
// ============================================================================
// 0x0900_0000 这个地址本身是 QEMU virt 机器的 PL011 串口地址，
// 借用它只是致敬惯例；KVM 不关心地址含义——只要这段 GPA 没有注册
// 内存，guest 一访问就会以 KVM_EXIT_MMIO 退出来找我们。
const UART_BASE: u64 = 0x0900_0000;
const UART_DR_OFFSET: u64 = 0x00; // 数据寄存器：guest 写一个字节 = 想输出一个字符
const UART_SHUTDOWN_OFFSET: u64 = 0x10; // 自定义"关机寄存器"（真实串口没这玩意）
const MAGIC_SHUTDOWN: u8 = 0x1; // 关机魔数（约定俗成，写别的也停，但语义要清晰）

// ============================================================================
// aarch64 核心寄存器 ID 的编码规则
// （内核头文件 arch/arm64/include/uapi/asm/kvm.h）
//
// 与 x86 的 KVM_SET_REGS"一把梭整个结构体"不同，aarch64 用 KVM_SET_ONE_REG
// 逐个寄存器设置，每个寄存器有一个 64 位 ID：
//   [63:56] 架构标识   = KVM_REG_ARM64 (0x60...)
//   [55:52] 寄存器宽度 = KVM_REG_SIZE_U64
//   [31:16] 寄存器组   = KVM_REG_ARM_CORE (0x0010 << 16，"通用核心寄存器组")
//   [15:0]  组内偏移   = struct user_pt_regs 里的字节偏移
// ============================================================================
fn arm64_core_reg_id(user_pt_regs_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (u64::from(KVM_REG_ARM_CORE)) | user_pt_regs_offset
}

// struct user_pt_regs { u64 regs[31]; u64 sp; u64 pc; u64 pstate; }
// （内核 arch/arm64/include/uapi/asm/ptrace.h）
// 注意：PC 字节偏移是 256，但 KVM_REG_ARM_CORE 组要求的 ID 低 16 位
// 是"按 4 字节字编号的偏移"（从 32 位 ARM 时代继承的历史包袱），
// 所以要除以 4。写错单位会得到 ENOENT——这是本阶段第一个经典坑。
const PT_REGS_SP_WORD_OFFSET: u64 = 31 * 2; // 248 字节 / 4 = 62
const PT_REGS_PC_WORD_OFFSET: u64 = 32 * 2; // 256 字节 / 4 = 64

fn main() -> Result<(), Box<dyn Error>> {
    // ------------------------------------------------------------------
    // 第 0 步：打开 /dev/kvm，确认 API 版本
    // Kvm::new() 内部：open("/dev/kvm") + KVM_GET_API_VERSION。
    // 版本号固定为 12（内核 ABI 版本，不是 KVM 软件版本），
    // 不匹配说明用户态工具和内核对不上，必须失败。
    // ------------------------------------------------------------------
    let kvm = Kvm::new()?;
    assert_eq!(kvm.get_api_version(), 12, "KVM API version mismatch");
    println!("[toyvmm] /dev/kvm opened, API version 12");

    // ------------------------------------------------------------------
    // 第 1 步：创建 VM（KVM_CREATE_VM）
    // 返回 VM fd：代表"一台虚拟机"的内核对象，之后关于"整机"的操作
    // （内存槽、中断控制器、注入中断）都发生在这个 fd 上。
    // ------------------------------------------------------------------
    let vm = kvm.create_vm()?;
    println!("[toyvmm] VM created");

    // ------------------------------------------------------------------
    // 第 2 步：分配 guest 物理内存（host 侧匿名 mmap）
    // 关键认知：guest 物理内存就是 host 上一块普通的匿名映射。
    // KVM 不负责分配内存，只负责"记住映射关系"——下一步告诉它。
    // ------------------------------------------------------------------
    let mem_size = GUEST_RAM_SIZE;
    let host_mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mem_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        ) as *mut u8 // 转成可算术运算的字节指针
    };
    if host_mem == libc::MAP_FAILED as *mut u8 {
        return Err("mmap for guest RAM failed".into());
    }

    // ------------------------------------------------------------------
    // 第 3 步：登记内存槽（KVM_SET_USER_MEMORY_REGION）
    // 向内核声明："guest 物理地址 [GUEST_RAM_START, +size) 对应 host 虚拟
    // 地址 userspace_addr 开始的这段内存"。之后 guest 读写这段物理地址，
    // KVM 直接翻译到这块 mmap 上，全程内核参与、零 exit——这是内存虚拟化
    // 快的根本原因。
    // slot 是内存槽编号（可以有多个槽，以后热插拔内存就靠它）；
    // flags=0 表示普通内存（KVM_MEM_LOG_DIRTY_PAGES 等是后续高级特性）。
    // ------------------------------------------------------------------
    let mem_region = kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr: GUEST_RAM_START,
        memory_size: mem_size as u64,
        userspace_addr: host_mem as u64,
    };
    // 这个调用是 unsafe 的：userspace_addr 必须是有效且生命周期足够长的
    // 映射，否则 guest 运行即 segfault（生产 VMM 用 vm-memory crate 管理）。
    unsafe { vm.set_user_memory_region(mem_region)? };
    println!("[toyvmm] guest RAM: {} MiB at GPA 0x{GUEST_RAM_START:08x}", mem_size / 1024 / 1024);

    // ------------------------------------------------------------------
    // 第 4 步：把 guest 程序镜像拷进 guest 物理内存
    // 等价于真实机器的" BootROM 把内核搬进内存"。
    // ------------------------------------------------------------------
    let image_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "guest/guest.bin".to_string());
    let image = fs::read(&image_path)?;
    assert!(
        image.len() as u64 <= GUEST_IMAGE_OFFSET,
        "guest image too large"
    );
    unsafe {
        std::ptr::copy_nonoverlapping(image.as_ptr(), host_mem.add(GUEST_IMAGE_OFFSET as usize), image.len());
    }
    println!("[toyvmm] loaded {} ({} bytes) at GPA 0x{GUEST_IMAGE_GPA:08x}",
             image_path, image.len());

    // ------------------------------------------------------------------
    // 第 5 步：创建 vCPU（KVM_CREATE_VCPU）
    // 每个 vCPU 一个 fd、一份独立状态；多核 VM 就是多次调用（阶段 3 玩）。
    // ------------------------------------------------------------------
    let mut vcpu = vm.create_vcpu(0)?;
    println!("[toyvmm] vCPU 0 created");

    // ------------------------------------------------------------------
    // 第 6 步：aarch64 特有的"协商式"初始化
    //   KVM_ARM_PREFERRED_TARGET：问内核"你推荐的虚拟 CPU 型号/特性"，
    //     内核填好 kvm_vcpu_init（target=KVM_ARM_TARGET_GENERIC_V8 等）
    //   KVM_ARM_VCPU_INIT：把这份配置提交生效。
    // x86 没有这两步（x86 的虚拟 CPU 型号由 MSR 另配）——这是两家
    // 架构对"CPU 是什么"的不同建模。
    // ------------------------------------------------------------------
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi)?; // KVM_ARM_PREFERRED_TARGET
    vcpu.vcpu_init(&kvi)?; // KVM_ARM_VCPU_INIT
    println!("[toyvmm] vCPU initialized (target = {})", kvi.target);

    // ------------------------------------------------------------------
    // 第 7 步：设置 vCPU 入口上下文（KVM_SET_ONE_REG，逐个寄存器）
    // 只需要设两个：PC（从哪执行）和 SP（栈在哪）。
    // guest 一上电看到的"机器状态"完全由这里决定——这就是"造一台机器"
    // 的字面意思。
    // ------------------------------------------------------------------
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PC_WORD_OFFSET),
        &GUEST_IMAGE_GPA.to_le_bytes(),
    )?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_SP_WORD_OFFSET),
        &GUEST_STACK_TOP.to_le_bytes(),
    )?;
    println!("[toyvmm] entry: PC = 0x{GUEST_IMAGE_GPA:08x}, SP = 0x{GUEST_STACK_TOP:08x}");

    // ------------------------------------------------------------------
    // 第 8 步：vCPU 运行循环（KVM_RUN）
    // kvm-ioctls 的 run() 帮我们做了两件事：
    //   - mmap 出 kvm_run 共享内存（KVM_GET_VCPU_MMAP_SIZE 决定大小）
    //   - 每次退出时从共享内存解析出 exit 原因
    // 循环的语义：把 CPU 交出去跑，直到发生内核处理不了的事（exit），
    // 我们处理完再继续——VMM 的全部工作就是这个循环。
    // ------------------------------------------------------------------
    println!("[toyvmm] === entering guest ===");
    let mut mmio_writes = 0u64;
    loop {
        // KVM_RUN：进入 guest（EL1）执行，直到 vm-exit。
        // 返回值是零拷贝引用，指向 kvm_run 共享内存里解析好的 exit 信息。
        match vcpu.run()? {
            // guest 访问了未注册内存 → 设备 I/O。
            // data 里是要写的字节（最多 8 字节，宽取决于 guest 的访存指令）。
            VcpuExit::MmioWrite(addr, data) => {
                mmio_writes += 1;
                match addr {
                    // 串口数据寄存器：当作字符打印
                    a if a == UART_BASE + UART_DR_OFFSET => {
                        print!("{}", data[0] as char);
                        use std::io::Write as _;
                        std::io::stdout().flush()?;
                    }
                    // 关机寄存器：检查魔数后退出循环
                    a if a == UART_BASE + UART_SHUTDOWN_OFFSET => {
                        if data[0] == MAGIC_SHUTDOWN {
                            println!("\n[toyvmm] guest requested shutdown (magic value)");
                            break;
                        }
                    }
                    // 未实现的"设备"：记下来，别让 guest 悄悄踩过去
                    _ => println!("\n[toyvmm] unknown MMIO write at 0x{addr:08x}"),
                }
            }
            // guest 读未注册内存：本阶段 guest 不会走到这；真走到就把
            // 数据槽清零返回（相当于"读到设备默认值 0"），并打印告警。
            VcpuExit::MmioRead(addr, data) => {
                println!("\n[toyvmm] unexpected MMIO read at 0x{addr:08x}, returning zeros");
                for b in data.iter_mut() {
                    *b = 0;
                }
            }
            // guest 触发系统级事件（aarch64 上 PSCI 关机/重启会产生这个；
            // 本阶段 guest 用的是自定义 MMIO 关机，但保留分支供以后使用）。
            VcpuExit::SystemEvent(reason, _flags) => {
                println!("\n[toyvmm] guest system event (reason={reason}), shutting down");
                break;
            }
            other => {
                return Err(format!("unhandled vCPU exit: {other:?}").into());
            }
        }
    }

    println!("[toyvmm] === guest exited, total MMIO writes: {mmio_writes} ===");
    Ok(())
}
