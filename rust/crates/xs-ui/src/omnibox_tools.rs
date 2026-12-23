//! 寻枢统一搜索框离线工具（政务财务计算器、人民币大写金额转换）与政策证据摘录篮。
//! 全部纯本地计算，零网络请求。

use serde::{Deserialize, Serialize};
use std::path::Path;

/// 统一搜索框即时离线工具计算结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuickToolResult {
    pub kind: &'static str,
    pub title: String,
    pub subtitle: String,
    pub copy_value: String,
}

/// 识别并计算离线工具命令：
/// - `=1250*1.13` 或 `calc 100+200`：安全四则运算（支持括号、小数、百分比）
/// - `rmb 12580.5` 或 `大写 12580.5`：人民币金额转政务报销标准中文大写
pub(crate) fn evaluate_quick_tool(raw_query: &str) -> Option<QuickToolResult> {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed
        .strip_prefix("rmb ")
        .or_else(|| trimmed.strip_prefix("RMB "))
        .or_else(|| trimmed.strip_prefix("大写 "))
        .or_else(|| trimmed.strip_prefix("金额 "))
    {
        let value = rest.trim().replace([',', '，', '￥', '¥', '元'], "");
        let amount = value.parse::<f64>().ok()?;
        let upper = format_rmb_uppercase(amount)?;
        return Some(QuickToolResult {
            kind: "政务大写金额",
            title: upper.clone(),
            subtitle: format!("输入金额 ¥{:.2} · 回车复制大写金额", amount),
            copy_value: upper,
        });
    }

    let expr = trimmed
        .strip_prefix('=')
        .or_else(|| trimmed.strip_prefix("calc "))
        .or_else(|| trimmed.strip_prefix("CALC "));
    if let Some(expr) = expr {
        let value = eval_arithmetic(expr.trim())?;
        let formatted = format_number(value);
        let rmb_hint = format_rmb_uppercase(value)
            .map(|u| format!(" · 大写：{u}"))
            .unwrap_or_default();
        return Some(QuickToolResult {
            kind: "离线计算器",
            title: format!("= {formatted}"),
            subtitle: format!("{} = {formatted}{rmb_hint} · 回车复制结果", expr.trim()),
            copy_value: formatted,
        });
    }

    None
}

