//! Generic GDB server engine via plain GDB Remote Serial Protocol.
//!
//! Works with any GDB server (OpenOCD, pyOCD, J-Link GDB Server, QEMU, Renode)
//! because it uses only standard packets and no `monitor` commands:
//!
//! - registers: `p<n>` (or `g` when `p` is unsupported), numbered from the
//!   server's target description (`qXfer:features:read`); without one, the ARM
//!   numbering (r13 = SP, r14 = LR, r15 = PC) is assumed
//! - run / halt / step: `c`, the interrupt byte 0x03 and `s`; `c` does not
//!   wait, so the backend tracks the run state and picks up the stop reply
//!   (a breakpoint hit) on the next call
//! - while the target runs, memory, register and breakpoint access is refused
//!   with a clear error instead of blocking (an all-stop server ignores other
//!   packets until the target stops)
//! - an empty reply (the server does not support a packet) is an error, never
//!   a silent success
//!
//! Reset has no standard packet. It goes through the server's own command
//! `monitor reset halt` (OpenOCD, pyOCD); the reply is checked, so a server
//! that does not know it (Renode, QEMU) gives an error, not a false success.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;

use super::openocd_backend::role_register_names;
use super::rsp::{decode_hex, encode_hex, RspClient};
use super::{BackendKind, CoreRegId, CoreSnapshot, CoreState, DebugBackend};
use crate::error::{DebugError, Result};

/// How long a command may take before the server counts as unresponsive.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the target may take to stop after an interrupt or a step.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to look for a second stop reply after a halt (an interrupt that
/// crossed a breakpoint hit can produce two).
const DRAIN_WAIT: Duration = Duration::from_millis(50);
/// How long to wait for a stop reply some servers (Renode) send unasked when
/// a debugger connects.
const GREETING_WAIT: Duration = Duration::from_millis(200);

/// One register of the target description.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RegDesc {
    name: String,
    regnum: u32,
    bitsize: u32,
}

pub struct GdbBackend {
    rsp: RspClient,
    address: String,
    running: bool,
    last_stop: Option<String>,
    regs: Option<Vec<RegDesc>>,
    use_g_packet: bool,
    breakpoints: BTreeSet<u64>,
}

impl GdbBackend {
    /// Connect and learn the target's state. GDB servers halt the target when
    /// a debugger attaches, so a fresh session starts halted.
    pub async fn connect(address: &str) -> Result<Self> {
        let rsp = RspClient::connect(address).await?;
        let mut backend = Self {
            rsp,
            address: address.to_string(),
            running: false,
            last_stop: None,
            regs: None,
            use_g_packet: false,
            breakpoints: BTreeSet::new(),
        };
        // Take an unasked stop reply first, so it is not read as the answer to '?'.
        if let Some(pkt) = backend.rsp.poll_packet(GREETING_WAIT).await? {
            backend.note_async_packet(pkt);
        }
        // Announce hwbreak/swbreak stop reasons; use no-ack mode when offered.
        let features = backend.command("qSupported:swbreak+;hwbreak+").await?;
        if features.split(';').any(|f| f == "QStartNoAckMode+") {
            backend.rsp.start_no_ack().await?;
        }
        let reply = backend.command("?").await?;
        if is_stop_reply(&reply) {
            backend.last_stop = Some(reply);
        }
        Ok(backend)
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    async fn command(&mut self, payload: &str) -> Result<String> {
        self.rsp.command_timeout(payload, COMMAND_TIMEOUT).await
    }

    /// Pick up a stop reply the server sent while the target was running.
    async fn poll_stop(&mut self) -> Result<()> {
        while self.running {
            match self.rsp.poll_packet(Duration::ZERO).await? {
                Some(pkt) => self.note_async_packet(pkt),
                None => break,
            }
        }
        Ok(())
    }

    /// Wait up to `wait` for the stop reply that ends a run or a step.
    async fn wait_stop(&mut self, wait: Duration, what: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.rsp.poll_packet(left).await? {
                Some(pkt) if is_stop_reply(&pkt) || is_exit_reply(&pkt) => {
                    self.running = false;
                    self.last_stop = Some(pkt);
                    return Ok(());
                }
                Some(pkt) if pkt.starts_with('E') => {
                    return Err(DebugError::InternalError(format!(
                        "GDB server refused {}: {}",
                        what, pkt
                    )))
                }
                Some(_) => continue, // console output ('O...') while running
                None => {
                    return Err(DebugError::InternalError(format!(
                        "target did not stop within {} ms after {}",
                        wait.as_millis(),
                        what
                    )))
                }
            }
        }
    }

