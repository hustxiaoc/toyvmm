//! virtio-blk（virtio-mmio transport）教学实现。
//!
//! 阶段 5 曾故意把 transport、virtqueue 和 block backend 放在一起，以先看清完整链路；
//! 阶段 7 增加网卡后，GPA 检查、寄存器常量与 split queue 已抽到 `virtio.rs`。
//! 数据路径是：
//! guest 写 QueueNotify -> KVM_EXIT_MMIO -> 读 avail ring -> 解析 descriptor chain
//! -> pread/pwrite 镜像文件 -> 写 used ring -> KVM_IRQ_LINE 通知 guest。

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use crate::bus::MmioDevice;
use crate::virtio::*;

/// MMIO 地址取自 QEMU virt 的第一个 virtio-mmio slot；只要 FDT、Bus、设备三方一致即可。
pub const VIRTIO_BLK_MMIO_BASE: u64 = 0x0a00_0000;
pub const VIRTIO_BLK_MMIO_SIZE: u64 = 0x200;
/// 实际 GIC INTID 34，与串口 INTID 33 错开；FDT 的 SPI cell 要写 `34 - 32`。
pub const VIRTIO_BLK_SPI: u32 = 34;

const BLOCK_QUEUE_SIZE_MAX: u16 = 128;

// virtio 1.2 §5.2.6：block request type 和完成状态。
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;
const SECTOR_SIZE: u64 = 512;

const VIRTIO_DEVICE_ID_BLOCK: u32 = 2;

pub struct VirtioBlock {
    mem: GuestMemory,
    disk: File,
    capacity_sectors: u64,
    features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queue: Queue,
    status: u32,
    interrupt_status: u32,
    notified_level: bool,
    pending_level: Option<bool>,
    pub requests: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
}

