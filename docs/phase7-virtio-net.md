# 阶段 7：virtio-net、TAP 与事件驱动设备线程

> 完成日期：2026-12-15  
> 里程碑：Linux 识别 `eth0`；host/guest 双向 ICMP；host 访问 guest BusyBox HTTP；
> QueueNotify 走 KVM ioeventfd，设备完成中断走 KVM irqfd；4 vCPU、串口和 virtio-blk 回归通过。

## 1. 从问题推导：为什么网卡不能照抄同步块设备

阶段 5 的块设备只在 guest 主动提交请求时工作：guest 写 `QueueNotify`，vCPU 发生
`KVM_EXIT_MMIO`，同一个 vCPU 线程读取镜像、更新 used ring，再继续 `KVM_RUN`。这个模型虽然
会阻塞 vCPU，但因果关系是单向且清楚的。

网卡多了一个不受 guest 控制的输入源：host 可能随时从 TAP 收到以太网帧。若仍只在
`KVM_EXIT_MMIO` 时处理设备，就会出现死锁式等待：guest 在 `KVM_RUN` 中等中断，而 VMM
只有等 guest 先产生 exit 才检查 TAP。用轮询能绕开死锁，却会让某个宿主线程空转。

因此自然推导出独立设备线程：

```text
guest TX descriptors ── QueueNotify ── KVM_IOEVENTFD ─┐
                                                       ├─ epoll ─ virtio-net worker
host TAP RX frame ─────────────────────────────────────┤             │
stop eventfd ──────────────────────────────────────────┘             │
                                                                     ├─ used ring
                                                                     └─ irqfd → vGIC → guest
```

这不是为了“线程更多”，而是把三种不同到达时间的事件收敛到一个阻塞点：没有事件时
`epoll_wait` 睡眠，有事件时只唤醒设备线程；vCPU 继续专心执行 guest 指令。

## 2. 本阶段的机器契约

### 2.1 FDT 与 MMIO

阶段 7 使用第二个 virtio-mmio slot：

| 项目 | 值 | 来源与含义 |
|---|---:|---|
| MMIO base | `0x0a00_0200` | 紧随 block 的 `0x0a00_0000..0x0a00_0200` |
| MMIO size | `0x200` | modern virtio-mmio transport 寄存器和 config 空间 |
| Device ID | `1` | virtio 1.2 §5.1：network device |
| 实际 GIC INTID | `35` | PL011=33、block=34 后的下一个 SPI |
| FDT/KVM irqfd GSI | `3` | ARM SPI cell 以 INTID 32 为零点：`35-32` |
| 触发方式 | edge-rising (`1`) | 普通 irqfd 每次 eventfd write 表示一次脉冲 |

`src/fdt.rs:308-330` 只在传入 `--tap` 时发布该节点。Linux 先凭
`compatible = "virtio,mmio"` 绑定 transport，再读 `DeviceID=1` 绑定 `virtio_net`。

这里刻意与 block 做对照：block 用 `KVM_IRQ_LINE(actual INTID=34, true/false)` 模拟
level-high；net 用普通 `KVM_IRQFD(relative GSI=3)` 发送 edge。两套 ioctl 的 IRQ 编号语义
不同，这是 aarch64 上很容易混淆的边界。

### 2.2 两条 virtqueue

单队列 virtio-net 仍有一对 split queue：

- queue 0（RX）：driver 预先放入可写 buffer；device 把 12 字节 virtio header 和 host
  收到的以太网帧写进去。
- queue 1（TX）：driver 放入可读 descriptor chain；device 跳过 12 字节 virtio header，
  把剩余以太网帧写入 TAP。

本阶段只协商 `VIRTIO_F_VERSION_1` 与 `VIRTIO_NET_F_MAC`。故意不实现 checksum/GSO、
mergeable RX buffers、control queue、multiqueue 和 indirect descriptors，使主路径保持可读。

