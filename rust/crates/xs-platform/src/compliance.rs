//! 寻枢纯本地零联网合规自检探针与自查报告生成器。
//!
//! 本模块全链路保持严格只读（绝不修改系统防火墙、注册表或业务文件），负责收集以下可核验的本机静态证据：
//! 1. 运行平台与 CPU 架构信息及对应离线运行策略（Linux 三架构 `seccomp-BPF` / Windows 离线防火墙约束）；
//! 2. Windows 防火墙出站规则（规则名含 `Xunshu Offline`）的只读实时探测结果（失败时显式披露）；
//! 3. 程序目录（`exe_dir`）下核心二进制与动态库文件的大小、标准 FIPS 180-4 SHA-256 指纹，
//!    以及与同目录 `release.json`（schema 1）安装清单的逐项实核比对结果；
//! 4. 数据目录（`data_dir`）的本地边界核验结果（确保为绝对本地路径、无网络/UNC/链接逃逸）；
//! 5. 明确分节披露“已检测到的本机配置与二进制指纹比对”“未检查范围与边界声明”与“探针执行失败或受限项”。

use crate::local::{io_error, normalize_path};
use crate::{open_local_read, validate_local_path, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// 同目录发布清单文件名（schema 1）。
pub const RELEASE_MANIFEST_FILENAME: &str = "release.json";
/// 未发现同目录 `release.json` 时的标准清单比对状态文案。
pub const MANIFEST_STATUS_MISSING: &str = "未发现同目录 release.json（便携/开发运行态）";
/// 二进制与 `release.json` SHA-256 完全匹配时的状态文案。
pub const MANIFEST_STATUS_MATCHED: &str = "一致";
/// 二进制未被同目录 `release.json` 收录时的状态文案。
pub const MANIFEST_STATUS_UNLISTED: &str = "清单未包含";

/// Windows 防火墙离线出站拦截规则匹配前缀（只读探测用）。
pub const WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX: &str = "Xunshu Offline";

/// 离线运行策略核验摘要。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflinePolicyStatus {
    /// 操作系统标识（例如 `windows`、`linux`）。
    pub platform: String,
    /// CPU 架构标识（例如 `x86_64`、`aarch64`、`loongarch64`）。
    pub arch: String,
    /// 当前平台与架构是否具备进程级内核离线沙箱能力（Linux 三架构 `seccomp-BPF`）。
    pub kernel_sandbox_supported: bool,
    /// 面向合规审计的策略详细说明。
    pub policy_summary: String,
}

/// 单条匹配到的 Windows 防火墙出站拦截规则摘要。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallRuleSummary {
    /// 防火墙规则名称。
    pub name: String,
    /// 规则是否处于启用状态。
    pub enabled: bool,
    /// 规则方向（如 `Out` / `出站`）。
    pub direction: String,
    /// 规则动作（如 `Block` / `阻止`）。
    pub action: String,
    /// 绑定的可执行程序路径（若规则未限定程序则为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

/// 系统防火墙出站规则只读探测结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallCheckResult {
    /// 当前平台是否适用 Windows 防火墙规则探测。
    pub applicable: bool,
    /// 是否成功完成只读探测。
    pub checked: bool,
    /// 探测使用的规则名前缀。
    pub rule_prefix: String,
    /// 匹配到且生效的出站阻断规则列表。
    pub active_block_rules: Vec<FirewallRuleSummary>,
    /// 探测到的全部匹配规则总数（含未启用或非阻止规则）。
    pub total_matched_rules: usize,
    /// 面向审批报告的中文结论摘要。
    pub status_summary: String,
}

/// 程序目录内核心二进制文件的完整性与清单比对记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryManifestEntry {
    /// 相对于 `exe_dir` 的规范化相对路径（统一使用 `/` 分隔符）。
    pub relative_path: String,
    /// 文件字节大小。
    pub size_bytes: u64,
    /// 标准小写 64 位十六进制 SHA-256 摘要。
    pub sha256: String,
    /// 与同目录 `release.json`（schema 1）清单的逐项比对状态。
    #[serde(default)]
    pub manifest_status: String,
    /// 清单中记录的期望 SHA-256（仅清单存在且包含该文件时填充）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// 清单比对是否一致：`Some(true)` 一致，`Some(false)` 不一致或清单未包含，`None` 无清单或清单解析失败。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_matched: Option<bool>,
}

/// 同目录 `release.json`（schema 1）安装清单实核比对摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifestCheck {
    /// 程序同目录是否存在 `release.json`。
    pub manifest_present: bool,
    /// `release.json` 是否成功按 schema 1 解析。
    pub manifest_valid: bool,
    /// 清单声明的发布版本号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_version: Option<String>,
    /// 清单声明的目标平台。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_platform: Option<String>,
    /// 实测 SHA-256 与清单完全一致的二进制条目数。
    pub matched_count: usize,
    /// 实测 SHA-256 与清单不一致的二进制条目数。
    pub mismatched_count: usize,
    /// 存在于目录但未被清单收录的二进制条目数。
    pub unlisted_count: usize,
    /// 清单中声明存在但在磁盘缺失的核心二进制路径。
    #[serde(default)]
    pub missing_from_disk: Vec<String>,
    /// 面向报告的清单核验总结。
    pub summary: String,
}

/// 数据目录本地边界安全核验结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataDirBoundaryCheck {
    /// 调用方传入的原始数据目录路径。
    pub requested_path: String,
    /// 通过本地路径规范化校验后的路径（未通过时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_path: Option<String>,
    /// 是否满足纯本地无符号链接、无 UNC/网络路径边界要求。
    pub is_local_valid: bool,
    /// 当前磁盘上该目录是否已存在。
    pub exists: bool,
    /// 校验结论中文说明。
    pub detail: String,
}

