//! 政务公文结构化抽取、涉密防呆识别、64 位 SimHash 版本指纹与段落级红绿 Diff。
//!
//! 本模块采用纯 Rust 确定性状态机与编译期正则（零大模型依赖、全离线执行），
//! 依据 GB/T 9704《党政机关公文格式》抽取发文字号、发文机关、主送机关、成文日期、
//! 紧急程度、标题及涉密等级证据。

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

/// 涉密与敏感等级，按严重程度递增排序。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityLevel {
    /// 非涉密/普通公开文档。
    #[default]
    None,
    /// 内部资料/内部文件/工作秘密。
    Internal,
    /// 秘密级。
    Secret,
    /// 机密级。
    Confidential,
    /// 绝密级。
    TopSecret,
}

impl SensitivityLevel {
    /// 返回数据库与 JSON 持久化使用的 snake_case 标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Internal => "internal",
            Self::Secret => "secret",
            Self::Confidential => "confidential",
            Self::TopSecret => "top_secret",
        }
    }

    /// 从持久化字符串还原涉密等级；无法识别时保守回退为 `None`。
    pub fn from_db(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "internal" => Self::Internal,
            "secret" => Self::Secret,
            "confidential" => Self::Confidential,
            "top_secret" => Self::TopSecret,
            _ => Self::None,
        }
    }

    /// 解析查询过滤语法 `secret:...` 对应的涉密等级集合。
    pub fn from_query_filter(value: &str) -> Option<Vec<Self>> {
        let lower = value.trim().to_ascii_lowercase();
        match lower.as_str() {
            "none" | "非密" | "公开" => Some(vec![Self::None]),
            "internal" | "内部" | "内部资料" => Some(vec![Self::Internal]),
            "secret" | "秘密" => Some(vec![Self::Secret]),
            "confidential" | "机密" => Some(vec![Self::Confidential]),
            "top_secret" | "topsecret" | "绝密" => Some(vec![Self::TopSecret]),
            "any" | "涉密" | "敏感" => Some(vec![
                Self::Internal,
                Self::Secret,
                Self::Confidential,
                Self::TopSecret,
            ]),
            _ => None,
        }
    }

    /// 是否属于涉密或内部敏感文档。
    pub fn is_sensitive(self) -> bool {
        self != Self::None
    }

    /// 返回数值严重度（越高越敏感），用于自查清单排序。
    pub fn severity(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Internal => 1,
            Self::Secret => 2,
            Self::Confidential => 3,
            Self::TopSecret => 4,
        }
    }
}

/// 政务公文结构化元数据。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct GovMeta {
    /// GB/T 9704 发文字号，括号统一归一化为标准六角括号 `〔〕`。
    pub doc_no: Option<String>,
    /// 发文机关名称。
    pub issuer: Option<String>,
    /// 主送机关。
    pub recipients: Option<String>,
    /// 归一化后的成文日期（`YYYY-MM-DD`）。
    pub doc_date: Option<String>,
    /// 紧急程度（`特急` / `加急`）。
    pub urgency: Option<String>,
    /// 公文标题。
    pub title: Option<String>,
    /// 涉密或内部敏感等级。
    #[serde(default)]
    pub sensitivity: SensitivityLevel,
    /// 命中的涉密/敏感标识原始证据文本。
    pub sensitivity_evidence: Option<String>,
}

impl GovMeta {
    /// 判断是否未抽取到任何政务公文元数据或涉密标识。
    pub fn is_empty(&self) -> bool {
        self.doc_no.is_none()
            && self.issuer.is_none()
            && self.recipients.is_none()
            && self.doc_date.is_none()
            && self.urgency.is_none()
            && self.title.is_none()
            && self.sensitivity == SensitivityLevel::None
            && self.sensitivity_evidence.is_none()
    }
}

/// 段落级 Diff 操作项。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", content = "text", rename_all = "snake_case")]
pub enum DiffOp {
    /// 两版本相同的段落。
    Equal(String),
    /// 旧版本被删除的段落。
    Delete(String),
    /// 新版本新增的段落。
    Insert(String),
}

struct GovRegexes {
    doc_no: Regex,
    arabic_date: Regex,
    chinese_date: Regex,
    top_secret: Regex,
    confidential: Regex,
    secret_marked: Regex,
    secret_standalone: Regex,
    internal: Regex,
    urgency_teji: Regex,
    urgency_jiaji: Regex,
    issuer_suffix: Regex,
    title_end: Regex,
}

