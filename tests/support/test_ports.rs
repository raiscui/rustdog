//! Loopback TCP test ports are unique within one test process. PID staggering
//! does not reserve separate ranges for different processes. The bind probe is
//! dropped before returning, so another process can still claim the port.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener},
    sync::atomic::{AtomicU32, Ordering},
};

const FIRST_PORT: u32 = 20_000;
const PORT_COUNT: u32 = 32_768 - FIRST_PORT;
const PID_STRIDE: u32 = 128;

/// 同进程内每次调用返回**不同**的端口 —— 这个不变量由 `CLAIMED` 的取值域保证, 不需要
/// 额外的登记表或锁:
///
/// - `CLAIMED.try_update` 只在 `offset < PORT_COUNT` 时成功, 所以一个进程里成功领到的
///   offset 互不相同, 且都落在 `[0, PORT_COUNT)`; 超出即 panic (池子耗尽)。
/// - `(start + offset) % PORT_COUNT` 在该区间上是双射, 因此端口下标也不会重复。
///
/// 真正的窗口在**别的进程/别的套件**那边: bind 探测返回后 socket 就 drop 了 (本模块开头的
/// 说明), 别人可以在这之后抢走这个号。那不是一个进程内的锁能解决的, 也不在本夹具职责内。
pub fn allocate_tcp_port() -> u16 {
    static CLAIMED: AtomicU32 = AtomicU32::new(0);
    let pid = std::process::id();
    let start = pid % (PORT_COUNT / PID_STRIDE) * PID_STRIDE;

    loop {
        // Suites claim at most hundreds of ports, including the stress
        // test. Long in-process loops or many blocked candidates can exhaust
        // the pool since failed probes also consume a claim.
        let offset = CLAIMED
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |offset| {
                (offset < PORT_COUNT).then_some(offset + 1)
            })
            .unwrap_or_else(|_| {
                panic!("test TCP port range exhausted (pid={pid}, capacity={PORT_COUNT})")
            });
        let port = (FIRST_PORT + (start + offset) % PORT_COUNT) as u16;
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(_) => return port,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::AddrInUse | ErrorKind::PermissionDenied
                ) => {}
            Err(err) => panic!("test TCP port probe failed for {port}: {err}"),
        }
    }
}
