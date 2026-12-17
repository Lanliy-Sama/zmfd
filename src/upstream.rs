//! 与 chatglm.cn（对话模式）的实际网络交互：签名头、文件上传、普通对话流、会话清理、SSE 解析。
//!
//! 端点（均相对上游基址，官方前端同源调用）：
//!   POST /chatglm/user-api/guest/access                    游客令牌
//!   POST /chatglm/user-api/user/refresh                    刷新访问令牌
//!   POST /chatglm/productivity-api/file/chat_upload        聊天附件上传（multipart）
//!   POST /chatglm/backend-api/assistant/stream             普通对话流式端点
//!   DELETE /chatglm/agent-api/conversation/delete          会话删除（best-effort）

use crate::config::UpstreamConfig;
use crate::error::{map_upstream_status, GatewayError};
use crate::state::AppState;
use crate::util::{deep_find_str, deep_find_u64};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct UploadedFile {
    pub file_id: String,
    pub file_name: String,
    pub file_type: String,
    pub file_url: String,
    pub file_size: u64,
}

/// 构造上游请求头（官方 J0() 形态 + 浏览器指纹）。
/// referer_suffix 为 None 时不发 Referer；json_content=false 时不设置 Content-Type（multipart 由 reqwest 自带）。
pub fn upstream_headers(
    secret: &str,
    device_id: &str,
    origin: &str,
    referer_suffix: Option<&str>,
    accept_stream: bool,
    json_content: bool,
    auth: Option<&str>,
) -> HeaderMap {
    let mut map = HeaderMap::new();
    let insert = |map: &mut HeaderMap, name: &'static str, value: String| {
        if let (Ok(n), Ok(v)) = (name.parse::<HeaderName>(), HeaderValue::from_str(&value)) {
            map.insert(n, v);
        }
    };

    insert(&mut map, "Accept", if accept_stream {
        "text/event-stream".to_string()
    } else {
        "application/json, text/plain, */*".to_string()
    });
    insert(&mut map, "Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8".to_string());
    insert(&mut map, "Origin", origin.to_string());
    if let Some(suffix) = referer_suffix {
        insert(&mut map, "Referer", format!("{origin}{suffix}"));
    }
    if json_content {
        insert(&mut map, "Content-Type", "application/json;charset=utf-8".to_string());
    }
    if let Some(token) = auth {
        insert(&mut map, "Authorization", format!("Bearer {token}"));
    }
    for (k, v) in crate::sign::sign_headers(secret, device_id) {
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
            map.insert(n, v);
        }
    }
    map
}

fn headers_for(state: &AppState, accept_stream: bool, json_content: bool, auth: Option<&str>) -> HeaderMap {
    let cfg = state.config();
    let origin = cfg.upstream.base_url.clone();
    let secret = if cfg.upstream.sign_secret.trim().is_empty() {
        crate::sign::FALLBACK_SIGN_SECRET.to_string()
    } else {
        cfg.upstream.sign_secret.clone()
    };
    let device_id = if cfg.device_id.trim().is_empty() {
        "zmfd-gateway".to_string()
    } else {
        cfg.device_id.clone()
    };
    upstream_headers(
        &secret,
        &device_id,
        &origin,
        Some("/"),
        accept_stream,
        json_content,
        auth,
    )
}

/// 上游业务响应校验：status 字段若存在，必须是 0 / 200（数字或字符串形态）。
fn check_business_ok(parsed: &Value, what: &str) -> Result<(), GatewayError> {
    if let Some(status) = parsed.get("status") {
        let ok = status
            .as_i64()
            .map(|s| s == 0 || s == 200)
            .or_else(|| {
                status
                    .as_str()
                    .map(|s| s == "0" || s == "200" || s == "success")
            })
            .unwrap_or(false);
        if !ok {
            let msg = parsed
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("（无错误消息）");
            return Err(GatewayError::upstream(format!("{what}业务失败: {msg}")));
        }
    }
    Ok(())
}