fn regexes() -> &'static GovRegexes {
    static RE: OnceLock<GovRegexes> = OnceLock::new();
    RE.get_or_init(|| GovRegexes {
        // 匹配 GB/T 9704 发文字号，兼容各种常见中英文括号及可选空格。
        doc_no: Regex::new(
            r"([\p{Han}]{2,12})\s*[〔\[\(（【﹝〈<]\s*((?:19|20)\d{2})\s*[〕\]\)）】﹞〉>]\s*(?:第\s*)?(\d{1,5})\s*号",
        )
        .expect("doc_no regex"),
        arabic_date: Regex::new(
            r"((?:19|20)\d{2})\s*年\s*(1[0-2]|0?[1-9])\s*月\s*(3[01]|[12]\d|0?[1-9])\s*日",
        )
        .expect("arabic_date regex"),
        chinese_date: Regex::new(
            r"([一二三四五六七八九零〇○Ｏ0壹贰叁肆伍陆柒捌玖]{4})\s*年\s*([一二三四五六七八九十壹贰叁肆伍陆柒捌玖拾]{1,3})\s*月\s*([一二三四五六七八九十廿卅壹贰叁肆伍陆柒捌玖拾]{1,4})\s*日",
        )
        .expect("chinese_date regex"),
        top_secret: Regex::new(
            r"(?:密级\s*[：:]\s*)?绝\s*密(?:\s*[★\*☆]\s*(?:长期|[0-9一二三四五六七八九十零〇两百]+年))?",
        )
        .expect("top_secret regex"),
        confidential: Regex::new(
            r"(?:密级\s*[：:]\s*)?机\s*密(?:\s*[★\*☆]\s*(?:长期|[0-9一二三四五六七八九十零〇两百]+年))?",
        )
        .expect("confidential regex"),
        secret_marked: Regex::new(
            r"(?:密级\s*[：:]\s*秘\s*密(?:\s*[★\*☆]\s*(?:长期|[0-9一二三四五六七八九十零〇两百]+年))?|秘\s*密\s*[★\*☆]\s*(?:长期|[0-9一二三四五六七八九十零〇两百]+年))",
        )
        .expect("secret_marked regex"),
        secret_standalone: Regex::new(r"^\s*秘\s*密\s*$").expect("secret_standalone regex"),
        internal: Regex::new(
            r"(?:内部资料(?:\s*注意保存)?|内部文件(?:\s*注意保存)?|内部明电|内部参阅|工作秘密|仅供内部(?:参阅|使用|传阅))",
        )
        .expect("internal regex"),
        urgency_teji: Regex::new(r"(?:紧急程度\s*[：:]\s*)?特\s*急").expect("urgency_teji regex"),
        urgency_jiaji: Regex::new(r"(?:紧急程度\s*[：:]\s*)?加\s*急").expect("urgency_jiaji regex"),
        issuer_suffix: Regex::new(
            r"(?:人民政府|办公厅|办公室|委员会|发改委|管理局|监督管理局|税务局|财政局|财政厅|审计局|审计厅|民政局|民政厅|司法局|司法厅|公安局|公安厅|教育局|教育厅|国务院|部|厅|局|委|署|院|会)(?:文件)?$",
        )
        .expect("issuer_suffix regex"),
        title_end: Regex::new(
            r"(?:的通知|的决定|的意见|的请示|的报告|的函|的纪要|的批复|的通告|的公告|的命令|的通报|的议案|的决议|的公报|的办法|的规定|的细则|的方案|的规划|的条例|通知|决定|意见|请示|报告|纪要|批复)$",
        )
        .expect("title_end regex"),
    })
}

/// 将任意括号形式的发文字号归一化为 GB/T 9704 标准六角括号格式（如 `国发〔2026〕15号`）。
pub fn normalize_doc_no(raw: &str) -> Option<String> {
    let re = &regexes().doc_no;
    let caps = re.captures(raw)?;
    let prefix = clean_doc_no_prefix(caps.get(1)?.as_str())?;
    let year = caps.get(2)?.as_str();
    let seq = caps.get(3)?.as_str().trim_start_matches('0');
    let seq = if seq.is_empty() { "0" } else { seq };
    Some(format!("{prefix}〔{year}〕{seq}号"))
}

/// 从发文字号候选中剔除正文中误吸入的前导动词（如“根据”“按照”“转发”）。
fn clean_doc_no_prefix(raw: &str) -> Option<&str> {
    const NOISE_PREFIXES: &[&str] = &[
        "贯彻落实",
        "根据",
        "按照",
        "依据",
        "转发",
        "印发",
        "执行",
        "参照",
        "详见",
        "见",
        "以",
        "将",
        "按",
    ];
    let mut prefix = raw;
    for noise in NOISE_PREFIXES {
        if let Some(stripped) = prefix.strip_prefix(noise) {
            if stripped.chars().count() >= 2 {
                prefix = stripped;
                break;
            }
        }
    }
    if prefix.chars().count() >= 2 {
        Some(prefix)
    } else {
        None
    }
}

