use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};

static NEXT: AtomicU16 = AtomicU16::new(0);

// why: the system hands out ports above 32768 to any program, so those can be gone before a server starts
const FIRST: u16 = 20_000;
const COUNT: u16 = 12_000;

// why: only TCP is tested, so the held UDP port keeps other tests from picking the same number
pub fn reserve() -> (u16, UdpSocket) {
    let start = u16::try_from(std::process::id() % u32::from(COUNT)).unwrap_or(0);
    for _ in 0..COUNT {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = FIRST + start.wrapping_add(step) % COUNT;
        if let Ok(held) = UdpSocket::bind(("127.0.0.1", port))
            && TcpListener::bind(("127.0.0.1", port)).is_ok()
        {
            return (port, held);
        }
    }
    panic!("no free port from {FIRST} on");
}
