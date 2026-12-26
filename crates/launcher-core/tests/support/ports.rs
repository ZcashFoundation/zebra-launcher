//! The ports the integration tests hand out to the nodes they run, shared by every test binary
//! of launcher-core through `support/helpers.rs`.

use std::{
    net::Ipv4Addr,
    ops::Range,
    sync::atomic::{AtomicU32, Ordering},
};

use launcher_core::registry::port_refusal;
use launcher_types::PortRole;

/// The ports [`free_ports`] hands out: below every system's ephemeral range (Linux
/// 32768-60999, macOS and Windows 49152-65535). The system gives a port of that range to each
/// socket bound to port 0 and to each outgoing connection, of this binary or of any other
/// program, so it could give one a test had been handed and had freed again before its node
/// probed it, and the node's add or start found the port in use. It holds none of the ports a
/// node gets by default (the kinds' defaults moved by 10,000: 28232, 28233, 29999...) and none
/// that zebra-network refuses to dial (26125).
const TEST_PORTS: Range<u16> = 20_000..26_000;

/// A test binary hands out the ports of a block of this many that it reserved
/// ([`reserve_block`]), and reserves another once they are all handed out.
const BLOCK: u16 = 100;

/// The first port of the block this binary hands ports out of and how many of its ports it
/// handed out, as `first << 16 | handed_out`; [`NO_BLOCK`] before its first block.
static HANDING_OUT: AtomicU32 = AtomicU32::new(NO_BLOCK);
const NO_BLOCK: u32 = u32::MAX;

/// A block of [`TEST_PORTS`] for this binary: its first port, which no test is handed, and a
/// listener on that port. While the listener is open, another test binary that runs meanwhile
/// finds the port held and takes another block. The first block tried depends on the process id,
/// so binaries that run at once seldom try the same ones. `None` when every block is held.
fn reserve_block() -> Option<(u16, std::net::TcpListener)> {
    let blocks = (TEST_PORTS.end - TEST_PORTS.start) / BLOCK;
    let start = u16::try_from(std::process::id() % u32::from(blocks)).expect("below `blocks`");
    (0..blocks)
        .map(|i| TEST_PORTS.start + (start + i) % blocks * BLOCK)
        .find_map(|first| {
            let lock = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, first));
            lock.ok().map(|lock| (first, lock))
        })
}

/// The next port of this binary's block, which no other test got, of this binary or of
/// another that runs meanwhile. No thread waits on another: a thread that finds the block used
/// up reserves the next one, and keeps it only if no other thread moved to a block first.
fn next_port() -> u16 {
    loop {
        let state = HANDING_OUT.load(Ordering::SeqCst);
        let first = u16::try_from(state >> 16).expect("16 bits");
        let handed_out = u16::try_from(state & 0xFFFF).expect("16 bits");
        if state != NO_BLOCK && handed_out < BLOCK - 1 {
            let taken =
                HANDING_OUT.compare_exchange(state, state + 1, Ordering::SeqCst, Ordering::SeqCst);
            if taken.is_ok() {
                return first + 1 + handed_out;
            }
            continue;
        }
        let (first, lock) =
            reserve_block().expect("a block of test ports no other test binary holds");
        let moved = HANDING_OUT.compare_exchange(
            state,
            (u32::from(first) << 16) | 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        if moved.is_ok() {
            // Held for as long as the binary runs.
            std::mem::forget(lock);
            return first + 1;
        }
        // Another thread moved to a block first: this one is freed, and the port comes from
        // that thread's block.
        drop(lock);
    }
}

/// `n` ports that were free a moment ago and that no other test got, of this binary or of
/// another that runs meanwhile. A port is free when it binds over TCP on every address, as the
/// probe of a node's P2P port binds it ([`port_refusal`]): a bind that never listens. A process
/// forked meanwhile on another thread copies the probe's socket, and every process these tests
/// keep running closes that copy moments after its fork, as zebrad does ([`InheritNone`]). On
/// macOS a process spawned without it could keep the copy for as long as it runs, and macOS
/// refuses a bind of that exact address while a copy is open: the probe binds the loopback
/// addresses that a node's RPC, metrics and health listeners bind. On Linux a copy of a socket
/// that never listens holds the port from no probe and no listener; a listener's copy would, and
/// so would a UDP socket's, so the port is not probed over UDP.
pub fn free_ports(n: usize) -> Vec<u16> {
    std::iter::repeat_with(next_port)
        .filter(|&port| port_refusal(PortRole::P2p, port).is_none())
        .take(n)
        .collect()
}
