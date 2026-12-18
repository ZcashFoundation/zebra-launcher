//! zebrad keeps none of the launcher's sockets: it closes every descriptor but its standard
//! streams when it runs its program, whatever their close-on-exec flag. On macOS a socket is open
//! without that flag for a moment after it is made, so a zebrad spawned in that moment would
//! keep, bound, a port probe made on another thread for another node, and macOS refuses that
//! node's zebrad the port for as long as the first one runs. Its own test binary, so no other
//! test spawns a process that keeps the socket while it is open without the flag. Unix only.

#![cfg(unix)]

use std::net::{Ipv4Addr, UdpSocket};

use launcher_core::process::{Spawner, ZebradCommand};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};

#[tokio::test]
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