/// 寻枢纯本地零联网合规自检报告数据结构（支持 JSON 序列化存档与 Markdown 渲染）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComplianceReport {
    /// 报告生成时的 UNIX 秒级时间戳。
    pub generated_at_unix: u64,
    /// 导出日期与搜索界面一致，旧版报告仍可读。
    #[serde(alias = "generated_at_utc")]
    pub generated_at: String,
    /// 操作系统标识。
    pub os: String,
    /// CPU 架构标识。
    pub arch: String,
    /// 离线策略核验状态。
    pub offline_policy: OfflinePolicyStatus,
    /// 系统防火墙出站规则只读探测结果。
    pub firewall_check: FirewallCheckResult,
    /// 程序目录二进制文件与 SHA-256 哈希清单。
    pub binaries: Vec<BinaryManifestEntry>,
    /// 同目录 `release.json`（schema 1）安装清单实核比对摘要。
    #[serde(default)]
    pub release_manifest: ReleaseManifestCheck,
    /// 数据目录本地边界校验结果。
    pub data_dir_boundary: DataDirBoundaryCheck,
    /// 综合静态与只读规则自查结论（仅覆盖本次探针范围，存在任何失败项或哈希不一致时恒为 `false`）。
    pub zero_network_verified: bool,
    /// 明确披露本次自检未覆盖的范围与边界声明。
    #[serde(default)]
    pub unchecked_scope: Vec<String>,
    /// 探针执行失败或受限项（如 `netsh` 失败、清单解析失败、文件读取受限或哈希不一致）。
    #[serde(default)]
    pub probe_failures: Vec<String>,
    /// 供审计参考的逐条补充说明。
    pub notes: Vec<String>,
}

/// 生成《寻枢纯本地零联网合规自检报告》结构化结果。
///
/// 全过程仅执行只读检查：
/// - 校验 `exe_dir` 为本地目录并枚举核心二进制/动态库计算 SHA-256；
/// - 若同目录存在 `release.json`（schema 1），逐项与实测 SHA-256 比对并记录一致/不一致/未包含/缺失；
/// - 校验 `data_dir` 满足本地边界约束（允许尚未首次初始化的目录）；
/// - Windows 下只读探测 `Xunshu Offline` 出站防火墙拦截规则，失败时显式披露；
/// - 明确列出未检查范围与探针失败项，不作超出探针能力的证明。
pub fn generate_compliance_report(exe_dir: &Path, data_dir: &Path) -> Result<ComplianceReport> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let generated_at = format_datetime(now_unix as i64);

    let os = std::env::consts::OS.to_owned();
    let arch = std::env::consts::ARCH.to_owned();
    let offline_policy = detect_offline_policy(&os, &arch);
    let firewall_check = probe_firewall_rules();

    validate_local_path(exe_dir, false)?;
    let normalized_exe_dir = normalize_path(exe_dir)?;
    let mut probe_failures = Vec::new();
    let mut binaries = collect_binary_manifest(&normalized_exe_dir, &mut probe_failures)?;
    let release_manifest =
        verify_release_manifest(&normalized_exe_dir, &mut binaries, &mut probe_failures);
    let data_dir_boundary = verify_data_dir_boundary(data_dir);

    if firewall_check.applicable && !firewall_check.checked {
        probe_failures.push(format!(
            "Windows 防火墙只读探测失败或受限：{}",
            firewall_check.status_summary
        ));
    }

    let mut notes = Vec::new();
    if binaries.is_empty() {
        notes.push(
            "程序目录下未检测到可执行文件或动态库，请核对传入的 exe_dir 是否为实际安装目录。"
                .into(),
        );
    } else {
        notes.push(format!(
            "已完成程序目录下 {} 个核心可执行/动态库文件的 SHA-256 指纹采集；{}",
            binaries.len(),
            release_manifest.summary
        ));
    }

    let platform_network_ok = if cfg!(windows) {
        if !firewall_check.checked {
            notes.push(format!(
                "未能完成 Windows 防火墙出站规则探测：{}",
                firewall_check.status_summary
            ));
            false
        } else if !firewall_check.active_block_rules.is_empty() {
            notes.push(format!(
                "已实测检测到 {} 条启用的 Windows 防火墙出站阻断规则（前缀：{}）。",
                firewall_check.active_block_rules.len(),
                firewall_check.rule_prefix
            ));
            true
        } else {
            notes.push(
                "未检测到已启用的 Xunshu Offline 出站阻断规则；建议通过管理员安装脚本补齐系统级防火墙出站拦截规则。"
                    .into(),
            );
            false
        }
    } else if offline_policy.kernel_sandbox_supported {
        notes.push(
            "当前 Linux 架构支持进程级 seccomp-BPF 离线沙箱（拒绝 io_uring 与一切非 AF_UNIX 套接字）。"
                .into(),
        );
        true
    } else {
        notes
            .push("当前操作系统/架构尚未配置内核级离线沙箱，请结合主机防火墙落实出站隔离。".into());
        false
    };

    if !data_dir_boundary.is_local_valid {
        notes.push(format!(
            "数据目录未通过本地边界校验：{}",
            data_dir_boundary.detail
        ));
    }

    let manifest_ok = !release_manifest.manifest_present
        || (release_manifest.manifest_valid
            && release_manifest.mismatched_count == 0
            && release_manifest.missing_from_disk.is_empty());

    let zero_network_verified = data_dir_boundary.is_local_valid
        && platform_network_ok
        && manifest_ok
        && probe_failures.is_empty();

    let unchecked_scope = default_unchecked_scope();

    Ok(ComplianceReport {
        generated_at_unix: now_unix,
        generated_at,
        os,
        arch,
        offline_policy,
        firewall_check,
        binaries,
        release_manifest,
        data_dir_boundary,
        zero_network_verified,
        unchecked_scope,
        probe_failures,
        notes,
    })
}

fn default_unchecked_scope() -> Vec<String> {
    vec![
        "本报告仅反映生成时刻的静态二进制 SHA-256 指纹、同目录 release.json 清单比对及只读系统规则探针结果。".into(),
        "未覆盖系统全局代理、VPN、第三方插件、宿主机驱动、其他外部进程或实时网络流量抓包审计。".into(),
        "未对程序全生命周期内的系统调用或宿主外部工具（如外部归档程序）实施持续网络流量监控。".into(),
        "本自检结果仅作本机部署自查参考，不可替代第三方渗透测试、独立代码审计或涉密资质认证。".into(),
    ]
}

