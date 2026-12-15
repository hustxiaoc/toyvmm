//! virtio 设备共享的 guest memory 与 split virtqueue 基础件。
//!
//! 阶段 5 为了先看清完整 I/O 链路，把这些逻辑直接写在 virtio-blk 中；阶段 7
//! 出现第二类 virtio 设备后才抽取。这里不隐藏协议：设备仍要明确选择 queue、遍历
//! descriptor chain、写 used ring，只把最容易写错的 GPA 边界和环形队列布局统一起来。

use std::io;
use std::sync::atomic::{fence, Ordering};

// virtio 1.2 §4.2.2：modern virtio-mmio 寄存器偏移。
pub const REG_MAGIC_VALUE: u64 = 0x000;
pub const REG_VERSION: u64 = 0x004;
pub const REG_DEVICE_ID: u64 = 0x008;
pub const REG_VENDOR_ID: u64 = 0x00c;
pub const REG_DEVICE_FEATURES: u64 = 0x010;
pub const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
pub const REG_DRIVER_FEATURES: u64 = 0x020;
pub const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
pub const REG_QUEUE_SEL: u64 = 0x030;
pub const REG_QUEUE_NUM_MAX: u64 = 0x034;
pub const REG_QUEUE_NUM: u64 = 0x038;
pub const REG_QUEUE_READY: u64 = 0x044;
pub const REG_QUEUE_NOTIFY: u64 = 0x050;
pub const REG_INTERRUPT_STATUS: u64 = 0x060;
pub const REG_INTERRUPT_ACK: u64 = 0x064;
pub const REG_STATUS: u64 = 0x070;
pub const REG_QUEUE_DESC_LOW: u64 = 0x080;
pub const REG_QUEUE_DESC_HIGH: u64 = 0x084;
pub const REG_QUEUE_AVAIL_LOW: u64 = 0x090;
pub const REG_QUEUE_AVAIL_HIGH: u64 = 0x094;
pub const REG_QUEUE_USED_LOW: u64 = 0x0a0;
pub const REG_QUEUE_USED_HIGH: u64 = 0x0a4;
pub const REG_CONFIG_GENERATION: u64 = 0x0fc;
pub const REG_CONFIG: u64 = 0x100;

// virtio 1.2 §2.7：split virtqueue descriptor flags。
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;
pub const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1;
pub const QUEUE_SIZE_MAX: u16 = 256;

// virtio 1.2 §2.1 / §4.2.2。
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // 小端 ASCII "virt"
pub const VIRTIO_MMIO_VERSION: u32 = 2;
pub const VIRTIO_VENDOR_ID: u32 = 0x5459_565d; // 教学用稳定标识
pub const VIRTIO_MMIO_INT_VRING: u32 = 1;

#[derive(Clone, Copy)]
pub struct GuestMemory {
    // 用整数而非裸指针保存地址，才能让设备状态跨线程；mmap 的所有权仍在 linux::run。
    host_addr: usize,
    guest_start: u64,
    size: usize,
}