/// 游客令牌：免账号获取 access_token（官方前端登录前即调用此接口）。
pub async fn guest_access(state: &AppState) -> Result<(String, String), GatewayError> {
    let cfg = state.config();
    let base = cfg.upstream.base_url.clone();
    let url = format!("{base}/chatglm/user-api/guest/access");
    let headers = headers_for(state, false, true, None);

    let client = state.http();
    let resp = client
        .post(&url)
        .headers(headers)
        .json(&json!({}))
        .send()
        .await
        .map_err(|e| GatewayError::upstream(format!("游客令牌请求失败: {e}")))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    if status != 200 {
        return Err(map_upstream_status(status, &body));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|_| GatewayError::upstream("游客令牌返回非 JSON"))?;
    check_business_ok(&parsed, "游客令牌")?;
    let access = deep_find_str(&parsed, "access_token")
        .ok_or_else(|| GatewayError::upstream("游客令牌响应缺少 access_token"))?;
    let refresh = deep_find_str(&parsed, "refresh_token").unwrap_or_default();
    Ok((access, refresh))
}

/// 上传上下文文件（multipart），返回可直接放入消息 content 的文件块信息。
pub async fn upload_context_file(
    state: &AppState,
    token: &str,
    file_name: &str,
    bytes: Vec<u8>,
) -> Result<UploadedFile, GatewayError> {
    let cfg = state.config();
    let base = cfg.upstream.base_url.clone();
    let url = format!("{base}/chatglm/productivity-api/file/chat_upload");
    let headers = headers_for(state, false, false, Some(token));

    let part = reqwest::multipart::Part::bytes(bytes.clone())
        .file_name(file_name.to_string())
        .mime_str("text/markdown")
        .map_err(|e| GatewayError::new(500, "internal_error", format!("构造上传体失败: {e}")))?;
    let form = reqwest::multipart::Form::new()
        .text("from", cfg.upstream.upload_from.clone())
        .text("assistant_id", cfg.upstream.assistant_id.clone())
        .part("file", part);

    let client = state.http();
    let resp = client
        .post(&url)
        .headers(headers)
        .multipart(form)
        .send()
        .await
        .map_err(|e| GatewayError::upstream(format!("上传上下文文件失败: {e}")))?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    if status != 200 {
        return Err(map_upstream_status(status, &body));
    }
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|_| GatewayError::upstream("上传响应非 JSON"))?;
    check_business_ok(&parsed, "上传")?;

    let file_id = deep_find_str(&parsed, "file_id")
        .ok_or_else(|| GatewayError::upstream("上传响应缺少 file_id"))?;
    let file_url = deep_find_str(&parsed, "url")
        .or_else(|| deep_find_str(&parsed, "file_url"))
        .unwrap_or_default();
    let resp_name = deep_find_str(&parsed, "file_name").unwrap_or_else(|| file_name.to_string());
    let file_type = deep_find_str(&parsed, "file_type").unwrap_or_else(|| "md".to_string());
    let file_size = deep_find_u64(&parsed, "file_size").unwrap_or(bytes.len() as u64);

    Ok(UploadedFile {
        file_id,
        file_name: resp_name,
        file_type,
        file_url,
        file_size,
    })
}

/// 普通对话的思考档位映射：effort -> (meta_data.chat_mode, meta_data.reasoning_effort)。
/// 官方普通聊天分支的 reasoning_effort 固定为 max；low/high/max 通过正文
/// chat_mode 的空串 / thinking / deep_thinking 表达。
fn normal_chat_meta(effort: &str) -> (&'static str, &'static str) {
    match effort {
        "low" => ("", "max"),
        "max" => ("deep_thinking", "max"),
        _ => ("thinking", "max"),
    }
}

