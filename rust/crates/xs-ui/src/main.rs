#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 寻枢离线桌面原生入口。

mod activity;
mod app;
mod basket_ui;
mod compliance_ui;
mod connectors_ui;
mod content;
mod desktop;
#[cfg(target_os = "linux")]
mod desktop_linux;
mod diagnostics;
mod onboarding;
mod runtime_log;
mod scope_estimate;
mod utility;

#[cfg(windows)]
pub(crate) use app::run_scan;
pub(crate) use app::{filename_query, open_path, size_label, Filter, ScanSummary};
pub(crate) use app::{primary, ACCENT, BACKGROUND, BORDER, ERROR, INK, MUTED, SOFT};

fn main() -> anyhow::Result<()> {
    app::run()
}