    fn note_async_packet(&mut self, pkt: String) {
        if is_stop_reply(&pkt) || is_exit_reply(&pkt) {
            self.running = false;
            self.last_stop = Some(pkt);
        }
    }

    /// Refuse an operation that needs a halted target, instead of sending a
    /// packet that an all-stop server would not answer.
    async fn ensure_halted(&mut self, what: &str) -> Result<()> {
        self.poll_stop().await?;
        if self.running {
            return Err(DebugError::InternalError(format!(
                "cannot {} while the target is running; halt it first",
                what
            )));
        }
        Ok(())
    }

    async fn registers(&mut self) -> Result<Vec<RegDesc>> {
        if let Some(regs) = &self.regs {
            return Ok(regs.clone());
        }
        let regs = match self.read_target_description().await? {
            Some(xml) => parse_registers(&xml),
            None => Vec::new(),
        };
        let regs = if regs.is_empty() {
            arm_fallback_registers()
        } else {
            regs
        };
        self.regs = Some(regs.clone());
        Ok(regs)
    }

    /// The target description with its `xi:include`s inlined, or `None` when
    /// the server does not offer one.
    async fn read_target_description(&mut self) -> Result<Option<String>> {
        let Some(mut xml) = self.read_xfer_features("target.xml").await? else {
            return Ok(None);
        };
        for _ in 0..8 {
            let Some((start, end, href)) = find_include(&xml) else {
                break;
            };
            let part = self.read_xfer_features(&href).await?.unwrap_or_default();
            xml.replace_range(start..end, &part);
        }
        Ok(Some(xml))
    }

    async fn read_xfer_features(&mut self, annex: &str) -> Result<Option<String>> {
        let mut out = String::new();
        loop {
            let reply = self
                .command(&format!(
                    "qXfer:features:read:{}:{:x},{:x}",
                    annex,
                    out.len(),
                    0xfff
                ))
                .await?;
            if reply.is_empty() || reply.starts_with('E') {
                return Ok(None);
            }
            let (more, data) = reply.split_at(1);
            out.push_str(data);
            match more {
                "m" if !data.is_empty() => continue,
                _ => return Ok(Some(out)),
            }
        }
    }

    async fn read_register(&mut self, reg: &RegDesc, all: &[RegDesc]) -> Result<u32> {
        if !self.use_g_packet {
            let reply = self.command(&format!("p{:x}", reg.regnum)).await?;
            if reply.is_empty() {
                self.use_g_packet = true; // server has no 'p': use 'g' from now on
            } else if reply.starts_with('E') {
                return Err(DebugError::InternalError(format!(
                    "GDB server refused to read register {}: {}",
                    reg.name, reply
                )));
            } else {
                return le_u32(&reply);
            }
        }
        let reply = self.command("g").await?;
        if reply.is_empty() || reply.starts_with('E') {
            return Err(DebugError::InternalError(format!(
                "GDB server did not return the registers ('g'): {:?}",
                reply
            )));
        }
        let offset: usize = all
            .iter()
            .filter(|r| r.regnum < reg.regnum)
            .map(|r| (r.bitsize as usize).div_ceil(8) * 2)
            .sum();
        let len = (reg.bitsize as usize).div_ceil(8) * 2;
        let hex = reply.get(offset..offset + len).ok_or_else(|| {
            DebugError::InternalError(format!(
                "'g' reply too short for register {} ({} hex digits)",
                reg.name,
                reply.len()
            ))
        })?;
        le_u32(hex)
    }

    async fn single_step(&mut self) -> Result<()> {
        self.rsp.send_packet("s").await?;
        self.running = true;
        self.wait_stop(STOP_TIMEOUT, "step").await
    }

    /// Move off a breakpoint the core sits on, as a debugger does before it
    /// steps or continues: servers such as OpenOCD step without regard to
    /// breakpoints, so the core would stop at the same one again. Returns
    /// whether it stepped.
    async fn step_off_breakpoint(&mut self) -> Result<bool> {
        if self.breakpoints.is_empty() {
            return Ok(false);
        }
        let pc = u64::from(self.core_reg(CoreRegId::Pc).await?);
        if !self.breakpoints.contains(&pc) {
            return Ok(false);
        }
        self.expect_ok(&format!("z1,{:x},2", pc), "hardware breakpoints")
            .await?;
        let stepped = self.single_step().await;
        let restored = self
            .expect_ok(&format!("Z1,{:x},2", pc), "hardware breakpoints")
            .await;
        stepped?;
        restored?;
        Ok(true)
    }