/// 构造普通对话流式请求体（与官方 ChatList 的 Che 函数构造一致的字段集）。
/// files 为按阅读顺序排列的附件（多文件合入同一个 file 块数组，order 递增）。
/// media 为客户端提交的图片/文档，排在上下文附件之后（order 继续递增）。
pub fn build_chat_body(
    cfg: &UpstreamConfig,
    instruction: &str,
    files: &[UploadedFile],
    media: &[UploadedFile],
    effort: &str,
    selected_model: &str,
) -> Value {
    let mut content = vec![json!({"type": "text", "text": instruction})];
    let all: Vec<&UploadedFile> = files.iter().chain(media.iter()).collect();
    if !all.is_empty() {
        // 附件块形态实测（官方前端 Che 函数）：file 是数组，元素带
        // url / cover_images / order / width / height 字段，缺任何一个都会
        // 被上游以 {"status":400,"message":"invalid param"} 拒绝。
        let items: Vec<Value> = all
            .iter()
            .enumerate()
            .map(|(i, f)| {
                json!({
                    "file_id": f.file_id,
                    "file_name": f.file_name,
                    "file_url": f.file_url,
                    "file_size": f.file_size,
                    "url": f.file_url,
                    "cover_images": Value::Null,
                    "order": i,
                    "width": 0,
                    "height": 0,
                })
            })
            .collect();
        content.push(json!({"type": "file", "file": items}));
    }
    let (meta_chat_mode, meta_effort) = normal_chat_meta(effort);
    json!({
        "assistant_id": cfg.assistant_id,
        "conversation_id": "",
        "chat_type": "user_chat",
        "meta_data": {
            "cogview": {"rm_label_watermark": true},
            "is_test": false,
            "input_question_type": "xxxx",
            "channel": "",
            "chat_mode": meta_chat_mode,
            "reasoning_effort": meta_effort,
            "selected_model": selected_model,
            "is_networking": cfg.is_networking,
            "platform": "pc",
        },
        "messages": [
            {"role": "user", "content": content}
        ],
    })
}

/// 发起对话流请求，返回原始响应（SSE 字节流）。
pub async fn chat_stream(
    state: &AppState,
    token: &str,
    body: Value,
) -> Result<reqwest::Response, GatewayError> {
    let cfg = state.config();
    let base = cfg.upstream.base_url.clone();
    // 普通对话固定使用官方 backend 端点；agent/engine 任务链路会消耗积分，
    // 本网关不允许下发到那些端点。
    let url = format!("{base}/chatglm/backend-api/assistant/stream");
    let headers = headers_for(state, true, true, Some(token));

    let client = state.http();
    let resp = client
        .post(&url)
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(|e| GatewayError::upstream(format!("上游网络连接失败: {e}")))?;
    let status = resp.status().as_u16();
    if status != 200 {
        let text = resp.text().await.unwrap_or_default();
        return Err(map_upstream_status(status, &text));
    }
    Ok(resp)
}

