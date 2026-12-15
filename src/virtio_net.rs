//! virtio-net + TAP 的教学实现（阶段 7）。
//!
//! 数据路径与阶段 5 的同步块设备不同：guest 写 QueueNotify 时，KVM 的
//! KVM_IOEVENTFD 不再让 vCPU 发生 MMIO exit，而是增加 kick eventfd；独立 worker
//! 用 epoll 同时等待 kick、TAP RX 和停止事件。这样宿主网络暂时没有数据时，阻塞的
//! 是设备线程，不是运行 guest 指令的 vCPU 线程。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use vmm_sys_util::eventfd::{EventFd, EFD_CLOEXEC, EFD_NONBLOCK};

use crate::bus::MmioDevice;
use crate::virtio::*;

/// 第二个 virtio-mmio slot，避免与阶段 5 block 的 0x0a00_0000 重叠。
pub const VIRTIO_NET_MMIO_BASE: u64 = 0x0a00_0200;
pub const VIRTIO_NET_MMIO_SIZE: u64 = 0x200;
/// 实际 GIC INTID 35；FDT SPI cell 写 35-32=3。
pub const VIRTIO_NET_SPI: u32 = 35;
/// KVM_IRQFD 在 aarch64 irqchip 路由中接收相对 SPI 号（GSI），与 KVM_IRQ_LINE
/// 接收实际 INTID 不同；这也是 FDT `interrupts` 的第二个 cell。
pub const VIRTIO_NET_GSI: u32 = VIRTIO_NET_SPI - 32;
pub const QUEUE_NOTIFY_ADDR: u64 = VIRTIO_NET_MMIO_BASE + REG_QUEUE_NOTIFY;

const VIRTIO_DEVICE_ID_NET: u32 = 1; // virtio 1.2 §5.1
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const RX_QUEUE: usize = 0;
const TX_QUEUE: usize = 1;
// modern virtio 1.x 使用 struct virtio_net_hdr_v1：10 字节基础字段后还有 2 字节
// num_buffers。即使没有协商 MRG_RXBUF，帧数据也从 12 字节之后开始；把 legacy
// header 的 10 当成长度会让以太网目的 MAC 整体错移两字节，TAP 因而无法解析。
const NET_HDR_LEN: usize = 12;
const MAX_FRAME: usize = 65_562;

/// `/usr/include/linux/if_tun.h`：二层 TAP，且不在每帧前添加 4 字节 tun_pi。
const IFF_TAP: i16 = 0x0002;
const IFF_NO_PI: i16 = 0x1000;

pub struct VirtioNet {
    mem: GuestMemory,
    mac: [u8; 6],
    features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queues: [Queue; 2],
    status: u32,
    interrupt_status: u32,
    pub rx_frames: u64,
    pub tx_frames: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_dropped: u64,
}

