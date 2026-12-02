#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::{
    io,
    net::{TcpListener, TcpStream, UdpSocket},
    os::unix::net::UnixStream,
    process::Command,
};

#[test]
fn tcp_udp_blocked_and_local_ipc_survives() {
    const CHILD: &str = "XUNSHU_OFFLINE_TEST_CHILD";
    let mode = std::env::var(CHILD).ok();
    if let Some(mode) = mode.as_deref() {
        assert!(!xs_runtime::process_filter_active());
        if mode == "install" {
            assert_eq!(
                xs_runtime::enforce_offline().unwrap(),
                xs_runtime::OfflinePolicy::StrictAirGapped
            );
            assert!(xs_runtime::process_filter_active());
        }
        for address in ["127.0.0.1:0", "[::1]:0"] {
            assert_eq!(
                TcpListener::bind(address).unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            assert_eq!(
                UdpSocket::bind(address).unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
        }
        // 使用文档保留地址，内核须在创建套接字时拒绝，无须访问远端或解析 DNS。
        assert_eq!(
            TcpStream::connect("192.0.2.1:443")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        std::thread::spawn(|| {
            assert_eq!(
                TcpListener::bind("0.0.0.0:0").unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
        })
        .join()
        .unwrap();
        let (mut left, mut right) = UnixStream::pair().unwrap();
        io::Write::write_all(&mut left, b"x").unwrap();
        let mut bytes = [0];
        io::Read::read_exact(&mut right, &mut bytes).unwrap();
        assert_eq!(bytes, *b"x");
        if mode == "install" {
            assert!(Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tcp_udp_blocked_and_local_ipc_survives"])
                .env(CHILD, "inherit")
                .status()
                .unwrap()
                .success());
        }
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tcp_udp_blocked_and_local_ipc_survives"])
        .env(CHILD, "install")
        .status()
        .unwrap();
    assert!(status.success());
}