/// 删除上游会话（best-effort，失败不影响主流程）。
///
/// 参数形态必须是 JSON 请求体 `{"conversation_ids":[...]}`：实测同一个接口用
/// 查询参数 `conversation_ids=<id>`（单值或 `conversation_ids[]=`）都返回
/// 400 invalid param，会话原样留在侧边栏（v2 列表）里，这是「自动删除无效」
/// 的直接原因。
pub async fn delete_conversation(state: &AppState, token: &str, conversation_id: &str) {
    let conversation_id = conversation_id.trim();
    if conversation_id.is_empty() {
        return;
    }
    let cfg = state.config();
    let base = cfg.upstream.base_url.clone();
    let url = format!("{base}/chatglm/agent-api/conversation/delete");
    let headers = headers_for(state, false, true, Some(token));
    let body = serde_json::json!({ "conversation_ids": [conversation_id] });
    let client = state.http();
    let result = client
        .delete(&url)
        .headers(headers)
        .json(&body)
        .timeout(Duration::from_secs(30))
        .send()
        .await;
    match result {
        Err(e) => eprintln!("[zmfd] 清理上游会话 {conversation_id} 失败（忽略）: {e}"),
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            // 成功判定必须与 check_business_ok 一致：status 为 0 或 200（数字/字符串）
            // 都算成功。用 json_truthy 会把 0 判成 false，导致成功的删除被误报为被拒绝。
            let body_ok = serde_json::from_str::<Value>(&text)
                .ok()
                .map(|v| check_business_ok(&v, "删除会话").is_ok())
                .unwrap_or(false);
            if !status.is_success() || !body_ok {
                eprintln!(
                    "[zmfd] 清理上游会话 {conversation_id} 被拒绝: HTTP {status} {}",
                    text.trim().chars().take(200).collect::<String>()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SSE 解码与上游事件解析
// ---------------------------------------------------------------------------

/// 把 SSE 字节流切成完整行（跨 chunk 的多字节字符安全：只在完整行上解码）。
pub struct SseDecoder {
    buf: Vec<u8>,
}

impl SseDecoder {
    pub fn new() -> Self {
        SseDecoder { buf: Vec::new() }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(data);
        let mut lines = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let mut end = raw.len() - 1; // 去掉 \n
            if end > 0 && raw[end - 1] == b'\r' {
                end -= 1;
            }
            lines.push(String::from_utf8_lossy(&raw[..end]).to_string());
        }
        lines
    }

    pub fn finish(&mut self) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let rest = std::mem::take(&mut self.buf);
        vec![String::from_utf8_lossy(&rest).to_string()]
    }
}

/// 上游一行 SSE 解析出的增量事件。
#[derive(Debug, Default, Clone)]
pub struct UpParsed {
    pub conversation_id: Option<String>,
    pub history_id: Option<String>,
    pub status: String,
    /// 可实时追加到标准 SSE 的正文增量。
    pub text: String,
    /// 可实时追加到标准 SSE 的思考链增量。
    pub reasoning: String,
    /// 上游当前权威全文（调试用；已实时发送的前缀不可撤回）。
    pub text_full: String,
    /// 上游当前思考链权威全文（调试用）。
    pub reasoning_full: String,
    pub error_text: String,
    pub error_code: Option<i64>,
    /// 收到 data: [DONE] 终止标记。
    pub done: bool,
}

impl UpParsed {
    fn empty() -> Self {
        UpParsed::default()
    }
}

/// 上游 SSE 流解析器：处理「增量帧 + 累积快照帧」混合推送，产出实时可追加的增量。
///
/// 帧语义（完整帧捕获确认，确定性规则）：
///   part.status == "init"  => 帧内容为增量（追加）；
///   part.status == "finish" => 帧内容为该 logic_id 的累积全量（替换）；
///   帧 meta_data 的 if_increase_push / full 显式标志优先于 part.status。
///
/// 标准 SSE 没有“撤回已发送 delta”的能力。快照收缩/等长修正不会回放；
/// 只有新权威全文仍是已发送前缀的延长时，才把缺失后缀作为增量发出。
pub struct UpstreamParser {
    order: Vec<String>,
    text: HashMap<String, String>,
    reasoning: HashMap<String, String>,
    emitted_text: HashMap<String, String>,
    emitted_reasoning: HashMap<String, String>,
}

impl UpstreamParser {
    pub fn new() -> Self {
        UpstreamParser {
            order: Vec::new(),
            text: HashMap::new(),
            reasoning: HashMap::new(),
            emitted_text: HashMap::new(),
            emitted_reasoning: HashMap::new(),
        }
    }

    pub fn parse_line(&mut self, line: &str) -> Option<UpParsed> {
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        // 接受三种形态：SSE "data:" 帧、HTTP 200 内裸 JSON 对象行、
        // 以及数组形态错误体（实测附件被拒时为 [{"status":400,...}]，取首个对象元素）。
        let payload = if let Some(rest) = line.strip_prefix("data:") {
            rest.trim()
        } else if line.starts_with('{') || line.starts_with('[') {
            line
        } else {
            return None;
        };
        if payload.is_empty() {
            return None;
        }
        if payload == "[DONE]" {
            let mut ev = UpParsed::empty();
            ev.done = true;
            return Some(ev);
        }
        let obj: Value = {
            let parsed: Value = match serde_json::from_str(payload) {
                Ok(v) => v,
                Err(_) => return None,
            };
            match parsed {
                Value::Array(items) => match items.into_iter().find(|v| v.is_object()) {
                    Some(v) => v,
                    None => return None,
                },
                other => other,
            }
        };

        let mut ev = UpParsed::empty();

        // 会话 / 消息 ID。
        for key in ["conversation_id", "conv_id"] {
            if let Some(v) = obj.get(key).and_then(Value::as_str) {
                if !v.is_empty() {
                    ev.conversation_id = Some(v.to_string());
                    break;
                }
            }
        }
        if ev.conversation_id.is_none() {
            if let Some(v) = obj
                .get("meta_data")
                .and_then(|m| m.get("conversation_id"))
                .and_then(Value::as_str)
            {
                if !v.is_empty() {
                    ev.conversation_id = Some(v.to_string());
                }
            }
        }
        if let Some(v) = obj.get("id").and_then(Value::as_str) {
            if !v.is_empty() {
                ev.history_id = Some(v.to_string());
            }
        }

        // 状态：字符串形态（finish/init/intervene/success…）或数字形态
        // （如 -1001 积分不足、400 invalid param）。数字判定对两种形态都生效：
        // 实测上游会用 HTTP 200 + 裸 JSON 帧承载业务错误，非 0/200 的数值状态都是错误帧。
        let status_val = obj.get("status");
        ev.status = status_val
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut numeric_status = status_val.and_then(Value::as_i64);
        if numeric_status.is_none() && !ev.status.is_empty() {
            numeric_status = ev.status.parse::<i64>().ok();
        }
        if let Some(n) = numeric_status {
            if ev.status.is_empty() {
                ev.status = n.to_string();
            }
            if n != 0 && n != 200 {
                if let Some(t) = str_field(&obj, "message") {
                    ev.error_text = t;
                }
                ev.error_code = Some(n);
            }
        }

        // 增量/快照判定：帧 meta_data 的显式标志优先；
        // 缺省时按 part.status 判定（finish=快照替换，init=增量追加）。
        let meta = obj.get("meta_data");
        let increase_mode: Option<bool> = match meta.and_then(|m| m.get("if_increase_push")) {
            Some(Value::Bool(b)) => Some(*b),
            _ => match meta.and_then(|m| m.get("full")) {
                Some(v) => Some(!json_truthy(v)),
                None => None,
            },
        };

        // 本帧内容按 logic_id 归组（保持出现顺序，并记录 part.status）。
        // 实测语义（完整帧捕获确认）：part.status=="init" 的帧内容是增量（追加）；
        // part.status=="finish" 的帧内容是该 logic_id 的累积全量快照（替换）。
        let mut frame_text: Vec<(String, String, bool)> = Vec::new();
        let mut frame_reasoning: Vec<(String, String, bool)> = Vec::new();
        if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
            for part in parts {
                let logic_id = part
                    .get("logic_id")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("id").and_then(Value::as_str))
                    .unwrap_or("default")
                    .to_string();
                let is_snapshot = part.get("status").and_then(Value::as_str) == Some("finish");
                let Some(blocks) = part.get("content").and_then(Value::as_array) else {
                    continue;
                };
                for block in blocks {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match btype {
                        "text" => {
                            let t = str_field(block, "text").or_else(|| str_field(block, "content"));
                            if let Some(t) = t {
                                frame_append(&mut frame_text, &logic_id, &t, is_snapshot);
                            }
                        }
                        "think" => {
                            let t = str_field(block, "think").or_else(|| str_field(block, "content"));
                            if let Some(t) = t {
                                frame_append(&mut frame_reasoning, &logic_id, &t, is_snapshot);
                            }
                        }
                        "execution_output" | "code" => {
                            // 附件工作流的内部执行输出不是对话回复；消费它会把
                            // 半截改写/工具结果拼到正文尾部，造成尾部残留。
                        }
                        // tool_calls / tool_result / image / file / dir 等平台内部块不消费。
                        _ => {}
                    }
                }
            }
        }

        // 帧内容并入全量状态：显式 meta 标志优先；否则按 part.status 判定
        // （finish=累积快照替换，init=增量追加）。
        for (id, val, part_snapshot) in &frame_text {
            if !self.order.contains(id) {
                self.order.push(id.clone());
            }
            let cur = self.text.get(id).cloned().unwrap_or_default();
            let merged = match increase_mode {
                Some(true) => format!("{cur}{val}"),
                Some(false) => val.clone(),
                None => {
                    if *part_snapshot {
                        val.clone()
                    } else {
                        format!("{cur}{val}")
                    }
                }
            };
            self.text.insert(id.clone(), merged);
        }
        for (id, val, part_snapshot) in &frame_reasoning {
            if !self.order.contains(id) {
                self.order.push(id.clone());
            }
            let cur = self.reasoning.get(id).cloned().unwrap_or_default();
            let merged = match increase_mode {
                Some(true) => format!("{cur}{val}"),
                Some(false) => val.clone(),
                None => {
                    if *part_snapshot {
                        val.clone()
                    } else {
                        format!("{cur}{val}")
                    }
                }
            };
            self.reasoning.insert(id.clone(), merged);
        }

        // 差分出实时增量，同时保留上游权威全文供调试。
        // 只有权威全文是“已发送前缀 + 缺失后缀”时才追加；收缩/改写不回放，
        // 避免把旧段重新拼到流末尾。
        for id in &self.order {
            if let Some(full) = self.text.get(id) {
                let emitted = self
                    .emitted_text
                    .get(id)
                    .cloned()
                    .unwrap_or_default();
                if full.starts_with(&emitted) && full.chars().count() > emitted.chars().count() {
                    let delta: String = full.chars().skip(emitted.chars().count()).collect();
                    self.emitted_text.insert(id.clone(), full.clone());
                    ev.text.push_str(&delta);
                }
                ev.text_full.push_str(full);
            }
            if let Some(full) = self.reasoning.get(id) {
                let emitted = self
                    .emitted_reasoning
                    .get(id)
                    .cloned()
                    .unwrap_or_default();
                if full.starts_with(&emitted) && full.chars().count() > emitted.chars().count() {
                    let delta: String = full.chars().skip(emitted.chars().count()).collect();
                    self.emitted_reasoning.insert(id.clone(), full.clone());
                    ev.reasoning.push_str(&delta);
                }
                ev.reasoning_full.push_str(full);
            }
        }

        // 错误信息。
        if let Some(le) = obj.get("last_error") {
            ev.error_text = str_field(le, "intervene_text")
                .or_else(|| str_field(le, "message"))
                .unwrap_or_default();
            ev.error_code = le.get("error_code").and_then(Value::as_i64);
        }
        if ev.error_text.is_empty() {
            if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
                for part in parts {
                    if part.get("status").and_then(Value::as_str) == Some("intervene") {
                        if let Some(err) = part.get("error") {
                            if let Some(t) = str_field(err, "intervene_text") {
                                ev.error_text = t;
                                break;
                            }
                        }
                    }
                }
            }
        }

        Some(ev)
    }
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn frame_append(
    target: &mut Vec<(String, String, bool)>,
    id: &str,
    val: &str,
    is_snapshot: bool,
) {
    if val.is_empty() {
        return;
    }
    for entry in target.iter_mut() {
        if entry.0 == id {
            entry.1.push_str(val);
            return;
        }
    }
    target.push((id.to_string(), val.to_string(), is_snapshot));
}