/// 涉密红线识别单次扫描的最大头部字节上限（256 KiB），兼顾全文本覆盖与 OOM 防护。
const MAX_SENSITIVE_SCAN_BYTES: usize = 256 * 1024;
/// 超长文档超过 256 KiB 时额外补扫的尾部字节窗口（32 KiB），防止末段落款/附注中的密级标记漏检。
const MAX_SENSITIVE_TAIL_BYTES: usize = 32 * 1024;

/// 从全文中以纯 Rust 确定性规则抽取政务公文元数据与涉密证据。
pub fn extract_gov_meta(full_text: &str) -> GovMeta {
    let mut meta = GovMeta::default();
    if full_text.trim().is_empty() {
        return meta;
    }

    // 版头/文尾窗口用于抽取公文版式要素；涉密标识覆盖全文本（前 256 KiB + 超长文档尾部 32 KiB）。
    let head = slice_head_chars(full_text, 4000);
    let tail = slice_tail_chars(full_text, 2000);

    let head_lines: Vec<&str> = head
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let tail_lines: Vec<&str> = tail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    // 1. 涉密/敏感标识检测（最高优先级覆盖低优先级）
    let (sensitivity, evidence) = detect_sensitivity_in_text(full_text);
    meta.sensitivity = sensitivity;
    meta.sensitivity_evidence = evidence;

    // 2. 紧急程度（通常位于版头左上角）
    meta.urgency = detect_urgency(&head_lines);

    // 3. 发文字号（优先匹配版头独立短行，其次版头全文）
    meta.doc_no = detect_doc_no(&head_lines, head);

    // 4. 公文标题（支持跨 1~3 行折行拼接）
    meta.title = detect_title(&head_lines);

    // 5. 发文机关（优先版头红头，其次文尾落款，最后发文字号代字）
    meta.issuer = detect_issuer(&head_lines, &tail_lines, meta.doc_no.as_deref());

    // 6. 主送机关
    meta.recipients = detect_recipients(&head_lines);

    // 7. 成文日期（公文规范通常在文尾落款处，尾部未命中时回退检查版头）
    meta.doc_date = extract_date_from_region(tail).or_else(|| extract_date_from_region(head));

    meta
}

/// 在全文本窗口（前 256 KiB + 超长文本尾部 32 KiB）内执行涉密红线识别。
pub(crate) fn detect_sensitivity_in_text(full_text: &str) -> (SensitivityLevel, Option<String>) {
    let scan_head = slice_head_bytes(full_text, MAX_SENSITIVE_SCAN_BYTES);
    if scan_head.len() < full_text.len() {
        let scan_tail = slice_tail_bytes(full_text, MAX_SENSITIVE_TAIL_BYTES);
        detect_sensitivity_regions(&[scan_head, scan_tail])
    } else {
        detect_sensitivity_regions(&[scan_head])
    }
}

fn slice_head_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn slice_tail_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn slice_head_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn slice_tail_chars(text: &str, max_chars: usize) -> &str {
    let total = text.chars().count();
    if total <= max_chars {
        return text;
    }
    match text.char_indices().nth(total - max_chars) {
        Some((idx, _)) => &text[idx..],
        None => text,
    }
}

fn detect_sensitivity_regions(regions: &[&str]) -> (SensitivityLevel, Option<String>) {
    let re = regexes();

    for &region in regions {
        for mat in re.top_secret.find_iter(region) {
            if !has_negation_before(region, mat.start()) {
                return (
                    SensitivityLevel::TopSecret,
                    Some(collapse_spaces(mat.as_str())),
                );
            }
        }
    }

    for &region in regions {
        for mat in re.confidential.find_iter(region) {
            if !has_negation_before(region, mat.start())
                && !has_commercial_prefix(region, mat.start())
            {
                return (
                    SensitivityLevel::Confidential,
                    Some(collapse_spaces(mat.as_str())),
                );
            }
        }
    }

    for &region in regions {
        for mat in re.secret_marked.find_iter(region) {
            if !has_negation_before(region, mat.start()) {
                return (
                    SensitivityLevel::Secret,
                    Some(collapse_spaces(mat.as_str())),
                );
            }
        }
        for line in region.lines() {
            if re.secret_standalone.is_match(line) {
                return (SensitivityLevel::Secret, Some(collapse_spaces(line)));
            }
        }
    }

    for &region in regions {
        for mat in re.internal.find_iter(region) {
            if !has_negation_before(region, mat.start()) {
                return (
                    SensitivityLevel::Internal,
                    Some(collapse_spaces(mat.as_str())),
                );
            }
        }
    }

    (SensitivityLevel::None, None)
}

