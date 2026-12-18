// minivm guest —— 阶段 2：最小的 guest 程序
//
// 教学目标：证明"VMM + KVM"可以运行一段不受信任的裸机代码。
// guest 做的事只有两件：
//   1. 逐字节向串口 MMIO 地址写字符（每次写都会触发 vm-exit 回到 VMM）
//   2. 向"关机寄存器"写魔数，通知 VMM 自己跑完了（真实系统中这一步是
//      PSCI SYSTEM_OFF，阶段 3/4 再引入，这里先用自定义 MMIO 保持极简）
//
// 汇编说明：
//   - 这是位置相关代码，被 VMM 加载到固定的 guest 物理地址（GUEST_IMAGE_GPA），
//     PC 直接指向这里，所以可以用绝对地址（ldr =imm）。
//   - guest 运行在 EL1（ARM 的 OS 特权级），KVM 保证它写 MMIO 会触发 exit，
//     不需要 guest 做任何特殊处理——这正是硬件虚拟化的意义。

    .section .text
    .globl _start

_start:
    // x1 = 串口 MMIO 基地址。必须与 VMM 侧 UART_BASE 一致（两边是一份契约）。
    ldr     x1, =0x09000000

    // x2 = 字符串首地址（adr 相对寻址，位置相关代码下与加载地址无关）
    adr     x2, msg

1:  // 打印循环：每次 strb 都是一次 MMIO 写 → 一次 vm-exit → VMM 打印一个字符
    ldrb    w3, [x2], #1        // 取当前字符，x2 自增指向下一个
    cbz     w3, 2f              // 遇到字符串结束符 '\0' 就退出循环
    strb    w3, [x1]            // 写入串口"数据寄存器"（偏移 0）
    b       1b

2:  // 通知 VMM 停机：向 offset 0x10 的"关机寄存器"写魔数 0x1
    mov     w3, #0x1
    strb    w3, [x1, #0x10]
    // 走到这里说明 VMM 应该已经退出 KVM_RUN 循环了；
    // 万一没停住，用 wfe（低功耗等待）挂起，避免 guest 空转烧 CPU
3:
    wfe
    b       3b

msg:
    .asciz "Hello, KVM! I am a guest running inside a VM.\n"
