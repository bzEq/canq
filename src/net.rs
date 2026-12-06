//! Embassy-net integration for the CYW43439.
//!
//! The CYW43 driver hands us a packet device once its firmware is loaded.
//! This module owns the static stack resources, runs DHCP on the HIGH
//! executor (the same cooperative band as the CYW43 runner and control
//! channel), and exposes a tiny TCP echo service for end-to-end checks.

use embassy_net::driver::Driver;
use embassy_net::tcp::TcpSocket;
use embassy_net::{Config, Ipv4Address, Ipv4Cidr, Runner, Stack, StackResources};
use embassy_time::Timer;
use embedded_io_async::Write;

use crate::exec::AsyncTask;
use crate::sched::PRIO_HIGH;
use crate::sync::IrqSpinLock;

const TCP_ECHO_PORT: u16 = 1234;
const SOCKETS: usize = 4;
const TCP_BUF: usize = 2048;
const ECHO_BUF: usize = 2048;

/// Cached DHCP result for the shell; the `Stack` itself stays on the HIGH
/// executor and is never touched by the console task.
#[derive(Clone, Copy)]
pub struct NetInfo {
    pub address: Ipv4Cidr,
    pub gateway: Option<Ipv4Address>,
    pub dns: Option<Ipv4Address>,
}

static INFO: IrqSpinLock<Option<NetInfo>> = IrqSpinLock::new(None);

pub fn info() -> Option<NetInfo> {
    *INFO.lock()
}

// `StackResources` is single-threaded state. `start` is called once and all
// users (the runner, status and echo tasks) live on the HIGH executor, which
// is pinned to CPU 0 by `exec::init`.
static mut RESOURCES: StackResources<SOCKETS> = StackResources::new();

static NET_RUNNER: AsyncTask<2048> = AsyncTask::new();
static NET_STATUS: AsyncTask<512> = AsyncTask::new();
static TCP_ECHO: AsyncTask<7168> = AsyncTask::new();

/// Build the stack and queue its background tasks. Returns the stack handle
/// so callers can add their own sockets later.
pub fn start<D>(device: D) -> Stack<'static>
where
    D: Driver + 'static,
{
    // SAFETY: `start` is called once during CYW43 init. The reference is
    // 'static and every user is polled by the HIGH executor on CPU 0.
    let resources = unsafe { &mut *core::ptr::addr_of_mut!(RESOURCES) };
    let seed = crate::trap::rdtime() ^ 0x9e37_79b9_7f4a_7c15;
    let (stack, runner) =
        embassy_net::new(device, Config::dhcpv4(Default::default()), resources, seed);

    let runner_fut = net_runner(runner);
    let status_fut = net_status(stack);
    let echo_fut = tcp_echo(stack);
    crate::println!(
        "canq: net futures runner={} status={} echo={} bytes",
        core::mem::size_of_val(&runner_fut),
        core::mem::size_of_val(&status_fut),
        core::mem::size_of_val(&echo_fut)
    );

    NET_RUNNER
        .spawn(runner_fut, PRIO_HIGH)
        .expect("net: spawn runner");
    NET_STATUS
        .spawn(status_fut, PRIO_HIGH)
        .expect("net: spawn status");
    TCP_ECHO
        .spawn(echo_fut, PRIO_HIGH)
        .expect("net: spawn TCP echo");

    crate::println!("canq: net stack started (DHCP, TCP echo port {TCP_ECHO_PORT})");
    stack
}

async fn net_runner<D: Driver>(mut runner: Runner<'static, D>) {
    runner.run().await;
}

async fn net_status(stack: Stack<'static>) {
    stack.wait_config_up().await;
    if let Some(config) = stack.config_v4() {
        let info = NetInfo {
            address: config.address,
            gateway: config.gateway,
            dns: config.dns_servers.first().copied(),
        };
        *INFO.lock() = Some(info);
        crate::println!(
            "canq: net DHCP up ip={} gw={:?}",
            config.address,
            config.gateway
        );
        if let Some(dns) = info.dns {
            crate::println!("canq: net DNS {dns}");
        }
    }
    crate::println!("canq: net ready; TCP echo on port {TCP_ECHO_PORT}");
}

async fn tcp_echo(stack: Stack<'static>) {
    stack.wait_config_up().await;

    loop {
        let mut rx_buf = [0u8; TCP_BUF];
        let mut tx_buf = [0u8; TCP_BUF];
        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        // Echo requests are latency-sensitive; do not hold a small segment
        // back waiting for an ACK of the previous one.
        socket.set_nagle_enabled(false);

        match socket.accept(TCP_ECHO_PORT).await {
            Ok(()) => crate::println!("canq: net tcp echo connected"),
            Err(err) => {
                crate::println!("canq: net tcp accept error: {err:?}");
                Timer::after_millis(1000).await;
                continue;
            }
        }

        let mut buf = [0u8; ECHO_BUF];
        loop {
            match socket.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if socket.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        crate::println!("canq: net tcp echo closed");
    }
}