impl VirtioBlock {
    pub fn new(
        host_mem: *mut u8,
        guest_start: u64,
        guest_size: usize,
        disk: File,
    ) -> io::Result<Self> {
        let bytes = disk.metadata()?.len();
        if bytes == 0 || bytes % SECTOR_SIZE != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "磁盘镜像大小必须是非零且为 512 字节的整数倍",
            ));
        }
        Ok(Self {
            mem: GuestMemory::new(host_mem, guest_start, guest_size),
            disk,
            capacity_sectors: bytes / SECTOR_SIZE,
            features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queue: Queue::default(),
            status: 0,
            interrupt_status: 0,
            notified_level: false,
            pending_level: None,
            requests: 0,
            bytes_read: 0,
            bytes_written: 0,
        })
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.capacity_sectors * SECTOR_SIZE
    }

    /// 返回中断线的下一次电平变化。实际 KVM_IRQ_LINE 必须由持有 VmFd 的主循环调用。
    pub fn drain_irq_event(&mut self) -> Option<bool> {
        let level = self.pending_level.take()?;
        self.notified_level = level;
        Some(level)
    }

    fn update_irq(&mut self) {
        let level = self.interrupt_status != 0;
        if level != self.notified_level {
            self.pending_level = Some(level);
        }
    }

    fn reset(&mut self) {
        self.features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.queue = Queue::default();
        self.interrupt_status = 0;
        self.update_irq();
    }

    fn disk_read_exact_at(&self, mut offset: u64, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            let n = self.disk.read_at(out, offset)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "disk read past end",
                ));
            }
            offset += n as u64;
            out = &mut out[n..];
        }
        Ok(())
    }

    fn disk_write_all_at(&self, mut offset: u64, mut input: &[u8]) -> io::Result<()> {
        while !input.is_empty() {
            let n = self.disk.write_at(input, offset)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "disk write returned zero",
                ));
            }
            offset += n as u64;
            input = &input[n..];
        }
        Ok(())
    }

    /// 执行一个 virtio-blk request，返回写入 guest 的字节数（used.len）。
    fn execute_request(&mut self, head: u16) -> io::Result<u32> {
        let chain = self.queue.descriptor_chain(&self.mem, head)?;
        if chain.len() < 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "block chain too short",
            ));
        }
        let header = chain[0];
        let status_desc = *chain.last().unwrap();
        if header.len < 16 || header.flags & VIRTQ_DESC_F_WRITE != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid block header descriptor",
            ));
        }
        if status_desc.len < 1 || status_desc.flags & VIRTQ_DESC_F_WRITE == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid block status descriptor",
            ));
        }

        let request_type = self.mem.read_u32(header.addr)?;
        let sector = self.mem.read_u64(header.addr + 8)?;
        if self.requests < 8 {
            println!(
                "[toyvmm][virtio-blk] parse: type={request_type}, sector={sector}, chain={:?}",
                chain
            );
        }
        let mut disk_offset = sector
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "sector overflow"))?;
        let data_descs = &chain[1..chain.len() - 1];
        let mut written_to_guest = 0u32;
        let mut status = VIRTIO_BLK_S_OK;

        let result: io::Result<()> = match request_type {
            VIRTIO_BLK_T_IN => (|| {
                for d in data_descs {
                    if d.flags & VIRTQ_DESC_F_WRITE == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "IN buffer is not writable",
                        ));
                    }
                    let mut data = vec![0u8; d.len as usize];
                    self.disk_read_exact_at(disk_offset, &mut data)?;
                    self.mem.write(d.addr, &data)?;
                    disk_offset += u64::from(d.len);
                    written_to_guest = written_to_guest.saturating_add(d.len);
                    self.bytes_read += u64::from(d.len);
                }
                Ok(())
            })(),
            VIRTIO_BLK_T_OUT => (|| {
                for d in data_descs {
                    if d.flags & VIRTQ_DESC_F_WRITE != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "OUT buffer is writable",
                        ));
                    }
                    let mut data = vec![0u8; d.len as usize];
                    self.mem.read(d.addr, &mut data)?;
                    self.disk_write_all_at(disk_offset, &data)?;
                    disk_offset += u64::from(d.len);
                    self.bytes_written += u64::from(d.len);
                }
                Ok(())
            })(),
            VIRTIO_BLK_T_FLUSH => self.disk.sync_data(),
            VIRTIO_BLK_T_GET_ID => {
                let id = b"toyvmm-disk000000001"; // virtio-blk ID 的上限是 20 字节
                let mut remaining = &id[..];
                for d in data_descs {
                    if d.flags & VIRTQ_DESC_F_WRITE == 0 {
                        continue;
                    }
                    let n = remaining.len().min(d.len as usize);
                    self.mem.write(d.addr, &remaining[..n])?;
                    remaining = &remaining[n..];
                    written_to_guest = written_to_guest.saturating_add(n as u32);
                }
                Ok(())
            }
            _ => {
                status = VIRTIO_BLK_S_UNSUPP;
                Ok(())
            }
        };
        if result.is_err() {
            status = VIRTIO_BLK_S_IOERR;
        }
        self.mem.write(status_desc.addr, &[status])?;
        self.requests += 1;
        Ok(written_to_guest.saturating_add(1)) // status byte 也由 device 写入 guest
    }

    fn process_queue(&mut self) -> io::Result<()> {
        if self.queue_sel != 0 || !self.queue.ready || self.queue.size == 0 {
            return Ok(());
        }
        let avail_idx = self.queue.avail_idx(&self.mem)?;
        let teach_trace = self.requests < 8;
        if teach_trace {
            println!(
                "[toyvmm][virtio-blk] notify: avail.idx={}, next_avail={}",
                avail_idx, self.queue.next_avail
            );
        }
        let mut completed = false;
        while self.queue.next_avail != avail_idx {
            let slot = self.queue.next_avail % self.queue.size;
            let head = self
                .mem
                .read_u16(self.queue.avail + 4 + u64::from(slot) * 2)?;
            if teach_trace {
                println!("[toyvmm][virtio-blk] request: head={head}");
            }
            let used_len = match self.execute_request(head) {
                Ok(len) => len,
                Err(e) => {
                    eprintln!("[toyvmm][virtio-blk] request head={head} 失败: {e}");
                    0
                }
            };
            if teach_trace {
                println!("[toyvmm][virtio-blk] complete: head={head}, used_len={used_len}");
            }
            self.queue.add_used(&self.mem, head, used_len)?;
            self.queue.next_avail = self.queue.next_avail.wrapping_add(1);
            completed = true;
        }

        if completed && self.queue.wants_interrupt(&self.mem)? {
            self.interrupt_status |= VIRTIO_MMIO_INT_VRING;
            self.update_irq();
        }
        Ok(())
    }

    fn read_register(&self, offset: u64) -> u32 {
        match offset {
            REG_MAGIC_VALUE => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_DEVICE_ID_BLOCK,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => {
                ((VIRTIO_F_VERSION_1 >> (self.features_sel * 32)) & 0xffff_ffff) as u32
            }
            REG_QUEUE_NUM_MAX if self.queue_sel == 0 => BLOCK_QUEUE_SIZE_MAX.into(),
            REG_QUEUE_READY if self.queue_sel == 0 => u32::from(self.queue.ready),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_CONFIG_GENERATION => 0,
            // virtio-blk config offset 0 是 capacity（512-byte sectors，小端 u64）。
            REG_CONFIG => self.capacity_sectors as u32,
            x if x == REG_CONFIG + 4 => (self.capacity_sectors >> 32) as u32,
            _ => 0,
        }
    }

    fn write_register(&mut self, offset: u64, value: u32) {
        match offset {
            REG_DEVICE_FEATURES_SEL => self.features_sel = value.min(1),
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = value.min(1),
            REG_DRIVER_FEATURES => {
                let shift = self.driver_features_sel * 32;
                let mask = 0xffff_ffffu64 << shift;
                self.driver_features = (self.driver_features & !mask) | (u64::from(value) << shift);
            }
            REG_QUEUE_SEL => self.queue_sel = value,
            REG_QUEUE_NUM
                if self.queue_sel == 0
                    && value.is_power_of_two()
                    && value <= u32::from(BLOCK_QUEUE_SIZE_MAX) =>
            {
                self.queue.size = value as u16;
            }
            REG_QUEUE_READY if self.queue_sel == 0 => {
                self.queue.ready = value == 1;
                if self.queue.ready {
                    println!(
                        "[toyvmm][virtio-blk] queue ready: size={}, desc=0x{:x}, avail=0x{:x}, used=0x{:x}",
                        self.queue.size, self.queue.desc, self.queue.avail, self.queue.used
                    );
                }
            }
            REG_QUEUE_DESC_LOW if self.queue_sel == 0 => {
                self.queue.desc = (self.queue.desc & !0xffff_ffff) | u64::from(value)
            }
            REG_QUEUE_DESC_HIGH if self.queue_sel == 0 => {
                self.queue.desc = (self.queue.desc & 0xffff_ffff) | (u64::from(value) << 32)
            }
            REG_QUEUE_AVAIL_LOW if self.queue_sel == 0 => {
                self.queue.avail = (self.queue.avail & !0xffff_ffff) | u64::from(value)
            }
            REG_QUEUE_AVAIL_HIGH if self.queue_sel == 0 => {
                self.queue.avail = (self.queue.avail & 0xffff_ffff) | (u64::from(value) << 32)
            }
            REG_QUEUE_USED_LOW if self.queue_sel == 0 => {
                self.queue.used = (self.queue.used & !0xffff_ffff) | u64::from(value)
            }
            REG_QUEUE_USED_HIGH if self.queue_sel == 0 => {
                self.queue.used = (self.queue.used & 0xffff_ffff) | (u64::from(value) << 32)
            }
            REG_QUEUE_NOTIFY if value == 0 => {
                if let Err(e) = self.process_queue() {
                    eprintln!("[toyvmm][virtio-blk] 处理队列失败: {e}");
                }
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !value;
                self.update_irq();
            }
            REG_STATUS => {
                self.status = value;
                if value == 0 {
                    self.reset();
                } else if value & 4 != 0 {
                    // DRIVER_OK，virtio 1.2 §2.1 status bit 2
                    println!(
                        "[toyvmm][virtio-blk] driver ready, negotiated features=0x{:x}",
                        self.driver_features
                    );
                }
            }
            _ => {}
        }
    }
}

