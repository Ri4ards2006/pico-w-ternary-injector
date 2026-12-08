[English](../ARCHITECTURE.md) | 简体中文

# 架构设计：DMA + PIO 数据流

## 异步任务划分（单线程模式 embassy 执行器）

| 任务 | 职责 | 静态内存占用 |
|---|---|---|
| `main` | 加入 WiFi、获取 DHCP 租约、TCP accept 循环、填充 DMA 数据块 | 9.6 KiB（含 8 KiB TCP 接收窗口） |
| `cyw43_task` | CYW43439 总线驱动与运行循环（基于 PIO0 SM0 + DMA_CH0 的 gSPI） | 4.3 KiB |
| `net_task` | smoltcp / embassy-net 网络协议栈驱动 | 136 B |
| `injector_task` | 通过 DMA_CH1 将数据块持续推入 PIO1 SM0 | 72 B |

所有异步 Future 均在编译期静态分配于各任务池中，运行时零堆分配。

## 外设资源分配

| 硬件资源 | 使用方 |
|---|---|
| PIO0 SM0、DMA_CH0、GP23/24/25/29 | CYW43439 WiFi（`cyw43-pio`） |
| PIO1 SM0、DMA_CH1、GP2/GP3/GP4 | 三值信号发射器 |

WiFi 与发射器分别独占独立的 PIO 模块，指令存储器、中断线与 FIFO 完全隔离；任何 WiFi 突发流量都不会干扰三值信号的发射时序。

## 数据通路

```
TCP segment ─▶ socket.read() ─▶ Block.words (viewed as bytes, zero-copy)
                                    │  word-aligned prefix only;
                                    │  0..3 byte remainder carried over
                                    ▼
             zerocopy_channel<Block; 4>   (back-pressure → TCP window)
                                    │
                                    ▼
      injector_task: DMA_CH1  memory ─▶ PIO1 TXF0   (DREQ-paced, 32-bit)
                                    │
                                    ▼
      PIO1 SM0: TX FIFO joined (8 words)  →  OSR (autopull @ 32, shift right)
                                    │
                         out pins, 2   side 0 [1]   ; P/N change, strobe low
                         nop           side 1 [1]   ; strobe high, FPGA latches
```

1. **零拷贝接收**：`main` 从 `zerocopy_channel` 申请一个空闲 `Block`（2 KiB），直接通过 `socket.read()` 写入其底层字节视图。RP2040 为小端架构，字节流中的第 *k* 字节恰好落在第 `k/4` 个 32 位字的 `8·(k%4)…` 比特位上，与右移模式 OSR 的吐出顺序完全吻合，无需额外重排。
2. **字对齐处理**：仅向后级投递完整的 32 位字前缀。未凑满一字的 1–3 字节尾部会被暂存并拷贝到下一个 `Block` 的起始位置，确保跨 TCP 分片边界时 trit 相位不会错位。连接遇到 EOF 时，最后一个残缺字会以 `0`（trit `0`）补齐。
3. **刷出策略**：当 `Block` 写满，或 socket 接收队列已清空（`recv_queue() == 0`）时立即释放块——兼顾小包低延迟与大流量下的 2 KiB 满载突发传输。
4. **背压传导**：当 4 个 `Block` 全部在途时，`tx.send().await` 会挂起，smoltcp 随之暂停消费接收缓冲并收窄 TCP 窗口，实现端到端无丢包流控。
5. **DMA 搬运**：`injector_task` 为每个 `Block` 发起一次 `dma_push`。DMA 通道由 PIO TX DREQ 节拍驱动，在搬运 8192 个 trit（耗时 1.31 ms）期间 CPU 完全空闲。
6. **PIO 移位**：开启 32 位自动拉取（autopull），每 16 个 trit 无缝补充 OSR，无空拍周期；合并为 8 字深度的 TX FIFO 可缓冲 128 个 trit（20.5 µs），足以掩盖相邻 `Block` 之间 DMA 重新装载的间隙。

## 时序波形

```
SM cycle   │ 0   │ 1   │ 2   │ 3   │ 0   │
P/N        ╳ trit n                ╳ trit n+1
STROBE     ▁▁▁▁▁▁▁▁▁▁▁▁╱▔▔▔▔▔▔▔▔▔▔▔╲▁▁▁▁▁
                       ↑ sample: 80 ns setup, 80 ns hold
```

* `clk_sys` 125 MHz ÷ **5**（整数分频，无小数分频抖动）= 25 MHz 状态机时钟。
* 每 trit 占用 4 个周期 → **6.25 MTrit/s**，strobe 频率 6.25 MHz，占空比 50 %。
* Tang Nano 9K 在 27 MHz 晶振时钟域通过两级触发器（2-FF）同步器采样 strobe；每个半周期（80 ns）均大于 2 个 FPGA 时钟周期（74 ns）。`src/pio_logic.rs` 中的编译期 `const` 断言会直接拒绝不满足该约束的分频值。

## 欠载（Underrun）行为

如果 WiFi 吞吐暂时跟不上 PIO 的持续消费速率（1.5625 MB/s），TX FIFO 耗尽后 `out` 指令会在 **strobe 为低电平** 时自动暂停：FPGA 不会观测到任何上升沿，也不会注入虚假 trit，待新数据到达后信号流将保持原相位继续输出。暂停期间 P/N 轨道维持上一拍电平，strobe 是唯一的采样选通信号。

## 当前边界与待扩展项

* TCP 端口暂无鉴权机制，仅限在受信任的局域网内使用。
* 尚未实现 FPGA → Pico 的反向流控信号（ready/ack）；若脉动阵列需要反压，可在 PIO 程序中引入额外 GPIO 与 `wait` 指令。
* 持续吞吐受限于 2.4 GHz WiFi 链路，可使用 `pv weights.2b1t | nc -N <pico-ip> 7878` 实测有效带宽。
