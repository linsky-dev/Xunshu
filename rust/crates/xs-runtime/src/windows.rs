use std::{
    ffi::OsString,
    io,
    os::windows::ffi::OsStringExt,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::{
    SystemInformation::GetSystemDirectoryW, Threading::CREATE_NO_WINDOW,
};

pub fn system_powershell(script: &str) -> io::Result<Command> {
    let mut buffer = [0_u16; 260];
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(io::Error::other("无法定位 Windows 系统目录"));
    }
    let system = PathBuf::from(OsString::from_wide(&buffer[..length]));
    let mut command = Command::new(system.join("WindowsPowerShell/v1.0/powershell.exe"));
    command.creation_flags(CREATE_NO_WINDOW).args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ]);
    Ok(command)
}

/// 普通用户即可通过系统防火墙接口核验每个工作进程的出站阻断规则。
pub fn verify_windows_firewall(directory: &Path) -> io::Result<()> {
    let paths = [
        "xunshu.exe",
        "xs-ui.exe",
        "xs-content-worker.exe",
        "xs-model-worker.exe",
    ]
    .map(|name| directory.join(name));
    let paths = serde_json::to_string(&paths).map_err(io::Error::other)?;
    let output = system_powershell(include_str!("verify-firewall.ps1"))?
        .env("XUNSHU_LAUNCH_PROGRAMS", paths)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}
