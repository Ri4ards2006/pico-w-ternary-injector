[English](README.md) | 简体中文

# pico-w-ternary-injector

面向 **Tang Nano 9K** 三值加速器的高速无线注入桥接固件。
**Raspberry Pi Pico W** 接入本地 WiFi 后，通过 TCP 接收按 2B1T 格式打包的神经网络权重流，并借助 DMA 与 **PIO 状态机** 以确定性时序输出 **双轨三值信号（dual-rail ternary signals）**（P rail、N rail、strobe）驱动 FPGA。

```
 host (trich-codec)        Pico W (RP2040 + CYW43439)                    Tang Nano 9K
┌──────────────┐  WiFi  ┌─────────┐  ┌──────────┐  DMA  ┌───────────┐ P ┌───────────┐
│ pack 2B1T +  │──TCP──▶│ cyw43 + │─▶│ 4×2 KiB  │──────▶│ PIO1 SM0  │──▶│ 2-FF sync │
│ sync / CRC   │ :7878  │ emb-net │  │ blk queue│       │ out pins,2│ N │ + systolic│
└──────────────┘        └─────────┘  └──────────┘       │ side strb │──▶│   array   │
                                                        └───────────┘ S └───────────┘
```

* 纯 `no_std` Rust 实现，基于 embassy 异步执行器，无堆内存分配
* 核心技术栈：`embassy-rp 0.10`（HAL、PIO、DMA）· `embassy-net 0.9`（smoltcp、DHCPv4）· `cyw43 0.7` + `cyw43-pio 0.10`（WiFi 驱动）· `pio 0.3`（`pio_asm!` 汇编宏）
* 透明透传桥接：固件对 TCP 字节流原样输出，不做二次拆包，帧结构（`0xFFFF` tile sync、帧头、CRC-16）与 `trich-spi-orchestrator` / `trich-codec` 中的 Pi-Zero SPI 链路完全一致

## 2B1T 线缆编码格式

| trit | 比特位 | P rail | N rail |
|:----:|:------:|:------:|:------:|
| 0    | `00`   | 0      | 0      |
| +1   | `01`   | 1      | 0      |
| −1   | `10`   | 0      | 1      |
| rsv  | `11`   | 1      | 1      | ← 仅用于 `0xFFFF` tile sync 同步字

每字节包含 4 个 trit（LSB 优先）；每个小端序 32 位 PIO 字承载 16 个 trit。

## 时序参数

| 参数 | 数值 |
|---|---|
| `clk_sys` | 125 MHz |
| PIO 时钟分频系数 | **5**（整数分频，零抖动） |
| 状态机（SM）时钟 | 25 MHz（40 ns/周期） |
| 每 trit 周期数 | 4 |
| Strobe / trit 速率 | **6.25 MHz / 6.25 MTrit/s**（净载荷 1.5625 MB/s） |
| 上升沿建立 / 保持时间（setup / hold） | 80 ns / 80 ns |

如需调整速率，可直接修改 `src/pio_logic.rs` 中的 `PIO_CLOCK_DIVIDER`；内置的编译期断言会自动校验 FPGA 27 MHz 时钟域下两级触发器（2-FF）同步器的最小时序余量。

## 硬件接线表（Pico W ↔ Tang Nano 9K）

两侧均为 3.3 V LVCMOS 电平，无需电平转换芯片。建议杜邦线长度控制在 10 cm 以内；若走线偏长，可将每根信号线分别与 GND 双绞以抑制串扰。

| 信号 | Pico W GPIO | Pico W 物理引脚 | 方向 | Tang Nano 9K 引脚¹ | `.cst` 约束名 |
|---|---|---|---|---|---|
| P rail (+1) | GP2 | 4 | Pico → FPGA | 25 | `tern_p` |
| N rail (−1) | GP3 | 5 | Pico → FPGA | 26 | `tern_n` |
| Strobe（上升沿采样） | GP4 | 6 | Pico → FPGA | 27 | `tern_strb` |
| GND | GND | 3（或 8） | 共地 | GND | — |

¹ 上述为推荐的空闲 3.3 V 排针引脚，请按你的实际 bitstream 约束调整：

