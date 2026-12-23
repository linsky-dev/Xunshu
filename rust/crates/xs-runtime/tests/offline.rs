#![cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "loongarch64"
    )
))]

use std::{
    io,
    net::{TcpListener, UdpSocket},
    os::unix::net::UnixStream,
    process::Command,
};

#[test]
fn tcp_udp_blocked_and_local_ipc_survives() {
    const CHILD: &str = "XUNSHU_OFFLINE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let before = xs_runtime::offline_policy_summary();
        assert!(before.kernel_sandbox_supported);
        assert!(!before.kernel_sandbox_active);

        assert!(xs_runtime::enforce_offline().unwrap());

        let after = xs_runtime::offline_policy_summary();
        assert!(after.kernel_sandbox_active);
        assert!(after.policy_description.contains("AF_UNIX"));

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
        let (mut left, mut right) = UnixStream::pair().unwrap();
        io::Write::write_all(&mut left, b"x").unwrap();
        let mut bytes = [0];
        io::Read::read_exact(&mut right, &mut bytes).unwrap();
        assert_eq!(bytes, *b"x");
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tcp_udp_blocked_and_local_ipc_survives"])
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success());
}