impl VirtioNet {
    pub fn new(host_mem: *mut u8, guest_start: u64, guest_size: usize, mac: [u8; 6]) -> Self {
        Self {
            mem: GuestMemory::new(host_mem, guest_start, guest_size),
            mac,
            features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queues: [Queue::default(), Queue::default()],
            status: 0,
            interrupt_status: 0,
            rx_frames: 0,
            tx_frames: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            rx_dropped: 0,
        }
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_sel as usize)
    }
    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    fn reset(&mut self) {
        self.features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.queue_sel = 0;
        self.queues = [Queue::default(), Queue::default()];
        self.interrupt_status = 0;
    }

    /// 完成 used ring 后把 interrupt status 从 0 变成 1。返回 true 表示 worker
    /// 需要写 irqfd；已经为 1 时不能重复注入，guest ACK 后才允许下一次上升沿。
    fn raise_irq(&mut self) -> bool {
        if self.interrupt_status & VIRTIO_MMIO_INT_VRING != 0 {
            return false;
        }
        self.interrupt_status |= VIRTIO_MMIO_INT_VRING;
        true
    }

    fn process_tx(&mut self, tap: &mut File) -> io::Result<bool> {
        let mem = self.mem;
        let mut completed = false;
        loop {
            let Some(head) = self.queues[TX_QUEUE].pop_avail(&mem)? else {
                break;
            };
            let chain = self.queues[TX_QUEUE].descriptor_chain(&mem, head)?;
            let mut packet = Vec::new();
            for d in chain {
                if d.flags & VIRTQ_DESC_F_WRITE != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "TX descriptor must be device-readable",
                    ));
                }
                let old = packet.len();
                packet.resize(old + d.len as usize, 0);
                mem.read(d.addr, &mut packet[old..])?;
            }
            if packet.len() < NET_HDR_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TX packet misses virtio_net_hdr",
                ));
            }
            let frame = &packet[NET_HDR_LEN..];
            match tap.write(frame) {
                Ok(n) if n == frame.len() => {
                    self.tx_frames += 1;
                    self.tx_bytes += n as u64;
                }
                Ok(n) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!("partial TAP write {n}/{}", frame.len()),
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // 教学版没有 TX backlog。TAP 短暂背压时丢包，但仍归还 descriptor，
                    // 避免 virtqueue 永久卡死；生产实现会注册 writable event 后重试。
                }
                Err(e) => return Err(e),
            }
            self.queues[TX_QUEUE].add_used(&mem, head, 0)?;
            completed = true;
        }
        let wants = completed && self.queues[TX_QUEUE].wants_interrupt(&mem)?;
        Ok(wants && self.raise_irq())
    }

    fn process_rx_frame(&mut self, frame: &[u8]) -> io::Result<bool> {
        let mem = self.mem;
        let Some(head) = self.queues[RX_QUEUE].pop_avail(&mem)? else {
            self.rx_dropped += 1;
            if self.rx_dropped <= 8 {
                let q = &self.queues[RX_QUEUE];
                let avail = if q.ready && q.size != 0 {
                    q.avail_idx(&mem).ok()
                } else {
                    None
                };
                println!(
                    "[toyvmm][virtio-net] RX drop: no buffer (ready={}, size={}, avail.idx={avail:?}, next_avail={})",
                    q.ready, q.size, q.next_avail
                );
            }
            return Ok(false);
        };
        let chain = self.queues[RX_QUEUE].descriptor_chain(&mem, head)?;
        let mut packet = vec![0u8; NET_HDR_LEN]; // flags/gso/checksum 全 0：普通完整帧
        packet.extend_from_slice(frame);
        let mut copied = 0usize;
        for d in chain {
            if d.flags & VIRTQ_DESC_F_WRITE == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RX descriptor must be device-writable",
                ));
            }
            let n = (packet.len() - copied).min(d.len as usize);
            if n != 0 {
                mem.write(d.addr, &packet[copied..copied + n])?;
            }
            copied += n;
            if copied == packet.len() {
                break;
            }
        }
        if copied != packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RX descriptor chain too small",
            ));
        }
        self.queues[RX_QUEUE].add_used(&mem, head, copied as u32)?;
        self.rx_frames += 1;
        self.rx_bytes += frame.len() as u64;
        let wants = self.queues[RX_QUEUE].wants_interrupt(&mem)?;
        Ok(wants && self.raise_irq())
    }

    fn read_register(&self, offset: u64) -> u32 {
        match offset {
            REG_MAGIC_VALUE => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => VIRTIO_DEVICE_ID_NET,
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => {
                let features = VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC;
                ((features >> (self.features_sel * 32)) & 0xffff_ffff) as u32
            }
            REG_QUEUE_NUM_MAX if self.queue().is_some() => u32::from(QUEUE_SIZE_MAX),
            REG_QUEUE_READY => self.queue().map_or(0, |q| u32::from(q.ready)),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_CONFIG_GENERATION => 0,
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
            REG_QUEUE_NUM if value.is_power_of_two() && value <= u32::from(QUEUE_SIZE_MAX) => {
                if let Some(q) = self.queue_mut() {
                    q.size = value as u16;
                }
            }
            REG_QUEUE_READY => {
                let sel = self.queue_sel;
                if let Some(q) = self.queue_mut() {
                    q.ready = value == 1;
                    if q.ready {
                        println!("[toyvmm][virtio-net] queue{sel} ready: size={}, desc=0x{:x}, avail=0x{:x}, used=0x{:x}", q.size, q.desc, q.avail, q.used);
                    }
                }
            }
            REG_QUEUE_DESC_LOW => {
                if let Some(q) = self.queue_mut() {
                    q.desc = (q.desc & !0xffff_ffff) | u64::from(value);
                }
            }
            REG_QUEUE_DESC_HIGH => {
                if let Some(q) = self.queue_mut() {
                    q.desc = (q.desc & 0xffff_ffff) | (u64::from(value) << 32);
                }
            }
            REG_QUEUE_AVAIL_LOW => {
                if let Some(q) = self.queue_mut() {
                    q.avail = (q.avail & !0xffff_ffff) | u64::from(value);
                }
            }
            REG_QUEUE_AVAIL_HIGH => {
                if let Some(q) = self.queue_mut() {
                    q.avail = (q.avail & 0xffff_ffff) | (u64::from(value) << 32);
                }
            }
            REG_QUEUE_USED_LOW => {
                if let Some(q) = self.queue_mut() {
                    q.used = (q.used & !0xffff_ffff) | u64::from(value);
                }
            }
            REG_QUEUE_USED_HIGH => {
                if let Some(q) = self.queue_mut() {
                    q.used = (q.used & 0xffff_ffff) | (u64::from(value) << 32);
                }
            }
            // QueueNotify 被 KVM_IOEVENTFD 截获，不会到这里；保留分支强调该事实。
            REG_QUEUE_NOTIFY => {}
            REG_INTERRUPT_ACK => self.interrupt_status &= !value,
            REG_STATUS => {
                self.status = value;
                if value == 0 {
                    self.reset();
                } else if value & 4 != 0 {
                    println!(
                        "[toyvmm][virtio-net] driver ready, negotiated features=0x{:x}",
                        self.driver_features
                    );
                }
            }
            _ => {}
        }
    }
}