/// 将合规自检报告渲染为结构清晰、如实披露覆盖边界与失败项的 Markdown 文档。
pub fn render_compliance_markdown(report: &ComplianceReport) -> String {
    let mut md = String::with_capacity(3072);
    let conclusion = if report.zero_network_verified {
        "已检查项未发现异常（仅覆盖本次静态与只读探针范围，详见未检查范围声明）"
    } else {
        "存在未通过项、哈希差异或探针受限（详见下方核验结果与失败项）"
    };

    md.push_str("# 寻枢（Xunshu）纯本地零联网合规自检报告\n\n");
    md.push_str("> 本报告由寻枢本地只读探针生成，未修改系统防火墙、注册表或业务文件。本报告仅反映静态二进制与当前只读规则探针结果，供内部部署自查参考，不可替代第三方渗透测试或涉密资质认证。\n\n");

    md.push_str("## 一、基本信息与综合自查结论\n\n");
    md.push_str("| 核验项目 | 采集结果 |\n");
    md.push_str("| :--- | :--- |\n");
    md.push_str(&format!(
        "| 报告生成时间 | `{}` |\n",
        format_datetime(report.generated_at_unix as i64)
    ));
    md.push_str(&format!(
        "| 操作系统 / CPU 架构 | `{}` / `{}` |\n",
        report.os, report.arch
    ));
    md.push_str(&format!(
        "| 发布清单（`release.json`） | {} |\n",
        escape_md_cell(&report.release_manifest.summary)
    ));
    md.push_str(&format!("| 已检查项综合结论 | **{}** |\n\n", conclusion));

    md.push_str("## 二、已检测到的本机配置与二进制指纹比对\n\n");

    md.push_str("### 2.1 离线运行与内核沙箱策略\n\n");
    md.push_str(&format!(
        "- **运行平台**：`{}` / `{}`\n",
        report.offline_policy.platform, report.offline_policy.arch
    ));
    md.push_str(&format!(
        "- **进程级内核沙箱支持（Linux seccomp-BPF）**：{}\n",
        if report.offline_policy.kernel_sandbox_supported {
            "支持（x86_64 / aarch64 / loongarch64 三架构）"
        } else {
            "不适用（Windows 平台依赖静态零网络构建与主机防火墙出站规则）"
        }
    ));
    md.push_str(&format!(
        "- **策略说明**：{}\n\n",
        report.offline_policy.policy_summary
    ));

    md.push_str("### 2.2 系统防火墙出站阻断规则只读探测\n\n");
    md.push_str(&format!(
        "- **适用性**：{}\n",
        if report.firewall_check.applicable {
            "适用（Windows Defender 防火墙出站规则）"
        } else {
            "不适用（非 Windows 平台）"
        }
    ));
    md.push_str(&format!(
        "- **探测执行状态**：{}\n",
        if report.firewall_check.checked {
            "已完成只读探测"
        } else {
            "探测失败或受限（详见“探针执行失败或受限项”）"
        }
    ));
    md.push_str(&format!(
        "- **规则匹配前缀**：`{}`\n",
        report.firewall_check.rule_prefix
    ));
    md.push_str(&format!(
        "- **探测结论**：{}\n\n",
        report.firewall_check.status_summary
    ));

    if !report.firewall_check.active_block_rules.is_empty() {
        md.push_str("| 规则名称 | 状态 | 方向 | 动作 | 限定程序路径 |\n");
        md.push_str("| :--- | :--- | :--- | :--- | :--- |\n");
        for rule in &report.firewall_check.active_block_rules {
            let program = rule.program.as_deref().unwrap_or("（未限定）");
            md.push_str(&format!(
                "| `{}` | {} | {} | {} | `{}` |\n",
                escape_md_cell(&rule.name),
                if rule.enabled {
                    "已启用"
                } else {
                    "未启用"
                },
                escape_md_cell(&rule.direction),
                escape_md_cell(&rule.action),
                escape_md_cell(program)
            ));
        }
        md.push('\n');
    }

    md.push_str("### 2.3 本地数据目录边界核验\n\n");
    md.push_str("| 核验维度 | 结果 |\n");
    md.push_str("| :--- | :--- |\n");
    md.push_str(&format!(
        "| 配置路径 | `{}` |\n",
        escape_md_cell(&report.data_dir_boundary.requested_path)
    ));
    md.push_str(&format!(
        "| 规范化本地路径 | `{}` |\n",
        escape_md_cell(
            report
                .data_dir_boundary
                .normalized_path
                .as_deref()
                .unwrap_or("（未通过校验）")
        )
    ));
    md.push_str(&format!(
        "| 本地边界核验 | **{}** |\n",
        if report.data_dir_boundary.is_local_valid {
            "通过（绝对本地路径，拒绝 UNC/网络/符号链接逃逸）"
        } else {
            "未通过"
        }
    ));
    md.push_str(&format!(
        "| 目录当前存在 | {} |\n",
        if report.data_dir_boundary.exists {
            "是"
        } else {
            "否（将在首次写入时按受控本地边界创建）"
        }
    ));
    md.push_str(&format!(
        "| 核验详情 | {} |\n\n",
        escape_md_cell(&report.data_dir_boundary.detail)
    ));

    md.push_str("### 2.4 核心二进制文件 SHA-256 指纹与安装清单比对\n\n");
    md.push_str(&format!(
        "- **安装清单状态**：{}\n\n",
        report.release_manifest.summary
    ));
    if report.binaries.is_empty() {
        md.push_str("_未在程序目录下检测到二进制或动态库文件。_\n\n");
    } else {
        md.push_str("| 相对路径 | 文件大小（字节） | 实测 SHA-256 | 安装清单比对状态 |\n");
        md.push_str("| :--- | ---: | :--- | :--- |\n");
        for item in &report.binaries {
            md.push_str(&format!(
                "| `{}` | {} | `{}` | {} |\n",
                escape_md_cell(&item.relative_path),
                item.size_bytes,
                item.sha256,
                escape_md_cell(&item.manifest_status)
            ));
        }
        md.push('\n');
    }
    if !report.release_manifest.missing_from_disk.is_empty() {
        md.push_str("**清单声明但磁盘缺失的文件：**\n\n");
        for missing in &report.release_manifest.missing_from_disk {
            md.push_str(&format!("- `{}`\n", escape_md_cell(missing)));
        }
        md.push('\n');
    }

    md.push_str("## 三、探针执行失败或受限项\n\n");
    if report.probe_failures.is_empty() {
        md.push_str("- 本次只读探针执行过程未报告失败或受限项。\n\n");
    } else {
        for (idx, failure) in report.probe_failures.iter().enumerate() {
            md.push_str(&format!("{}. {}\n", idx + 1, failure));
        }
        md.push('\n');
    }

    md.push_str("## 四、未检查范围与边界声明\n\n");
    for (idx, item) in report.unchecked_scope.iter().enumerate() {
        md.push_str(&format!("{}. {}\n", idx + 1, item));
    }
    md.push('\n');

    md.push_str("## 五、审计备注与人工复核\n\n");
    for (idx, note) in report.notes.iter().enumerate() {
        md.push_str(&format!("{}. {}\n", idx + 1, note));
    }
    md.push_str("\n---\n\n");
    md.push_str("- 使用部门核验人：____________________　日期：____年__月__日\n");
    md.push_str("- 信息中心 / 网安复核：________________　日期：____年__月__日\n");
    md
}

