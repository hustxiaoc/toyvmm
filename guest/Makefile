# guest 程序的构建：gas 汇编 + objcopy 提取纯二进制。
# 三个 guest：
#   guest.bin       阶段 2：最小打印（回归测试用）
#   guest_poll.bin  阶段 3a：轮询式串口回显
#   guest_irq.bin   阶段 3b：中断驱动串口回显（GICv3）

AS      = as
OBJCOPY = objcopy

GUESTS = guest.bin guest_poll.bin guest_irq.bin guest_timer.bin

all: $(GUESTS)

%.o: %.s
	$(AS) -o $@ $<

# -O binary：丢弃 ELF 头/符号表，只留裸指令字节，加载地址由 VMM 决定
%.bin: %.o
	$(OBJCOPY) -O binary $< $@

clean:
	rm -f *.o $(GUESTS)

.PHONY: all clean

guest_timer.bin: guest_timer.s
	$(AS) -o guest_timer.o $<
	$(OBJCOPY) -O binary guest_timer.o $@