// GuestMemory 指向 VM 生命周期内固定不变的共享 mmap。并发访问的协议所有权由
// virtqueue 的 avail/used 索引和设备 Mutex 保证，而不是由 Rust 引用系统表达。
unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    pub fn new(host_addr: *mut u8, guest_start: u64, size: usize) -> Self {
        Self {
            host_addr: host_addr as usize,
            guest_start,
            size,
        }
    }

    fn range_offset(&self, gpa: u64, len: usize) -> io::Result<usize> {
        let off = gpa
            .checked_sub(self.guest_start)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "GPA below RAM"))?;
        let end = off
            .checked_add(len as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "GPA overflow"))?;
        if end > self.size as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "GPA outside RAM",
            ));
        }
        Ok(off as usize)
    }

    pub fn read(&self, gpa: u64, data: &mut [u8]) -> io::Result<()> {
        let off = self.range_offset(gpa, data.len())?;
        // SAFETY：上面的完整区间检查保证源位于仍存活的 guest RAM mmap 中。
        unsafe {
            std::ptr::copy_nonoverlapping(
                (self.host_addr as *const u8).add(off),
                data.as_mut_ptr(),
                data.len(),
            )
        };
        Ok(())
    }

    pub fn write(&self, gpa: u64, data: &[u8]) -> io::Result<()> {
        let off = self.range_offset(gpa, data.len())?;
        // SAFETY：目标区间已验证；Rust buffer 与 guest mmap 不重叠。
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.host_addr as *mut u8).add(off),
                data.len(),
            )
        };
        Ok(())
    }

    pub fn read_u16(&self, gpa: u64) -> io::Result<u16> {
        let mut b = [0; 2];
        self.read(gpa, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }
    pub fn read_u32(&self, gpa: u64) -> io::Result<u32> {
        let mut b = [0; 4];
        self.read(gpa, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    pub fn read_u64(&self, gpa: u64) -> io::Result<u64> {
        let mut b = [0; 8];
        self.read(gpa, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    pub fn write_u16(&self, gpa: u64, v: u16) -> io::Result<()> {
        self.write(gpa, &v.to_le_bytes())
    }
    pub fn write_u32(&self, gpa: u64, v: u32) -> io::Result<()> {
        self.write(gpa, &v.to_le_bytes())
    }
}

#[derive(Clone, Default)]
pub struct Queue {
    pub size: u16,
    pub ready: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub next_avail: u16,
    pub next_used: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Queue {
    pub fn read_desc(&self, mem: &GuestMemory, index: u16) -> io::Result<Descriptor> {
        if index >= self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "descriptor index out of range",
            ));
        }
        let base = self.desc + u64::from(index) * 16; // virtio split descriptor 固定 16 字节
        Ok(Descriptor {
            addr: mem.read_u64(base)?,
            len: mem.read_u32(base + 8)?,
            flags: mem.read_u16(base + 12)?,
            next: mem.read_u16(base + 14)?,
        })
    }

    pub fn descriptor_chain(&self, mem: &GuestMemory, head: u16) -> io::Result<Vec<Descriptor>> {
        let mut chain = Vec::new();
        let mut index = head;
        for _ in 0..self.size {
            let d = self.read_desc(mem, index)?;
            if d.flags & VIRTQ_DESC_F_INDIRECT != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "indirect descriptor not negotiated",
                ));
            }
            chain.push(d);
            if d.flags & VIRTQ_DESC_F_NEXT == 0 {
                return Ok(chain);
            }
            index = d.next;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "descriptor chain loop",
        ))
    }

    pub fn avail_idx(&self, mem: &GuestMemory) -> io::Result<u16> {
        fence(Ordering::Acquire);
        mem.read_u16(self.avail + 2)
    }

    pub fn pop_avail(&mut self, mem: &GuestMemory) -> io::Result<Option<u16>> {
        if !self.ready || self.size == 0 || self.next_avail == self.avail_idx(mem)? {
            return Ok(None);
        }
        let slot = self.next_avail % self.size;
        let head = mem.read_u16(self.avail + 4 + u64::from(slot) * 2)?;
        self.next_avail = self.next_avail.wrapping_add(1);
        Ok(Some(head))
    }

    pub fn add_used(&mut self, mem: &GuestMemory, head: u16, len: u32) -> io::Result<()> {
        let slot = self.next_used % self.size;
        let elem = self.used + 4 + u64::from(slot) * 8;
        mem.write_u32(elem, u32::from(head))?;
        mem.write_u32(elem + 4, len)?;
        // 数据和 used element 必须先可见，guest 才能看见增长后的 used.idx。
        fence(Ordering::Release);
        self.next_used = self.next_used.wrapping_add(1);
        mem.write_u16(self.used + 2, self.next_used)
    }

    pub fn wants_interrupt(&self, mem: &GuestMemory) -> io::Result<bool> {
        Ok(mem.read_u16(self.avail)? & VIRTQ_AVAIL_F_NO_INTERRUPT == 0)
    }
}