### 2.3 为什么 modern header 是 12 字节

`struct virtio_net_hdr_v1` 是 10 字节 checksum/GSO 字段加 2 字节 `num_buffers`。即使没有
协商 mergeable RX buffers，modern 帧数据仍从 12 字节之后开始。初版误用了 legacy 的
10 字节：virtqueue 与中断全部工作，统计也显示 TX/RX 在增长，但写入 TAP 的 Ethernet
destination MAC 被向前错移两字节，ARP 永远失败。这是“传输机制正确、线上字节协议错误”
的典型故障。修正在 `src/virtio_net.rs:29-37`。

## 3. 关键系统调用与参数

### 3.1 `TUNSETIFF`

`src/virtio_net.rs:320-350` 打开 `/dev/net/tun`，构造 `struct ifreq`：

- `ifr_name`：`--tap` 传入的接口名，Linux `IFNAMSIZ=16`，所以最多 15 字节；
- `IFF_TAP`：fd 读写完整二层 Ethernet frame，而不是三层 IP packet；
- `IFF_NO_PI`：不要在每帧前增加额外的 4 字节 packet-info header；
- `TUNSETIFF`：把 `/dev/net/tun` fd attach 到指定 TAP；
- `F_SETFL(O_NONBLOCK)`：一次 epoll 唤醒后可以循环读到 `EAGAIN`，不会在第二次 read 卡住。

`tools/setup-tap.sh:12-28` 负责创建 persistent TAP、把 owner 设为当前用户并配置
`172.20.0.1/24`。脚本不设置 NAT、默认路由或防火墙，实验范围只有 host 与 guest。

### 3.2 `KVM_IOEVENTFD`

`src/linux.rs:462-468` 调用 `VmFd::register_ioevent`：

- fd：worker 监听的 `kick_evt`；
- address：MMIO `0x0a00_0250`，即 net base + QueueNotify(0x50)；
- `NoDatamatch`：RX/TX 任意 queue index 的 32 位写都增加同一个 eventfd。

效果是 guest 的 QueueNotify 写由 KVM 直接转成 eventfd counter 增量，不产生
`KVM_EXIT_MMIO`。worker 被唤醒后扫描 TX avail ring；RX kick 的意义是告诉设备“新 RX
buffer 已发布”，真正有 TAP frame 时再读取同一份 avail ring。

### 3.3 `KVM_IRQFD`

`src/linux.rs:469-471` 把 `irq_evt` 注册到 GSI 3。worker 完成 used ring 后写 eventfd，KVM
直接向 vGIC 发送 edge interrupt。注意三个看起来都与“35 号中断”有关的值：

```text
Linux /proc/interrupts 显示：GICv3 35 Edge
FDT interrupts cell：       3 (= 35 - 32)
KVM_IRQFD gsi：             3
KVM_IRQ_LINE irq（若使用）：type bits | 35
```

初版给 irqfd 错传了实际 INTID 35，Linux 能发现网卡但 TX completion interrupt 不到达，
数秒后出现 `NETDEV WATCHDOG`。这一失败说明“ioctl 成功”只代表注册格式合法，不代表路由到
了 guest 期待的那根线。

### 3.4 `epoll_create1 / epoll_ctl / epoll_wait`

`src/virtio_net.rs:400-463` 将三个 fd 放进同一 epoll：

- token 1：kick eventfd，读取累计 counter 后处理 TX；
- token 2：TAP fd，循环收帧并填 RX queue；
- token 3：stop eventfd，退出 worker。

`NetRuntime::Drop` 也会写 stop 并 join，因此启动中途出错不会遗留一个仍访问 guest RAM 的
后台线程。正常关机在所有 vCPU join 后停止 worker，保证 mmap 释放前不再修改 used ring。

## 4. 代码逐段讲解

### 4.1 共享 virtio 基础：`src/virtio.rs`

