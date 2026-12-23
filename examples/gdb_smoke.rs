//! Smoke test for the generic GDB backend.
//!
//! Drives `GdbBackend` against any running GDB server (default
//! 127.0.0.1:3333) and prints each operation's result: OpenOCD, pyOCD,
//! J-Link GDB Server, QEMU (`-s -S`, port 1234) or Renode
//! (`machine StartGdbServer 3333`).
//!
//! Usage:
//!   cargo run --release --example gdb_smoke -- [addr] [mem_hex]
//!
//! It halts the target, reads PC/SP/LR and memory, steps one instruction,
//! runs and halts again, then detaches, which leaves the target running.
//! Nothing is written. Registers come from the server's target description,
//! so PC/SP/LR are found by name on any architecture the server describes.

use embedded_debugger_mcp::backend::{CoreRegId, DebugBackend, GdbBackend};

#[tokio::main]
async fn main() {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:3333".to_string());
    // Default read address: start of SRAM on most Cortex-M parts.
    let mem_addr = std::env::args()
        .nth(2)
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0x2000_0000);

    println!("== gdb smoke test ==");
    println!("connecting to {addr} ...");
    let mut be = match GdbBackend::connect(&addr).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("CONNECT FAILED: {e}");
            std::process::exit(1);
        }
    };
    println!("connected (backend = {})", be.kind());

    match be.halt().await {
        Ok(()) => println!("halt        : OK"),
        Err(e) => println!("halt        : ERR {e}"),
    }
    print_snapshot(&mut be).await;

    // On Cortex-M, address 0 usually holds the vector table (initial SP, reset).
    for a in [0x0000_0000, mem_addr] {
        match be.read_bytes(a, 16).await {
            Ok(d) => {
                let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
                println!("read 0x{a:08X}: {hex}");
            }
            Err(e) => println!("read 0x{a:08X}: ERR {e}"),
        }
    }

    for reg in [CoreRegId::Pc, CoreRegId::Sp, CoreRegId::Lr] {
        match be.core_reg(reg).await {
            Ok(v) => println!("{reg:<10?}: 0x{v:08X}"),
            Err(e) => println!("{reg:<10?}: ERR {e}"),
        }
    }

    match be.step().await {
        Ok(()) => println!("step        : OK"),
        Err(e) => println!("step        : ERR {e}"),
    }
    print_snapshot(&mut be).await;

    match be.run().await {
        Ok(()) => println!("run         : OK"),
        Err(e) => println!("run         : ERR {e}"),
    }
    match be.status().await {
        Ok(s) => println!("status      : {s}"),
        Err(e) => println!("status      : ERR {e}"),
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    match be.halt().await {
        Ok(()) => println!("halt        : OK"),
        Err(e) => println!("halt        : ERR {e}"),
    }
    print_snapshot(&mut be).await;

    // Removes this session's breakpoints and leaves the target running.
    match be.detach().await {
        Ok(()) => println!("detach      : OK"),
        Err(e) => println!("detach      : ERR {e}"),
    }
    println!("== done ==");
}

async fn print_snapshot(be: &mut GdbBackend) {
    match be.snapshot().await {
        Ok(s) => println!(
            "status      : {} pc=0x{:08X} sp=0x{:08X} ({})",
            s.state,
            s.pc,
            s.sp,
            s.halt_reason.as_deref().unwrap_or("-")
        ),
        Err(e) => println!("status      : ERR {e}"),
    }
}
