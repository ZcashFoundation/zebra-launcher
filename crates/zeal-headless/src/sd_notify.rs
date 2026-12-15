//! systemd's notify protocol (`sd_notify(3)`): each state is one datagram to the socket that
//! `$NOTIFY_SOCKET` names, a path or, after an `@`, an abstract name. Without the variable,
//! outside systemd or under `Type=simple`, nothing is sent.

use std::{
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    },
};

/// Tells systemd `state`: `READY=1`, `WATCHDOG=1` or `STOPPING=1`. A failure is logged.
pub fn notify(state: &str) {
    if let Some(socket) = std::env::var_os("NOTIFY_SOCKET")
        && let Err(err) = send(socket.as_bytes(), state)
    {
        tracing::warn!(%err, state, "could not notify systemd");
    }
}

/// Sends `state` to the socket `socket` names.
fn send(socket: &[u8], state: &str) -> io::Result<()> {
    let addr = match socket.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(socket))?,
    };
    UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &addr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_abstract_name_is_reached() {
        let name = format!("zeal-headless-test-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).expect("a short name");
        let listener = UnixDatagram::bind_addr(&addr).expect("the name is free");
        send(format!("@{name}").as_bytes(), "READY=1").expect("sent");
        let mut buf = [0; 64];
        let len = listener.recv(&mut buf).expect("one datagram");
        assert_eq!(&buf[..len], b"READY=1");
    }
}