fn has_negation_before(text: &str, start: usize) -> bool {
    let prefix = &text[..start];
    let last_chars: String = prefix
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    last_chars.ends_with('非')
        || last_chars.ends_with("不涉")
        || last_chars.ends_with("不含")
        || last_chars.ends_with("并非")
}

fn has_commercial_prefix(text: &str, start: usize) -> bool {
    let prefix = &text[..start];
    prefix.ends_with("商业") || prefix.ends_with("企业")
}

fn collapse_spaces(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn detect_urgency(head_lines: &[&str]) -> Option<String> {
    let re = regexes();
    for line in head_lines.iter().take(15) {
        let count = line.chars().count();
        if count <= 24 || line.contains("紧急程度") {
            if re.urgency_teji.is_match(line) {
                return Some("特急".to_owned());
            }
            if re.urgency_jiaji.is_match(line) {
                return Some("加急".to_owned());
            }
        }
    }
    None
}

fn detect_doc_no(head_lines: &[&str], head: &str) -> Option<String> {
    // 优先检查版头前 20 行的独立短行，避免误抓正文中引用的上位文件字号。
    for line in head_lines.iter().take(20) {
        let len = line.chars().count();
        if len <= 32 {
            if let Some(normalized) = normalize_doc_no(line) {
                return Some(normalized);
            }
        }
    }
    normalize_doc_no(head)
}

fn detect_title(head_lines: &[&str]) -> Option<String> {
    let re = regexes();
    let limit = head_lines.len().min(30);
    for idx in 0..limit {
        let line = head_lines[idx];
        if line.contains("关于") && !line.ends_with('：') && !line.ends_with(':') {
            // 最多合并后续 2 行短行，兼容红头文件标题折行。
            let mut combined = line.to_owned();
            if re.title_end.is_match(&combined) && combined.chars().count() <= 100 {
                return Some(combined);
            }
            for extra in head_lines.iter().take(limit).skip(idx + 1).take(2) {
                if extra.ends_with('：')
                    || extra.ends_with(':')
                    || normalize_doc_no(extra).is_some()
                {
                    break;
                }
                combined.push_str(extra);
                if re.title_end.is_match(&combined) && combined.chars().count() <= 120 {
                    return Some(combined);
                }
            }
        }
    }
    // 回退：检查无“关于”前缀但符合典型公文文种结尾的独立标题行（如“XX工作方案”“XX会议纪要”）。
    for line in head_lines.iter().take(15) {
        let count = line.chars().count();
        if (6..=60).contains(&count)
            && !line.ends_with('：')
            && !line.ends_with(':')
            && !line.ends_with('。')
            && !line.contains("文件")
            && re.title_end.is_match(line)
        {
            return Some((*line).to_owned());
        }
    }
    None
}

fn detect_issuer(head_lines: &[&str], tail_lines: &[&str], doc_no: Option<&str>) -> Option<String> {
    let re = regexes();
    // 1. 优先识别版头红头机关名称
    for line in head_lines.iter().take(10) {
        let cleaned = line.replace(' ', "");
        let count = cleaned.chars().count();
        if (3..=36).contains(&count)
            && !cleaned.contains("关于")
            && !cleaned.ends_with('：')
            && !cleaned.ends_with(':')
            && !cleaned.contains('〔')
            && !cleaned.contains('[')
            && re.issuer_suffix.is_match(&cleaned)
        {
            let issuer = cleaned.strip_suffix("文件").unwrap_or(&cleaned);
            if issuer.chars().count() >= 2 {
                return Some(issuer.to_owned());
            }
        }
    }

    // 2. 其次识别文尾成文日期上方的落款机关
    for (idx, line) in tail_lines.iter().enumerate() {
        if extract_date_from_region(line).is_some() && idx > 0 {
            let candidate = tail_lines[idx - 1].replace(' ', "");
            let count = candidate.chars().count();
            if (3..=36).contains(&count) && re.issuer_suffix.is_match(&candidate) {
                let issuer = candidate.strip_suffix("文件").unwrap_or(&candidate);
                return Some(issuer.to_owned());
            }
        }
    }

    // 3. 回退到发文字号机关代字
    if let Some(no) = doc_no {
        if let Some((prefix, _)) = no.split_once('〔') {
            if !prefix.is_empty() {
                return Some(prefix.to_owned());
            }
        }
    }
    None
}

fn detect_recipients(head_lines: &[&str]) -> Option<String> {
    const RECIPIENT_KEYWORDS: &[&str] = &[
        "各区",
        "各县",
        "各市",
        "各省",
        "各部门",
        "各单位",
        "各司局",
        "各处室",
        "各直属",
        "各有关",
        "人民政府",
        "委员会",
        "办公厅",
        "办公室",
        "党委",
        "厅",
        "局",
        "部",
        "委",
        "院",
        "中心",
        "公司",
    ];
    const EXCLUDE_PREFIXES: &[&str] = &[
        "抄送",
        "附件",
        "联系人",
        "联系电话",
        "主题词",
        "密级",
        "紧急程度",
        "印发",
        "一、",
        "二、",
        "三、",
        "（一）",
        "（二）",
    ];

    for line in head_lines.iter().take(35) {
        if !(line.ends_with('：') || line.ends_with(':')) {
            continue;
        }
        let count = line.chars().count();
        if !(3..=120).contains(&count) {
            continue;
        }
        if EXCLUDE_PREFIXES
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            continue;
        }
        if RECIPIENT_KEYWORDS.iter().any(|kw| line.contains(kw)) {
            return Some((*line).to_owned());
        }
    }
    None
}