    /// Run one of the server's own commands (`qRcmd`, GDB's `monitor`). An
    /// error, an empty reply (no `qRcmd`) or output saying the command is
    /// unknown is an error; otherwise the command's output is returned.
    async fn monitor(&mut self, cmd: &str) -> Result<String> {
        self.rsp
            .send_packet(&format!("qRcmd,{}", encode_hex(cmd.as_bytes())))
            .await?;
        let mut out = String::new();
        loop {
            let pkt = tokio::time::timeout(COMMAND_TIMEOUT, self.rsp.recv_packet())
                .await
                .map_err(|_| DebugError::OperationTimeout)??;
            if pkt == "OK" {
                break;
            }
            if pkt.is_empty() {
                return Err(DebugError::InternalError(format!(
                    "the server has no 'monitor' commands (qRcmd), so '{}' is not available",
                    cmd
                )));
            }
            if is_error_reply(&pkt) {
                return Err(DebugError::InternalError(format!(
                    "the server refused 'monitor {}': {} {}",
                    cmd,
                    pkt,
                    out.trim()
                )));
            }
            if let Some(rest) = pkt.strip_prefix('O') {
                if let Ok(bytes) = decode_hex(rest) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
                continue; // console output; a bare 'O' is a keep-alive
            }
            // OpenOCD sends a command's output as one hex packet without 'OK'.
            let bytes = decode_hex(&pkt).map_err(|_| {
                DebugError::InternalError(format!(
                    "unexpected reply to 'monitor {}': {:?}",
                    cmd, pkt
                ))
            })?;
            out.push_str(&String::from_utf8_lossy(&bytes));
            break;
        }
        let lower = out.to_lowercase();
        if [
            "invalid command",
            "unknown command",
            "not supported",
            "error",
        ]
        .iter()
        .any(|s| lower.contains(s))
        {
            return Err(DebugError::InternalError(format!(
                "the server did not run 'monitor {}': {}",
                cmd,
                out.trim()
            )));
        }
        Ok(out)
    }

    async fn expect_ok(&mut self, payload: &str, what: &str) -> Result<()> {
        let reply = self.command(payload).await?;
        match reply.as_str() {
            "OK" => Ok(()),
            "" => Err(DebugError::InternalError(format!(
                "GDB server does not support {} (packet {:?})",
                what,
                payload.split(':').next().unwrap_or(payload)
            ))),
            _ => Err(DebugError::InternalError(format!(
                "GDB server refused {}: {}",
                what, reply
            ))),
        }
    }
}