fn format_number(value: f64) -> String {
    if !value.is_finite() {
        return "无效数值".into();
    }
    if (value - value.round()).abs() < 1e-9 && value.abs() < 1e15 {
        format!("{}", value.round() as i64)
    } else {
        let s = format!("{value:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// 人民币金额转财务报销标准中文大写（支持至万亿元级，精确到分）。
pub(crate) fn format_rmb_uppercase(amount: f64) -> Option<String> {
    if !amount.is_finite() || amount < 0.0 || amount >= 1e13 {
        return None;
    }
    let cents_total = (amount * 100.0).round() as u64;
    if cents_total == 0 {
        return Some("零元整".into());
    }

    const DIGITS: [char; 10] = ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖'];
    const SMALL_UNITS: [&str; 4] = ["", "拾", "佰", "仟"];
    const BIG_UNITS: [&str; 4] = ["", "万", "亿", "万亿"];

    let yuan = cents_total / 100;
    let jiao = ((cents_total / 10) % 10) as usize;
    let fen = (cents_total % 10) as usize;

    let mut result = String::new();
    if yuan > 0 {
        let mut sections = Vec::new();
        let mut rem = yuan;
        while rem > 0 {
            sections.push((rem % 10_000) as u32);
            rem /= 10_000;
        }
        let mut need_zero = false;
        for (idx, &sec) in sections.iter().enumerate().rev() {
            if sec == 0 {
                need_zero = true;
                continue;
            }
            if need_zero || (!result.is_empty() && sec < 1000) {
                result.push('零');
            }
            need_zero = false;
            let digits = [
                (sec / 1000) as usize,
                ((sec / 100) % 10) as usize,
                ((sec / 10) % 10) as usize,
                (sec % 10) as usize,
            ];
            let mut zero_pending = false;
            let mut started = false;
            for (pos, &d) in digits.iter().enumerate() {
                if d == 0 {
                    if started {
                        zero_pending = true;
                    }
                } else {
                    if zero_pending {
                        result.push('零');
                        zero_pending = false;
                    }
                    result.push(DIGITS[d]);
                    result.push_str(SMALL_UNITS[3 - pos]);
                    started = true;
                }
            }
            result.push_str(BIG_UNITS[idx]);
        }
        result.push('元');
    }

    match (jiao, fen) {
        (0, 0) => result.push('整'),
        (j, 0) => {
            result.push(DIGITS[j]);
            result.push('角');
            result.push('整');
        }
        (0, f) => {
            if yuan > 0 {
                result.push('零');
            }
            result.push(DIGITS[f]);
            result.push('分');
        }
        (j, f) => {
            result.push(DIGITS[j]);
            result.push('角');
            result.push(DIGITS[f]);
            result.push('分');
        }
    }
    Some(result)
}

/// 安全无递归爆炸的四则算术求值器（支持 `+ - * / ( ) %`）。
pub(crate) fn eval_arithmetic(input: &str) -> Option<f64> {
    if input.is_empty() || input.len() > 256 {
        return None;
    }
    let normalized = input
        .replace('×', "*")
        .replace('÷', "/")
        .replace('（', "(")
        .replace('）', ")");
    let mut parser = ExprParser {
        bytes: normalized.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let val = parser.parse_expr()?;
    parser.skip_ws();
    if parser.pos == parser.bytes.len() && val.is_finite() {
        Some(val)
    } else {
        None
    }
}

struct ExprParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl ExprParser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut left = self.parse_term()?;
        while let Some(op) = self.peek() {
            match op {
                b'+' => {
                    self.pos += 1;
                    left += self.parse_term()?;
                }
                b'-' => {
                    self.pos += 1;
                    left -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut left = self.parse_unary()?;
        while let Some(op) = self.peek() {
            match op {
                b'*' => {
                    self.pos += 1;
                    left *= self.parse_unary()?;
                }
                b'/' => {
                    self.pos += 1;
                    let right = self.parse_unary()?;
                    if right.abs() < f64::EPSILON {
                        return None;
                    }
                    left /= right;
                }
                _ => break,
            }
        }
        Some(left)
    }

    fn parse_unary(&mut self) -> Option<f64> {
        match self.peek()? {
            b'+' => {
                self.pos += 1;
                self.parse_unary()
            }
            b'-' => {
                self.pos += 1;
                Some(-self.parse_unary()?)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        if self.peek()? == b'(' {
            self.depth += 1;
            if self.depth > 32 {
                return None;
            }
            self.pos += 1;
            let value = self.parse_expr()?;
            if self.peek()? != b')' {
                return None;
            }
            self.pos += 1;
            self.depth -= 1;
            return Some(value);
        }
        self.skip_ws();
        let start = self.pos;
        let mut seen_dot = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() {
                self.pos += 1;
            } else if b == b'.' && !seen_dot {
                seen_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        let mut num = std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<f64>()
            .ok()?;
        if self.peek() == Some(b'%') {
            self.pos += 1;
            num /= 100.0;
        }
        Some(num)
    }
}

/// 摘录条目与磁盘原文件的修订一致性状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipFreshness {
    /// 磁盘原文件对象修订与摘录记录完全一致，可作为当前有效依据。
    Current,
    /// 磁盘原文件已被修改或替换，当前摘录属于旧版。
    Modified,
    /// 磁盘原文件已删除或不可达，当前摘录属于旧版。
    Missing,
    /// 历史兼容摘录缺少修订指纹，暂无法核验最新性。
    Unknown,
}

impl ClipFreshness {
    pub(crate) fn is_stale(self) -> bool {
        matches!(self, Self::Modified | Self::Missing)
    }

    pub(crate) fn stale_badge(self) -> Option<&'static str> {
        match self {
            Self::Modified => Some("旧版摘录（原文件已变动，非当前依据）"),
            Self::Missing => Some("旧版摘录（原文件已删除，非当前依据）"),
            Self::Current | Self::Unknown => None,
        }
    }
}

/// 政务“政策证据摘录篮”单条证据项。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CitationClip {
    pub path: String,
    pub doc_title: String,
    pub doc_no: Option<String>,
    pub location_label: String,
    pub excerpt: String,
    pub sensitive: bool,
    /// 摘录加入时记录的底层文件对象修订版本（向后兼容旧数据，缺省为 `None`）。
    #[serde(default)]
    pub file_revision: Option<xs_platform::FileRevision>,
    /// 摘录记录时的 Unix 秒级时间戳（向后兼容旧数据，缺省为 0）。
    #[serde(default)]
    pub recorded_at_unix: u64,
}

impl CitationClip {
    /// 对比磁盘当前 `FileRevision::at_path`，核验该摘录是否仍为原文件当前版本。
    pub(crate) fn check_freshness(&self) -> ClipFreshness {
        let path = Path::new(&self.path);
        match self.file_revision {
            Some(expected) => match xs_platform::FileRevision::at_path(path) {
                Ok(current) if current == expected => ClipFreshness::Current,
                Ok(_) => ClipFreshness::Modified,
                Err(xs_platform::PlatformError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    ClipFreshness::Missing
                }
                Err(_) => {
                    if std::fs::symlink_metadata(path).is_err() {
                        ClipFreshness::Missing
                    } else {
                        ClipFreshness::Modified
                    }
                }
            },
            None => match std::fs::symlink_metadata(path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => ClipFreshness::Missing,
                _ => ClipFreshness::Unknown,
            },
        }
    }
}

/// 政策证据摘录篮：用于公文/报告起草时快速收集多文档原文依据与出处。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct EvidenceBasket {
    pub items: Vec<CitationClip>,
}

impl EvidenceBasket {
    pub(crate) fn add(&mut self, clip: CitationClip) -> bool {
        if self.items.len() >= 100 {
            return false;
        }
        if self
            .items
            .iter()
            .any(|item| item.path == clip.path && item.excerpt == clip.excerpt)
        {
            return false;
        }
        self.items.push(clip);
        true
    }

    pub(crate) fn remove(&mut self, index: usize) {
        if index < self.items.len() {
            self.items.remove(index);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    /// 批量检测篮内全部条目的修订新鲜度。
    pub(crate) fn freshness_report(&self) -> Vec<ClipFreshness> {
        self.items
            .iter()
            .map(CitationClip::check_freshness)
            .collect()
    }

    /// 一键移除所有原文件已变动或已删除的旧版摘录，返回移除条数。
    pub(crate) fn remove_stale(&mut self) -> usize {
        let before = self.items.len();
        self.items.retain(|item| !item.check_freshness().is_stale());
        before.saturating_sub(self.items.len())
    }

    /// 清理所有不再位于当前授权根目录集合内的摘录条目（仅清内存缓存，绝不删除用户磁盘文件）。
    pub(crate) fn purge_outside_roots(&mut self, authorized_roots: &[String]) -> usize {
        let before = self.items.len();
        if authorized_roots.is_empty() {
            self.items.clear();
            return before;
        }
        self.items.retain(|item| {
            authorized_roots
                .iter()
                .any(|root| crate::query_plan::path_is_within(&item.path, root))
        });
        before.saturating_sub(self.items.len())
    }

    fn format_markdown_slice(items: &[&CitationClip]) -> String {
        let mut out = String::from("# 政策与材料证据摘录清单\n\n");
        for (idx, item) in items.iter().enumerate() {
            let file_name = Path::new(&item.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&item.path);
            let title = if item.doc_title.trim().is_empty() {
                file_name
            } else {
                item.doc_title.trim()
            };
            let doc_no = item
                .doc_no
                .as_deref()
                .map(|n| format!("（{n}）"))
                .unwrap_or_default();
            let sensitive_tag = if item.sensitive {
                " [注意：含敏感/涉密标识]"
            } else {
                ""
            };
            out.push_str(&format!(
                "{}. **《{}》{}** — {}`{}`{}\n> {}\n\n",
                idx + 1,
                title,
                doc_no,
                item.location_label,
                if item.location_label.is_empty() {
                    ""
                } else {
                    " · "
                },
                sensitive_tag,
                item.excerpt.trim().replace('\n', "\n> ")
            ));
        }
        out
    }

    /// 导出规范政务引文 Markdown（自动附带文件名、发文字号、页码/段号出处）。
    #[cfg(test)]
    pub(crate) fn format_markdown(&self) -> String {
        let refs: Vec<&CitationClip> = self.items.iter().collect();
        Self::format_markdown_slice(&refs)
    }

    /// 仅导出仍为当前有效版本的规范政务引文 Markdown，自动排除旧版摘录并返回 `(markdown, exported_count, skipped_stale)`。
    pub(crate) fn format_markdown_current_only(&self) -> (String, usize, usize) {
        let mut valid = Vec::new();
        let mut skipped_stale = 0usize;
        for item in &self.items {
            if item.check_freshness().is_stale() {
                skipped_stale += 1;
            } else {
                valid.push(item);
            }
        }
        (
            Self::format_markdown_slice(&valid),
            valid.len(),
            skipped_stale,
        )
    }

    /// 导出供本地大模型（MCP / 粘贴）使用的安全脱敏上下文（自动跳过涉密条目）。
    #[cfg(test)]
    pub(crate) fn format_safe_ai_context(&self) -> (String, usize) {
        let mut out = String::new();
        let mut skipped = 0usize;
        for item in &self.items {
            if item.sensitive {
                skipped += 1;
                continue;
            }
            let doc_no = item
                .doc_no
                .as_deref()
                .map(|n| format!(" [{n}]"))
                .unwrap_or_default();
            out.push_str(&format!(
                "[来源：{}{} | 位置：{}]\n{}\n\n",
                item.doc_title,
                doc_no,
                item.location_label,
                item.excerpt.trim()
            ));
        }
        (out, skipped)
    }

    /// 仅导出当前有效且非涉密的安全 AI 上下文，返回 `(text, exported_count, skipped_sensitive, skipped_stale)`。
    pub(crate) fn format_safe_ai_context_current_only(&self) -> (String, usize, usize, usize) {
        let mut out = String::new();
        let mut exported = 0usize;
        let mut skipped_sensitive = 0usize;
        let mut skipped_stale = 0usize;
        for item in &self.items {
            if item.check_freshness().is_stale() {
                skipped_stale += 1;
                continue;
            }
            if item.sensitive {
                skipped_sensitive += 1;
                continue;
            }
            let doc_no = item
                .doc_no
                .as_deref()
                .map(|n| format!(" [{n}]"))
                .unwrap_or_default();
            out.push_str(&format!(
                "[来源：{}{} | 位置：{}]\n{}\n\n",
                item.doc_title,
                doc_no,
                item.location_label,
                item.excerpt.trim()
            ));
            exported += 1;
        }
        (out, exported, skipped_sensitive, skipped_stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic_and_rmb_uppercase_work_offline() {
        let r = evaluate_quick_tool("=(1200 + 300) * 1.13").unwrap();
        assert_eq!(r.copy_value, "1695");
        let rmb = evaluate_quick_tool("rmb 12580.5").unwrap();
        assert_eq!(rmb.copy_value, "壹万贰仟伍佰捌拾元伍角整");
        assert_eq!(format_rmb_uppercase(10005.08).unwrap(), "壹万零伍元零捌分");
        assert_eq!(format_rmb_uppercase(0.0).unwrap(), "零元整");
    }

    #[test]
    fn evidence_basket_formats_citations_and_filters_sensitive_for_ai() {
        let mut basket = EvidenceBasket::default();
        assert!(basket.add(CitationClip {
            path: r"D:\公文\通知.ofd".into(),
            doc_title: "关于专项资金管理的通知".into(),
            doc_no: Some("财预〔2026〕12号".into()),
            location_label: "第 3 页".into(),
            excerpt: "严禁截留挪用专项资金。".into(),
            sensitive: false,
            file_revision: None,
            recorded_at_unix: 0,
        }));
        assert!(basket.add(CitationClip {
            path: r"D:\内部\密件.docx".into(),
            doc_title: "涉密通报".into(),
            doc_no: None,
            location_label: "第 1 段".into(),
            excerpt: "内部机密数据".into(),
            sensitive: true,
            file_revision: None,
            recorded_at_unix: 0,
        }));
        let md = basket.format_markdown();
        assert!(md.contains("财预〔2026〕12号"));
        assert!(md.contains("含敏感/涉密标识"));
        let (safe, skipped) = basket.format_safe_ai_context();
        assert_eq!(skipped, 1);
        assert!(safe.contains("严禁截留挪用专项资金"));
        assert!(!safe.contains("内部机密数据"));
    }

    #[test]
    fn citation_clip_detects_modified_and_missing_files_and_purges_revoked_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("授权A");
        let root_b = tmp.path().join("授权B");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        let file_keep = root_a.join("保持.txt");
        let file_mod = root_a.join("变更.txt");
        let file_del = root_a.join("已删.txt");
        let file_revoked = root_b.join("被撤销.txt");
        std::fs::write(&file_keep, "旧版有效条款").unwrap();
        std::fs::write(&file_mod, "原始内容第一版").unwrap();
        std::fs::write(&file_del, "即将删除的内容").unwrap();
        std::fs::write(&file_revoked, "另一目录条款").unwrap();

        let rev_keep = xs_platform::FileRevision::at_path(&file_keep).unwrap();
        let rev_mod = xs_platform::FileRevision::at_path(&file_mod).unwrap();
        let rev_del = xs_platform::FileRevision::at_path(&file_del).unwrap();
        let rev_revoked = xs_platform::FileRevision::at_path(&file_revoked).unwrap();

        let mut basket = EvidenceBasket::default();
        basket.add(CitationClip {
            path: file_keep.to_string_lossy().into_owned(),
            doc_title: "保持文档".into(),
            doc_no: None,
            location_label: "第 1 行".into(),
            excerpt: "旧版有效条款".into(),
            sensitive: false,
            file_revision: Some(rev_keep),
            recorded_at_unix: 1_760_000_000,
        });
        basket.add(CitationClip {
            path: file_mod.to_string_lossy().into_owned(),
            doc_title: "变更文档".into(),
            doc_no: None,
            location_label: "第 1 行".into(),
            excerpt: "原始内容第一版".into(),
            sensitive: false,
            file_revision: Some(rev_mod),
            recorded_at_unix: 1_760_000_000,
        });
        basket.add(CitationClip {
            path: file_del.to_string_lossy().into_owned(),
            doc_title: "已删文档".into(),
            doc_no: None,
            location_label: "第 1 行".into(),
            excerpt: "即将删除的内容".into(),
            sensitive: false,
            file_revision: Some(rev_del),
            recorded_at_unix: 1_760_000_000,
        });
        basket.add(CitationClip {
            path: file_revoked.to_string_lossy().into_owned(),
            doc_title: "撤销范围文档".into(),
            doc_no: None,
            location_label: "第 1 行".into(),
            excerpt: "另一目录条款".into(),
            sensitive: false,
            file_revision: Some(rev_revoked),
            recorded_at_unix: 1_760_000_000,
        });

        // 修改 file_mod 并删除 file_del
        std::fs::write(&file_mod, "内容已被修订并追加新条款，长度不同").unwrap();
        std::fs::remove_file(&file_del).unwrap();

        let report = basket.freshness_report();
        assert_eq!(
            report,
            vec![
                ClipFreshness::Current,
                ClipFreshness::Modified,
                ClipFreshness::Missing,
                ClipFreshness::Current,
            ]
        );

        // 仅导出当前有效项：必须跳过 Modified 与 Missing
        let (md_valid, exported, skipped_stale) = basket.format_markdown_current_only();
        assert_eq!(exported, 2);
        assert_eq!(skipped_stale, 2);
        assert!(md_valid.contains("保持文档"));
        assert!(!md_valid.contains("原始内容第一版"));
        assert!(!md_valid.contains("即将删除的内容"));

        // 撤销 root_b 范围：只清内存中 root_b 的条目，绝不删磁盘文件！
        let purged = basket.purge_outside_roots(&[root_a.to_string_lossy().into_owned()]);
        assert_eq!(purged, 1);
        assert!(file_revoked.is_file(), "范围撤销清理绝不可删除用户磁盘原文");
        assert_eq!(basket.items.len(), 3);

        // 一键移除旧版摘录：只保留 Current 的保持文档
        let removed_stale = basket.remove_stale();
        assert_eq!(removed_stale, 2);
        assert_eq!(basket.items.len(), 1);
        assert_eq!(basket.items[0].doc_title, "保持文档");

        // 兼容反序列化缺少 file_revision / recorded_at_unix 的旧版 JSON
        let legacy_json = r#"{"path":"C:\\nonexistent\\old.txt","doc_title":"旧记录","doc_no":null,"location_label":"第 1 页","excerpt":"摘录","sensitive":false}"#;
        let legacy: CitationClip = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.file_revision, None);
        assert_eq!(legacy.recorded_at_unix, 0);
    }
}
