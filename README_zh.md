# 嵌入式调试器 MCP 服务器

[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://rust-lang.org)
[![RMCP](https://img.shields.io/badge/RMCP-0.3.2-blue.svg)](https://github.com/modelcontextprotocol/rust-sdk)
[![License](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)

Embedded Debugger MCP 是一个 Rust 嵌入式调试服务器，可通过 probe-rs（原生）、
OpenOCD 或任意其他 GDB server（走 GDB Remote Serial Protocol）调试。它为 AI
助手提供同一套 MCP 工具——探针发现、目标控制、内存、断点、Flash、RTT，以及面向 AI 的崩溃诊断
——同时也提供小型 CLI 和内置 skill，让用户即使不安装 MCP 客户端也能先用命令行
工作流。

语言版本: [English](README.md) | [中文](README_zh.md)

## 功能

- 同一套 MCP 工具运行在三种可切换后端上（probe-rs 原生 / OpenOCD 走 GDB RSP /
  任意 GDB server 走纯 RSP），在 connect 时选择。已在真实 ESP32-S3（OpenOCD）
  和 STM32H745（纯 GDB）上验证。
- MCP 工具覆盖探针发现、目标连接、核心控制、内存访问、断点、Flash 编程、RTT 通信
  和崩溃诊断（`diagnose_fault`、`unwind_exception`）。
- probe-rs 后端支持 STM32U3（probe-rs 0.32，该系列在 0.31 加入）。`connect`
  使用封装名，例如 `STM32U375CETx`。
- RTT 上可选的 defmt 解码。传入固件 ELF 后，`rtt_read` 返回解码后的日志行。
  见下方「RTT 上的 defmt」。
- CLI 命令覆盖环境检查、配置查看、探针列表、MCP 启动和 skill prompt 输出。
- 内置 Codex / Claude Code 兼容 skill: `skills/embedded-debugger`。
- 发布检查覆盖 rustfmt、clippy、测试、文档、打包和 STM32 demo 构建。

## 架构

```text
MCP client or CLI
        |
        v
embedded-debugger-mcp  (one MCP tool set)
        |
        v
DebugBackend:  probe-rs (native)  |  OpenOCD (GDB RSP)  |  GDB server (plain RSP)
        |
        v
debug probe / openocd / GDB server  ->  target MCU
```

## 要求

- Rust stable 工具链。
- probe-rs 兼容调试探针，例如 ST-Link、J-Link、DAPLink、Black Magic Probe
  或受支持的 FTDI 探针。或者一个已运行、暴露了 GDB 端口的 `openocd`（例如 ESP32
  用 openocd-esp32），以使用 `openocd` 后端；或任意一个已运行的 GDB server
  （OpenOCD、pyOCD、J-Link GDB Server、QEMU、Renode），以使用 `gdb` 后端。
- 目标芯片和可工作的 SWD/JTAG 连线。
- STM32 demo 固件检查需要 nightly Rust 和 `rust-src`。

## 构建

```bash
git clone https://github.com/adancurusul/embedded-debugger-mcp.git
cd embedded-debugger-mcp
cargo build --release
```

二进制位于 `target/release/embedded-debugger-mcp`。

## MCP 模式

显式启动服务器:

```bash
embedded-debugger-mcp serve
```

为了兼容旧配置，不带子命令运行 `embedded-debugger-mcp` 也会通过 stdio
启动 MCP 服务。

使用 MCP 2026-07-28（SEP-2575）的客户端，包括 Google Antigravity 和较新的
Gemini CLI，会在 `initialize` 之前发送 `server/discover`。服务器对该方法以及
其它未实现的方法回复 JSON-RPC `-32601`（method not found），客户端据此完成
旧版握手。

MCP 客户端配置示例:

```json
{
  "mcpServers": {
    "embedded-debugger": {
      "command": "/path/to/embedded-debugger-mcp/target/release/embedded-debugger-mcp",
      "args": ["serve"],
      "env": {
        "RUST_LOG": "info"
      }
    }
  }
}
```

Windows 下请使用 `.exe` 路径和 Windows 路径分隔符。

## CLI 与 Skill 模式

CLI 模式适合在 MCP 客户端配置前做环境检查、自动化和 agent 工作流。

```bash
embedded-debugger-mcp doctor
embedded-debugger-mcp doctor --json
embedded-debugger-mcp probes list
embedded-debugger-mcp probes list --json
embedded-debugger-mcp config generate
embedded-debugger-mcp config validate
embedded-debugger-mcp config show
embedded-debugger-mcp skill print-prompt
embedded-debugger-mcp skill install --target both
```

内置 skill 位于:

```text
skills/embedded-debugger/
```

它是普通 Codex skill，同时通过 `.claude-plugin/plugin.json` 提供 Claude Code
插件加载方式。工作流会先运行 CLI 检查；只有 MCP 客户端可用时，才会使用 MCP
工具做会话型调试操作。

安装到 Codex 和 Claude Code:

```bash
embedded-debugger-mcp skill install --target both
```

可以先预览，也可以用 JSON 做自动化:

```bash
embedded-debugger-mcp skill install --target both --dry-run --json
embedded-debugger-mcp skill install --target both --force --json
```

`--target` 支持 `codex`、`claude` 或 `both`。该命令会把 Codex skill 安装到
`~/.codex/skills/embedded-debugger`，把 Claude Code skill 安装到
`~/.claude/skills/embedded-debugger`，并把可通过 `--plugin-dir` 加载的 Claude
plugin 包安装到 `~/.claude/plugins/local/embedded-debugger-mcp`。已有目录默认不会
覆盖，需要显式传入 `--force`。

Codex 里可以用类似这样的 prompt 触发:

```text
Use $embedded-debugger to inspect my embedded target setup.
```

从已安装的 Claude Code plugin 包加载:

```bash
claude --plugin-dir ~/.claude/plugins/local/embedded-debugger-mcp --print '/embedded-debugger inspect my embedded target setup'
```

对于只支持 skill 目录的环境，也可以直接复制 `skills/embedded-debugger` 到本地
skills 目录。

验证 skill 包:

```bash
python3 .github/scripts/validate_skill.py skills/embedded-debugger
python3 ~/.codex/skills/.system/skill-creator/scripts/quick_validate.py skills/embedded-debugger
claude plugin validate .
embedded-debugger-mcp skill install --target both --home /tmp/embedded-debugger-skill-home --force --json
```

第一个命令验证仓库内 skill 元数据，第二个命令在已安装 Codex skill creator
validator 时验证标准 `SKILL.md` 布局，第三个命令验证 Claude Code 插件 manifest。

## 后端

同一套工具运行在三个可互换的引擎之上，在 `connect` 时选择：

- `backend: "probe-rs"`（默认）——原生 probe-rs，完整支持 flash 与 RTT。
- `backend: "openocd"`（实验性）——通过 GDB Remote Serial Protocol 连接一个已运行
  的 `openocd`（`openocd_address`，默认 `127.0.0.1:3333`），用于 probe-rs 覆盖不佳的
  芯片（如 Xtensa ESP32，走 openocd-esp32）。内存读写与 halt/run/step/reset 已在真实
  ESP32-S3 上验证；flash 与 RTT 暂仅 probe-rs。读寄存器走 openocd 的
  `monitor reg <name>`，由 openocd 按架构解析名称（`pc`、`sp`/`a1`、
  `lr`/`ra`/`a0`）。PC、SP、LR 已在真实 ESP32-S3 上核对。`diagnose_fault` 与
  `unwind_exception` 仍是 Cortex-M 专属，不适用于 Xtensa。启动 openocd 时须加
  `gdb_memory_map disable`，否则它会在 GDB 连接时探 flash 失败并拒绝连接，例如
  `openocd -f board/esp32s3-builtin.cfg -c "gdb_memory_map disable"`。
- `backend: "gdb"`——连接 `openocd_address`（同一个字段，默认 `127.0.0.1:3333`）上
  任意一个已运行的 GDB server，只使用标准的 GDB Remote Serial Protocol 报文。适用于
  不认识 OpenOCD `monitor` 命令的 server（Renode、QEMU、pyOCD、J-Link GDB Server）；
  在 OpenOCD 上，若不希望结果依赖对其文本输出的解析，也可以使用它。flash 与 RTT
  仍仅 probe-rs 支持。详见下方「纯 GDB 后端」。

对 AI 而言它们是同一套工具，只有 `connect` 参数不同。

STM32U3（以及本服务能挂接的其他芯片）由 probe-rs 内置目标库按名称解析。本仓库
使用 probe-rs 0.32，其中包含 0.31 起加入的 STM32U3 系列。`target_chip` 填
probe-rs 的封装名，例如 `STM32U375CETx` 或 `STM32U385RGTx`，与其他 STM32
（如 `STM32F407VGTx`）相同。OpenOCD 后端不内置芯片定义，本仓库也不附带 STM32U3
脚本；只有当你启动的 OpenOCD 进程本身带有对应 target 配置（较新的上游 OpenOCD
提供 `target/stm32u3x.cfg`）时，OpenOCD 路径才能连上 U3。STM32U3 的支持路径是
probe-rs。

### 纯 GDB 后端

行为说明：

- 寄存器编号取自 server 的 target description（`qXfer:features:read`），用 `p`
  读取；server 不支持 `p` 时改用 `g`。没有 target description 时按 ARM 编号处理。
- `run`、`halt`、`step` 分别发送 `c`、中断字节和 `s`。`run` 立即返回；
  `get_status` 报告 `Running`，命中断点会在下一次调用时被识别。
- 目标运行时，内存、寄存器和断点操作会立即报错（提示先 halt），而不是一直阻塞。
- 空回复（不支持该报文）或错误回复一律报告为错误，绝不当作成功。
- `disconnect` 会清除本会话设置的断点，并让目标继续运行。若设置
  `halt_after_connect: false`，连接后会立即恢复运行（GDB server 在调试器接入时会
  halt 目标）。
- `reset` 没有标准报文。它发送 server 自己的 `monitor reset halt`（OpenOCD、
  pyOCD），检查回复，并确认目标随后报告已 halt。不支持该命令的 server（Renode、QEMU）
  会返回错误，正在运行的目标保持运行。
- `connect` 仍要求填写 `probe_selector` 和 `target_chip`，但在这里只作标签；
  连接到哪个核由 GDB server 决定。

已在 Renode 1.16、QEMU 7.2（`netduinoplus2`）上以及通过 OpenOCD 0.12 在真实
STM32H745（两个核）上验证。pyOCD 使用同样的协议，但尚未实测。

OpenOCD（每个核一个 GDB 端口；要调试 STM32H745 的第二个核，在 target 配置之前加
`-c "set DUAL_CORE 1"`，并连接 3334 端口）：

```bash
openocd -f interface/stlink-dap.cfg -f target/stm32h7x.cfg
```

```json
{"probe_selector": "auto", "target_chip": "STM32H745", "backend": "gdb", "openocd_address": "127.0.0.1:3333"}
```

在 STM32H745 上使用 OpenOCD 的默认设置即可。任何 GDB 客户端连接时 OpenOCD 都会
探测 flash，探测失败就拒绝连接；因此在探测会失败的目标上（见上面的 ESP32 说明），
本后端同样需要用 `gdb_memory_map disable` 启动 OpenOCD。

Renode，在其 monitor 中执行：

```text
include @scripts/single-node/stm32f4_discovery.resc
machine StartGdbServer 3333
start
```

然后按上面的方式连接，`openocd_address` 填 `127.0.0.1:3333`。Renode 没有
`monitor reset halt`，因此 `reset` 在这里会报错。停在 `wfi` 的核在中断到来之前，
`step` 不会执行任何指令。

QEMU（`-s` 在 1234 端口开启 GDB server，`-S` 让 CPU 保持停止，直到调试器让它继续）：

```bash
qemu-system-arm -M netduinoplus2 -nographic -kernel firmware.elf -s -S
```

连接时 `openocd_address` 填 `127.0.0.1:1234`。STM32F4 的 ELF 即可，
例如 Renode 的 `stm32f4_discovery.resc` 加载的 Contiki 演示程序。

不想先配置 MCP 客户端时，可以直接用 smoke 示例试一个 server。它会 halt、读寄存器
和内存、单步、运行、再次 halt，最后 detach，全程不写入任何内容：

```bash
cargo run --release --example gdb_smoke -- 127.0.0.1:3333 0x20000000
```

限制：

- 仅支持 all-stop：每个连接一个核，不支持 non-stop 模式，也不感知线程或 RTOS。
  多核目标请每个 GDB 端口各开一个会话。
- 仅支持硬件断点（`Z1`）；在真实硬件上数量受内核限制。不支持软件断点和观察点。
- 不支持 flash 擦除、烧录和 RTT；请使用 probe-rs 后端或你自己的烧录工具。
- `diagnose_fault` 与 `unwind_exception` 的行为与 `openocd` 后端相同：仅适用于
  Cortex-M，`unwind_exception` 映射的是异常栈帧，而不是完整的 DWARF 调用栈。

## MCP 工具集

探针管理:

| 工具 | 用途 |
|------|------|
| `list_probes` | 发现连接的调试探针。 |
| `connect` | 为目标芯片打开探针会话。 |
| `probe_info` | 查看活动会话信息。 |

目标控制:

| 工具 | 用途 |
|------|------|
| `halt` | 暂停核心执行。 |
| `run` | 恢复执行。 |
| `reset` | 复位核心。当前服务器只接受已实现的硬件风格复位路径。 |
| `step` | 单步执行一条指令。 |
| `get_status` | 读取核心和会话状态。 |
| `disconnect` | 断开会话并清理资源。 |

内存与断点:

| 工具 | 用途 |
|------|------|
| `read_memory` | 在配置的大小和范围限制内读取目标内存。 |
| `write_memory` | 在配置允许时写入目标内存。 |
| `set_breakpoint` | 设置硬件断点。 |
| `clear_breakpoint` | 清除硬件断点。 |

诊断:

| 工具 | 用途 |
|------|------|
| `diagnose_fault` | 一次调用读取 Cortex-M SCB 故障寄存器（CFSR/HFSR/MMFAR/BFAR/SHCSR/CPUID）及 PC/SP/LR，返回含已置位故障标志的紧凑结构化证据。只给原始证据、不下根因结论。请先 halt 目标。 |
| `unwind_exception` | 崩溃后回溯栈并把每帧映射到源码行。probe-rs 后端用 probe-rs 自带回溯器给出完整 DWARF 调用栈（每帧函数名+file:line）；OpenOCD 后端读取 Cortex-M 异常栈帧，把出错 PC/调用者 LR 映射到源码行，`gdb` 后端相同。需 `elf_path` 指向带调试信息(`.debug_line`)的固件。 |

Flash:

| 工具 | 用途 |
|------|------|
| `flash_erase` | 在擦除权限开启时擦除 Flash。`sectors` 按地址范围擦除，probe-rs 会擦除完整落在该范围内的每个扇区。 |
| `flash_program` | 通过 probe-rs Flash 算法烧录 ELF、HEX 或 BIN。 |
| `flash_verify` | 将原始期望数据与目标 Flash 内容比较。 |
| `run_firmware` | 擦除、烧录、复位/运行，并可选择连接 RTT。 |

RTT:

| 工具 | 用途 |
|------|------|
| `rtt_attach` | 连接 SEGGER RTT 控制块。可选 `elf_path` 从固件 ELF 加载 defmt 表；`defmt` 可强制开启或关闭解码。 |
| `rtt_detach` | 断开 RTT。 |
| `rtt_channels` | 列出发现的 RTT 通道。 |
| `rtt_read` | 从上行通道读取，并遵守最大字节数和超时限制。已加载 defmt 表时解码日志帧，否则仍为纯文本。 |
| `rtt_write` | 向下行通道写入。 |

## RTT 上的 defmt

使用 [defmt](https://defmt.ferrous-systems.com/) 的固件把压缩帧写到 RTT 上行通道，
并把格式字符串放在 ELF 的 `.defmt` 段里。解码方式：

- 在 `rtt_attach` 或 `rtt_read` 上传入指向该 ELF 的 `elf_path`。
- `run_firmware` 在开启 RTT 时会加载同一份 ELF，之后的 `rtt_read` 直接解码。
- `rtt_read` 返回解码后的日志行。跨多次读取拆开的帧会在后续读取里补齐。

不传 `elf_path`、把 `defmt` 设为 `false`，或指向没有 `.defmt` 段的 ELF，读到的仍是纯文本。

最小示例固件在 `examples/defmt_rtt`。它只做 `cargo check`（不需要探针）。内存布局
按 STM32F4 一类芯片给出，烧录前请按实际芯片改 `memory.x` 和芯片名。

```bash
cd examples/defmt_rtt
rustup target add thumbv7em-none-eabi
cargo check --locked
```

固件烧录并运行后，对 `rtt_attach` 传入该 ELF 的 `elf_path`，或用同一份 ELF 调用
开启了 RTT 的 `run_firmware`，再 `rtt_read`。详见
[examples/defmt_rtt/README.md](examples/defmt_rtt/README.md)。

## 崩溃诊断

芯片崩溃后，先 halt，再让模型基于证据推理：

1. `halt`，然后 `diagnose_fault`——一次调用读取 Cortex-M SCB 故障寄存器
   （CFSR/HFSR/MMFAR/BFAR/SHCSR/CPUID）及 PC/SP/LR，返回含已置位故障标志的紧凑
   结构化证据；只给证据、不下根因结论。
2. `unwind_exception`（带 `elf_path`）——把崩溃映射到源码行。probe-rs 后端给出
   完整 DWARF 调用栈（每帧函数名 + `file:line`）；OpenOCD 后端读取异常栈帧并映射
   出错 PC / 调用者 LR。

两者都是 Cortex-M 专属（SCB 寄存器、ARM 异常帧），不适用于 Xtensa（ESP32）。源码
映射需要固件带调试信息（`.debug_line`）。

## 安全说明

- 除非启用 `security.allow_flash_erase` 或 `flash.allow_erase`，否则 Flash
  擦除会被拒绝。
- 除非启用 `security.allow_memory_write`（或启动服务时加 `--allow-memory-write`），
  否则内存写入（`write_memory`）会被拒绝。
- 可选内存范围限制使用配置中的目标 memory region。
- 固件文件路径会做 canonicalize；如果配置了 `security.allowed_file_paths`，
  还会检查路径是否在允许目录内，并检查文件大小限制。
- `flash_erase` 的类型 `sectors` 按地址范围擦除（传入 `address` 和 `size`）。
  probe-rs 会擦除完整落在该范围内的每个扇区。未开启 `security.allow_flash_erase`
  或 `flash.allow_erase` 时，该调用仍会被拒绝。
- `flash_verify` 做原始数据比较。文件方式验证请使用原始 BIN 文件或十六进制数据。

生成起始配置:

```bash
embedded-debugger-mcp config generate > embedded-debugger.toml
embedded-debugger-mcp --config embedded-debugger.toml config validate
```

## STM32 Demo

STM32 RTT demo 位于 `examples/STM32_demo`。

```bash
cd examples/STM32_demo
CARGO_TARGET_DIR=/tmp/embedded-debugger-mcp-stm32-target cargo +nightly check --locked
```

该 demo 展示多通道 RTT 通信，主要用于硬件验证。详见
[examples/STM32_demo/README.md](examples/STM32_demo/README.md)。

## 发布检查

发布前运行:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked --all-features --no-deps
cargo package --locked
python3 .github/scripts/validate_skill.py skills/embedded-debugger
claude plugin validate .
embedded-debugger-mcp skill install --target both --home /tmp/embedded-debugger-skill-home --force --json
(cd examples/STM32_demo && CARGO_TARGET_DIR=/tmp/embedded-debugger-mcp-stm32-target cargo +nightly check --locked)
rustup target add thumbv7em-none-eabi
(cd examples/defmt_rtt && cargo check --locked)
```

## 致谢

- [probe-rs](https://probe.rs/) 提供嵌入式调试探针支持。
- [rmcp](https://github.com/modelcontextprotocol/rust-sdk) 提供 Rust MCP SDK。
- [tokio](https://tokio.rs/) 提供异步运行时。

## 许可证

本项目采用 MIT 许可证。详见 [LICENSE](LICENSE)。