- `10-48`：集中定义 virtio-mmio register offset、descriptor flag 和 modern 常量；block/net
  不再各复制一份魔术数字。
- `50-135`：`GuestMemory` 把 GPA 转成 host mmap offset。减法、加法和末端都 checked，
  防止恶意 descriptor 越界或整数回绕。
- `137-194`：`Queue` 与 `Descriptor`；descriptor chain 最多走 `queue.size` 步，用这个上界
  检测 guest 制造的环。
- `196-224`：Acquire 读取 avail、Release 推进 used。先写 payload/used element，最后写
  `used.idx`，否则 guest 可能观察到半完成请求。

`src/virtio_blk.rs` 已迁移到这些基础件，阶段 5 的块盘单测继续通过，证明抽取没有改变原有
设备语义。

### 4.2 net transport 与 feature negotiation

`src/virtio_net.rs:19-58` 定义地址、IRQ、queue index 和设备状态；`208-317` 实现
virtio-mmio 寄存器。MAC config 支持非 4 字节读取，因为 Linux 可能逐字节读取 6 字节
MAC；transport register 则仍严格要求 4 字节、4 字节对齐。

driver 写 QueueReady 后只保存 guest 提供的 desc/avail/used GPA。实际数据不经过 MMIO，
worker 直接访问共享 guest RAM。这解释了 virtio 的性能来源：MMIO 只传“门铃和配置”，大块
packet 在内存描述符中传递。

### 4.3 TX：guest → TAP

`src/virtio_net.rs:106-155`：

1. 从 TX avail ring 取 head；
2. 验证每个 descriptor 都是 device-readable；
3. 合并 scatter-gather chain；
4. 跳过 12 字节 `virtio_net_hdr_v1`；
5. 写完整 Ethernet frame 到 TAP；
6. 写 used element，必要时触发 irqfd。

教学版遇到 TAP `EAGAIN` 会丢包但仍归还 descriptor，避免队列永久卡死。生产实现应保留 TX
backlog，并在 TAP writable 时重试。

### 4.4 RX：TAP → guest

`src/virtio_net.rs:157-206`：

1. TAP 可读后，从 RX avail ring 取 driver 预投放的 writable chain；
2. 生成全零的 12 字节 header（表示无 GSO、无需 checksum offload）；
3. 将 header + Ethernet frame 分散写入 chain；
4. `used.len` 写实际写入 guest 的总字节数；
5. 更新统计并按需触发 irqfd。

若没有 RX buffer，帧只能丢弃。启动早期 host 的 IPv6/ARP 广播可能发生在 Linux 初始化网卡
之前，因此最终统计中的少量 `rx_dropped` 是预期现象，不是 queue 损坏。

### 4.5 Linux 启动与生命周期

`src/linux.rs:234-269` 增加 `--tap`，并要求同时开启 `--irq`；`373-382` 只在有 TAP 时把
网卡写进 FDT；`451-485` 打开 TAP、启动 worker、注册两个 KVM eventfd 并把控制面挂到 MMIO
bus。关机时先停止全部 vCPU，再停止 net worker，最后打印帧/字节/丢包统计。

`src/fdt.rs:308-330` 描述 `virtio_mmio@a000200` 与 edge SPI；`tools/setup-tap.sh` 把 host
网络准备与 VMM 本身分开，避免 VMM 进程获得不必要的 `CAP_NET_ADMIN`。

## 5. 构建、运行和实际输出

### 5.1 构建与单元测试

```bash
cargo build
cargo test --all-targets
```

2026-12-15 实测 5 项通过，其中阶段 7 新增：

```text
test virtio_net::tests::rx_frame_writes_header_payload_and_used_ring ... ok
test virtio_net::tests::tx_frame_strips_virtio_header_before_host_write ... ok
test result: ok. 5 passed; 0 failed
```