fn extract_date_from_region(text: &str) -> Option<String> {
    let re = regexes();
    // 尾部多日期时优先最后一个成文日期（通常紧随落款）
    let mut best: Option<(usize, String)> = None;

    for caps in re.arabic_date.captures_iter(text) {
        let pos = caps.get(0)?.start();
        let year: u32 = caps.get(1)?.as_str().parse().ok()?;
        let month: u32 = caps.get(2)?.as_str().parse().ok()?;
        let day: u32 = caps.get(3)?.as_str().parse().ok()?;
        if valid_date(year, month, day) {
            let formatted = format!("{year:04}-{month:02}-{day:02}");
            if best.as_ref().is_none_or(|(p, _)| pos >= *p) {
                best = Some((pos, formatted));
            }
        }
    }

    for caps in re.chinese_date.captures_iter(text) {
        let pos = caps.get(0)?.start();
        if let (Some(year), Some(month), Some(day)) = (
            parse_chinese_year(caps.get(1)?.as_str()),
            parse_chinese_small_num(caps.get(2)?.as_str()),
            parse_chinese_small_num(caps.get(3)?.as_str()),
        ) {
            if valid_date(year, month, day) {
                let formatted = format!("{year:04}-{month:02}-{day:02}");
                if best.as_ref().is_none_or(|(p, _)| pos >= *p) {
                    best = Some((pos, formatted));
                }
            }
        }
    }

    best.map(|(_, d)| d)
}

fn valid_date(year: u32, month: u32, day: u32) -> bool {
    if !(1900..=2100).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    day <= max_day
}

fn chinese_digit(ch: char) -> Option<u32> {
    match ch {
        '零' | '〇' | '○' | 'Ｏ' | '0' => Some(0),
        '一' | '壹' => Some(1),
        '二' | '贰' => Some(2),
        '三' | '叁' => Some(3),
        '四' | '肆' => Some(4),
        '五' | '伍' => Some(5),
        '六' | '陆' => Some(6),
        '七' | '柒' => Some(7),
        '八' | '捌' => Some(8),
        '九' | '玖' => Some(9),
        _ => None,
    }
}

fn parse_chinese_year(text: &str) -> Option<u32> {
    let mut year = 0_u32;
    let mut count = 0_u32;
    for ch in text.chars() {
        let d = chinese_digit(ch)?;
        year = year * 10 + d;
        count += 1;
    }
    (count == 4).then_some(year)
}

fn parse_chinese_small_num(text: &str) -> Option<u32> {
    let chars: Vec<char> = text.chars().collect();
    match chars.as_slice() {
        [a] => match *a {
            '十' | '拾' => Some(10),
            '廿' => Some(20),
            '卅' => Some(30),
            other => chinese_digit(other),
        },
        [a, b] => match (*a, *b) {
            ('十' | '拾', d) => chinese_digit(d).map(|v| 10 + v),
            ('廿', d) => chinese_digit(d).map(|v| 20 + v),
            ('卅', d) => chinese_digit(d).map(|v| 30 + v),
            (d, '十' | '拾') => chinese_digit(d).map(|v| v * 10),
            _ => None,
        },
        [a, '十' | '拾', c] => {
            let tens = chinese_digit(*a)?;
            let ones = chinese_digit(*c)?;
            Some(tens * 10 + ones)
        }
        _ => None,
    }
}

/// 判断字符是否属于 CJK 统一表意文字。
fn is_han(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{2ffff}'
            | '\u{30000}'..='\u{323af}'
    )
}

