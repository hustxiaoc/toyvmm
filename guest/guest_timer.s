// minivm guest —— 定时器中断实验（PLAN 原定对比实验）
//
// 用 ARM 通用定时器的虚拟定时器（PPI27）。与串口 SPI 的关键区别：
// 它的中断由 KVM 内核在计时到期时【直接注入】，不经过任何用户态
// KVM_IRQ_LINE/irqfd 调用。若本实验能收到中断而串口实验不能，
// 即可把问题精确定位到"用户态注入路径"而非整个 VGIC。
//
// 定时器寄存器（EL0 可访问，guest 内核态用 *_EL0 名字）：
//   CNTV_TVAL_EL0 = S3_3_C14_C3_1  倒计时值（写 0 触发 immediately）
//   CNTV_CTL_EL0  = S3_3_C14_C3_2  控制位 bit0=ENABLE
//   CNTFRQ_EL0    = S3_3_C14_C0_0  计数频率（可先读出来算时间）

    .section .text
    .globl _start

_start:
    ldr     x10, =0x09000000        // 串口

    // ============ 异常向量表 ============
    adr     x1, vtable
    msr     vbar_el1, x1

    // ============ redistributor：唤醒 + PPI27 配置 ============
    ldr     x2, =0x080a0000
    str     wzr, [x2, #0x14]        // GICR_WAKER = 0
1:  ldr     w3, [x2, #0x14]
    and     w3, w3, #0x6
    cbnz    w3, 1b

    mov     w3, #0x08000000
    str     w3, [x2, #0x80]         // GICR_IGROUPR0 bit27：PPI27 属 group1
    str     w3, [x2, #0x100]        // GICR_ISENABLER0 bit27：使能 PPI27
    // PPI 优先级寄存器 GICR_IPRIORITYR6 (0x418) byte3 = int27，复位值 0 即最高优先级，够用

    // ============ distributor 总闸（group1）============
    ldr     x2, =0x08000000
    mov     w3, #0x12               // EnableGrp1(NS) | ARE_NS
    str     w3, [x2]

    // ============ CPU interface ============
    mov     w3, #0xff
    msr     s3_0_c4_c6_0, x3        // ICC_PMR_EL1
    mov     w3, #1
    msr     s3_0_c12_c12_7, x3      // ICC_IGRPEN1_EL1
    isb

    // ============ 启动虚拟定时器：1 秒后第一次到期 ============
    mrs     x3, s3_3_c14_c0_0       // CNTFRQ_EL0（如 24MHz~100MHz）
    lsr     x3, x3, #2              // 频率/4 秒……直接算 0.25 秒够用
    msr     s3_3_c14_c3_1, x3       // CNTV_TVAL_EL0
    mov     w3, #1
    msr     s3_3_c14_c3_2, x3       // CNTV_CTL_EL0.ENABLE

    msr     daifclr, #2             // 开 IRQ

    // banner
    adr     x2, banner
2:  ldrb    w3, [x2], #1
    cbz     w3, 3f
    strb    w3, [x10]
    b       2b

3:  wfe                             // 睡，等 timer 来
    b       3b

// ---------------------------------------------------------------------------
irq_handler:
    mrs     x4, s3_0_c12_c12_0      // ICC_IAR1_EL1
    cmp     w4, #27                 // PPI27 = 虚拟定时器
    b.ne    eoi
    // 每收一次中断打印一个 '+' 并重装定时器（周期中断）
    mov     w6, #'+'
    strb    w6, [x10]
    mrs     x3, s3_3_c14_c0_0
    lsr     x3, x3, #2
    msr     s3_3_c14_c3_1, x3
eoi:
    msr     s3_0_c12_c12_1, x4      // ICC_EOIR1_EL1
    eret

hang:
    wfe
    b       hang

    .balign 2048
vtable:
    .rept 5
    b       hang
    .endr
    b       irq_handler             // 0x280
    .rept 10
    b       hang
    .endr

banner:
    .asciz "guest[timer]: vtimer armed, expect '+' every 0.25s. Ctrl-A X to kill VM.\n"
