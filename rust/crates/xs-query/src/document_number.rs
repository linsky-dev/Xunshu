//! 公文字号的识别及独立检索条件。

use crate::{QueryError, fold};
use regex::Regex;
use std::{ops::Range, sync::OnceLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentNumber {
    pub agency: String,
    pub year: u16,
    pub serial: u32,
}

const AGENCY: &str = r"[\p{Han}A-Za-zＡ-Ｚａ-ｚ][\p{Han}A-Za-z0-9Ａ-Ｚａ-ｚ０-９]{0,19}";
const YEAR: &str = r"[0-9０-９]{4}";
const SERIAL: &str = r"[0-9０-９]{1,9}";

impl DocumentNumber {
    /// 识别正文片段中字节偏移仍指向原文的完整发文字号。
    pub fn in_text(text: &str) -> impl Iterator<Item = (Self, Range<usize>)> + '_ {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(&format!(
            r"({AGENCY})[ \t\u{{3000}}]*([〔\[（(【［])\s*({YEAR})\s*([〕\]）)】］])\s*({SERIAL})\s*号"
        )).expect("内置字号正则"))
        .captures_iter(text).filter_map(|match_| {
            if !matches!(
                (&match_[2], &match_[4]),
                ("〔", "〕") | ("[", "]") | ("(", ")") | ("（", "）") | ("【", "】") | ("［", "］")
            ) {
                return None;
            }
            let agency = ["依据", "根据", "按照", "引用"].iter()
                .filter_map(|prefix| match_[1].rsplit_once(prefix).map(|(_, agency)| agency))
                .filter(|agency| !agency.is_empty())
                .min_by_key(|agency| agency.len())
                .unwrap_or(&match_[1]);
            let number = Self {
                agency: fold(agency),
                year: fold(&match_[3]).parse().ok()?,
                serial: fold(&match_[5]).parse().ok()?,
            };
            let range = match_.get(0)?.range();
            Some((number, (range.start + match_[1].len() - agency.len())..range.end))
        })
    }

    pub fn from_query(query: &str) -> Result<Option<Self>, QueryError> {
        static COMPACT: OnceLock<Regex> = OnceLock::new();
        static SHORT: OnceLock<Regex> = OnceLock::new();
        let query = query.trim();
        if let Some((prefix, value)) = query.split_once(':') {
            if !prefix.eq_ignore_ascii_case("docno") {
                return Ok(None);
            }
            let value = value.trim();
            if let Some((number, range)) = Self::in_text(value).next()
                && range.start == 0
                && range.end == value.len()
            {
                return Ok(Some(number));
            }
            if let Some(found) = COMPACT
                .get_or_init(|| {
                    Regex::new(&format!(
                        r"\A({AGENCY})?\s*({YEAR})\s*[-－]\s*({SERIAL})(?:号)?\z"
                    ))
                    .expect("内置紧凑字号正则")
                })
                .captures(value)
            {
                return Ok(Some(Self {
                    agency: found
                        .get(1)
                        .map_or_else(String::new, |value| fold(value.as_str())),
                    year: fold(&found[2]).parse().expect("四位年份"),
                    serial: fold(&found[3]).parse().expect("有界发文序号"),
                }));
            }
            return Err(QueryError::new(
                prefix.len() + 1,
                "字号格式示例 docno:国发2026-12",
            ));
        }
        if !query.ends_with('号')
            || !query
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_digit() || matches!(ch, '０'..='９'))
        {
            return Ok(None);
        }
        Ok(SHORT
            .get_or_init(|| {
                Regex::new(&format!(r"\A({YEAR})\s+({SERIAL})\s*号\z")).expect("内置年份序号正则")
            })
            .captures(query)
            .map(|found| Self {
                agency: String::new(),
                year: fold(&found[1]).parse().expect("四位年份"),
                serial: fold(&found[2]).parse().expect("有界发文序号"),
            }))
    }

    pub fn matches(&self, actual: &Self) -> bool {
        self.year == actual.year
            && self.serial == actual.serial
            && (self.agency.is_empty() || self.agency == actual.agency)
    }
}
