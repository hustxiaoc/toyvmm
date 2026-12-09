// toyvmm guest —— 阶段 3a：轮询式串口回显
//
// 流程：打印 banner → 轮询 UARTFR 的 RXFE 位 → 有数据则读 UARTDR，
//       原样写回（VMM 侧打印 = 回显）→ 收到 'q' 写关机寄存器。
// 这个 guest 演示"无中断"时代的设备交互：CPU 盯着状态位死等，
// 每次轮询都是一次 MMIO exit —— 这正是中断要解决的问题。

    .section .text
    .globl _start

_start:
    ldr     x1, =0x09000000         // 串口基地址（与 VMM 契约）

    // ---- banner ----
    adr     x2, banner
1:  ldrb    w3, [x2], #1
    cbz     w3, 2f
    strb    w3, [x1]
    b       1b

2:  // ---- 轮询回显主循环 ----
    ldrb    w3, [x1, #0x18]         // UARTFR
    tst     w3, #(1 << 4)           // RXFE：RX 队列空？
    b.ne    2b                      // 空就继续轮询（每次轮询 = 一次 vm-exit）
    ldrb    w3, [x1]                // 读 UARTDR（弹出队首字符）
    cmp     w3, #'q'
    b.eq    3f
    strb    w3, [x1]                // 写回 = 回显（VMM 会打印到终端）
    b       2b

3:  // 关机：offset 0x10 写 0x1
    mov     w3, #0x1
    strb    w3, [x1, #0x10]
4:  wfe
    b       4b

banner:
    .asciz "guest[poll]: type a char, I echo it. 'q' to quit.\n"
