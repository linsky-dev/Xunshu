//! MCP 2.0 仅通过继承的标准输入输出提供工具。
//! 实际查询前须经本地独立入口逐次授权，强制开启涉密文档红线隔离（`exclude_sensitive: true`），
//! 并将每次授权请求、人工批准与查询执行追加记录至不可篡改审计日志 `agent/audit.jsonl`。
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use xs_core::operations;

const PROTOCOL: &str = "2025-11-25";
const MAX_FRAME: usize = 64 * 1024;
const MAX_PENDING: usize = 16;
const MAX_QUERY: usize = 1024;
const TTL: Duration = Duration::from_secs(300);
const SENSITIVE_ISOLATION_NOTICE: &str =
    "已自动强制开启涉密与内部敏感文档红线隔离（exclude_sensitive=true），含密级标识文档永不返回给本地大模型或 AI Agent。";

/// MCP 2.0 审计日志单条事件（以 JSONL 逐行追加至 `dir/agent/audit.jsonl`，不覆盖历史记录）。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditEvent {
    /// 事件类型：`approval_requested` / `approval_granted` / `query_executed`。
    pub event: String,
    /// Unix UTC 秒级时间戳。
    pub timestamp: u64,
    /// 授权请求 ID。
    pub request_id: String,
    /// MCP 会话 ID。
    pub session: String,
    /// 查询表达式。
    pub query: String,
    /// 允许返回的最大条数。
    pub limit: usize,
    /// 实际返回命中条数（授权与审批阶段为 `None`，查询执行后记录实际值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_hits: Option<usize>,
    /// 涉密红线隔离标记（恒为 `true`）。
    pub sensitive_excluded: bool,
}

/// 构造 MCP 正文检索参数：强制开启 `exclude_sensitive: true` 涉密红线隔离，
/// 并完整透传 `ext_filter` / `path_prefixes` / `file_filter` 过滤条件。
fn mcp_search_options(
    limit: usize,
    ext_filter: Option<Vec<String>>,
    path_prefixes: Option<Vec<String>>,
    file_filter: Option<String>,
) -> xs_content::SearchOptions {
    xs_content::SearchOptions {
        limit,
        offset: 0,
        exclude_sensitive: true,
        ext_filter,
        path_prefixes,
        file_filter,
        ..Default::default()
    }
}