/// 对特征字符串计算确定性 64 位哈希（FNV-1a + SplitMix64 终结混合，保证各 bit 分布均匀）。
fn hash_feature_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // SplitMix64 finalizer 确保极佳的雪崩效应
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// 基于中文 2-gram 与拉丁/数字词项计算 64 位 SimHash 语义指纹。
///
/// 相同或轻微修订的公文版本（如修改文号、日期或增删少量条款）具有极小的汉明距离，
/// 可用于离线“公文版本家族”聚类。
pub fn simhash64(text: &str) -> u64 {
    let mut weights: HashMap<String, i64> = HashMap::new();
    let mut han_run: Vec<char> = Vec::new();
    let mut latin = String::new();

    let flush_han = |run: &mut Vec<char>, map: &mut HashMap<String, i64>| {
        if run.len() == 1 {
            let key = run[0].to_string();
            let entry = map.entry(key).or_insert(0);
            *entry = (*entry + 1).min(8);
        } else if run.len() >= 2 {
            for pair in run.windows(2) {
                let mut key = String::with_capacity(8);
                key.push(pair[0]);
                key.push(pair[1]);
                let entry = map.entry(key).or_insert(0);
                *entry = (*entry + 1).min(8);
            }
        }
        run.clear();
    };

    let flush_latin = |buf: &mut String, map: &mut HashMap<String, i64>| {
        if buf.len() >= 2 {
            let entry = map.entry(std::mem::take(buf)).or_insert(0);
            *entry = (*entry + 1).min(8);
        } else {
            buf.clear();
        }
    };

    // 对超大文本截断前 128 KiB 字符以控制指纹计算在毫秒级。
    for ch in text.nfkc().flat_map(char::to_lowercase).take(131_072) {
        if is_han(ch) {
            flush_latin(&mut latin, &mut weights);
            han_run.push(ch);
        } else if ch.is_ascii_alphanumeric() {
            flush_han(&mut han_run, &mut weights);
            latin.push(ch);
        } else {
            flush_han(&mut han_run, &mut weights);
            flush_latin(&mut latin, &mut weights);
        }
    }
    flush_han(&mut han_run, &mut weights);
    flush_latin(&mut latin, &mut weights);

    if weights.is_empty() {
        return 0;
    }

    let mut acc = [0_i64; 64];
    for (feature, weight) in weights {
        let h = hash_feature_64(feature.as_bytes());
        for (bit, slot) in acc.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *slot += weight;
            } else {
                *slot -= weight;
            }
        }
    }

    let mut fingerprint = 0_u64;
    for (bit, &score) in acc.iter().enumerate() {
        if score > 0 {
            fingerprint |= 1_u64 << bit;
        }
    }
    fingerprint
}

/// 计算两个 64 位 SimHash 指纹的汉明距离（0..=64）。
pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// LCS DP 表最大单元格预算（200 万格 × 4 字节 ≈ 8 MiB），防止极端超长文档 OOM。
const MAX_LCS_CELLS: usize = 2_000_000;