fn escape_md_cell(input: &str) -> String {
    input.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn detect_offline_policy(os: &str, arch: &str) -> OfflinePolicyStatus {
    let kernel_sandbox_supported =
        os == "linux" && matches!(arch, "x86_64" | "aarch64" | "loongarch64");
    let policy_summary = if kernel_sandbox_supported {
        let arch_desc = match arch {
            "x86_64" => "x86_64（AUDIT_ARCH_X86_64，含 X32 位拦截）",
            "aarch64" => "aarch64（飞腾/鲲鹏 ARM64，AUDIT_ARCH_AARCH64）",
            "loongarch64" => "loongarch64（龙芯 3A5000/3A6000，AUDIT_ARCH_LOONGARCH64）",
            _ => arch,
        };
        format!(
            "Linux {arch_desc} 启用进程级 seccomp-BPF 离线沙箱：拒绝 io_uring_setup，socket/socketpair 仅放行 AF_UNIX 本地通信。"
        )
    } else if os == "windows" {
        format!(
            "Windows {arch} 采用纯本地零网络依赖编译，结合 Windows 防火墙出站阻止规则（{WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX}）实现零联网隔离。"
        )
    } else {
        format!("当前平台 {os}/{arch} 需配合系统主机防火墙落实零联网约束。")
    };

    OfflinePolicyStatus {
        platform: os.to_owned(),
        arch: arch.to_owned(),
        kernel_sandbox_supported,
        policy_summary,
    }
}

fn verify_data_dir_boundary(data_dir: &Path) -> DataDirBoundaryCheck {
    let requested_path = data_dir.to_string_lossy().into_owned();
    let normalized = match normalize_path(data_dir) {
        Ok(path) => path,
        Err(err) => {
            return DataDirBoundaryCheck {
                requested_path,
                normalized_path: None,
                is_local_valid: false,
                exists: false,
                detail: err.to_string(),
            };
        }
    };
    match validate_local_path(&normalized, true) {
        Ok(()) => {
            let exists = fs::symlink_metadata(&normalized)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);
            DataDirBoundaryCheck {
                requested_path,
                normalized_path: Some(normalized.to_string_lossy().into_owned()),
                is_local_valid: true,
                exists,
                detail: "数据目录已通过绝对本地路径与无符号链接边界校验。".into(),
            }
        }
        Err(err) => DataDirBoundaryCheck {
            requested_path,
            normalized_path: Some(normalized.to_string_lossy().into_owned()),
            is_local_valid: false,
            exists: false,
            detail: err.to_string(),
        },
    }
}

#[derive(Deserialize)]
struct ReleaseManifestFileRecord {
    #[serde(default)]
    bytes: Option<u64>,
    sha256: String,
}

#[derive(Deserialize)]
struct ReleaseManifestDocument {
    schema: u32,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    files: BTreeMap<String, ReleaseManifestFileRecord>,
}

