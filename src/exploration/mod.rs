//! Exploration domain (#646): tuple-cost routing, probe
//! notebook, Eve-Scout highways. Pure/offline-first; notebook
//! data never transmits externally and unverified scans never
//! become route edges. Logs use `[EXPLORE]` (in LOG_TAGS).

pub mod evescout;
pub mod hauling;
pub mod notebook;
pub mod rolling;
pub mod router;
pub mod wanderer;

// Unrelated GET / probes reach new listeners on the Linux development host.
// Identify our test client by source address before inspecting any bytes.
#[cfg(test)]
pub(crate) mod feed_fixture {
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::{TcpListener, TcpStream};

    pub const BIND: &str = "127.0.0.1:0";
    #[cfg(target_os = "linux")]
    pub const CLIENT: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
    #[cfg(not(target_os = "linux"))]
    pub const CLIENT: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn ours(peer: SocketAddr) -> bool {
        peer.ip() == CLIENT
    }

    pub async fn accept(listener: &TcpListener) -> TcpStream {
        loop {
            let (socket, peer) = listener.accept().await.unwrap();
            if ours(peer) {
                return socket;
            }
        }
    }

    pub fn assert_idle(listener: &std::net::TcpListener) {
        loop {
            match listener.accept() {
                Ok((_, peer)) => assert!(!ours(peer), "unexpected feed request"),
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                    return;
                }
            }
        }
    }
}
