//! 协议层共享的规范请求/消息类型与通用提取函数。

pub mod anthropic;
pub mod responses_api;

use crate::error::GatewayError;
use crate::tools::ToolDef;
use crate::util::estimate_tokens;
use serde_json::Value;

/// 输入端硬编码 token 上限：调用请求的输入 token 估算值超过该值直接返回错误。
pub const MAX_INPUT_TOKENS: u32 = 130_000;

/// 校验输入端 token 数是否超过硬编码上限。
pub fn check_input_token_limit(prompt_est: u32) -> Result<(), GatewayError> {
    if prompt_est > MAX_INPUT_TOKENS {
        return Err(GatewayError::bad_request(format!(
            "输入 token 数 {prompt_est} 超过上限 {MAX_INPUT_TOKENS}，请减少上下文后再试"
        )));
    }
    Ok(())
}

/// 本地估算规范请求的输入 token 数（消息正文、工具调用参数、工具名/说明/Schema）。
pub fn estimate_prompt_tokens(canon: &CanonRequest) -> u32 {
    let mut total: u64 = 0;
    for m in &canon.messages {
        total += u64::from(estimate_tokens(&m.content));
        for c in &m.tool_calls {
            total += u64::from(estimate_tokens(&c.arguments));
        }
    }
    for t in &canon.tools {
        total += u64::from(estimate_tokens(&t.name));
        total += u64::from(estimate_tokens(&t.description));
        total += u64::from(estimate_tokens(&t.parameters.to_string()));
    }
    total.min(u64::from(u32::MAX)) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone)]
pub struct CanonToolCall {
    pub id: String,
    pub name: String,
    /// 紧凑 JSON 字符串。
    pub arguments: String,
}