/// 读取并解析程序同目录 `release.json`（schema 1），逐项与实测二进制 SHA-256 进行实核比对。
fn verify_release_manifest(
    exe_dir: &Path,
    binaries: &mut [BinaryManifestEntry],
    probe_failures: &mut Vec<String>,
) -> ReleaseManifestCheck {
    const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
    let manifest_path = exe_dir.join(RELEASE_MANIFEST_FILENAME);
    match fs::symlink_metadata(&manifest_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            for item in binaries.iter_mut() {
                item.manifest_status = MANIFEST_STATUS_MISSING.to_owned();
                item.expected_sha256 = None;
                item.manifest_matched = None;
            }
            return ReleaseManifestCheck {
                manifest_present: false,
                manifest_valid: false,
                manifest_version: None,
                manifest_platform: None,
                matched_count: 0,
                mismatched_count: 0,
                unlisted_count: 0,
                missing_from_disk: Vec::new(),
                summary: MANIFEST_STATUS_MISSING.to_owned(),
            };
        }
        Err(err) => {
            let msg = format!("读取同目录 {RELEASE_MANIFEST_FILENAME} 元数据失败：{err}");
            probe_failures.push(msg.clone());
            for item in binaries.iter_mut() {
                item.manifest_status = format!("清单读取失败({err})");
                item.expected_sha256 = None;
                item.manifest_matched = None;
            }
            return ReleaseManifestCheck {
                manifest_present: true,
                manifest_valid: false,
                summary: msg,
                ..ReleaseManifestCheck::default()
            };
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            let msg = format!(
                "同目录 {RELEASE_MANIFEST_FILENAME} 不是受控本地普通文件（拒绝符号链接或目录）"
            );
            probe_failures.push(msg.clone());
            for item in binaries.iter_mut() {
                item.manifest_status = "清单文件类型非法".into();
                item.expected_sha256 = None;
                item.manifest_matched = None;
            }
            return ReleaseManifestCheck {
                manifest_present: true,
                manifest_valid: false,
                summary: msg,
                ..ReleaseManifestCheck::default()
            };
        }
        Ok(_) => {}
    }

    let raw = match open_local_read(&manifest_path).and_then(|file| {
        let mut bytes = Vec::new();
        file.take(MAX_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| io_error(&manifest_path, err))?;
        Ok(bytes)
    }) {
        Ok(bytes) if bytes.len() <= MAX_MANIFEST_BYTES => bytes,
        Ok(_) => {
            let msg = format!("同目录 {RELEASE_MANIFEST_FILENAME} 超出安全大小上限");
            probe_failures.push(msg.clone());
            for item in binaries.iter_mut() {
                item.manifest_status = "清单解析失败(文件超限)".into();
            }
            return ReleaseManifestCheck {
                manifest_present: true,
                manifest_valid: false,
                summary: msg,
                ..ReleaseManifestCheck::default()
            };
        }
        Err(err) => {
            let msg = format!("读取同目录 {RELEASE_MANIFEST_FILENAME} 失败：{err}");
            probe_failures.push(msg.clone());
            for item in binaries.iter_mut() {
                item.manifest_status = format!("清单读取失败({err})");
            }
            return ReleaseManifestCheck {
                manifest_present: true,
                manifest_valid: false,
                summary: msg,
                ..ReleaseManifestCheck::default()
            };
        }
    };

    let doc: ReleaseManifestDocument = match serde_json::from_slice(&raw) {
        Ok(doc) => doc,
        Err(err) => {
            let msg = format!("解析同目录 {RELEASE_MANIFEST_FILENAME} 失败：{err}");
            probe_failures.push(msg.clone());
            for item in binaries.iter_mut() {
                item.manifest_status = format!("清单解析失败({err})");
            }
            return ReleaseManifestCheck {
                manifest_present: true,
                manifest_valid: false,
                summary: msg,
                ..ReleaseManifestCheck::default()
            };
        }
    };

    if doc.schema != 1 {
        let msg = format!(
            "同目录 {RELEASE_MANIFEST_FILENAME} 的 schema={} 不受支持（仅支持 schema 1）",
            doc.schema
        );
        probe_failures.push(msg.clone());
        for item in binaries.iter_mut() {
            item.manifest_status = format!("清单 schema 不支持({})", doc.schema);
        }
        return ReleaseManifestCheck {
            manifest_present: true,
            manifest_valid: false,
            manifest_version: doc.version,
            manifest_platform: doc.platform,
            summary: msg,
            ..ReleaseManifestCheck::default()
        };
    }

    let mut matched_count = 0usize;
    let mut mismatched_count = 0usize;
    let mut unlisted_count = 0usize;

    for item in binaries.iter_mut() {
        let expected = doc.files.get(&item.relative_path).or_else(|| {
            if cfg!(windows) {
                doc.files
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&item.relative_path))
                    .map(|(_, v)| v)
            } else {
                None
            }
        });
        match expected {
            Some(record) => {
                let expected_sha = record.sha256.trim().to_ascii_lowercase();
                let size_ok = record.bytes.is_none_or(|b| b == item.size_bytes);
                item.expected_sha256 = Some(expected_sha.clone());
                if item.sha256.eq_ignore_ascii_case(&expected_sha) && size_ok {
                    item.manifest_status = MANIFEST_STATUS_MATCHED.to_owned();
                    item.manifest_matched = Some(true);
                    matched_count += 1;
                } else {
                    item.manifest_status =
                        format!("不一致(期望 {expected_sha} 实测 {})", item.sha256);
                    item.manifest_matched = Some(false);
                    mismatched_count += 1;
                    probe_failures.push(format!(
                        "二进制文件 {} 与 release.json SHA-256 不一致：期望 {}，实测 {}",
                        item.relative_path, expected_sha, item.sha256
                    ));
                }
            }
            None => {
                item.manifest_status = MANIFEST_STATUS_UNLISTED.to_owned();
                item.expected_sha256 = None;
                item.manifest_matched = Some(false);
                unlisted_count += 1;
            }
        }
    }

    // 核查清单中声明的二进制条目是否在磁盘上存在。
    let mut missing_from_disk = Vec::new();
    for rel in doc.files.keys() {
        let normalized_rel = rel.replace('\\', "/");
        if !is_manifest_binary_path(Path::new(&normalized_rel)) {
            continue;
        }
        let found = binaries.iter().any(|b| {
            if cfg!(windows) {
                b.relative_path.eq_ignore_ascii_case(&normalized_rel)
            } else {
                b.relative_path == normalized_rel
            }
        });
        if !found {
            missing_from_disk.push(normalized_rel.clone());
            probe_failures.push(format!(
                "release.json 声明的核心二进制文件缺失或未能读取：{normalized_rel}"
            ));
        }
    }

    let ver_label = doc
        .version
        .as_deref()
        .map(|v| format!("（版本 {v}）"))
        .unwrap_or_default();
    let summary = if mismatched_count == 0 && missing_from_disk.is_empty() && unlisted_count == 0 {
        format!("已与同目录 release.json{ver_label} 完成比对：全部 {matched_count} 个二进制 SHA-256 一致。")
    } else {
        format!(
            "已与同目录 release.json{ver_label} 完成比对：一致 {matched_count} 个，不一致 {mismatched_count} 个，清单未包含 {unlisted_count} 个，磁盘缺失 {} 个。",
            missing_from_disk.len()
        )
    };

    ReleaseManifestCheck {
        manifest_present: true,
        manifest_valid: true,
        manifest_version: doc.version,
        manifest_platform: doc.platform,
        matched_count,
        mismatched_count,
        unlisted_count,
        missing_from_disk,
        summary,
    }
}

/// 递归（上限 2 层）收集 `exe_dir` 下的核心二进制与动态库清单并计算 SHA-256；
/// 单个文件读取失败或权限受限时显式记录到 `probe_failures` 而不静默跳过。
fn collect_binary_manifest(
    exe_dir: &Path,
    probe_failures: &mut Vec<String>,
) -> Result<Vec<BinaryManifestEntry>> {
    let mut entries = Vec::new();
    collect_binaries_recursive(exe_dir, exe_dir, 0, &mut entries, probe_failures)?;
    entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(entries)
}

