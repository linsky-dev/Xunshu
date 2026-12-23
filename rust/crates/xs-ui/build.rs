//! Windows 桌面图标资源嵌入脚本：沿用原有 `assets/xunshu.ico`，不替换图标资产。

use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ico_path = manifest_dir.join("../../assets/xunshu.ico");
    println!("cargo:rerun-if-changed=../../assets/xunshu.ico");
    println!("cargo:rerun-if-changed=../../assets/xunshu.png");
    println!("cargo:rerun-if-changed=../../assets/xunshu-tray.png");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" || !ico_path.is_file() {
        return;
    }

    let out_dir = match env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => return,
    };
    let rc_path = out_dir.join("xunshu_icon.rc");
    let escaped = ico_path
        .canonicalize()
        .unwrap_or(ico_path)
        .to_string_lossy()
        .replace("\\\\?\\", "")
        .replace('\\', "/");
    let rc_content = format!("1 ICON \"{escaped}\"\n");
    if fs::write(&rc_path, rc_content).is_err() {
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("xunshu_icon.o");
        let status = Command::new("windres")
            .args([
                rc_path.to_str().unwrap_or_default(),
                "-O",
                "coff",
                "-o",
                obj_path.to_str().unwrap_or_default(),
            ])
            .status();
        if status.is_ok_and(|s| s.success()) && obj_path.is_file() {
            println!("cargo:rustc-link-arg={}", obj_path.display());
            return;
        }
        // 当构建机未在 PATH 安装 windres 时，回退复用与 assets/xunshu.ico 对应的预编译 COFF 图标资源。
        let prebuilt = manifest_dir.join("../../assets/xunshu_icon_x64.o");
        if prebuilt.is_file() {
            println!("cargo:rerun-if-changed=../../assets/xunshu_icon_x64.o");
            println!("cargo:rustc-link-arg={}", prebuilt.display());
        }
    }
}