/// 客户端随消息提交的多媒体附件。
///
/// 上游支持图片与文档（真机实测：PNG 能读出图中文字，PDF / txt 能读出正文）。
/// 数据可能来自内联 base64（Anthropic image/document 块）或远程 URL
/// （Responses 的 input_image.file_url），统一在这里归一化。
#[derive(Debug, Clone)]
pub struct CanonAttachment {
    /// 原始 MIME 类型，例如 image/png、application/pdf。
    pub mime: String,
    /// 上传用的文件名（含正确扩展名，上游按扩展名识别类型）。
    pub file_name: String,
    /// 内联数据；与 url 二选一。
    pub data: Option<Vec<u8>>,
    /// 远程地址；与 data 二选一。pipeline 会先下载再上传。
    pub url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CanonMessage {
    pub role: Role,
    pub content: String,
    /// 该消息携带的多媒体附件（按出现顺序）。
    pub attachments: Vec<CanonAttachment>,
    /// assistant 消息携带的工具调用。
    pub tool_calls: Vec<CanonToolCall>,
    /// tool 消息对应的调用 ID。
    pub tool_call_id: String,
    /// tool 消息对应的函数名。
    pub name: String,
}

impl CanonMessage {
    pub fn simple(role: Role, content: impl Into<String>) -> Self {
        CanonMessage {
            role,
            content: content.into(),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
            name: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CanonRequest {
    /// 客户端原始模型名（响应需原样回显）。
    pub model: String,
    pub messages: Vec<CanonMessage>,
    pub tools: Vec<ToolDef>,
    /// auto | required | named | none
    pub tool_choice_kind: String,
    /// tool_choice 指定的工具名（kind = named 时）。
    pub tool_choice_name: String,
    pub stream: bool,
    /// 上游思考强度：low | high | max（已映射）。
    pub effort: String,
}

impl CanonRequest {
    pub fn new_empty(model: impl Into<String>) -> Self {
        CanonRequest {
            model: model.into(),
            messages: Vec::new(),
            tools: Vec::new(),
            tool_choice_kind: "auto".to_string(),
            tool_choice_name: String::new(),
            stream: false,
            effort: "high".to_string(),
        }
    }

    pub fn known_tool_names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name.clone()).collect()
    }
}

/// 把消息 content（字符串或 part 数组）提取为纯文本。
/// 多媒体 part（image / file / document 等）不在这里报错，由
/// `content_attachments` 单独提取后走附件通道。
pub fn content_to_text(content: Option<&Value>) -> Result<String, GatewayError> {
    let Some(content) = content else {
        return Ok(String::new());
    };
    match content {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        Value::Array(items) => {
            let mut parts: Vec<String> = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Object(map) => {
                        let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                        match kind {
                            "text" | "input_text" | "output_text" | "summary_text" => {
                                if let Some(t) = map.get("text").and_then(Value::as_str) {
                                    parts.push(t.to_string());
                                }
                            }
                            // Anthropic tool_result 内容块出现在 user 消息里，
                            // 由各协议适配器单独处理，这里跳过。
                            "tool_use" | "tool_result" | "thinking" | "redacted_thinking" => {}
                            // 多媒体块不贡献正文：图片/文件由 attachments 通道承载。
                            "image" | "input_image" | "document" | "input_file" | "file" => {}
                            "" => {
                                if let Some(t) = map.get("text").and_then(Value::as_str) {
                                    parts.push(t.to_string());
                                }
                            }
                            _ => {
                                return Err(GatewayError::bad_request(format!(
                                    "不支持的 content 块类型: {kind}"
                                )));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(parts.join("\n"))
        }
        _ => Ok(String::new()),
    }
}

/// MIME -> 上传文件名后缀。上游按扩展名判定类型，后缀不对会解析失败。
pub fn ext_for_mime(mime: &str) -> &'static str {
    let m = mime.trim().to_lowercase();
    match m.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "application/json" => "json",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ => "bin",
    }
}

/// 从 data URL（`data:image/png;base64,....`）拆出 MIME 与字节。
fn parse_data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let is_b64 = meta.contains(";base64");
    let mime = meta.split(';').next().unwrap_or("").to_string();
    if is_b64 {
        use base64_decode::decode;
        let bytes = decode(payload)?;
        Some((mime, bytes))
    } else {
        None
    }
}

/// 极简 base64 解码（RFC 4648 标准表，容忍换行与空白）。
mod base64_decode {
    pub fn decode(input: &str) -> Option<Vec<u8>> {
        let mut out: Vec<u8> = Vec::with_capacity(input.len() / 4 * 3);
        let mut buf: u32 = 0;
        let mut bits = 0u32;
        for ch in input.bytes() {
            let v = match ch {
                b'A'..=b'Z' => (ch - b'A') as u32,
                b'a'..=b'z' => (ch - b'a') as u32 + 26,
                b'0'..=b'9' => (ch - b'0') as u32 + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                _ if ch.is_ascii_whitespace() => continue,
                _ => return None,
            };
            buf = (buf << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
        Some(out)
    }
}

/// 从 content 的 part 数组里提取多媒体附件。
///
/// 支持三种客户端形态：
///   - Anthropic: {type:"image", source:{type:"base64"|"url", media_type, data|url}}
///                {type:"document", source:{type:"base64"|"text", media_type, data}}
///   - Responses: {type:"input_image", image_url:"..."} / {file_url}
///                {type:"input_file", file_data:"..." | file_url, filename}
pub fn content_attachments(content: Option<&Value>) -> Vec<CanonAttachment> {
    let mut out: Vec<CanonAttachment> = Vec::new();
    let Some(Value::Array(items)) = content else {
        return out;
    };
    for (idx, item) in items.iter().enumerate() {
        let Some(map) = item.as_object() else { continue };
        let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "image" | "document" => {
                let Some(src) = map.get("source") else { continue };
                let src_type = src.get("type").and_then(Value::as_str).unwrap_or("");
                let media = src
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or(if kind == "image" { "image/png" } else { "application/pdf" })
                    .to_string();
                match src_type {
                    "base64" => {
                        if let Some(data) = src.get("data").and_then(Value::as_str) {
                            if let Some(bytes) = base64_decode::decode(data) {
                                out.push(CanonAttachment {
                                    file_name: format!("attachment-{idx}.{}", ext_for_mime(&media)),
                                    mime: media,
                                    data: Some(bytes),
                                    url: None,
                                });
                            }
                        }
                    }
                    "url" => {
                        if let Some(url) = src.get("url").and_then(Value::as_str) {
                            out.push(CanonAttachment {
                                file_name: format!("attachment-{idx}.{}", ext_for_mime(&media)),
                                mime: media,
                                data: None,
                                url: Some(url.to_string()),
                            });
                        }
                    }
                    "text" => {
                        // Anthropic 纯文本 document：按文本附件上传。
                        if let Some(data) = src.get("data").and_then(Value::as_str) {
                            out.push(CanonAttachment {
                                file_name: format!("attachment-{idx}.txt"),
                                mime: "text/plain".to_string(),
                                data: Some(data.as_bytes().to_vec()),
                                url: None,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "input_image" => {
                if let Some(url) = map.get("image_url").and_then(Value::as_str) {
                    if url.starts_with("data:") {
                        if let Some((mime, bytes)) = parse_data_url(url) {
                            out.push(CanonAttachment {
                                file_name: format!("attachment-{idx}.{}", ext_for_mime(&mime)),
                                mime,
                                data: Some(bytes),
                                url: None,
                            });
                        }
                    } else if !url.is_empty() {
                        out.push(CanonAttachment {
                            file_name: format!("attachment-{idx}.png"),
                            mime: "image/png".to_string(),
                            data: None,
                            url: Some(url.to_string()),
                        });
                    }
                }
            }
            "input_file" | "file" => {
                let name = map
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let media = map
                    .get("mime_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/pdf")
                    .to_string();
                if let Some(data) = map.get("file_data").and_then(Value::as_str) {
                    if let Some(bytes) = base64_decode::decode(data) {
                        let file_name = if name.is_empty() {
                            format!("attachment-{idx}.{}", ext_for_mime(&media))
                        } else {
                            name
                        };
                        out.push(CanonAttachment {
                            file_name,
                            mime: media,
                            data: Some(bytes),
                            url: None,
                        });
                    }
                } else if let Some(url) = map.get("file_url").and_then(Value::as_str) {
                    let file_name = if name.is_empty() {
                        format!("attachment-{idx}.{}", ext_for_mime(&media))
                    } else {
                        name
                    };
                    out.push(CanonAttachment {
                        file_name,
                        mime: media,
                        data: None,
                        url: Some(url.to_string()),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Anthropic tool_result 的 content 提取（字符串或 [{type:"text",text}] 或 [{type:"tool_result"...}]）。
pub fn tool_result_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut parts: Vec<String> = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => parts.push(s.clone()),
                    Value::Object(map) => {
                        if let Some(t) = map.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        Some(Value::Object(map)) => map
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 思考强度归一化：客户端字符串 -> low|high|max。
pub fn normalize_effort(effort: &str) -> String {
    match effort.trim().to_lowercase().as_str() {
        "minimal" | "low" | "fast" => "low".to_string(),
        "medium" | "high" => "high".to_string(),
        "max" | "xhigh" => "max".to_string(),
        _ => String::new(),
    }
}

/// 是否表达了「要思考」的意图（OpenAI/Anthropic 各种思考参数）。
pub fn detect_reasoning_intent(body: &Value) -> bool {
    if body.get("enable_thinking").and_then(Value::as_bool).unwrap_or(false) {
        return true;
    }
    if body.get("thinking_enabled").and_then(Value::as_bool).unwrap_or(false) {
        return true;
    }
    if let Some(t) = body.get("thinking") {
        match t {
            Value::Bool(true) => return true,
            Value::Object(map) => {
                if map.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                    return true;
                }
                if let Some(k) = map.get("type").and_then(Value::as_str) {
                    if matches!(k, "enabled" | "on" | "adaptive") {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// 合并解析 effort：显式 reasoning_effort 优先；其次模型名 / 思考意图 -> high；最后网关默认。
pub fn resolve_effort(body: &Value, model: &str, default_effort: &str) -> String {
    if let Some(e) = body.get("reasoning_effort").and_then(Value::as_str) {
        let mapped = normalize_effort(e);
        if !mapped.is_empty() {
            return mapped;
        }
        // "none" 等无法映射的值：按是否有思考意图回落。
        if detect_reasoning_intent(body) {
            return "high".to_string();
        }
        return default_effort.to_string();
    }
    if let Some(e) = body
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        let mapped = normalize_effort(e);
        if !mapped.is_empty() {
            return mapped;
        }
    }
    let model_lower = model.to_lowercase();
    if model_lower.contains("think") || model_lower.contains("reasoner") {
        return "high".to_string();
    }
    if detect_reasoning_intent(body) {
        return "high".to_string();
    }
    default_effort.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_token_limit_is_hard_coded_at_130000() {
        assert_eq!(MAX_INPUT_TOKENS, 130_000);
        assert!(check_input_token_limit(130_000).is_ok(), "等于上限应放行");
        let err = check_input_token_limit(130_001).expect_err("超过上限应报错");
        assert_eq!(err.status, 400);
        assert!(err.message.contains("130001"));
        assert!(err.message.contains("130000"));
    }

    #[test]
    fn estimate_prompt_tokens_counts_messages_and_tools() {
        let mut canon = CanonRequest::new_empty("glm-5.3");
        canon.messages.push(CanonMessage::simple(Role::User, "你好"));
        let without_tools = estimate_prompt_tokens(&canon);
        canon.tools.push(ToolDef {
            name: "Bash".to_string(),
            description: "run a command".to_string(),
            parameters: serde_json::json!({"type": "object"}),
        });
        let with_tools = estimate_prompt_tokens(&canon);
        assert!(with_tools > without_tools, "工具定义应计入输入 token");
    }
}