fn collect_binaries_recursive(
    base_dir: &Path,
    current_dir: &Path,
    depth: usize,
    out: &mut Vec<BinaryManifestEntry>,
    probe_failures: &mut Vec<String>,
) -> Result<()> {
    const MAX_DEPTH: usize = 2;
    let read_dir = match fs::read_dir(current_dir) {
        Ok(rd) => rd,
        Err(err) => {
            if depth == 0 {
                return Err(io_error(current_dir, err));
            }
            probe_failures.push(format!("读取子目录 {} 失败：{err}", current_dir.display()));
            return Ok(());
        }
    };
    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                probe_failures.push(format!("遍历目录 {} 项失败：{err}", current_dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                probe_failures.push(format!("读取文件元数据 {} 失败：{err}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            // 严禁跟随符号链接读取目录外文件。
            continue;
        }
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                collect_binaries_recursive(base_dir, &path, depth + 1, out, probe_failures)?;
            }
            continue;
        }
        if !meta.is_file() || !is_manifest_binary_file(&path, &meta) {
            continue;
        }
        let sha256 = match sha256_local_file(&path) {
            Ok(digest) => digest,
            Err(err) => {
                probe_failures.push(format!(
                    "计算二进制文件 {} 的 SHA-256 失败：{err}",
                    path.display()
                ));
                continue;
            }
        };
        let relative = path
            .strip_prefix(base_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push(BinaryManifestEntry {
            relative_path: relative,
            size_bytes: meta.len(),
            sha256,
            manifest_status: MANIFEST_STATUS_MISSING.to_owned(),
            expected_sha256: None,
            manifest_matched: None,
        });
    }
    Ok(())
}

fn is_manifest_binary_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if matches!(
        ext.as_deref(),
        Some("exe" | "dll" | "sys" | "so" | "dylib" | "pyd")
    ) {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.contains(".so."))
}

fn is_manifest_binary_file(path: &Path, meta: &fs::Metadata) -> bool {
    if is_manifest_binary_path(path) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.extension().is_none() && (meta.permissions().mode() & 0o111) != 0 {
            return true;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
    }
    false
}

/// 通过受控本地句柄流式计算单个文件的标准 SHA-256 哈希值。
pub fn sha256_local_file(path: &Path) -> Result<String> {
    let mut file = open_local_read(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|err| io_error(path, err))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

fn probe_firewall_rules() -> FirewallCheckResult {
    #[cfg(windows)]
    {
        probe_windows_firewall_rules()
    }
    #[cfg(not(windows))]
    {
        FirewallCheckResult {
            applicable: false,
            checked: true,
            rule_prefix: WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX.to_owned(),
            active_block_rules: Vec::new(),
            total_matched_rules: 0,
            status_summary:
                "当前为非 Windows 平台，离线网络隔离由进程级 seccomp-BPF 内核沙箱保障。".into(),
        }
    }
}

#[cfg(windows)]
fn probe_windows_firewall_rules() -> FirewallCheckResult {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    // 严格只读执行 `netsh advfirewall firewall show rule name=all dir=out`，绝不修改系统配置。
    let output = Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "show",
            "rule",
            "name=all",
            "dir=out",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    match output {
        Ok(out) => {
            let stdout = decode_windows_console_bytes(&out.stdout);
            if !out.status.success() {
                let stderr = decode_windows_console_bytes(&out.stderr);
                let detail = if !stderr.trim().is_empty() {
                    stderr.trim().to_owned()
                } else {
                    stdout.trim().to_owned()
                };
                return FirewallCheckResult {
                    applicable: true,
                    checked: false,
                    rule_prefix: WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX.to_owned(),
                    active_block_rules: Vec::new(),
                    total_matched_rules: 0,
                    status_summary: format!(
                        "netsh 只读探测返回非零退出码（{:?}）：{}",
                        out.status.code(),
                        detail
                    ),
                };
            }
            summarize_firewall_output(&stdout, WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX)
        }
        Err(err) => FirewallCheckResult {
            applicable: true,
            checked: false,
            rule_prefix: WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX.to_owned(),
            active_block_rules: Vec::new(),
            total_matched_rules: 0,
            status_summary: format!("只读探测 Windows 防火墙出站规则失败：{err}"),
        },
    }
}

#[cfg(windows)]
fn decode_windows_console_bytes(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP};
    let Ok(in_len) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    if in_len == 0 {
        return String::new();
    }
    let wide_len =
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), in_len, std::ptr::null_mut(), 0) };
    if wide_len <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut wide = vec![0u16; wide_len as usize];
    let written = unsafe {
        MultiByteToWideChar(
            CP_ACP,
            0,
            bytes.as_ptr(),
            in_len,
            wide.as_mut_ptr(),
            wide_len,
        )
    };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    String::from_utf16_lossy(&wide[..written as usize])
}

/// 兼容英文与简体中文 Windows `netsh advfirewall firewall show rule` 输出的纯函数解析器。
pub(crate) fn summarize_firewall_output(output: &str, rule_prefix: &str) -> FirewallCheckResult {
    let matched = parse_netsh_outbound_rules(output, rule_prefix);
    let total_matched_rules = matched.len();
    let active_block_rules: Vec<FirewallRuleSummary> = matched
        .into_iter()
        .filter(|rule| {
            rule.enabled && is_outbound_direction(&rule.direction) && is_block_action(&rule.action)
        })
        .collect();

    let status_summary = if !active_block_rules.is_empty() {
        format!(
            "已检测到 {} 条生效中的 `{}` 出站阻断规则（共匹配 {} 条规则）。",
            active_block_rules.len(),
            rule_prefix,
            total_matched_rules
        )
    } else if total_matched_rules > 0 {
        format!(
            "检测到 {total_matched_rules} 条 `{rule_prefix}` 规则，但均未处于启用且出站阻止状态。"
        )
    } else {
        format!("当前系统防火墙未检测到名称包含 `{rule_prefix}` 的出站阻断规则。")
    };

    FirewallCheckResult {
        applicable: true,
        checked: true,
        rule_prefix: rule_prefix.to_owned(),
        active_block_rules,
        total_matched_rules,
        status_summary,
    }
}

