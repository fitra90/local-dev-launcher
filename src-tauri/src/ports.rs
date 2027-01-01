//! Port of the upstream `server/ports.ts`: loopback port probing and allocation.

use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

fn can_listen(port: u16, host: &str) -> bool {
    let addr = format!("{host}:{port}");
    match TcpListener::bind(&addr) {
        Ok(listener) => {
            drop(listener);
            true
        }
        Err(error) => {
            // No IPv6 on this machine means nothing can be holding the port there.
            matches!(error.kind(), std::io::ErrorKind::AddrNotAvailable)
        }
    }
}

/// Dev servers bind to 127.0.0.1, ::1 or a wildcard depending on how `localhost` resolves,
/// so a port only counts as free when both loopback families can take it.
pub fn is_port_free(port: u16) -> bool {
    can_listen(port, "127.0.0.1") && can_listen(port, "::1")
}

/// Returns the first free port at or above `start` that isn't in `reserved`.
pub fn find_free_port(start: u16, reserved: &std::collections::HashSet<u16>) -> Result<u16, String> {
    for offset in 0..200u32 {
        // checked_add stops the scan at the top of the port range.
        let Some(port) = start.checked_add(offset as u16) else {
            break;
        };
        if !reserved.contains(&port) && is_port_free(port) {
            return Ok(port);
        }
    }
    Err(format!("No free port found between {start} and 65535"))
}

/// A just-stopped dev server can take a moment to release its port; waits for it to come free.
pub fn wait_for_free_port(port: u16, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !is_port_free(port) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

fn can_connect(port: u16, host: &str) -> bool {
    let Ok(addrs) = format!("{host}:{port}").to_socket_addrs() else {
        return false;
    };
    addrs.into_iter().any(|addr| {
        TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
    })
}

pub fn is_port_accepting(port: u16) -> bool {
    can_connect(port, "127.0.0.1") || can_connect(port, "::1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::net::TcpListener;

    #[test]
    fn detects_busy_and_free_ports() {
        // Port 0 asks the OS for a free ephemeral port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!is_port_free(port));
        assert!(is_port_accepting(port));
        drop(listener);
        // After the listener is gone the port is free again (may take a moment on Windows).
        assert!(wait_for_free_port(port, 2000));
        assert!(!is_port_accepting(port));
    }

    #[test]
    fn finds_a_free_port_away_from_busy_ones() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = listener.local_addr().unwrap().port();
        let reserved = HashSet::from([busy]);
        let found = find_free_port(40000, &reserved).unwrap();
        assert_ne!(found, busy);
        assert!(!reserved.contains(&found));
        assert!(is_port_free(found));
    }
}