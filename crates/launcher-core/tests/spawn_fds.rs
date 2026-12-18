//! zebrad keeps none of the launcher's sockets: it closes every IPv4 and IPv6 socket as soon as it
//! is forked, and every other descriptor but its standard streams when it runs its program,
//! whatever their close-on-exec flag. On macOS a socket is open without that flag for a moment
//! after it is made, so a zebrad spawned in that moment would keep, bound, a port probe made on
//! another thread for another node, and macOS refuses that node's zebrad the port for as long as
//! the first one runs. A child whose program sits on a share that stopped answering does not run
//! it for minutes, while the next node's zebrad starts on another thread, and it holds every
//! descriptor it has not closed. Its own test binary, with one test, so no other process is
//! spawned while a socket of the test is open. Unix only.

#![cfg(unix)]

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, UdpSocket},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::Command,
};

use launcher_core::process::{InheritNone, Spawner, ZebradCommand};
use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    libc,
};

/// The two cases one after the other: run at once, the child of each would hold the other's
/// socket for the moment before it closes it.
#[tokio::test]
async fn a_child_keeps_no_socket_of_the_launcher() {
    zebrad_keeps_no_socket_the_launcher_had_open().await;
    a_child_holds_no_socket_before_it_runs_its_program();
}

async fn zebrad_keeps_no_socket_the_launcher_had_open() {
    // A probe's socket as a spawn on another thread finds it on macOS: bound, and open without
    // close-on-exec. UDP, since a copy of a bound UDP socket holds its port on every Unix.
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port binds");
    fcntl(&socket, FcntlArg::F_SETFD(FdFlag::empty())).expect("close-on-exec turns off");
    let addr = socket.local_addr().expect("the socket is bound");

    let spawner =
        Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts");
    // `sh -c <config> start` runs its config as a command: a zebrad that runs until it is
    // killed.
    let mut zebrad = spawner
        .spawn(ZebradCommand::new("/bin/sh", "exec sleep 60"))
        .await
        .expect("sh spawns");
    drop(socket);
    let bound = UdpSocket::bind(addr);
    zebrad.child.kill().await.expect("the child is killed");
    bound.expect("the port is free once the launcher closes its socket");
}

/// A child that has yet to run its program, as one whose program sits on a share that stopped
/// answering, holds no socket of the launcher: the next node's zebrad, which the spawner starts
/// on another thread meanwhile, binds the address a probe on that socket held.
fn a_child_holds_no_socket_before_it_runs_its_program() {
    // A probe's socket, open as the child is forked, close-on-exec or not. UDP, as above.
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port binds");
    let addr = socket.local_addr().expect("the socket is bound");
    // The child says when it is held before its program, and goes on when told to.
    let (mut held, held_tx) = std::io::pipe().expect("a pipe");
    let (go_rx, mut go) = std::io::pipe().expect("a pipe");
    let fds = (held_tx.as_raw_fd(), go_rx.as_raw_fd(), go.as_raw_fd());
    let mut child = Command::new("true");
    child.inherit_none();
    // SAFETY: the closure runs in the forked child before exec, after inherit_none's, and only
    // makes the close, write and read system calls.
    unsafe {
        child.pre_exec(move || {
            let (held_tx, go_rx, go) = fds;
            // Its own copy of the writer would keep the read from ending if the test failed.
            libc::close(go);
            libc::write(held_tx, [0u8].as_ptr().cast(), 1);
            let mut byte = 0u8;
            libc::read(go_rx, (&raw mut byte).cast(), 1);
            Ok(())
        });
    }
    let spawning = std::thread::spawn(move || {
        let spawned = child.spawn();
        drop((held_tx, go_rx));
        spawned
    });
    held.read_exact(&mut [0u8])
        .expect("the child is held before its program runs");

    drop(socket);
    let bound = UdpSocket::bind(addr);
    go.write_all(&[0]).expect("the child goes on");
    let mut child = (spawning.join())
        .expect("the spawn returns")
        .expect("true spawns");
    child.wait().expect("true exits");
    bound.expect("the port is free while the child has yet to run its program");
}