/// 与 JS 布尔真值语义一致（用于 meta_data.full）。
fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// 结束状态判定：(是否结束, finish_reason)。None 表示尚未结束。
/// 数值状态码（如 -1001 积分不足、400 invalid param，除 0/200 外）按错误结束处理。
pub fn status_reason(status: &str) -> Option<(bool, &'static str)> {
    match status {
        "finish" | "stop" => Some((true, "stop")),
        "intervene" => Some((true, "content_filter")),
        "error" => Some((true, "error")),
        _ => {
            if let Ok(n) = status.parse::<i64>() {
                if n != 0 && n != 200 {
                    return Some((true, "error"));
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_success_statuses_are_accepted() {
        // 回归：删除接口成功响应是 {"status":0,"message":"success"}，
        // 曾用 json_truthy 判定（0 视为 false），把成功误报成「被拒绝」。
        for body in [
            r#"{"status":0,"message":"success","result":null}"#,
            r#"{"status":200,"message":"success"}"#,
            r#"{"status":"0"}"#,
            r#"{"status":"success"}"#,
            r#"{"message":"no status field"}"#,
        ] {
            let v: Value = serde_json::from_str(body).expect("json");
            assert!(
                check_business_ok(&v, "删除会话").is_ok(),
                "应判定为成功: {body}"
            );
        }
        // 真正的失败必须仍然被抓出来。
        for body in [
            r#"{"status":400,"message":"invalid param"}"#,
            r#"{"status":-1001,"message":"积分不足"}"#,
        ] {
            let v: Value = serde_json::from_str(body).expect("json");
            assert!(
                check_business_ok(&v, "删除会话").is_err(),
                "应判定为失败: {body}"
            );
        }
    }

    #[test]
    fn normal_chat_body_maps_effort_to_official_fields() {
        let cfg = UpstreamConfig::with_defaults();
        let body = build_chat_body(&cfg, "任务", &[], &[], "low", "glm-5.3-flash");
        let meta = body.get("meta_data").expect("meta_data");
        assert_eq!(meta.get("chat_mode").and_then(Value::as_str), Some(""));
        assert_eq!(meta.get("reasoning_effort").and_then(Value::as_str), Some("max"));
        assert_eq!(meta.get("selected_model").and_then(Value::as_str), Some("glm-5.3-flash"));

        let body = build_chat_body(&cfg, "任务", &[], &[], "max", "glm-5.3");
        let meta = body.get("meta_data").expect("meta_data");
        assert_eq!(meta.get("chat_mode").and_then(Value::as_str), Some("deep_thinking"));
        assert_eq!(meta.get("reasoning_effort").and_then(Value::as_str), Some("max"));
    }

    #[test]
    fn config_normalize_forces_normal_chat() {
        let mut cfg = crate::config::Config::default();
        cfg.upstream.chat_mode = "chat_agent".to_string();
        cfg.normalize();
        assert_eq!(cfg.upstream.chat_mode, "chat");
    }

    #[test]
    fn config_normalize_migrates_legacy_base_url() {
        // 旧配置默认值（AgentMore 子域）必须自动迁移到 chatglm.cn 主站；
        // 用户自定义的其它地址保持不动。
        let mut cfg = crate::config::Config::default();
        assert_eq!(cfg.upstream.base_url, "https://chatglm.cn");
        cfg.upstream.base_url = "https://agentmore.chatglm.cn".to_string();
        cfg.normalize();
        assert_eq!(cfg.upstream.base_url, "https://chatglm.cn");
        cfg.upstream.base_url = "https://agentmore.chatglm.cn/".to_string();
        cfg.normalize();
        assert_eq!(cfg.upstream.base_url, "https://chatglm.cn");
        cfg.upstream.base_url = "https://custom.example.com/".to_string();
        cfg.normalize();
        assert_eq!(cfg.upstream.base_url, "https://custom.example.com");
    }

    #[test]
    fn parser_streams_extensions_but_not_rewrites() {
        let mut parser = UpstreamParser::new();
        let frames = [
            json!({
                "parts": [{
                    "logic_id": "answer",
                    "content": [{"type": "text", "text": "ABC!"}],
                    "status": "init",
                }],
                "status": "init",
                "meta_data": {"if_increase_push": true},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "answer",
                    "content": [{"type": "text", "text": "ABC!"}],
                    "status": "finish",
                }],
                "status": "init",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "answer",
                    "content": [{"type": "text", "text": "AB"}],
                    "status": "finish",
                }],
                "status": "init",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "answer",
                    "content": [{"type": "execution_output", "content": "半截旧输出"}],
                    "status": "finish",
                }],
                "status": "finish",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
        ];
        let mut all_text = String::new();
        for line in frames {
            let ev = parser
                .parse_line(&format!("data: {line}"))
                .expect("parse upstream frame");
            all_text.push_str(&ev.text);
        }
        assert_eq!(all_text, "ABC!");
    }

    #[test]
    fn parser_uses_authoritative_snapshot_corrections() {
        let lines = [
            json!({
                "parts": [],
                "status": "init",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "text",
                    "content": [{"type": "text", "text": "ABC!"}],
                    "status": "init",
                }],
                "status": "init",
                "meta_data": {"if_increase_push": true},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "text",
                    "content": [{"type": "text", "text": "AB"}],
                    "status": "finish",
                }],
                "status": "init",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
            json!({
                "parts": [{
                    "logic_id": "text",
                    "content": [{"type": "text", "text": "AB。"}],
                    "status": "finish",
                }],
                "status": "finish",
                "meta_data": {"if_increase_push": false},
            }).to_string(),
        ];
        let mut parser = UpstreamParser::new();
        let mut last = UpParsed::default();
        for line in lines {
            let payload = format!("data: {line}");
            last = parser.parse_line(&payload).expect("parse upstream frame");
        }
        assert_eq!(last.text_full, "AB。");
    }
}