impl MmioDevice for VirtioNet {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if offset >= REG_CONFIG && offset < REG_CONFIG + self.mac.len() as u64 {
            let start = (offset - REG_CONFIG) as usize;
            let n = data.len().min(self.mac.len() - start);
            data[..n].copy_from_slice(&self.mac[start..start + n]);
        } else if data.len() == 4 && offset % 4 == 0 {
            data.copy_from_slice(&self.read_register(offset).to_le_bytes());
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.len() == 4 && offset % 4 == 0 {
            self.write_register(offset, u32::from_le_bytes(data.try_into().unwrap()));
        }
    }
}

/// 打开或创建一个 TAP。TUNSETIFF 的 ifreq 前 16 字节是接口名，紧随其后的
/// i16 是 ifr_flags；union 的其余字节清零。返回的 fd 是以太网帧的读写端。
pub fn open_tap(name: &str) -> io::Result<File> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TAP 名称必须为 1..15 字节",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;
    let mut ifreq = [0u8; 40]; // Linux aarch64 struct ifreq = IFNAMSIZ(16) + 24-byte union
    ifreq[..name.len()].copy_from_slice(name.as_bytes());
    ifreq[libc::IFNAMSIZ..libc::IFNAMSIZ + 2].copy_from_slice(&(IFF_TAP | IFF_NO_PI).to_ne_bytes());
    // TUNSETIFF：把这个 fd 绑定到指定名字的 TAP 网络接口。
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, ifreq.as_mut_ptr()) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    // F_SETFL(O_NONBLOCK)：epoll 唤醒后循环读到 EAGAIN，避免漏掉突发帧。
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

pub struct NetRuntime {
    pub kick_evt: EventFd,
    pub irq_evt: EventFd,
    stop_evt: EventFd,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl NetRuntime {
    pub fn start(net: Arc<Mutex<VirtioNet>>, mut tap: File) -> io::Result<Self> {
        let kick_evt = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let irq_evt = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let stop_evt = EventFd::new(EFD_NONBLOCK | EFD_CLOEXEC)?;
        let worker_kick = kick_evt.try_clone()?;
        let worker_irq = irq_evt.try_clone()?;
        let worker_stop = stop_evt.try_clone()?;
        let worker = thread::Builder::new()
            .name("toyvmm-net".into())
            .spawn(move || run_worker(net, &mut tap, worker_kick, worker_irq, worker_stop))?;
        Ok(Self {
            kick_evt,
            irq_evt,
            stop_evt,
            worker: Some(worker),
        })
    }

    pub fn stop(mut self) -> io::Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> io::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.stop_evt.write(1)?;
        match worker.join() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("virtio-net worker panic")),
        }
    }
}

impl Drop for NetRuntime {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("[toyvmm][virtio-net] 停止 worker 失败: {e}");
        }
    }
}