#[async_trait]
impl DebugBackend for GdbBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Gdb
    }

    async fn read_bytes(&mut self, address: u64, len: usize) -> Result<Vec<u8>> {
        self.ensure_halted("read memory").await?;
        let reply = self.command(&format!("m{:x},{:x}", address, len)).await?;
        if reply.is_empty() || reply.starts_with('E') {
            return Err(DebugError::MemoryAccessFailed(format!(
                "read 0x{:08X} ({} bytes): {:?}",
                address, len, reply
            )));
        }
        decode_hex(&reply)
    }

    async fn write_bytes(&mut self, address: u64, data: &[u8]) -> Result<()> {
        self.ensure_halted("write memory").await?;
        let payload = format!("M{:x},{:x}:{}", address, data.len(), encode_hex(data));
        self.expect_ok(&payload, "memory write").await
    }

    async fn halt(&mut self) -> Result<()> {
        self.poll_stop().await?;
        if !self.running {
            return Ok(());
        }
        self.rsp.send_break().await?;
        self.wait_stop(STOP_TIMEOUT, "halt").await?;
        // A breakpoint hit that crossed the interrupt leaves a second reply.
        if let Some(pkt) = self.rsp.poll_packet(DRAIN_WAIT).await? {
            self.note_async_packet(pkt);
        }
        Ok(())
    }

    async fn run(&mut self) -> Result<()> {
        self.poll_stop().await?;
        if self.running {
            return Ok(());
        }
        self.step_off_breakpoint().await?;
        self.rsp.send_packet("c").await?;
        self.running = true;
        self.last_stop = None;
        Ok(())
    }

    async fn step(&mut self) -> Result<()> {
        self.ensure_halted("step").await?;
        if self.step_off_breakpoint().await? {
            return Ok(());
        }
        self.single_step().await
    }

    async fn reset(&mut self, halt_after: bool) -> Result<()> {
        self.poll_stop().await?;
        let was_running = self.running;
        self.halt().await?;
        if let Err(e) = self.monitor("reset halt").await {
            if was_running {
                self.run().await?; // leave the target as it was
            }
            return Err(DebugError::InternalError(format!(
                "reset failed: the GDB protocol has no standard reset, and the server's \
                 'monitor reset halt' (OpenOCD, pyOCD) did not work: {}",
                e
            )));
        }
        let reply = self.command("?").await?;
        if !is_stop_reply(&reply) {
            return Err(DebugError::InternalError(format!(
                "after 'monitor reset halt' the server does not report a halted target: {:?}",
                reply
            )));
        }
        self.running = false;
        self.last_stop = Some(reply);
        if !halt_after {
            self.run().await?;
        }
        Ok(())
    }

    async fn core_reg(&mut self, reg: CoreRegId) -> Result<u32> {
        self.ensure_halted("read registers").await?;
        let regs = self.registers().await?;
        let names = role_register_names(reg);
        let desc = names
            .iter()
            .find_map(|n| regs.iter().find(|r| r.name.eq_ignore_ascii_case(n)))
            .cloned()
            .ok_or_else(|| {
                DebugError::InternalError(format!(
                    "the target description has no register {:?} (looked for {:?})",
                    reg, names
                ))
            })?;
        self.read_register(&desc, &regs).await
    }

    async fn status(&mut self) -> Result<CoreState> {
        self.poll_stop().await?;
        Ok(if self.running {
            CoreState::Running
        } else {
            CoreState::Halted
        })
    }

    async fn set_hw_breakpoint(&mut self, address: u64) -> Result<()> {
        self.ensure_halted("set a breakpoint").await?;
        self.expect_ok(&format!("Z1,{:x},2", address), "hardware breakpoints")
            .await?;
        self.breakpoints.insert(address);
        Ok(())
    }

    async fn clear_hw_breakpoint(&mut self, address: u64) -> Result<()> {
        self.ensure_halted("clear a breakpoint").await?;
        self.expect_ok(&format!("z1,{:x},2", address), "hardware breakpoints")
            .await?;
        self.breakpoints.remove(&address);
        Ok(())
    }

    async fn snapshot(&mut self) -> Result<CoreSnapshot> {
        let state = self.status().await?;
        let (pc, sp) = if state == CoreState::Halted {
            (
                self.core_reg(CoreRegId::Pc).await?,
                self.core_reg(CoreRegId::Sp).await?,
            )
        } else {
            (0, 0)
        };
        Ok(CoreSnapshot {
            pc,
            sp,
            state,
            halt_reason: self.last_stop.as_deref().map(describe_stop),
        })
    }

    /// Leave the target as a debugger's detach does: our breakpoints removed
    /// and the target running.
    async fn detach(&mut self) -> Result<()> {
        self.halt().await?;
        for address in std::mem::take(&mut self.breakpoints) {
            let _ = self.command(&format!("z1,{:x},2", address)).await;
        }
        self.run().await
    }
}

/// "E01", or Renode's "E9999". Command output comes as lowercase hex.
fn is_error_reply(pkt: &str) -> bool {
    pkt.len() > 1 && pkt.starts_with('E') && pkt[1..].chars().all(|c| c.is_ascii_digit())
}

fn is_stop_reply(pkt: &str) -> bool {
    pkt.len() >= 3 && (pkt.starts_with('T') || pkt.starts_with('S'))
}

fn is_exit_reply(pkt: &str) -> bool {
    pkt.len() >= 3 && (pkt.starts_with('W') || pkt.starts_with('X'))
}

/// "T05hwbreak:;thread:1;" -> "SIGTRAP (hardware breakpoint)".
fn describe_stop(pkt: &str) -> String {
    let signal = u8::from_str_radix(pkt.get(1..3).unwrap_or(""), 16).ok();
    let name = match signal {
        Some(2) => "SIGINT (interrupted)".to_string(),
        Some(5) => "SIGTRAP".to_string(),
        Some(11) => "SIGSEGV".to_string(),
        Some(n) => format!("signal {}", n),
        None => pkt.to_string(),
    };
    if pkt.starts_with('W') || pkt.starts_with('X') {
        return format!("target exited ({})", pkt);
    }
    let reason = pkt.get(3..).unwrap_or("").split(';').find_map(|kv| {
        match kv.split(':').next().unwrap_or("") {
            "hwbreak" => Some("hardware breakpoint"),
            "swbreak" => Some("software breakpoint"),
            "watch" | "rwatch" | "awatch" => Some("watchpoint"),
            _ => None,
        }
    });
    match reason {
        Some(r) => format!("{} ({})", name, r),
        None => name,
    }
}