/// 基于最长公共子序列（LCS）的段落级红绿 Diff。
///
/// 按换行符切分非空段落；先剥离首尾公共段落缩减问题规模，
/// 当中间段矩阵规模超过安全预算时自动降级为有界锚点对齐，防止超长文档内存溢出。
pub fn diff_paragraphs(old_text: &str, new_text: &str) -> Vec<DiffOp> {
    let old_paras: Vec<&str> = old_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let new_paras: Vec<&str> = new_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if old_paras.is_empty() && new_paras.is_empty() {
        return Vec::new();
    }

    // 1. 剥离公共前缀
    let mut prefix = 0;
    let min_len = old_paras.len().min(new_paras.len());
    while prefix < min_len && old_paras[prefix] == new_paras[prefix] {
        prefix += 1;
    }

    // 2. 剥离公共后缀
    let mut suffix = 0;
    while suffix < (min_len - prefix)
        && old_paras[old_paras.len() - 1 - suffix] == new_paras[new_paras.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(old_paras.len().max(new_paras.len()));
    for &p in &old_paras[..prefix] {
        ops.push(DiffOp::Equal(p.to_owned()));
    }

    let mid_old = &old_paras[prefix..old_paras.len() - suffix];
    let mid_new = &new_paras[prefix..new_paras.len() - suffix];

    if !mid_old.is_empty() || !mid_new.is_empty() {
        let cells = mid_old.len().saturating_mul(mid_new.len());
        if cells <= MAX_LCS_CELLS {
            diff_lcs(mid_old, mid_new, &mut ops);
        } else {
            diff_bounded_anchor(mid_old, mid_new, &mut ops);
        }
    }

    for &p in &old_paras[old_paras.len() - suffix..] {
        ops.push(DiffOp::Equal(p.to_owned()));
    }

    ops
}

fn diff_lcs(a: &[&str], b: &[&str], out: &mut Vec<DiffOp>) {
    let m = a.len();
    let n = b.len();
    let cols = n + 1;
    let mut dp = vec![0_u32; (m + 1) * cols];

    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if a[i] == b[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut i = 0;
    let mut j = 0;
    while i < m && j < n {
        if a[i] == b[j] {
            out.push(DiffOp::Equal(a[i].to_owned()));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            out.push(DiffOp::Delete(a[i].to_owned()));
            i += 1;
        } else {
            out.push(DiffOp::Insert(b[j].to_owned()));
            j += 1;
        }
    }
    while i < m {
        out.push(DiffOp::Delete(a[i].to_owned()));
        i += 1;
    }
    while j < n {
        out.push(DiffOp::Insert(b[j].to_owned()));
        j += 1;
    }
}

/// 超长文档回退方案：利用唯一行锚点与前向窗口对齐，O(M+N) 内存避免 OOM。
fn diff_bounded_anchor(a: &[&str], b: &[&str], out: &mut Vec<DiffOp>) {
    let mut b_positions: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, &line) in b.iter().enumerate() {
        b_positions.entry(line).or_default().push(idx);
    }

    let mut i = 0;
    let mut j = 0;
    const LOOKAHEAD: usize = 64;

    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(DiffOp::Equal(a[i].to_owned()));
            i += 1;
            j += 1;
            continue;
        }
        // 在有限前瞻窗口内寻找最近的精确匹配对齐点
        let next_b = b_positions.get(a[i]).and_then(|list| {
            list.iter()
                .copied()
                .find(|&pos| pos >= j && pos <= j + LOOKAHEAD)
        });
        if let Some(target_j) = next_b {
            while j < target_j {
                out.push(DiffOp::Insert(b[j].to_owned()));
                j += 1;
            }
            out.push(DiffOp::Equal(a[i].to_owned()));
            i += 1;
            j += 1;
        } else {
            out.push(DiffOp::Delete(a[i].to_owned()));
            i += 1;
        }
    }
    while i < a.len() {
        out.push(DiffOp::Delete(a[i].to_owned()));
        i += 1;
    }
    while j < b.len() {
        out.push(DiffOp::Insert(b[j].to_owned()));
        j += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_standard_gov_document_meta_and_normalizes_brackets() {
        let doc = r#"
机密 ★ 10年
特急
杭州市人民政府文件
杭政发[2026]15号

关于全面推进政务数据共享与
人工智能赋能基层治理的通知

各区、县（市）人民政府，市政府各部门、各直属单位：
为进一步提升政务服务水平，现将有关事项通知如下……

杭州市人民政府
二〇二六年五月八日
"#;
        let meta = extract_gov_meta(doc);
        assert_eq!(meta.doc_no.as_deref(), Some("杭政发〔2026〕15号"));
        assert_eq!(meta.issuer.as_deref(), Some("杭州市人民政府"));
        assert_eq!(
            meta.recipients.as_deref(),
            Some("各区、县（市）人民政府，市政府各部门、各直属单位：")
        );
        assert_eq!(meta.doc_date.as_deref(), Some("2026-05-08"));
        assert_eq!(meta.urgency.as_deref(), Some("特急"));
        assert_eq!(
            meta.title.as_deref(),
            Some("关于全面推进政务数据共享与人工智能赋能基层治理的通知")
        );
        assert_eq!(meta.sensitivity, SensitivityLevel::Confidential);
        assert_eq!(meta.sensitivity_evidence.as_deref(), Some("机密 ★ 10年"));
    }

    #[test]
    fn normalizes_dates_and_sensitivity_without_false_positives() {
        let doc_arabic =
            "国发(2025)3号\n加急\n2025年12月31日\n本法旨在保护商业秘密与保守国家秘密法。";
        let meta = extract_gov_meta(doc_arabic);
        assert_eq!(meta.doc_no.as_deref(), Some("国发〔2025〕3号"));
        assert_eq!(meta.doc_date.as_deref(), Some("2025-12-31"));
        assert_eq!(meta.urgency.as_deref(), Some("加急"));
        assert_eq!(meta.sensitivity, SensitivityLevel::None);

        let doc_internal = "内部资料 注意保存\n二零二四年十月二十三日";
        let meta_int = extract_gov_meta(doc_internal);
        assert_eq!(meta_int.sensitivity, SensitivityLevel::Internal);
        assert_eq!(
            meta_int.sensitivity_evidence.as_deref(),
            Some("内部资料 注意保存")
        );
        assert_eq!(meta_int.doc_date.as_deref(), Some("2024-10-23"));

        let doc_top = "绝密\n秘密★5年";
        let meta_top = extract_gov_meta(doc_top);
        assert_eq!(meta_top.sensitivity, SensitivityLevel::TopSecret);
        assert_eq!(meta_top.sensitivity_evidence.as_deref(), Some("绝密"));
    }

    #[test]
    fn simhash_clusters_revised_versions_and_separates_unrelated_docs() {
        let v1 = "关于2026年春季农业补贴资金申领工作的通知。各区县财政局需在5月15日前完成申报材料审核汇总，并按照规定流程拨付农户账户。";
        let v2 = "关于2026年春季农业补贴资金申领工作的通知。各区县财政局需在5月20日前完成申报材料审核汇总，并按照规定流程拨付农户账户。";
        let other = "轨道交通三号线盾构隧道施工安全应急预案与消防演练验收标准技术规范。";

        let h1 = simhash64(v1);
        let h2 = simhash64(v2);
        let h3 = simhash64(other);
        assert_ne!(h1, 0);
        assert!(
            hamming_distance(h1, h2) <= 8,
            "修订版汉明距离应极小: {}",
            hamming_distance(h1, h2)
        );
        assert!(
            hamming_distance(h1, h3) > hamming_distance(h1, h2) + 8,
            "无关文档汉明距离应明显大于修订版: {} vs {}",
            hamming_distance(h1, h3),
            hamming_distance(h1, h2)
        );
        assert_eq!(simhash64("   "), 0);
    }

    #[test]
    fn diff_paragraphs_tracks_equal_delete_insert_and_handles_large_docs() {
        let old = "第一条 总则\n第二条 旧补贴标准为每亩100元\n第三条 附则";
        let new = "第一条 总则\n第二条 新补贴标准为每亩150元\n新增条款 绩效评价\n第三条 附则";
        let ops = diff_paragraphs(old, new);
        assert_eq!(
            ops,
            vec![
                DiffOp::Equal("第一条 总则".into()),
                DiffOp::Delete("第二条 旧补贴标准为每亩100元".into()),
                DiffOp::Insert("第二条 新补贴标准为每亩150元".into()),
                DiffOp::Insert("新增条款 绩效评价".into()),
                DiffOp::Equal("第三条 附则".into()),
            ]
        );

        // 触发有界锚点回退分支，确保超大段落数不会 OOM
        let big_a: Vec<String> = (0..1500).map(|i| format!("段落A-{i}")).collect();
        let mut big_b = big_a.clone();
        big_b[750] = "修改后的段落750".to_owned();
        let big_ops = diff_paragraphs(&big_a.join("\n"), &big_b.join("\n"));
        assert!(big_ops.contains(&DiffOp::Delete("段落A-750".into())));
        assert!(big_ops.contains(&DiffOp::Insert("修改后的段落750".into())));
    }

    #[test]
    fn detects_sensitivity_across_long_document_middle_and_tail_with_false_positive_guards() {
        // 构造约 72,000 汉字（约 216 KiB）长文档，将“内部资料”置于原 65,536 字符截断点之后、尾部 2,000 字符之前
        let filler_para =
            "本段为常规政务工作进展与统计说明正文内容，不涉及任何密级事项。".repeat(10);
        let mut long_internal = String::new();
        for _ in 0..240 {
            long_internal.push_str(&filler_para);
            long_internal.push('\n');
        }
        long_internal.push_str("附注：本件为内部资料，请妥善留存。\n");
        for _ in 0..30 {
            long_internal.push_str(&filler_para);
            long_internal.push('\n');
        }
        assert!(long_internal.chars().count() > 70_000);
        let meta_internal = extract_gov_meta(&long_internal);
        assert_eq!(meta_internal.sensitivity, SensitivityLevel::Internal);
        assert_eq!(
            meta_internal.sensitivity_evidence.as_deref(),
            Some("内部资料")
        );

        // 构造超过 280 KiB 的超长文档，将“机密”放在最末段
        let mut ultra_long_conf = String::new();
        while ultra_long_conf.len() < 280 * 1024 {
            ultra_long_conf.push_str(&filler_para);
            ultra_long_conf.push('\n');
        }
        ultra_long_conf.push_str("附件落款：密级：机密 ★ 20年\n");
        let meta_conf = extract_gov_meta(&ultra_long_conf);
        assert_eq!(meta_conf.sensitivity, SensitivityLevel::Confidential);
        assert_eq!(
            meta_conf.sensitivity_evidence.as_deref(),
            Some("密级：机密 ★ 20年")
        );

        // 误报抑制在长文档中依然有效，且前文否定出现后不阻断后文真实涉密标记
        let benign = format!(
            "{filler_para}\n本文件属于非绝密、非机密公开件，不涉内部资料，仅讨论商业机密与企业机密保护以及保守国家秘密法。\n"
        );
        assert_eq!(
            extract_gov_meta(&benign).sensitivity,
            SensitivityLevel::None
        );

        let negated_then_real =
            format!("说明：原稿并非秘密★5年。\n{filler_para}\n正式定密：秘密★5年\n");
        let meta_secret = extract_gov_meta(&negated_then_real);
        assert_eq!(meta_secret.sensitivity, SensitivityLevel::Secret);
        assert_eq!(
            meta_secret.sensitivity_evidence.as_deref(),
            Some("秘密★5年")
        );
    }
}