TX 单测使用 Unix datagram pair 代替真实 TAP，因此无需 root，也能精确断言 VMM 删除了 12
字节 header 后才写 host fd。

### 5.2 准备 TAP 并启动

```bash
./tools/setup-tap.sh setup

./target/debug/minivm \
  --kernel assets/kernel.img \
  --initrd assets/initrd-rootfs.cpio.gz \
  --disk assets/rootfs.ext4 \
  --tap minivm-tap0 --irq --smp 4
```

预期 VMM/guest 输出包含：

```text
[minivm] virtio-net: TAP minivm-tap0, MAC 02:fc:00:00:00:01 ... SPI35 (ioeventfd + irqfd)
[minivm][virtio-net] queue0 ready: size=256, ...
[minivm][virtio-net] queue1 ready: size=256, ...
[minivm][virtio-net] driver ready, negotiated features=0x100000020
smp: Brought up 1 node, 4 CPUs
```

### 5.3 guest → host

在 guest shell：

```sh
ip addr add 172.20.0.2/24 dev eth0
ip link set eth0 up
ping -c 3 -W 2 172.20.0.1
```

实测：`3 packets transmitted, 3 packets received, 0% packet loss`。

### 5.4 host → guest 与 TCP

guest 启动 HTTP：

```sh
mkdir -p /www
echo phase7-http-ok > /www/index.html
httpd -h /www -p 8080
cat /proc/interrupts | grep virtio
```

中断应显示 block level 与 net edge 的对照：

```text
14: ... GICv3 34 Level virtio0
15: ... GICv3 35 Edge  virtio1
```

host 执行：

```bash
ping -c 3 -W 2 172.20.0.2
curl --max-time 5 http://172.20.0.2:8080/
```

实测 ping 3/3，HTTP 返回 `phase7-http-ok`。`poweroff -f` 后实测汇总：

```text
[minivm] virtio-blk stats: requests=504, read=2305 KiB, written=264 KiB
[minivm] virtio-net stats: rx=14 frames/1155 bytes (dropped 14), tx=22 frames/1949 bytes
[minivm] === VM stopped ===
```

实验结束可清理 host 状态：

```bash
./tools/setup-tap.sh cleanup
```

## 6. 动手改一改

### 实验一：把 12 字节 header 故意改回 10

把 `NET_HDR_LEN` 改成 10，重新启动并 ping。观察：virtio queues ready、IRQ 计数和 TX/RX
统计都可能增长，但 ARP 邻居状态最终是 `FAILED`。用 `tcpdump -eni minivm-tap0` 可看到畸形
二层帧。结论：控制面成功不能证明数据面字节布局正确。

### 实验二：给 irqfd 传实际 INTID 35

把 `register_irqfd(... VIRTIO_NET_GSI)` 改成 `VIRTIO_NET_SPI`。网卡仍会被 Linux probe，首个
ARP 甚至可能已写入 TAP，但 `/proc/interrupts` 中 virtio1 不增长，随后出现：

```text
virtio_net virtio1 eth0: NETDEV WATCHDOG: transmit queue 0 timed out
```

结论：KVM_IRQFD 与 KVM_IRQ_LINE 的编号空间不同。

### 实验三：去掉 ioeventfd

注释 `register_ioevent` 后，QueueNotify 会重新成为普通 `KVM_EXIT_MMIO`。当前 net 的
`REG_QUEUE_NOTIFY` 故意不处理队列，所以 TX 会停住。可以再让 MMIO write 分支写
`kick_evt`，比较两种路径：功能都能做成事件驱动，但后者每次 kick 仍要打断 vCPU。

### 实验四：耗尽 RX buffers

在 `process_rx_frame` 中临时不归还 used element，或把 guest 的 eth0 拉起后从 host 快速发送
大量小包。观察 `rx_dropped` 和 guest 丢包。思考生产实现为什么需要 multiqueue、buffer
补充策略、rate limiter 与 backpressure，而不只是更大的 queue。