impl MmioDevice for VirtioBlock {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if data.len() != 4 || offset % 4 != 0 {
            return;
        }
        data.copy_from_slice(&self.read_register(offset).to_le_bytes());
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.len() != 4 || offset % 4 != 0 {
            return;
        }
        self.write_register(offset, u32::from_le_bytes(data.try_into().unwrap()));
    }
}

/// 将 virtio 中断状态的电平变化提交给 KVM。底层 ioctl 是 KVM_IRQ_LINE。
pub fn inject_pending_irq(
    vm: &kvm_ioctls::VmFd,
    block: &std::sync::Arc<std::sync::Mutex<VirtioBlock>>,
) -> Result<(), kvm_ioctls::Error> {
    loop {
        // 只在取出事件时持有设备锁，KVM_IRQ_LINE 期间允许其他 vCPU 访问设备。
        let (level, requests) = {
            let mut b = block.lock().unwrap();
            let Some(level) = b.drain_irq_event() else {
                break;
            };
            (level, b.requests)
        };
        let irq = u32::from(kvm_bindings::KVM_ARM_IRQ_TYPE_SPI)
            << kvm_bindings::KVM_ARM_IRQ_TYPE_SHIFT
            | VIRTIO_BLK_SPI;
        // KVM_IRQ_LINE
        vm.set_irq_line(irq, level)?;
        // 前几笔请求保留电平变化教学日志；文件系统启动后会产生数百笔 I/O，继续逐笔
        // 打印只会淹没 guest 控制台，完整数量由退出时的统计汇总体现。
        if requests <= 8 {
            println!("[toyvmm][virtio-blk] IRQ INTID {VIRTIO_BLK_SPI} -> {level}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn put_desc(mem: &GuestMemory, base: u64, index: u16, d: Descriptor) {
        let p = base + u64::from(index) * 16;
        mem.write(p, &d.addr.to_le_bytes()).unwrap();
        mem.write(p + 8, &d.len.to_le_bytes()).unwrap();
        mem.write(p + 12, &d.flags.to_le_bytes()).unwrap();
        mem.write(p + 14, &d.next.to_le_bytes()).unwrap();
    }

    #[test]
    fn split_queue_reads_a_sector_and_updates_used_ring() {
        let mut ram = vec![0u8; 0x20_000];
        let guest_start = 0x4000_0000;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("toyvmm-virtio-{unique}.img"));
        let disk = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        disk.set_len(4096).unwrap();
        disk.write_all_at(&[0x5a; 512], 512).unwrap();

        let mut block = VirtioBlock::new(ram.as_mut_ptr(), guest_start, ram.len(), disk).unwrap();
        block.queue = Queue {
            size: 8,
            ready: true,
            desc: guest_start + 0x1000,
            avail: guest_start + 0x2000,
            used: guest_start + 0x3000,
            ..Queue::default()
        };
        let header = guest_start + 0x4000;
        let data = guest_start + 0x5000;
        let status = guest_start + 0x6000;
        block
            .mem
            .write(header, &VIRTIO_BLK_T_IN.to_le_bytes())
            .unwrap();
        block.mem.write(header + 8, &1u64.to_le_bytes()).unwrap();
        put_desc(
            &block.mem,
            block.queue.desc,
            0,
            Descriptor {
                addr: header,
                len: 16,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        );
        put_desc(
            &block.mem,
            block.queue.desc,
            1,
            Descriptor {
                addr: data,
                len: 512,
                flags: VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE,
                next: 2,
            },
        );
        put_desc(
            &block.mem,
            block.queue.desc,
            2,
            Descriptor {
                addr: status,
                len: 1,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        );
        block.mem.write_u16(block.queue.avail + 2, 1).unwrap();
        block.mem.write_u16(block.queue.avail + 4, 0).unwrap();

        block.process_queue().unwrap();

        let mut sector = [0u8; 512];
        block.mem.read(data, &mut sector).unwrap();
        assert_eq!(sector, [0x5a; 512]);
        assert_eq!(block.mem.read_u16(block.queue.used + 2).unwrap(), 1);
        assert_eq!(block.mem.read_u32(block.queue.used + 4).unwrap(), 0);
        assert_eq!(block.mem.read_u32(block.queue.used + 8).unwrap(), 513);
        assert_eq!(block.interrupt_status, VIRTIO_MMIO_INT_VRING);
        std::fs::remove_file(path).unwrap();
    }
}
