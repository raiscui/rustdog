//! Loopback TCP test ports are unique within one test process. PID staggering
//! does not reserve separate ranges for different processes. The bind probe is
//! dropped before returning, so another process can still claim the port.

use std::{
    collections::HashSet,
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener},
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex, OnceLock,
    },
};

const FIRST_PORT: u32 = 20_000;
const PORT_COUNT: u32 = 32_768 - FIRST_PORT;
const PID_STRIDE: u32 = 128;

/// 进程内已经发出去的端口。
///
/// `CLAIMED` 计数器只是单调前进, 而端口下标是 `(start + offset) % PORT_COUNT`: 一个进程里
/// 分配上万次就会回绕到同一个下标。所以「唯一」不能靠计数器, 要由这张表兜住。
///
/// 唯一一把锁放在模块顶层, 所有分配都从 `allocate_tcp_port` 进 —— 与
/// `docs/solutions/best-practices/parallel-test-global-state-single-lock.md` 的纪律一致
/// (各测试各加一把锁等于没锁)。锁只在查表/登记时持有, 不跨 bind 探测。
fn issued_ports() -> &'static Mutex<HashSet<u16>> {
    static ISSUED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    ISSUED.get_or_init(|| Mutex::new(HashSet::new()))
}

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
        {
            let mut issued = issued_ports()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !issued.insert(port) {
                // 回绕到已经发过的号: 换一个, 不交给调用方。
                continue;
            }
        }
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
