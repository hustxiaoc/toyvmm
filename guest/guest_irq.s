// minivm guest —— 阶段 3b：中断驱动串口回显（GICv3 bring-up + 异常向量表）
//
// 这是本阶段的主角：guest 自己完成一个 OS 内核要做的事——
//   1. 安装异常向量表（VBAR_EL1，2KiB 对齐；我们跑在 EL1h，IRQ 入口在 0x280）
//   2. 唤醒 redistributor（GICR_WAKER）
//   3. 配置 distributor：SPI33 分组/优先级/使能，最后开 GICD_CTLR
//   4. 配置 CPU interface（ICC_* 系统寄存器，KVM 在内核模拟）
//   5. 打开 IRQ，然后 wfe 睡大觉——等串口中断来敲门
// ISR 里应答(IAR)→读字符→回显→EOI；收到 'q' 走关机寄存器。
//
// 寄存器编号说明：
//   ICC_PMR_EL1    = S3_0_C4_C6_0    中断优先级掩码
//   ICC_IGRPEN1_EL1= S3_0_C12_C12_7  使能 1 组中断
//   ICC_IAR1_EL1   = S3_0_C12_C12_0  应答（读=取中断号）← C12_C8_0 是 IAR0，别搞混
//   ICC_EOIR1_EL1  = S3_0_C12_C12_1  中断结束（写中断号）
//   （S3_0_Cn_Cm_k 是 ARM 系统寄存器的标准编号，gas 原生支持这种写法）

    .section .text
    .globl _start

_start:
    ldr     x10, =0x09000000        // 串口（后面反复用）

    // ============ 1. 异常向量表 ============
    adr     x1, vtable              // .balign 2048 保证 2KiB 对齐
    msr     vbar_el1, x1

    // ============ 2. 唤醒 redistributor ============
    // GICR_WAKER（SGI 帧 +0x14）：写 0 清 ProcessorSleep，
    // 轮询 bits[2:1]（ChildrenAsleep|ProcessorSleep）归零。
    ldr     x2, =0x080a0000
    str     wzr, [x2, #0x14]
1:  ldr     w3, [x2, #0x14]
    and     w3, w3, #0x6
    cbnz    w3, 1b

    // ============ 3. distributor：配置 SPI33 ============
    ldr     x2, =0x08000000         // GICD_BASE
    mov     w3, #2
    str     w3, [x2, #0x084]        // GICD_IGROUPR1：bit1 → SPI33 属 group1（非安全）
    mov     w3, #0xa0
    str     w3, [x2, #0x420]        // GICD_IPRIORITYR8：int32-35 优先级 0xa0
    str     wzr, [x2, #0xc08]       // GICD_ICFGR2：int32-47 电平触发（默认即 0）
    mov     w3, #0x00000100
    str     w3, [x2, #0x808]        // GICD_ITARGETSR8：int33 → CPU0（ARE=0 时有效）
    ldr     x9, =0x08006108         // 0x6108 超出 str 立即数偏移，用绝对地址
    str     wzr, [x9]               // GICD_IROUTER33：affinity 全 0 = vCPU0
                                    //（ARE_NS=1 时 ITARGETSR 被忽略，路由只看这里）
    mov     w3, #2
    str     w3, [x2, #0x104]        // GICD_ISENABLER1：bit1 → 使能 SPI33
    mov     w3, #0x13               // EnableGrp0|EnableGrp1(NS)|ARE_NS
    str     w3, [x2]                // GICD_CTLR：最后开总闸

    // ============ 4. CPU interface ============
    mov     w3, #0xff
    msr     s3_0_c4_c6_0, x3        // ICC_PMR_EL1 = 0xff（不屏蔽任何优先级）
    mov     w3, #1
    msr     s3_0_c12_c12_7, x3      // ICC_IGRPEN1_EL1 = 1
    isb

    // ============ 5. 打开串口 RX 中断，开 IRQ，打印 banner，睡觉 ============
    mov     w3, #(1 << 4)
    str     w3, [x10, #0x38]        // UARTIMSC.RXIM = 1：允许 RX 中断
    msr     daifclr, #2             // 清 DAIF 的 I 位 → 允许 IRQ

    adr     x2, banner
2:  ldrb    w3, [x2], #1
    cbz     w3, 3f
    strb    w3, [x10]
    b       2b

3:  wfe                             // 睡。串口中断会把它唤醒（硬件保证）
    b       3b

// ---------------------------------------------------------------------------
// IRQ handler（当前 EL、SP_ELx 的 IRQ 入口在 VBAR+0x280，由向量表转跳到这里）
// 约束：进来时 IRQ 已被屏蔽（DAIF.I 置位），上下文要省着用。
// ---------------------------------------------------------------------------
irq_handler:
    mrs     x4, s3_0_c12_c12_0       // ICC_IAR1_EL1：应答，x4 = 中断号
    cmp     w4, #33                 // 是串口 SPI 吗？
    b.ne    eoi                     // 不是（比如 1023 伪中断）直接 EOI
    ldrb    w6, [x10]               // 读 UARTDR（队列首字符被取走 → VMM 拉低电平）
    strb    w6, [x10]               // 回显
    cmp     w6, #'q'
    b.ne    eoi
    mov     w6, #1
    strb    w6, [x10, #0x10]        // 关机
eoi:
    msr     s3_0_c12_c12_1, x4      // ICC_EOIR1_EL1 = 中断号（结束中断）
    eret

// 未实现的异常入口：挂起（真出故障时停在这里，便于观察）
hang:
    wfe
    b       hang

// ---------------------------------------------------------------------------
// 向量表：16 个槽位 × 128 字节。我们只实现"当前 EL SPx"组的 IRQ（0x280）。
// ---------------------------------------------------------------------------
    .balign 2048
vtable:
    .rept 5
    b       hang                    // 0x000-0x200：sync/irq/fiq/serror、SP_EL0 组
    .endr
    b       irq_handler             // 0x280：当前 EL（SPx）的 IRQ ← 我们在这里
    .rept 10
    b       hang                    // 0x300-0x780：其余槽位
    .endr

banner:
    .asciz "guest[irq]: interrupts armed. type a char, I echo it. 'q' to quit.\n"