## 7. 与 Firecracker 的具体对照

| minivm | Firecracker | 差异 |
|---|---|---|
| `src/virtio.rs` | `src/vmm/src/devices/virtio/queue.rs` | Firecracker 处理间接描述符、EVENT_IDX、恶意 guest 校验与 metrics |
| `src/virtio_net.rs:106-206` | `src/vmm/src/devices/virtio/net/device.rs` | Firecracker 有成熟 iovec、offload、rate limiter、MMDS 路径 |
| `src/virtio_net.rs:412-463` | `src/vmm/src/devices/virtio/net/event_handler.rs` | 都用事件循环；Firecracker 有 activate/preboot/runtime 状态和 patch 生命周期 |
| `src/linux.rs:462-471` | `src/vmm/src/device_manager/mmio.rs` | 都注册 ioeventfd/irqfd；生产版统一资源分配与错误回滚 |
| `src/fdt.rs:308-330` | `src/vmm/src/arch/aarch64/fdt.rs::create_virtio_node` | 都将普通 irqfd 声明为 edge-rising |
| `tools/setup-tap.sh` | jailer/network namespace 外部编排 | minivm 只有 host↔guest TAP，无 namespace、NAT 和隔离策略 |

本阶段仍不是生产网络边界：没有校验所有 feature/status 状态转换，没有 TX backlog、
checksum/GSO、multiqueue、限流、网络 namespace、seccomp，也没有针对恶意 descriptor 的
fuzzing。它的价值是贯通了真实数据路径，并明确了 vCPU、KVM eventfd、设备 worker、TAP 和
guest IRQ 之间的责任边界。

## 8. 自测题与参考答案

1. **为什么 TAP RX 不能只在 `KVM_EXIT_MMIO` 后检查？**  
   host 帧可以在 guest 没有任何 MMIO 时到达；guest 此时可能在 `KVM_RUN` 中等网卡中断。
   只靠 exit 检查会无限等待，独立 worker 才能响应外部 fd。

2. **ioeventfd 为什么比“MMIO exit 后再写 eventfd”更快？**  
   前者由 KVM 在内核中把特定 GPA 写直接变成 eventfd counter，不需要退出到 vCPU 用户态
   循环、总线路由和设备锁；两者最终都能唤醒 worker，但 trap 次数不同。

3. **为什么 net 的 FDT 是 edge，而 block 是 level-high？**  
   net 使用普通 irqfd，每次 write 是无 deassert 路径的脉冲；block 使用
   `KVM_IRQ_LINE(true/false)`，interrupt status 保持到 guest ACK，能真实模拟电平线。

4. **为什么 irqfd 传 3，而 `/proc/interrupts` 显示 35？**  
   ARM GIC 的 SPI 从实际 INTID 32 开始，FDT/KVM irqfd 的 GSI 以第一个 SPI 为 0；因此
   GSI 3 映射到 INTID 35。`KVM_IRQ_LINE` 则使用编码后的实际 INTID。

5. **TX 为什么要求 descriptor device-readable，RX 要求 device-writable？**  
   flag 是从 device 视角描述内存权限：TX 数据由 driver 写好、device 读取；RX buffer 由
   driver 提供、device 写入。方向检查反了会把 guest 输入当输出内存，形成安全漏洞。

6. **为什么写 `used.idx` 前需要 Release fence？**  
   `used.idx` 是完成提交点。若 CPU/编译器把它重排到 payload 或 used element 之前，guest
   会认为请求已完成，却读到旧数据或半写结构。Release/Acquire 建立发布—观察顺序。

7. **为什么启动早期 RX drop 不一定是 bug？**  
   persistent TAP 已处于 host 网络环境，会收到广播；Linux 尚未 ready queue 或尚未给 RX
   buffer 时设备只能丢弃。接口 UP 后双向 ping/TCP 和持续 IRQ 才是功能验收依据。