/// A register value in target (little-endian) byte order, low 32 bits.
fn le_u32(hex: &str) -> Result<u32> {
    let bytes = decode_hex(hex)?;
    let mut word = [0u8; 4];
    for (i, b) in bytes.iter().take(4).enumerate() {
        word[i] = *b;
    }
    Ok(u32::from_le_bytes(word))
}

/// Registers of a target description, numbered as GDB numbers them: by
/// `regnum` when given, otherwise one after the previous register.
fn parse_registers(xml: &str) -> Vec<RegDesc> {
    let mut regs = Vec::new();
    let mut next = 0u32;
    let mut rest = xml;
    while let Some(pos) = rest.find("<reg ") {
        let tag_end = rest[pos..].find('>').map_or(rest.len(), |e| pos + e);
        let tag = &rest[pos..tag_end];
        if let Some(name) = xml_attr(tag, "name") {
            let regnum = xml_attr(tag, "regnum")
                .and_then(|v| v.parse().ok())
                .unwrap_or(next);
            let bitsize = xml_attr(tag, "bitsize")
                .and_then(|v| v.parse().ok())
                .unwrap_or(32);
            regs.push(RegDesc {
                name,
                regnum,
                bitsize,
            });
            next = regnum + 1;
        }
        rest = &rest[tag_end..];
    }
    regs
}

/// ARM numbering, for servers without a target description.
fn arm_fallback_registers() -> Vec<RegDesc> {
    (0..16)
        .map(|n| RegDesc {
            name: match n {
                13 => "sp".to_string(),
                14 => "lr".to_string(),
                15 => "pc".to_string(),
                _ => format!("r{}", n),
            },
            regnum: n,
            bitsize: 32,
        })
        .collect()
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let key = format!(" {}={}", name, quote);
        if let Some(start) = tag.find(&key) {
            let value = &tag[start + key.len()..];
            return value.find(quote).map(|end| value[..end].to_string());
        }
    }
    None
}