fn epoll_add(epoll: i32, fd: i32, token: u64) -> io::Result<()> {
    let mut event = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: token,
    };
    // epoll_ctl(EPOLL_CTL_ADD)：把 eventfd/TAP 加入同一个等待集合。
    if unsafe { libc::epoll_ctl(epoll, libc::EPOLL_CTL_ADD, fd, &mut event) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn run_worker(
    net: Arc<Mutex<VirtioNet>>,
    tap: &mut File,
    kick: EventFd,
    irq: EventFd,
    stop: EventFd,
) -> io::Result<()> {
    // epoll_create1：设备线程只需一个阻塞点，同时等待 guest 与 host 两个方向。
    let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epoll < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY：epoll_create1 成功返回一个由本函数独占的 fd，交给 File 保证退出时 close。
    let _epoll_owner = unsafe { File::from_raw_fd(epoll) };
    epoll_add(epoll, kick.as_raw_fd(), 1)?;
    epoll_add(epoll, tap.as_raw_fd(), 2)?;
    epoll_add(epoll, stop.as_raw_fd(), 3)?;
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
    let mut frame = vec![0u8; MAX_FRAME];
    loop {
        // epoll_wait：-1 表示没有事件时睡眠，不消耗 CPU。
        let count =
            unsafe { libc::epoll_wait(epoll, events.as_mut_ptr(), events.len() as i32, -1) };
        if count < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for event in &events[..count as usize] {
            match event.u64 {
                1 => {
                    let _ = kick.read(); // eventfd read 一次取走累计 kick 数
                    let inject = net.lock().unwrap().process_tx(tap)?;
                    if inject {
                        irq.write(1)?;
                    }
                }
                2 => loop {
                    match tap.read(&mut frame) {
                        Ok(0) => break,
                        Ok(n) => {
                            let inject = net.lock().unwrap().process_rx_frame(&frame[..n])?;
                            if inject {
                                irq.write(1)?;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                },
                3 => {
                    let _ = stop.read();
                    return Ok(());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    fn put_desc(mem: &GuestMemory, base: u64, index: u16, d: Descriptor) {
        let p = base + u64::from(index) * 16;
        mem.write(p, &d.addr.to_le_bytes()).unwrap();
        mem.write(p + 8, &d.len.to_le_bytes()).unwrap();
        mem.write(p + 12, &d.flags.to_le_bytes()).unwrap();
        mem.write(p + 14, &d.next.to_le_bytes()).unwrap();
    }

    #[test]
    fn rx_frame_writes_header_payload_and_used_ring() {
        let mut ram = vec![0u8; 0x10_000];
        let start = 0x4000_0000;
        let mut net = VirtioNet::new(ram.as_mut_ptr(), start, ram.len(), [2, 0, 0, 0, 0, 1]);
        net.queues[RX_QUEUE] = Queue {
            size: 8,
            ready: true,
            desc: start + 0x1000,
            avail: start + 0x2000,
            used: start + 0x3000,
            ..Queue::default()
        };
        put_desc(
            &net.mem,
            net.queues[RX_QUEUE].desc,
            0,
            Descriptor {
                addr: start + 0x4000,
                len: 2048,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        );
        net.mem
            .write_u16(net.queues[RX_QUEUE].avail + 2, 1)
            .unwrap();
        net.mem
            .write_u16(net.queues[RX_QUEUE].avail + 4, 0)
            .unwrap();
        assert!(net.process_rx_frame(&[0xaa; 60]).unwrap());
        let mut packet = [0u8; NET_HDR_LEN + 60];
        net.mem.read(start + 0x4000, &mut packet).unwrap();
        assert_eq!(&packet[..NET_HDR_LEN], &[0; NET_HDR_LEN]);
        assert_eq!(&packet[NET_HDR_LEN..], &[0xaa; 60]);
        assert_eq!(net.mem.read_u32(net.queues[RX_QUEUE].used + 8).unwrap(), 72);
    }

    #[test]
    fn tx_frame_strips_virtio_header_before_host_write() {
        let mut ram = vec![0u8; 0x10_000];
        let start = 0x4000_0000;
        let mut net = VirtioNet::new(ram.as_mut_ptr(), start, ram.len(), [2, 0, 0, 0, 0, 1]);
        net.queues[TX_QUEUE] = Queue {
            size: 8,
            ready: true,
            desc: start + 0x1000,
            avail: start + 0x2000,
            used: start + 0x3000,
            ..Queue::default()
        };
        let mut packet = vec![0u8; NET_HDR_LEN];
        packet.extend_from_slice(&[0xbb; 60]);
        net.mem.write(start + 0x4000, &packet).unwrap();
        put_desc(
            &net.mem,
            net.queues[TX_QUEUE].desc,
            0,
            Descriptor {
                addr: start + 0x4000,
                len: packet.len() as u32,
                flags: 0,
                next: 0,
            },
        );
        net.mem
            .write_u16(net.queues[TX_QUEUE].avail + 2, 1)
            .unwrap();
        net.mem
            .write_u16(net.queues[TX_QUEUE].avail + 4, 0)
            .unwrap();

        // UnixDatagram 也提供一个可 write/read 的报文 fd，单测借它观察送往 TAP 的字节，
        // 不需要 root 或真实网络接口；from_raw_fd 转移 clone 的所有权给 File。
        let (host, peer) = UnixDatagram::pair().unwrap();
        let cloned = unsafe { libc::dup(host.as_raw_fd()) };
        assert!(cloned >= 0);
        let mut host_file = unsafe { File::from_raw_fd(cloned) };
        assert!(net.process_tx(&mut host_file).unwrap());
        let mut frame = [0u8; 128];
        let n = peer.recv(&mut frame).unwrap();
        assert_eq!(&frame[..n], &[0xbb; 60]);
        assert_eq!(net.mem.read_u16(net.queues[TX_QUEUE].used + 2).unwrap(), 1);
    }
}