fn parse_netsh_outbound_rules(output: &str, rule_prefix: &str) -> Vec<FirewallRuleSummary> {
    let prefix_lower = rule_prefix.to_ascii_lowercase();
    let mut results = Vec::new();
    let mut current: Option<FirewallRuleSummary> = None;

    let flush_current = |slot: &mut Option<FirewallRuleSummary>,
                         out: &mut Vec<FirewallRuleSummary>| {
        if let Some(rule) = slot.take() {
            if rule.name.to_ascii_lowercase().contains(&prefix_lower) {
                out.push(rule);
            }
        }
    };

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.chars().all(|c| c == '-') {
            continue;
        }
        let Some((key, value)) = split_netsh_kv(line) else {
            continue;
        };
        let key_lower = key.to_ascii_lowercase();
        if key_lower == "rule name" || key == "规则名称" {
            flush_current(&mut current, &mut results);
            current = Some(FirewallRuleSummary {
                name: value.to_owned(),
                enabled: false,
                direction: String::new(),
                action: String::new(),
                program: None,
            });
            continue;
        }
        if let Some(rule) = current.as_mut() {
            if key_lower == "enabled" || key == "已启用" {
                rule.enabled = value.eq_ignore_ascii_case("yes") || value == "是";
            } else if key_lower == "direction" || key == "方向" {
                rule.direction = value.to_owned();
            } else if key_lower == "action" || key == "操作" {
                rule.action = value.to_owned();
            } else if (key_lower == "program" || key == "程序")
                && !value.is_empty()
                && !value.eq_ignore_ascii_case("any")
                && value != "任何"
            {
                rule.program = Some(value.to_owned());
            }
        }
    }
    flush_current(&mut current, &mut results);
    results
}

fn split_netsh_kv(line: &str) -> Option<(&str, &str)> {
    // 兼容英文半角冒号 `:` 与中文全角冒号 `：`。
    let sep_idx = line.find(':').or_else(|| line.find('：'))?;
    let sep_len = line[sep_idx..].chars().next()?.len_utf8();
    let key = line[..sep_idx].trim();
    let value = line[sep_idx + sep_len..].trim();
    if key.is_empty() {
        None
    } else {
        Some((key, value))
    }
}

fn is_outbound_direction(direction: &str) -> bool {
    direction.eq_ignore_ascii_case("out") || direction == "出站"
}

fn is_block_action(action: &str) -> bool {
    action.eq_ignore_ascii_case("block") || action == "阻止"
}