/// The first `<xi:include href="..."/>`: its byte range and its href.
fn find_include(xml: &str) -> Option<(usize, usize, String)> {
    let start = xml.find("<xi:include")?;
    let end = start + xml[start..].find('>')? + 1;
    let href = xml_attr(&xml[start..end], "href")?;
    Some((start, end, href))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::{sleep, timeout};

    const TARGET_XML: &str = r#"<?xml version="1.0"?>
<target version="1.0"><architecture>arm</architecture>
<xi:include href="arm-m-profile.xml"/></target>"#;

    const ARM_M_XML: &str = r#"<feature name="org.gnu.gdb.arm.m-profile">
<reg name="r0" bitsize="32"/><reg name="r1" bitsize="32"/><reg name="r2" bitsize="32"/>
<reg name="r3" bitsize="32"/><reg name="r4" bitsize="32"/><reg name="r5" bitsize="32"/>
<reg name="r6" bitsize="32"/><reg name="r7" bitsize="32"/><reg name="r8" bitsize="32"/>
<reg name="r9" bitsize="32"/><reg name="r10" bitsize="32"/><reg name="r11" bitsize="32"/>
<reg name="r12" bitsize="32"/><reg name="sp" bitsize="32" type="data_ptr"/>
<reg name="lr" bitsize="32"/><reg name="pc" bitsize="32" type="code_ptr"/>
<reg name="xpsr" bitsize="32" regnum="25"/></feature>"#;

    const R0: u32 = 0x2000_6C54;
    const SP: u32 = 0x2000_1000;
    const PC: u32 = 0x0800_0100;
    const RESET_PC: u32 = 0x0800_0400;

    /// What the fake GDB server does, and what it saw.
    #[derive(Default)]
    struct Stub {
        no_p_packet: bool,
        no_z1_packet: bool,
        /// After `c`, stop as if at a breakpoint after this many ms.
        stop_after_ms: Option<u64>,
        /// Announce the halt with a stop reply on connect, as Renode does.
        greet_with_stop: bool,
        /// While running, send keep-alive packets and wait for their ack, as
        /// OpenOCD does (it blocks until the `+` arrives).
        keep_alive: bool,
        /// Do not offer QStartNoAckMode.
        no_ack_unsupported: bool,
        /// Answer 'monitor reset halt' like a server that does not know it.
        no_reset: bool,
        packets: Vec<String>,
    }

    fn frame(payload: &str) -> Vec<u8> {
        let sum = payload.bytes().fold(0u8, |a, b| a.wrapping_add(b));
        format!("${}#{:02x}", payload, sum).into_bytes()
    }

    fn hex_le(v: u32) -> String {
        v.to_le_bytes()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect()
    }

    fn register_value(n: u32) -> u32 {
        match n {
            0 => R0,
            13 => SP,
            14 => 0x0800_0201,
            15 => PC,
            _ => n,
        }
    }

    fn xfer(doc: &str, args: &str) -> String {
        let (off, len) = args.split_once(',').unwrap();
        let off = usize::from_str_radix(off, 16).unwrap();
        let len = usize::from_str_radix(len, 16).unwrap();
        let end = (off + len).min(doc.len());
        let more = if end < doc.len() { "m" } else { "l" };
        format!("{}{}", more, &doc[off.min(doc.len())..end])
    }

    /// An all-stop GDB server: while the target runs it answers nothing but
    /// the interrupt byte, like OpenOCD or Renode.
    async fn fake_gdb_server(listener: TcpListener, stub: Arc<Mutex<Stub>>) {
        let (mut sock, _) = listener.accept().await.unwrap();
        if stub.lock().unwrap().greet_with_stop {
            sock.write_all(&frame("S05")).await.unwrap();
        }
        let mut running = false;
        let mut ack = true;
        let mut pc = PC;
        let mut bps = std::collections::HashSet::new();
        let mut stop_at: Option<tokio::time::Instant> = None;
        let keep_alive = stub.lock().unwrap().keep_alive;
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            let byte = tokio::select! {
                b = sock.read_u8() => match b { Ok(b) => b, Err(_) => return },
                _ = tick.tick(), if running && keep_alive => {
                    sock.write_all(&frame("O")).await.unwrap();
                    if ack {
                        // Like OpenOCD: nothing else happens until the ack.
                        loop {
                            match sock.read_u8().await {
                                Ok(b'+') => break,
                                Ok(_) => continue,
                                Err(_) => return,
                            }
                        }
                    }
                    continue;
                }
                _ = async { tokio::time::sleep_until(stop_at.unwrap()).await }, if stop_at.is_some() => {
                    stop_at = None;
                    running = false;
                    sock.write_all(&frame("T05hwbreak:;")).await.unwrap();
                    continue;
                }
            };
            if byte == 0x03 {
                if running {
                    running = false;
                    stop_at = None;
                    sock.write_all(&frame("T02")).await.unwrap();
                }
                continue;
            }
            if byte != b'$' {
                continue; // acks
            }
            let mut data = Vec::new();
            loop {
                let b = sock.read_u8().await.unwrap();
                if b == b'#' {
                    break;
                }
                data.push(b);
            }
            let mut cks = [0u8; 2];
            sock.read_exact(&mut cks).await.unwrap();
            if ack {
                sock.write_all(b"+").await.unwrap();
            }
            let pkt = String::from_utf8(data).unwrap();
            let (no_p, no_z1, stop_after, no_noack, no_reset) = {
                let mut s = stub.lock().unwrap();
                s.packets.push(pkt.clone());
                (
                    s.no_p_packet,
                    s.no_z1_packet,
                    s.stop_after_ms,
                    s.no_ack_unsupported,
                    s.no_reset,
                )
            };
            if running {
                continue; // an all-stop server does not answer while running
            }
            let reply = if pkt.starts_with("qSupported") {
                if no_noack {
                    "PacketSize=4000;qXfer:features:read+".to_string()
                } else {
                    "PacketSize=4000;qXfer:features:read+;QStartNoAckMode+".to_string()
                }
            } else if pkt == "QStartNoAckMode" && !no_noack {
                sock.write_all(&frame("OK")).await.unwrap();
                // The OK is still acked; then both sides stop acking.
                loop {
                    match sock.read_u8().await {
                        Ok(b'+') => break,
                        Ok(_) => continue,
                        Err(_) => return,
                    }
                }
                ack = false;
                continue;
            } else if let Some(hexcmd) = pkt.strip_prefix("qRcmd,") {
                let cmd = String::from_utf8(decode_hex(hexcmd).unwrap()).unwrap();
                if cmd == "reset halt" && !no_reset {
                    pc = RESET_PC;
                    let line = encode_hex(b"[cpu0] halted due to debug-request\n");
                    sock.write_all(&frame(&format!("O{}", line))).await.unwrap();
                    "OK".to_string()
                } else {
                    encode_hex(format!("invalid command name \"{}\"\n", cmd).as_bytes())
                }
            } else if pkt == "?" {
                "T05".to_string()
            } else if pkt == "c" && bps.contains(&pc) {
                "T05hwbreak:;".to_string() // like OpenOCD: stops at once
            } else if pkt == "c" {
                running = true;
                stop_at =
                    stop_after.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
                continue;
            } else if pkt == "s" {
                if !bps.contains(&pc) {
                    pc += 2; // like OpenOCD: a breakpoint here keeps the core in place
                }
                "T05".to_string()
            } else if let Some(args) = pkt.strip_prefix("qXfer:features:read:target.xml:") {
                xfer(TARGET_XML, args)
            } else if let Some(args) = pkt.strip_prefix("qXfer:features:read:arm-m-profile.xml:") {
                xfer(ARM_M_XML, args)
            } else if let Some(n) = pkt.strip_prefix('p') {
                if no_p {
                    String::new()
                } else {
                    let n = u32::from_str_radix(n, 16).unwrap();
                    hex_le(if n == 15 { pc } else { register_value(n) })
                }
            } else if pkt == "g" {
                (0..16)
                    .map(|n| hex_le(if n == 15 { pc } else { register_value(n) }))
                    .collect()
            } else if pkt.starts_with('m') {
                "deadbeef".to_string()
            } else if pkt.starts_with('M') {
                "OK".to_string()
            } else if pkt.starts_with("Z1") || pkt.starts_with("z1") {
                if no_z1 {
                    String::new()
                } else {
                    let addr = u32::from_str_radix(pkt.split(',').nth(1).unwrap(), 16).unwrap();
                    if pkt.starts_with('Z') {
                        bps.insert(addr);
                    } else {
                        bps.remove(&addr);
                    }
                    "OK".to_string()
                }
            } else {
                String::new()
            };
            sock.write_all(&frame(&reply)).await.unwrap();
        }
    }

    async fn start(stub: Stub) -> (GdbBackend, Arc<Mutex<Stub>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stub = Arc::new(Mutex::new(stub));
        tokio::spawn(fake_gdb_server(listener, stub.clone()));
        let backend = GdbBackend::connect(&addr).await.expect("connect");
        (backend, stub)
    }

    #[tokio::test]
    async fn registers_come_from_the_target_description() {
        let (mut b, _) = start(Stub::default()).await;
        assert_eq!(b.kind(), BackendKind::Gdb);
        assert_eq!(b.status().await.unwrap(), CoreState::Halted);
        // Not r0: the bug a `monitor reg pc` reply listing all registers caused.
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC);
        assert_eq!(b.core_reg(CoreRegId::Sp).await.unwrap(), SP);
        assert_eq!(
            b.read_bytes(0x2000_0000, 4).await.unwrap(),
            [0xde, 0xad, 0xbe, 0xef]
        );
        b.write_bytes(0x2000_0000, &[1, 2]).await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_reply_on_connect_is_not_taken_for_an_answer() {
        let (mut b, _) = start(Stub {
            greet_with_stop: true,
            ..Stub::default()
        })
        .await;
        assert_eq!(b.status().await.unwrap(), CoreState::Halted);
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC);
        assert_eq!(
            b.read_bytes(0x2000_0000, 4).await.unwrap(),
            [0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[tokio::test]
    async fn keep_alives_while_running_do_not_block_the_server() {
        let (mut b, _) = start(Stub {
            keep_alive: true,
            ..Stub::default()
        })
        .await;
        b.run().await.unwrap();
        sleep(Duration::from_millis(200)).await; // a few keep-alives
        b.halt()
            .await
            .expect("the server must not hang waiting for acks");
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC);
    }

    #[tokio::test]
    async fn works_in_ack_mode_when_no_ack_is_not_offered() {
        let (mut b, _) = start(Stub {
            no_ack_unsupported: true,
            ..Stub::default()
        })
        .await;
        b.run().await.unwrap();
        b.halt().await.unwrap();
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC);
    }

    #[tokio::test]
    async fn registers_fall_back_to_g_when_p_is_unsupported() {
        let (mut b, _) = start(Stub {
            no_p_packet: true,
            ..Stub::default()
        })
        .await;
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC);
        assert_eq!(b.core_reg(CoreRegId::Sp).await.unwrap(), SP);
    }

    #[tokio::test]
    async fn run_halt_and_step_track_the_target() {
        let (mut b, _) = start(Stub::default()).await;
        b.run().await.unwrap();
        assert_eq!(b.status().await.unwrap(), CoreState::Running);

        // Refused at once rather than blocking on a server that does not answer.
        let err = timeout(Duration::from_secs(1), b.read_bytes(0x2000_0000, 4))
            .await
            .expect("must not block")
            .unwrap_err();
        assert!(err.to_string().contains("running"), "{err}");

        b.halt().await.unwrap();
        let snap = b.snapshot().await.unwrap();
        assert_eq!(snap.state, CoreState::Halted);
        assert_eq!(snap.halt_reason.as_deref(), Some("SIGINT (interrupted)"));

        b.step().await.unwrap();
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC + 2);
    }

    #[tokio::test]
    async fn a_breakpoint_hit_is_noticed_on_the_next_call() {
        let (mut b, _) = start(Stub {
            stop_after_ms: Some(50),
            ..Stub::default()
        })
        .await;
        b.set_hw_breakpoint(0x0800_0200).await.unwrap();
        b.run().await.unwrap();
        sleep(Duration::from_millis(150)).await;
        let snap = b.snapshot().await.unwrap();
        assert_eq!(snap.state, CoreState::Halted);
        assert_eq!(
            snap.halt_reason.as_deref(),
            Some("SIGTRAP (hardware breakpoint)")
        );
        // Halting a target that already stopped sends nothing.
        b.halt().await.unwrap();
    }

    #[tokio::test]
    async fn step_and_run_move_off_a_breakpoint_the_core_sits_on() {
        let (mut b, stub) = start(Stub::default()).await;
        b.set_hw_breakpoint(u64::from(PC)).await.unwrap();
        b.step().await.unwrap();
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), PC + 2);
        let packets = stub.lock().unwrap().packets.clone();
        assert!(packets.ends_with(&[
            "z1,8000100,2".to_string(),
            "s".to_string(),
            "Z1,8000100,2".to_string(),
            "pf".to_string(),
        ]));

        let (mut b, _) = start(Stub::default()).await;
        b.set_hw_breakpoint(u64::from(PC)).await.unwrap();
        b.run().await.unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(b.status().await.unwrap(), CoreState::Running);
    }

    #[tokio::test]
    async fn unsupported_packets_and_reset_are_errors() {
        let (mut b, _) = start(Stub {
            no_z1_packet: true,
            ..Stub::default()
        })
        .await;
        let err = b.set_hw_breakpoint(0x0800_0200).await.unwrap_err();
        assert!(err.to_string().contains("does not support"), "{err}");

        let (mut b, _) = start(Stub {
            no_reset: true,
            ..Stub::default()
        })
        .await;
        b.run().await.unwrap();
        let err = b.reset(true).await.unwrap_err();
        assert!(err.to_string().contains("invalid command name"), "{err}");
        // A failed reset leaves a running target running.
        assert_eq!(b.status().await.unwrap(), CoreState::Running);
    }

    #[test]
    fn error_replies_include_renodes() {
        assert!(is_error_reply("E01") && is_error_reply("E9999"));
        assert!(!is_error_reply("OK") && !is_error_reply("E") && !is_error_reply("4572726f72"));
    }

    #[tokio::test]
    async fn reset_goes_through_monitor_reset_halt() {
        let (mut b, stub) = start(Stub::default()).await;
        b.run().await.unwrap();
        b.reset(true).await.unwrap(); // halts the running target first
        assert_eq!(b.status().await.unwrap(), CoreState::Halted);
        assert_eq!(b.core_reg(CoreRegId::Pc).await.unwrap(), RESET_PC);
        b.reset(false).await.unwrap();
        assert_eq!(b.status().await.unwrap(), CoreState::Running);
        let packets = stub.lock().unwrap().packets.clone();
        let reset = format!("qRcmd,{}", encode_hex(b"reset halt"));
        assert_eq!(packets.iter().filter(|p| **p == reset).count(), 2);
    }

    #[tokio::test]
    async fn detach_removes_breakpoints_and_resumes() {
        let (mut b, stub) = start(Stub::default()).await;
        b.set_hw_breakpoint(0x0800_0200).await.unwrap();
        b.detach().await.unwrap();
        sleep(Duration::from_millis(50)).await; // no-ack: 'c' returns before it arrives
        let packets = stub.lock().unwrap().packets.clone();
        let tail: Vec<&str> = packets
            .iter()
            .rev()
            .take(2)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(tail, ["z1,8000200,2", "c"]);
    }

    #[test]
    fn parses_register_numbers_like_gdb() {
        let regs = parse_registers(ARM_M_XML);
        let num = |n: &str| regs.iter().find(|r| r.name == n).unwrap().regnum;
        assert_eq!(
            (num("r0"), num("sp"), num("lr"), num("pc")),
            (0, 13, 14, 15)
        );
        assert_eq!(num("xpsr"), 25);
    }

    #[test]
    fn describes_stop_replies() {
        assert_eq!(
            describe_stop("T05swbreak:;thread:1;"),
            "SIGTRAP (software breakpoint)"
        );
        assert_eq!(describe_stop("S02"), "SIGINT (interrupted)");
        assert_eq!(describe_stop("W00"), "target exited (W00)");
    }
}
