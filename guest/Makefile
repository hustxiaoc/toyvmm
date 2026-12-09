# guest 程序的构建：gas 汇编 + objcopy 提取纯二进制。
# guest.bin 会被 VMM 原样拷贝到 guest 物理内存的 GUEST_IMAGE_GPA 处执行。

AS      = as
OBJCOPY = objcopy

all: guest.bin

guest.o: guest.s
	$(AS) -o $@ $<

# -O binary：丢弃 ELF 头/符号表，只留裸指令字节，加载地址由 VMM 决定
guest.bin: guest.o
	$(OBJCOPY) -O binary $< $@

clean:
	rm -f guest.o guest.bin

.PHONY: all clean