/// 文件时间、索引状态和导出共用固定民用时间，绝对时戳不偏移入库。
pub fn format_datetime(unix_secs: i64) -> String {
    let Some(stamp) = chrono::DateTime::from_timestamp(unix_secs, 0) else {
        return String::new();
    };
    let zone = chrono::FixedOffset::east_opt(8 * 3600).expect("固定的有效时区");
    stamp
        .with_timezone(&zone)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 严格遵循 FIPS 180-4 标准的纯 Rust SHA-256 流式摘要器（零第三方依赖、零 `unsafe`）。
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_local_dir_all;

    #[test]
    fn sha256_matches_nist_fips_180_4_test_vectors() {
        let digest = |input: &[u8]| {
            let mut h = Sha256::new();
            h.update(input);
            h.finalize_hex()
        };
        assert_eq!(
            digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn report_clock_matches_calendar_boundaries() {
        assert_eq!(format_datetime(0), "1970-01-01 08:00:00");
        assert_eq!(format_datetime(1_700_000_000), "2023-11-15 06:13:20");
        assert_eq!(format_datetime(1_709_251_199), "2024-03-01 07:59:59");
        assert_eq!(format_datetime(57_599), "1970-01-01 23:59:59");
        assert_eq!(format_datetime(57_600), "1970-01-02 00:00:00");
    }

    #[test]
    fn netsh_parser_supports_both_english_and_chinese_windows_outputs() {
        let sample = "\
Rule Name:                            Xunshu Offline - Main UI
----------------------------------------------------------------------
Enabled:                              Yes
Direction:                            Out
Action:                               Block
Program:                              C:\\Program Files\\Xunshu\\xunshu.exe

规则名称:                             Xunshu Offline - CLI
----------------------------------------------------------------------
已启用:                               是
方向:                                 出站
操作:                                 阻止
程序:                                 C:\\Program Files\\Xunshu\\xs-cli.exe

Rule Name:                            Xunshu Offline - Disabled Rule
----------------------------------------------------------------------
Enabled:                              No
Direction:                            Out
Action:                               Block
Program:                              Any

Rule Name:                            Unrelated System Rule
----------------------------------------------------------------------
Enabled:                              Yes
Direction:                            Out
Action:                               Allow
";
        let summary = summarize_firewall_output(sample, WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX);
        assert!(summary.checked);
        assert_eq!(summary.total_matched_rules, 3);
        assert_eq!(summary.active_block_rules.len(), 2);
        assert_eq!(
            summary.active_block_rules[0].name,
            "Xunshu Offline - Main UI"
        );
        assert_eq!(summary.active_block_rules[1].name, "Xunshu Offline - CLI");
        assert_eq!(
            summary.active_block_rules[1].program.as_deref(),
            Some(r"C:\Program Files\Xunshu\xs-cli.exe")
        );
    }

    #[test]
    fn generate_and_render_compliance_report_hashes_binaries_and_checks_boundaries() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root =
            std::env::temp_dir().join(format!("xs-compliance-test-{}-{nonce}", std::process::id()));
        let exe_dir = temp_root.join("bin");
        let data_dir = temp_root.join("data");
        create_local_dir_all(&exe_dir).unwrap();
        create_local_dir_all(&data_dir).unwrap();

        let fake_exe = exe_dir.join("xunshu.exe");
        let fake_dll = exe_dir.join("core.dll");
        let readme = exe_dir.join("README.txt");
        fs::write(&fake_exe, b"abc").unwrap();
        fs::write(&fake_dll, b"").unwrap();
        fs::write(&readme, b"ignored text file").unwrap();

        let report = generate_compliance_report(&exe_dir, &data_dir).unwrap();
        assert_eq!(report.os, std::env::consts::OS);
        assert_eq!(report.arch, std::env::consts::ARCH);
        assert!(report.data_dir_boundary.is_local_valid);
        assert!(report.data_dir_boundary.exists);
        assert_eq!(report.binaries.len(), 2);
        assert_eq!(report.binaries[0].relative_path, "core.dll");
        assert_eq!(
            report.binaries[0].sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(report.binaries[1].relative_path, "xunshu.exe");
        assert_eq!(
            report.binaries[1].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // 场景 1：未发现同目录 release.json（便携/开发运行态）。
        assert!(!report.release_manifest.manifest_present);
        assert_eq!(report.release_manifest.summary, MANIFEST_STATUS_MISSING);
        assert!(report
            .binaries
            .iter()
            .all(|b| b.manifest_status == MANIFEST_STATUS_MISSING && b.manifest_matched.is_none()));
        assert!(!report.unchecked_scope.is_empty());

        // JSON 序列化往返验证。
        let json = serde_json::to_string(&report).unwrap();
        let decoded: ComplianceReport = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, report);

        // Markdown 诚实分节渲染验证。
        let md = render_compliance_markdown(&report);
        assert!(md.contains("寻枢（Xunshu）纯本地零联网合规自检报告"));
        assert!(md.contains("已检测到的本机配置与二进制指纹比对"));
        assert!(md.contains("探针执行失败或受限项"));
        assert!(md.contains("未检查范围与边界声明"));
        assert!(md.contains("不可替代第三方渗透测试"));
        assert!(md.contains("xunshu.exe"));
        assert!(md.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert!(md.contains(MANIFEST_STATUS_MISSING));
        assert!(md.contains("Xunshu Offline"));

        // 非法网络数据目录应被拦截标记为不合规。
        let unc_report =
            generate_compliance_report(&exe_dir, Path::new(r"\\server\share")).unwrap();
        assert!(!unc_report.data_dir_boundary.is_local_valid);
        assert!(!unc_report.zero_network_verified);

        let _ = fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn release_manifest_verification_detects_match_tamper_unlisted_and_missing() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = std::env::temp_dir().join(format!(
            "xs-compliance-manifest-{}-{nonce}",
            std::process::id()
        ));
        let exe_dir = temp_root.join("bin");
        let data_dir = temp_root.join("data");
        create_local_dir_all(&exe_dir).unwrap();
        create_local_dir_all(&data_dir).unwrap();

        let fake_exe = exe_dir.join("xunshu.exe");
        let fake_dll = exe_dir.join("core.dll");
        fs::write(&fake_exe, b"abc").unwrap();
        fs::write(&fake_dll, b"").unwrap();

        let manifest_path = exe_dir.join(RELEASE_MANIFEST_FILENAME);
        let valid_manifest = r#"{
  "schema": 1,
  "version": "0.19.0",
  "platform": "windows",
  "files": {
    "core.dll": {
      "bytes": 0,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    },
    "xunshu.exe": {
      "bytes": 3,
      "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    }
  }
}"#;
        fs::write(&manifest_path, valid_manifest).unwrap();

        // 场景 2：同目录 release.json 存在且全部 SHA-256 一致。
        let matched_report = generate_compliance_report(&exe_dir, &data_dir).unwrap();
        assert!(matched_report.release_manifest.manifest_present);
        assert!(matched_report.release_manifest.manifest_valid);
        assert_eq!(
            matched_report.release_manifest.manifest_version.as_deref(),
            Some("0.19.0")
        );
        assert_eq!(matched_report.release_manifest.matched_count, 2);
        assert_eq!(matched_report.release_manifest.mismatched_count, 0);
        assert_eq!(matched_report.release_manifest.unlisted_count, 0);
        assert!(matched_report.release_manifest.missing_from_disk.is_empty());
        assert!(matched_report
            .binaries
            .iter()
            .all(|b| b.manifest_status == MANIFEST_STATUS_MATCHED
                && b.manifest_matched == Some(true)));
        let matched_md = render_compliance_markdown(&matched_report);
        assert!(matched_md.contains("| `xunshu.exe` | 3 | `ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad` | 一致 |"));

        // 场景 3：篡改 xunshu.exe 且新增一个清单未包含的 extra.dll，必须准确检出不一致并置 zero_network_verified = false。
        fs::write(&fake_exe, b"tampered-binary").unwrap();
        fs::write(exe_dir.join("extra.dll"), b"extra").unwrap();
        let tampered_report = generate_compliance_report(&exe_dir, &data_dir).unwrap();
        assert!(tampered_report.release_manifest.manifest_present);
        assert!(tampered_report.release_manifest.manifest_valid);
        assert_eq!(tampered_report.release_manifest.matched_count, 1);
        assert_eq!(tampered_report.release_manifest.mismatched_count, 1);
        assert_eq!(tampered_report.release_manifest.unlisted_count, 1);
        assert!(!tampered_report.zero_network_verified);
        assert!(tampered_report
            .probe_failures
            .iter()
            .any(|f| f.contains("xunshu.exe") && f.contains("不一致")));
        let exe_entry = tampered_report
            .binaries
            .iter()
            .find(|b| b.relative_path == "xunshu.exe")
            .unwrap();
        assert_eq!(exe_entry.manifest_matched, Some(false));
        assert!(exe_entry.manifest_status.starts_with("不一致(期望 "));
        let extra_entry = tampered_report
            .binaries
            .iter()
            .find(|b| b.relative_path == "extra.dll")
            .unwrap();
        assert_eq!(extra_entry.manifest_status, MANIFEST_STATUS_UNLISTED);

        let tampered_md = render_compliance_markdown(&tampered_report);
        assert!(tampered_md.contains(
            "不一致(期望 ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad 实测 "
        ));
        assert!(tampered_md.contains("清单未包含"));

        let _ = fs::remove_dir_all(&temp_root);
    }
}