/// 归一化 MCP 传入的扩展名白名单（保留 `Some(vec![])` 语义以严格返回 0 命中）。
fn normalize_ext_filter(raw: Option<Vec<String>>) -> Option<Vec<String>> {
    raw.map(|items| {
        items
            .into_iter()
            .flat_map(|item| {
                item.split([',', ';'])
                    .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect()
    })
}

/// 归一化 MCP 传入的目录前缀白名单（保留 `Some(vec![])` 语义以严格返回 0 命中）。
fn normalize_path_prefixes(raw: Option<Vec<String>>) -> Option<Vec<String>> {
    raw.map(|items| {
        items
            .into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect()
    })
}

/// 归一化 MCP 传入的文件属性过滤表达式（如 `size:>1MB dm:2025`）。
fn normalize_file_filter(raw: Option<String>) -> Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                ensure!(trimmed.len() <= MAX_QUERY, "文件属性过滤表达式长度超出限制");
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

/// 安全追加写入不可篡改审计日志 `dir/agent/audit.jsonl`（校验本地路径边界，仅追加绝不截断覆盖）。
pub(crate) fn append_audit_log(dir: &Path, event: &AuditEvent) -> Result<()> {
    ensure!(
        event.sensitive_excluded,
        "MCP 审计记录必须强制保持涉密文档隔离标记为 true"
    );
    let agent_dir = dir.join("agent");
    xs_platform::create_local_dir_all(&agent_dir)?;
    let audit_path = agent_dir.join("audit.jsonl");
    xs_platform::validate_local_path(&audit_path, true)?;
    if let Ok(meta) = fs::symlink_metadata(&audit_path) {
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "审计日志路径必须是本地普通文件，禁止符号链接或目录"
        );
    }
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&audit_path)
        .with_context(|| format!("无法以追加模式打开审计日志：{}", audit_path.display()))?;
    file.write_all(&line)?;
    file.flush()?;
    file.sync_data()?;
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Pending {
    request_id: String,
    session: String,
    scope: ApprovalScope,
    query: String,
    limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ext_filter: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path_prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_filter: Option<String>,
    expires_at: u64,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ApprovalScope {
    token: String,
    settings_revision: xs_platform::FileRevision,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    query: String,
    #[serde(default = "default_limit")]
    limit: usize,
    approval_id: Option<String>,
    #[serde(default)]
    ext_filter: Option<Vec<String>>,
    #[serde(default)]
    path_prefixes: Option<Vec<String>>,
    #[serde(default)]
    file_filter: Option<String>,
}

fn default_limit() -> usize {
    10
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn new_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("无法生成本地授权标识：{error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn request_path(dir: &Path, kind: &str, id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "授权请求标识无效"
    );
    Ok(dir.join("agent").join(kind).join(format!("{id}.json")))
}

fn read_record(dir: &Path, kind: &str, id: &str) -> Result<Pending> {
    let path = request_path(dir, kind, id)?;
    let mut bytes = Vec::new();
    xs_platform::open_local_read(&path)?
        .take(MAX_FRAME as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_FRAME, "本地授权文件超出长度限制");
    let record: Pending = serde_json::from_slice(&bytes).context("本地授权文件损坏")?;
    ensure!(record.request_id == id, "授权文件标识不一致");
    Ok(record)
}

fn save_record(dir: &Path, kind: &str, record: &Pending) -> Result<()> {
    let path = request_path(dir, kind, &record.request_id)?;
    xs_platform::create_local_dir_all(path.parent().context("授权目录不存在")?)?;
    // 只创建新文件，禁止重复授权或覆盖消费审计。
    let outcome = xs_platform::atomic_write_local(&path, &serde_json::to_vec(record)?, false)?;
    ensure!(outcome.is_durable(), "本地授权写入未确认持久化");
    Ok(())
}

fn current_scope(dir: &Path) -> Result<ApprovalScope> {
    let settings_path = operations::settings_path(dir);
    let settings_revision = xs_platform::FileRevision::at_path(&settings_path)?;
    let settings = operations::load_settings(dir)?;
    ensure!(settings.content_enabled, "正文功能已关闭");
    ensure!(
        settings_revision == xs_platform::FileRevision::at_path(&settings_path)?,
        "授权范围正在变化，请重试"
    );
    Ok(ApprovalScope {
        token: settings.content_scope_token()?,
        settings_revision,
    })
}

pub(crate) fn inspect(dir: &Path, id: &str) -> Result<Value> {
    let pending = read_record(dir, "pending", id)?;
    ensure!(
        pending.expires_at >= now()? && pending.scope == current_scope(dir)?,
        "授权请求已失效"
    );
    Ok(json!({
        "request_id": id,
        "tool": "search_content",
        "query": pending.query,
        "limit": pending.limit,
        "ext_filter": pending.ext_filter,
        "path_prefixes": pending.path_prefixes,
        "file_filter": pending.file_filter,
        "expires_at": pending.expires_at,
        "sensitive_excluded": true,
        "security_notice": SENSITIVE_ISOLATION_NOTICE
    }))
}

pub(crate) fn approve(dir: &Path, id: &str) -> Result<Value> {
    let pending = read_record(dir, "pending", id)?;
    let timestamp = now()?;
    ensure!(
        pending.expires_at >= timestamp && pending.scope == current_scope(dir)?,
        "授权请求已失效"
    );
    save_record(dir, "approved", &pending)?;
    append_audit_log(
        dir,
        &AuditEvent {
            event: "approval_granted".into(),
            timestamp,
            request_id: pending.request_id.clone(),
            session: pending.session.clone(),
            query: pending.query.clone(),
            limit: pending.limit,
            returned_hits: None,
            sensitive_excluded: true,
        },
    )?;
    Ok(json!({
        "approved": true,
        "request_id": id,
        "expires_at": pending.expires_at,
        "sensitive_excluded": true
    }))
}

struct Session<'a> {
    dir: &'a Path,
    id: String,
    pending: HashMap<String, (Pending, Instant)>,
    reader: xs_content::ContentReader,
}

impl Session<'_> {
    fn clear_request(&self, id: &str) {
        for kind in ["pending", "approved"] {
            if let Ok(path) = request_path(self.dir, kind, id) {
                let _ = xs_platform::remove_local_file(&path);
            }
        }
    }

    fn call(&mut self, arguments: Arguments) -> Result<Value> {
        ensure!(
            !arguments.query.trim().is_empty() && arguments.query.len() <= MAX_QUERY,
            "正文查询长度无效"
        );
        ensure!(
            (1..=25).contains(&arguments.limit),
            "授权查询每次允许 1 至 25 条结果"
        );
        let ext_filter = normalize_ext_filter(arguments.ext_filter);
        let path_prefixes = normalize_path_prefixes(arguments.path_prefixes);
        let file_filter = normalize_file_filter(arguments.file_filter)?;
        let scope = current_scope(self.dir)?;
        if let Some(id) = arguments.approval_id {
            let (pending, expiry) = self
                .pending
                .get(&id)
                .context("授权请求不属于当前会话，或已经消费")?;
            ensure!(
                expiry > &Instant::now() && pending.expires_at >= now()?,
                "授权请求已过期"
            );
            ensure!(
                pending.scope == scope
                    && pending.query == arguments.query
                    && pending.limit == arguments.limit
                    && pending.ext_filter == ext_filter
                    && pending.path_prefixes == path_prefixes
                    && pending.file_filter == file_filter,
                "当前范围或查询参数与授权请求不一致"
            );
            let approved = read_record(self.dir, "approved", &id).context("尚未收到本地授权")?;
            ensure!(
                approved == *pending && approved.session == self.id,
                "本地授权与会话不一致"
            );
            // 先持久化消费，再执行查询。任何异常退出后的新进程都使用不同会话。
            self.pending.remove(&id);
            let consumed = save_record(self.dir, "consumed", &approved);
            self.clear_request(&id);
            consumed?;
            let response = self.reader.search(
                &arguments.query,
                &mcp_search_options(arguments.limit, ext_filter, path_prefixes, file_filter),
                &AtomicBool::new(false),
            )?;
            xs_content::validate_response(self.dir, &response)?;
            ensure!(
                current_scope(self.dir)? == scope,
                "授权范围在查询期间已变化"
            );
            let hits = response
                .hits
                .iter()
                .map(|hit| {
                    let gov = hit.gov.as_ref().map(|g| {
                        json!({
                            "doc_no": g.doc_no,
                            "issuer": g.issuer,
                            "doc_date": g.doc_date,
                            "title": g.title
                        })
                    });
                    json!({
                        "path": hit.path,
                        "location": hit.location,
                        "snippet": hit.snippet,
                        "highlights": hit.highlights,
                        "hit_count": hit.hit_count,
                        "gov": gov
                    })
                })
                .collect::<Vec<_>>();
            append_audit_log(
                self.dir,
                &AuditEvent {
                    event: "query_executed".into(),
                    timestamp: now()?,
                    request_id: id,
                    session: self.id.clone(),
                    query: arguments.query,
                    limit: arguments.limit,
                    returned_hits: Some(hits.len()),
                    sensitive_excluded: true,
                },
            )?;
            return Ok(tool_result(
                &json!({
                    "indexed_total": response.indexed_total,
                    "omitted_stale": response.omitted_stale,
                    "scope_state": response.scope_state,
                    "online_roots": response.online_roots,
                    "offline_roots": response.offline_roots,
                    "sensitive_excluded": true,
                    "security_notice": SENSITIVE_ISOLATION_NOTICE,
                    "hits": hits
                }),
                false,
            ));
        }

        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, (_, expiry))| *expiry <= Instant::now())
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.pending.remove(&id);
            self.clear_request(&id);
        }
        ensure!(self.pending.len() < MAX_PENDING, "此会话的待授权请求已满");
        let id = new_id()?;
        let timestamp = now()?;
        let pending = Pending {
            request_id: id.clone(),
            session: self.id.clone(),
            scope,
            query: arguments.query.clone(),
            limit: arguments.limit,
            ext_filter,
            path_prefixes,
            file_filter,
            expires_at: timestamp.saturating_add(TTL.as_secs()),
        };
        save_record(self.dir, "pending", &pending)?;
        append_audit_log(
            self.dir,
            &AuditEvent {
                event: "approval_requested".into(),
                timestamp,
                request_id: id.clone(),
                session: self.id.clone(),
                query: arguments.query,
                limit: arguments.limit,
                returned_hits: None,
                sensitive_excluded: true,
            },
        )?;
        self.pending
            .insert(id.clone(), (pending, Instant::now() + TTL));
        Ok(tool_result(
            &json!({
                "state": "approval_required",
                "approval_id": id,
                "sensitive_excluded": true,
                "security_notice": SENSITIVE_ISOLATION_NOTICE,
                "message": "请由用户在本地核对并授权，再用相同参数及 approval_id 重试。系统已自动开启涉密文档隔离。"
            }),
            true,
        ))
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        for id in self.pending.keys() {
            self.clear_request(id);
        }
    }
}