```
IO_LOC "tern_p" 25;    IO_PORT "tern_p"    IO_TYPE=LVCMOS33 PULL_MODE=DOWN;
IO_LOC "tern_n" 26;    IO_PORT "tern_n"    IO_TYPE=LVCMOS33 PULL_MODE=DOWN;
IO_LOC "tern_strb" 27; IO_PORT "tern_strb" IO_TYPE=LVCMOS33 PULL_MODE=DOWN;
```

GP2 与 GP3 **必须保持连续**（对应 PIO `OUT` 引脚的 base 与 base+1）。
GP23 / GP24 / GP25 / GP29 由板载 CYW43439 WiFi 芯片独占，切勿复用。

## 依赖环境与编译烧录

前置条件：Rust ≥ 1.85（支持 `edition = "2024"`）、`thumbv6m-none-eabi` 编译目标、`probe-rs` 以及一支 SWD 调试探针（Raspberry Pi Debug Probe 或刷入 picoprobe 的另一块 Pico）。

```sh
rustup target add thumbv6m-none-eabi
cargo install probe-rs-tools --locked

cp .env.example .env        # 填写 WIFI_SSID / WIFI_PSK（可选 TCP_PORT=7878、AUTH_TOKEN；已加入 .gitignore）
cargo run --release         # 编译固件、经 SWD 烧录并通过 RTT 实时查看 defmt 日志
```

> **国内网络提示**：如果 `rustup` 或 crates.io 下载较慢，可先配置 `RUSTUP_DIST_SERVER` / `RUSTUP_UPDATE_ROOT` 镜像，或在 `~/.cargo/config.toml` 中使用稀疏索引镜像（如 rsproxy 或中科大源）加速依赖拉取。

烧录启动后，DHCP 分配的 IP 地址与监听端口会通过 RTT 日志输出。宿主机推送权重数据时需按 12 字节 `T3IN` v1 帧头封装（`magic[4]`、`version=1`、`flags=0`、`token_len: u16 LE`、`payload_len: u32 LE` ≤ 64 KiB、可选预共享令牌与 2B1T 载荷）：

```sh
python3 -c 'import struct,sys; d=open("weights.2b1t","rb").read(); t=b""; sys.stdout.buffer.write(struct.pack("<4sBBHI",b"T3IN",1,0,len(t),len(d))+t+d)' | nc -N <pico-ip> 7878
```

在开发机上运行纯逻辑单元测试（涵盖 2B1T 线缆模型、PIO 机器码校验与分频数学）：

```sh
cargo test-host
# 在 macOS 或 ARM64 Linux 宿主机上请显式指定本机 target：
cargo test --lib --target "$(rustc -vV | awk '/host:/ {print $2}')"
```

## 目录结构

```
src/lib.rs            宿主机可测核心模块导出（wire、protocol、pio_logic）
src/main.rs           WiFi 连接、DHCP、TCP 服务端、零拷贝块队列与任务编排
src/pio_logic.rs      PIO 汇编程序、时序常量与 ARM 端状态机驱动
src/protocol.rs       TCP 帧格式校验与可选预共享令牌认证（宿主机单测覆盖）
src/wire.rs           2B1T 参考模型与字对齐辅助函数（宿主机单测覆盖）
build.rs              链接脚本注入与编译期 env / .env 配置读取
cyw43-firmware/       CYW43439 固件 / CLM / NVRAM（Infineon 许可协议）
docs/ARCHITECTURE.md  英文版 DMA + PIO 数据流架构文档
```

完整的 DMA + PIO 数据路径与背压机制说明请参阅 [docs/zh-CN/ARCHITECTURE.md](docs/zh-CN/ARCHITECTURE.md)。

## 安全说明（OpSec）

代码仓库中不包含任何 WiFi SSID、密码、令牌、IP 地址或主机名。网络凭据在编译阶段由 `build.rs` 从环境变量或被 `.gitignore` 忽略的 `.env` 文件注入，仅存在于同样被忽略的 `target/` 固件产物中。
TCP 注入端口强制执行 `T3IN` 帧头校验（在输出任何 trit 前拒绝畸形、空载荷、截断或超过 64 KiB 的帧），并支持通过 `AUTH_TOKEN` 编译期配置可选预共享令牌（隔离实验局域网默认留空以保持向后兼容；共享局域网请务必配置密钥）。