fn tool_result(value: &Value, error: bool) -> Value {
    json!({"content":[{"type":"text","text":value.to_string()}],"isError":error})
}

fn send(output: &mut impl Write, response: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(response)?;
    ensure!(bytes.len() <= 1024 * 1024, "MCP 响应超出长度限制");
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub(crate) fn serve(dir: &Path, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut session = Session {
        dir,
        id: new_id()?,
        pending: HashMap::new(),
        reader: xs_content::ContentReader::new(dir),
    };
    let mut negotiated = false;
    let mut ready = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        if Read::take(&mut input, MAX_FRAME as u64 + 1).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.len() > MAX_FRAME {
            bail!("MCP 输入超出长度限制");
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            send(&mut output, &error(Value::Null, -32700, "JSON 无效"))?;
            continue;
        };
        let id = message.get("id").cloned();
        let method = message.get("method").and_then(Value::as_str);
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() {
            send(
                &mut output,
                &error(id.unwrap_or(Value::Null), -32600, "请求无效"),
            )?;
            continue;
        }
        let method = method.unwrap_or_default();
        let Some(id) = id else {
            if negotiated && method == "notifications/initialized" {
                ready = true;
            }
            continue;
        };
        let params = &message["params"];
        let result = match method {
            "initialize" if !negotiated && params["protocolVersion"].is_string() => {
                negotiated = true;
                json!({"protocolVersion":PROTOCOL,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"xunshu","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            _ if !ready => {
                send(&mut output, &error(id, -32002, "请先初始化会话"))?;
                continue;
            }
            "tools/list" => json!({"tools":[
                {
                    "name": "search_content",
                    "description": "在本地已授权正文范围内搜索片段，每次查询须由用户独立授权。已强制开启涉密与内部敏感文档红线隔离（exclude_sensitive=true），所有授权与查询操作均追加记录至本地不可篡改审计日志。",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {"type": "string", "maxLength": MAX_QUERY},
                            "limit": {"type": "integer", "minimum": 1, "maximum": 25},
                            "approval_id": {"type": "string"},
                            "ext_filter": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "可选扩展名白名单过滤（小写不带点，如 [\"pdf\", \"ofd\"]）"
                            },
                            "path_prefixes": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "可选目录前缀白名单过滤（严格按目录边界匹配）"
                            },
                            "file_filter": {
                                "type": "string",
                                "maxLength": MAX_QUERY,
                                "description": "可选文件属性过滤表达式（支持 size:/dm:/dc: 等 xs-query 语法）"
                            }
                        },
                        "required": ["query"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "get_security_policy",
                    "description": "查看寻枢 MCP 2.0 本地只读安全策略（涉密红线强制隔离、逐次人工授权与不可篡改审计日志说明）。",
                    "inputSchema": {
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false
                    }
                }
            ]}),
            "tools/call" if params["name"] == "search_content" => {
                let result = serde_json::from_value(params["arguments"].clone())
                    .map_err(anyhow::Error::from)
                    .and_then(|arguments| session.call(arguments));
                result.unwrap_or_else(|error| {
                    tool_result(&json!({"message":error.to_string()}), true)
                })
            }
            "tools/call" if params["name"] == "get_security_policy" => tool_result(
                &json!({
                    "offline_only": true,
                    "approval_required": true,
                    "sensitive_excluded": true,
                    "audit_log": "agent/audit.jsonl",
                    "security_notice": SENSITIVE_ISOLATION_NOTICE
                }),
                false,
            ),
            _ => {
                send(&mut output, &error(id, -32601, "方法不受支持"))?;
                continue;
            }
        };
        send(
            &mut output,
            &json!({"jsonrpc":"2.0","id":id,"result":result}),
        )?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use xs_platform::{Scope, Settings};

    #[test]
    fn mcp_search_options_always_enforces_sensitive_exclusion() {
        let opts = mcp_search_options(
            15,
            Some(vec!["pdf".into(), "txt".into()]),
            Some(vec![r"D:\Docs\Sub".into()]),
            Some("size:>1KB dm:2025".into()),
        );
        assert_eq!(opts.limit, 15);
        assert_eq!(opts.offset, 0);
        assert!(opts.exclude_sensitive);
        assert_eq!(opts.ext_filter, Some(vec!["pdf".into(), "txt".into()]));
        assert_eq!(opts.path_prefixes, Some(vec![r"D:\Docs\Sub".into()]));
        assert_eq!(opts.file_filter.as_deref(), Some("size:>1KB dm:2025"));

        // 空集合白名单必须保留为 Some(vec![])，不可被错误降级为 None。
        assert_eq!(normalize_ext_filter(Some(vec![])), Some(vec![]));
        assert_eq!(normalize_path_prefixes(Some(vec![])), Some(vec![]));
        assert_eq!(
            normalize_ext_filter(Some(vec![".PDF, ofd".into()])),
            Some(vec!["pdf".into(), "ofd".into()])
        );
        assert_eq!(normalize_file_filter(Some("  ".into())).unwrap(), None);
        assert_eq!(
            normalize_file_filter(Some(" size:>1GB ".into())).unwrap(),
            Some("size:>1GB".into())
        );
    }

    #[test]
    fn audit_log_appends_without_overwriting_history() {
        let dir = tempfile::tempdir().unwrap();
        let ev1 = AuditEvent {
            event: "approval_requested".into(),
            timestamp: 1_700_000_001,
            request_id: "0123456789abcdef0123456789abcdef".into(),
            session: "abcdef0123456789abcdef0123456789".into(),
            query: "专项资金".into(),
            limit: 10,
            returned_hits: None,
            sensitive_excluded: true,
        };
        let ev2 = AuditEvent {
            event: "query_executed".into(),
            timestamp: 1_700_000_005,
            request_id: ev1.request_id.clone(),
            session: ev1.session.clone(),
            query: ev1.query.clone(),
            limit: 10,
            returned_hits: Some(3),
            sensitive_excluded: true,
        };
        append_audit_log(dir.path(), &ev1).unwrap();
        append_audit_log(dir.path(), &ev2).unwrap();

        let raw = fs::read_to_string(dir.path().join("agent").join("audit.jsonl")).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        let parsed1: AuditEvent = serde_json::from_str(lines[0]).unwrap();
        let parsed2: AuditEvent = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(parsed1, ev1);
        assert_eq!(parsed2, ev2);
        assert!(parsed2.sensitive_excluded);
        assert_eq!(parsed2.returned_hits, Some(3));
    }

    #[test]
    fn mcp_session_exposes_isolation_policy_and_audits_approval_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("corpus");
        fs::create_dir(&corpus).unwrap();
        let settings = Settings {
            content_enabled: true,
            content_roots: vec![Scope::new(corpus.to_str().unwrap())],
            ..Default::default()
        };
        operations::save_settings(dir.path(), &settings).unwrap();

        let requests = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":PROTOCOL}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_security_policy","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_content","arguments":{"query":"预算","limit":5}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";

        let mut output = Vec::new();
        serve(dir.path(), Cursor::new(requests.as_bytes()), &mut output).unwrap();
        let responses: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(responses.len(), 4);

        // 1. tools/list 说明已强制开启涉密文档隔离
        let tools = responses[1]["result"]["tools"].as_array().unwrap();
        assert!(tools[0]["description"]
            .as_str()
            .unwrap()
            .contains("exclude_sensitive=true"));

        // 2. get_security_policy 返回强制涉密隔离策略
        let policy_text = responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let policy_val: Value = serde_json::from_str(policy_text).unwrap();
        assert_eq!(policy_val["sensitive_excluded"], true);

        // 3. search_content 返回 approval_required 与 sensitive_excluded: true
        let call_text = responses[3]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let call_val: Value = serde_json::from_str(call_text).unwrap();
        assert_eq!(call_val["state"], "approval_required");
        assert_eq!(call_val["sensitive_excluded"], true);
        let approval_id = call_val["approval_id"].as_str().unwrap().to_owned();

        // 4. 审计日志已记录 approval_requested
        let raw = fs::read_to_string(dir.path().join("agent").join("audit.jsonl")).unwrap();
        let lines: Vec<AuditEvent> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].event, "approval_requested");
        assert_eq!(lines[0].request_id, approval_id);
        assert_eq!(lines[0].query, "预算");
        assert_eq!(lines[0].limit, 5);
        assert!(lines[0].sensitive_excluded);

        // 5. 直接验证 approve() 也会追加 approval_granted 审计日志，且不覆盖已有记录
        let scope = current_scope(dir.path()).unwrap();
        let manual_id = new_id().unwrap();
        let pending = Pending {
            request_id: manual_id.clone(),
            session: "11111111111111111111111111111111".into(),
            scope,
            query: "财政补贴".into(),
            limit: 8,
            ext_filter: Some(vec!["pdf".into()]),
            path_prefixes: Some(vec![corpus.to_string_lossy().into_owned()]),
            file_filter: Some("size:>10B".into()),
            expires_at: now().unwrap() + 120,
        };
        save_record(dir.path(), "pending", &pending).unwrap();
        let inspected = inspect(dir.path(), &manual_id).unwrap();
        assert_eq!(inspected["sensitive_excluded"], true);
        assert_eq!(inspected["file_filter"], "size:>10B");
        assert_eq!(inspected["ext_filter"], json!(["pdf"]));
        let approved = approve(dir.path(), &manual_id).unwrap();
        assert_eq!(approved["approved"], true);
        assert_eq!(approved["sensitive_excluded"], true);

        let raw_after = fs::read_to_string(dir.path().join("agent").join("audit.jsonl")).unwrap();
        let after_lines: Vec<AuditEvent> = raw_after
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(after_lines.len(), 2);
        assert_eq!(after_lines[0].event, "approval_requested");
        assert_eq!(after_lines[1].event, "approval_granted");
        assert_eq!(after_lines[1].request_id, manual_id);
        assert_eq!(after_lines[1].query, "财政补贴");
        assert!(after_lines[1].sensitive_excluded);

        // 6. 拒绝 sensitive_excluded=false 的非法审计写入
        let bad_event = AuditEvent {
            sensitive_excluded: false,
            ..after_lines[1].clone()
        };
        assert!(append_audit_log(dir.path(), &bad_event).is_err());

        // 7. 验证 tools/list schema 暴露 file_filter / path_prefixes / ext_filter，
        //    且审批后篡改过滤参数会被会话拒绝。
        let props = &tools[0]["inputSchema"]["properties"];
        assert!(props.get("file_filter").is_some());
        assert!(props.get("path_prefixes").is_some());
        assert!(props.get("ext_filter").is_some());

        let mut session = Session {
            dir: dir.path(),
            id: new_id().unwrap(),
            pending: HashMap::new(),
            reader: xs_content::ContentReader::new(dir.path()),
        };
        let req_res = session
            .call(Arguments {
                query: "预算".into(),
                limit: 5,
                approval_id: None,
                ext_filter: Some(vec!["txt".into()]),
                path_prefixes: Some(vec![corpus.to_string_lossy().into_owned()]),
                file_filter: Some("size:>10B".into()),
            })
            .unwrap();
        let req_val: Value =
            serde_json::from_str(req_res["content"][0]["text"].as_str().unwrap()).unwrap();
        let req_id = req_val["approval_id"].as_str().unwrap().to_owned();
        approve(dir.path(), &req_id).unwrap();

        // 篡改 file_filter 必须拒绝执行
        let tampered = session.call(Arguments {
            query: "预算".into(),
            limit: 5,
            approval_id: Some(req_id),
            ext_filter: Some(vec!["txt".into()]),
            path_prefixes: Some(vec![corpus.to_string_lossy().into_owned()]),
            file_filter: Some("size:>0B".into()),
        });
        assert!(tampered.is_err());
    }
}
