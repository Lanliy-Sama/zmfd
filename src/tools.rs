//! 工具调用桥。
//!
//! 请求侧：把结构化 tools[] 序列化为注入提示词的文本契约，约定模型用
//!   <tool>{"name": "...", "arguments": {...}}</tool>
//! 块描述调用；响应侧：从流式文本中增量剥离这些块，还原为结构化工具调用。

use serde_json::Value;

/// 提示词与解析两端必须一致的标记。
pub const TOOL_BLOCK_OPEN: &str = "<tool>";
pub const TOOL_BLOCK_CLOSE: &str = "</tool>";
pub const TOOL_CALL_OPEN: &str = "<tool_call";
pub const TOOL_CALL_CLOSE: &str = "</tool_call>";

/// 长程任务中单个未闭合工具块的最大缓冲字节数：超过后按草稿丢弃，
/// 防止上游截断/漏写闭标签时缓冲无限增长、吞掉后续全部正文。
const MAX_TOOL_BUFFER_BYTES: usize = 256 * 1024;
/// 无标签 JSON 对象持留窗口（字节）：超过此长度的正文直接实时转发，
/// 不再当成「可能丢失标签的工具调用」缓冲。
const MAX_UNTAGGED_TOOL_SPAN: usize = 16 * 1024;

/// 上游普通对话分支自身携带的网页端内置工具名（search / open / click /
/// find / edit_image 等，见上游 `show_type: mc_tool_think2` 帧）。
/// 这些工具**不在**客户端 tools[] 清单里，模型却会在思考链里当成可用工具。
/// 校验时除了与客户端清单精确匹配外，还必须排除这些内置名，避免被模糊
/// 匹配纠偏成相似客户端工具（例如 edit_image -> Edit / edit_file）。
const UPSTREAM_BUILTIN_TOOLS: &[&str] = &[
    "edit_image",
    "search",
    "open",
    "click",
    "find",
    "image_gen",
    "generate_image",
    "code_interpreter",
    "web_search",
    "drawing",
    "run_code",
];

/// 判断工具名是否属于上游内置工具（忽略大小写与常见分隔符差异）。
fn is_upstream_builtin(name: &str) -> bool {
    let norm: String = name
        .chars()
        .map(|c| if c == '-' || c == ' ' { '_' } else { c.to_ascii_lowercase() })
        .collect();
    UPSTREAM_BUILTIN_TOOLS.iter().any(|b| norm == *b)
}

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 工具调用格式约定（含工具名清单）。附件模式下完整 Schema 合并进上下文附件，
/// 正文只携带格式约定、工具名与文件阅读引导。
pub fn format_rules(tools: &[ToolDef], bias_kind: &str, bias_name: &str) -> String {
    if bias_kind == "none" || tools.is_empty() {
        return String::new();
    }
    let names = tools
        .iter()
        .map(|t| t.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines: Vec<String> = vec![
        "[TOOL USE INSTRUCTIONS]".to_string(),
        "When you need to call a tool, output one or more call blocks in exactly this format, one block per tool:"
            .to_string(),
        String::new(),
        format!("{TOOL_BLOCK_OPEN}{{\"name\": \"<tool name>\", \"arguments\": {{ ... }}}}{TOOL_BLOCK_CLOSE}"),
        String::new(),
        format!("Tools actually available in this request: {names}."),
        String::new(),
        "Rules:".to_string(),
        "1. Only emit a call block when you genuinely need the tool. When no tool is needed, answer normally and do not mention these instructions."
            .to_string(),
        "2. The tools defined in the \"Available tool definitions\" section of the attached context file are the real external tools available in this request, and they are the only ones. Do not refuse to call them just because they are not in the upstream platform's built-in tool list."
            .to_string(),
        "3. The tool list above is the complete set of tools available in this request; no other tool exists. Do not invoke, mention as callable, or substitute ANY upstream platform built-in tool — especially `edit_image`, `image_gen`, `search`, `open`, `click`, `find`, `code_interpreter`, `web_search`, `drawing`, or `run_code`. Those names are NOT tools in this request even if the upstream web UI or your reasoning mentions them; a call block with any such name is invalid and is discarded by the gateway. If a task appears to need one of them, either use a listed tool from the exact list above or explain that no such tool is available."
            .to_string(),
        "4. `name` must match one of the names in the exact list above, character for character, including case and underscores. Never invent, abbreviate, or fuzzy-match a tool name, and never call a built-in tool with a similar name. `arguments` must be a valid JSON object that satisfies that tool's input schema."
            .to_string(),
        "5. Argument values must come from the current user request, the conversation history, or tool results. Preserve every name, place, path and URL exactly as given; never substitute example values or change them. String arguments must be copied verbatim, including whitespace, indentation, consecutive newlines and trailing newlines. Do not reformat as Markdown, add or remove blank lines, or trim the trailing newline."
            .to_string(),
        "6. Once you decide to call a tool, start immediately with <tool>. Emit no preamble, explanation, code fence or other markers outside the call blocks."
            .to_string(),
        "7. When you need several tools, emit several consecutive call blocks, one per tool.".to_string(),
    ];
    match bias_kind {
        "required" => lines.push(
            "8. This request requires at least one tool call; do not give a plain answer instead."
                .to_string(),
        ),
        "named" => lines.push(format!(
            "8. This request requires a call to the tool named \"{bias_name}\"; do not use another tool and do not give a plain answer instead."
        )),
        _ => {}
    }
    lines.push("[/TOOL USE INSTRUCTIONS]".to_string());
    lines.join("\n")
}

/// 工具定义文档（合并进上下文附件）：名称、说明与入参 Schema。
pub fn tools_document(tools: &[ToolDef]) -> String {
    let mut s = String::new();
    s.push_str("# Available tool definitions\n\n");
    s.push_str(&format!(
        "{} tool(s) in total. Before calling any tool, check that tool's input schema in this file. The `arguments` of a call block must be a valid JSON object that satisfies the schema.\n\n",
        tools.len()
    ));
    for (i, tool) in tools.iter().enumerate() {
        s.push_str(&format!("## Tool {}: {}\n", i + 1, tool.name));
        if !tool.description.is_empty() {
            s.push_str(&format!("- description: {}\n", tool.description));
        }
        s.push_str(&format!(
            "- input schema:\n\n```json\n{}\n```\n\n",
            compact_json(&tool.parameters)
        ));
    }
    s
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

#[derive(Debug, Clone)]
pub struct ParsedToolCall {
    pub name: String,
    pub arguments_json: String,
}

/// 流拆分产物：正文片段或一个完整的工具调用。
#[derive(Debug, Clone)]
pub enum SplitPiece {
    Text(String),
    Tool(ParsedToolCall),
}

/// 增量地把模型输出拆成「正文」与「工具调用」。
/// 工具块可能跨流式分片，未闭合的块开头会保留在缓冲区。
pub struct ToolStreamSplitter {
    known_names: Vec<String>,
    buffer: String,
    /// 被丢弃的疑似工具草稿字节数（收集期不完整/畸形调用块）。
    /// 管线据此区分「上游确实没内容」与「上游写了残块」。
    dropped_drafts: usize,
    /// 被丢弃的清单外/上游内置工具调用块数量（用于明确诊断与日志）。
    rejected_foreign: usize,
}

impl ToolStreamSplitter {
    pub fn new(known_names: Vec<String>) -> Self {
        ToolStreamSplitter {
            known_names,
            buffer: String::new(),
            dropped_drafts: 0,
            rejected_foreign: 0,
        }
    }

    /// 已丢弃的疑似工具草稿字节数。
    pub fn dropped_drafts(&self) -> usize {
        self.dropped_drafts
    }

    /// 已丢弃的清单外/上游内置工具调用块数量。
    pub fn rejected_foreign(&self) -> usize {
        self.rejected_foreign
    }

    pub fn feed(&mut self, text: &str) -> Vec<SplitPiece> {
        self.buffer.push_str(text);
        // 长程防护：未闭合调用块超过缓冲上限时按草稿丢弃，避免上游漏写闭标签
        // 或异常输出导致缓冲无限增长，把后续所有正文吞掉。
        if self.buffer.len() > MAX_TOOL_BUFFER_BYTES {
            self.dropped_drafts += self.buffer.len();
            self.buffer.clear();
            return Vec::new();
        }
        self.drain(false)
    }

    pub fn flush(&mut self) -> Vec<SplitPiece> {
        self.drain(true)
    }

    fn drain(&mut self, flush_rest: bool) -> Vec<SplitPiece> {
        let mut out: Vec<SplitPiece> = Vec::new();
        // 本次请求没有工具：完全透明，正文原样透传（`<tool>` 只是普通文字）。
        if self.known_names.is_empty() {
            if !self.buffer.is_empty() {
                out.push(SplitPiece::Text(std::mem::take(&mut self.buffer)));
            }
            return out;
        }
        loop {
            // 找最早出现的块开头："<tool>" 或 "<tool_call"。
            let open_exact = self.buffer.find(TOOL_BLOCK_OPEN);
            let open_call = self.buffer.find(TOOL_CALL_OPEN);
            let open_pos = match (open_exact, open_call) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let Some(open_pos) = open_pos else {
                break;
            };

            // 开标签之前的正文可以立即交付；进入块内后则必须保留整个块，
            // 直到闭标签完整到达，避免把 JSON 或半个闭标签泄漏成正文。
            if open_pos > 0 {
                out.push(SplitPiece::Text(self.buffer[..open_pos].to_string()));
                self.buffer.drain(..open_pos);
            }

            let is_call = self.buffer.starts_with(TOOL_CALL_OPEN);
            let (open_tag_end, close_tag) = if is_call {
                match self.buffer.find('>') {
                    Some(gt) => (gt + 1, TOOL_CALL_CLOSE),
                    None if flush_rest => break,
                    None => return out,
                }
            } else {
                (TOOL_BLOCK_OPEN.len(), TOOL_BLOCK_CLOSE)
            };

            let Some(close_rel) = self.buffer[open_tag_end..].find(close_tag) else {
                if !flush_rest {
                    return out;
                }
                // 流已结束但没有闭标签：上游常把调用块写到 `}}}` 就断掉。
                // 只要块内 JSON 本身完整，就仍然还原为调用，而不是丢弃。
                let calls = scan_tool_calls(&self.buffer, &self.known_names);
                if calls.is_empty() {
                    break;
                }
                for call in calls {
                    out.push(SplitPiece::Tool(call));
                }
                self.buffer.clear();
                break;
            };
            let close_start = open_tag_end + close_rel;
            let close_end = close_start + close_tag.len();

            let body = self.buffer[open_tag_end..close_start].to_string();
            let mut calls: Vec<ParsedToolCall> = Vec::new();
            let mut rejected_foreign = false;
            if let Some(call) = parse_tool_block(&body, &self.known_names) {
                calls.push(call);
            } else {
                // 块内 JSON 无法按单对象解析：先判断是否是「内容完整但名称非法」
                // 的上游内置/未知工具调用。若是，立即整块丢弃，不能一直缓冲到
                // 流结束（否则后续正常正文会被这个死块一起吞掉，长程任务直接失声）。
                rejected_foreign = rejected_foreign_block(&body);
                if !rejected_foreign {
                    // 畸形块：模型可能把多个调用塞进同一段标签，或写丢了中间的
                    // 闭标签。扫描整个区间内所有平衡 JSON 对象逐个抢救。
                    calls = scan_tool_calls(&self.buffer[..close_end], &self.known_names);
                }
            }
            if rejected_foreign {
                self.dropped_drafts += close_end;
                self.rejected_foreign += 1;
                self.buffer.drain(..close_end);
                continue;
            }
            if calls.is_empty() {
                // 块内 JSON 仍无法抢救时，保留到收尾；不要边流边把疑似
                // 工具块泄漏为正文。
                if flush_rest {
                    break;
                }
                return out;
            }
            for call in calls {
                out.push(SplitPiece::Tool(call));
            }
            self.buffer.drain(..close_end);
        }

        if flush_rest {
            if !self.buffer.is_empty() {
                let rest = std::mem::take(&mut self.buffer);
                let mut rescued = rescue_tool_fragments(&rest, &self.known_names);
                if !rescued.is_empty() {
                    out.append(&mut rescued);
                } else if !looks_like_tool_draft(&rest) {
                    // 普通正文：原样交付。
                    out.push(SplitPiece::Text(rest));
                } else {
                    // 疑似工具草稿：丢弃而不是泄漏成正文，避免客户端看到残缺
                    // 调用块。同时记账，管线据此把「只剩草稿」判为上游失败。
                    self.dropped_drafts += rest.len();
                }
            }
        } else {
            // 疑似畸形工具块可能没有精确开标签（如 `<toolname`）。
            // 只要出现 `<tool` 前缀就进入抢救缓冲；开标签之前的正文照常交付。
            if let Some(suspect) = self.buffer.find("<tool") {
                if suspect > 0 {
                    out.push(SplitPiece::Text(self.buffer[..suspect].to_string()));
                    self.buffer.drain(..suspect);
                }
                return out;
            }
            // 标签完全丢失但出现了疑似工具对象时，同样持留到收尾抢救；
            // 但只对「靠近流末尾」的短片段持留，避免长程回复中引用一段普通
            // JSON 示例（含 name/arguments 键）就把整段正文一直缓冲到流结束。
            if let Some(suspect) = likely_tool_object_start(&self.buffer) {
                if suspect + MAX_UNTAGGED_TOOL_SPAN >= self.buffer.len() {
                    if suspect > 0 {
                        out.push(SplitPiece::Text(self.buffer[..suspect].to_string()));
                        self.buffer.drain(..suspect);
                    }
                    return out;
                }
            }

            // 块外正文即时交付，只持留可能是开标签前缀的尾部。
            // 闭标签由上面的块内路径持留，不能在这里把块体当作正文发出。
            let mut hold = 0usize;
            for tag in [TOOL_BLOCK_OPEN, TOOL_CALL_OPEN] {
                for k in 1..=tag.len().min(self.buffer.len()) {
                    if self.buffer.ends_with(&tag[..k]) {
                        hold = hold.max(k);
                    }
                }
            }
            let emit_len = self.buffer.len() - hold;
            if emit_len > 0 {
                let keep = self.buffer.split_off(emit_len);
                let emit = std::mem::replace(&mut self.buffer, keep);
                out.push(SplitPiece::Text(emit));
            }
        }
        out
    }
}

/// 判断一个已闭合的工具块是否为「结构完整但工具名不在客户端清单」的调用。
/// 用于区分「上游内置工具误调（立即丢弃）」与「JSON 畸形（继续抢救/缓冲）」。
fn rejected_foreign_block(body: &str) -> bool {
    let trimmed = body.trim();
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    // parse_tool_block 已返回 None，而这里 JSON 完整且带 name/arguments，
    // 说明必然是工具名被拒绝（未知或上游内置工具）。
    map.get("name").and_then(Value::as_str).is_some()
        && map.contains_key("arguments")
}

/// 解析一个工具块体：{"name": ..., "arguments": ...}。
fn parse_tool_block(body: &str, known: &[String]) -> Option<ParsedToolCall> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let parsed = loose_json_parse(body)?;
    match parsed {
        Value::Object(map) => {
            let name = map.get("name").and_then(Value::as_str)?.to_string();
            let Some(matched) = match_tool_name(&name, known) else {
                // 调用块带了一个清单外的工具名：丢弃并留下排查线索，
                // 这是「调用工具经常失败」最常见的直接原因。
                eprintln!("[zmfd] 丢弃未知工具名调用块: {name:?}（本次可用: {known:?}）");
                return None;
            };
            let args_json = arguments_to_json(map.get("arguments"));
            Some(ParsedToolCall {
                name: matched,
                arguments_json: args_json,
            })
        }
        Value::Array(items) => {
            // 数组形态不支持单块返回多个调用，取第一个合法元素。
            for item in items {
                if let Value::Object(map) = item {
                    if let Some(name) = map.get("name").and_then(Value::as_str) {
                        if let Some(matched) = match_tool_name(name, known) {
                            let args_json = arguments_to_json(map.get("arguments"));
                            return Some(ParsedToolCall {
                                name: matched,
                                arguments_json: args_json,
                            });
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// arguments 归一化为紧凑 JSON 字符串。
fn arguments_to_json(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::Object(_)) => compact_json(value.unwrap()),
        Some(Value::String(s)) => {
            // 字符串形态的 arguments：尝试按 JSON 对象解析。
            if let Some(v) = loose_json_parse(s) {
                if v.is_object() {
                    return compact_json(&v);
                }
            }
            // 无法解析时包一层，保证始终是合法 JSON 对象。
            serde_json::to_string(&json_object_with("value", &Value::String(s.clone())))
                .unwrap_or("{}".to_string())
        }
        Some(other) => serde_json::to_string(&json_object_with("value", other))
            .unwrap_or("{}".to_string()),
    }
}

fn json_object_with(key: &str, value: &Value) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(key.to_string(), value.clone());
    Value::Object(map)
}

/// 工具名匹配：精确 -> 忽略大小写 -> 高相似度模糊匹配（>= 0.85）。
///
/// 上游内置工具名（如 edit_image）一律拒绝，绝不进入模糊匹配路径；
/// 相似度阈值从 0.72 提高到 0.85，防止把清单外的名字纠偏到语义无关的工具。
fn match_tool_name(requested: &str, known: &[String]) -> Option<String> {
    if is_upstream_builtin(requested) {
        eprintln!("[zmfd] 拒绝上游内置工具名调用: {requested:?}");
        return None;
    }
    for name in known {
        if name == requested {
            return Some(name.clone());
        }
    }
    let lower = requested.to_lowercase();
    for name in known {
        if name.to_lowercase() == lower {
            return Some(name.clone());
        }
    }
    // 模糊匹配取相似度最高且唯一明显胜出的工具，避免多个相近工具名误绑。
    let mut best: Option<(f64, &String)> = None;
    for name in known {
        let score = similarity(&name.to_lowercase(), &lower);
        if score >= 0.85 && best.map_or(true, |(top, _)| score > top) {
            best = Some((score, name));
        }
    }
    if let Some((_, name)) = best {
        eprintln!("[zmfd] 工具名模糊匹配纠偏: {requested:?} -> {name:?}");
        return Some(name.clone());
    }
    None
}

/// 找出可能丢失标签的工具对象起点。仅匹配明确的工具键开头，避免普通
/// 正文中的代码块/花括号被过度缓冲。
fn likely_tool_object_start(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    ["{\"name\"", "{ \"name\"", "{\"arguments\"", "{ \"arguments\""]
        .iter()
        .filter_map(|needle| lower.find(needle))
        .min()
}

/// 从畸形/无标签文本中抢救工具调用。
///
/// 覆盖两类真实模型瑕疵：
/// 1. 标签被模型写坏（如 `<toolname "Bash", "arguments": {...}}}`）；
/// 2. 标签完全丢失，但残留了完整的 `{"name":...,"arguments":...}` 对象。
fn rescue_tool_fragments(text: &str, known: &[String]) -> Vec<SplitPiece> {
    let mut out: Vec<SplitPiece> = Vec::new();
    let mut consumed = text;

    // 先抢救畸形标签：标签前缀之后通常仍能找到已知的工具名和 arguments 对象。
    if let Some(tag_pos) = consumed.find("<tool") {
        if let Some((call, end)) = rescue_tagged_tool(&consumed[tag_pos..], known) {
            out.push(SplitPiece::Tool(call));
            consumed = &consumed[tag_pos + end..];
        } else {
            consumed = &consumed[tag_pos..];
        }
    }

    // 再抢救所有仍完整的裸 JSON 工具对象。
    let mut search = 0usize;
    while search < consumed.len() {
        let rel = match consumed[search..].find('{') {
            Some(v) => v,
            None => break,
        };
        let obj_start = search + rel;
        let Some(obj_len) = balanced_json_end(&consumed[obj_start..]) else {
            break;
        };
        // balanced_json_end 返回的是相对切片起点的偏移，需换算成绝对下标。
        let obj_end = obj_start + obj_len;
        let candidate = &consumed[obj_start..obj_end];
        if let Some(call) = parse_tool_block(candidate, known) {
            out.push(SplitPiece::Tool(call));
            search = obj_end;
        } else {
            search = obj_start + 1;
        }
    }
    out
}

/// 判断一段残留文本是否像工具调用草稿（而不是普通正文）。
///
/// 命中任一特征即视为草稿：出现 `<tool` 标记、同时出现 name 与 arguments 键。
/// 用于在收尾阶段避免把残缺的调用块当正文回吐给客户端。
fn looks_like_tool_draft(text: &str) -> bool {
    if text.contains("<tool") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    let has_name = lower.contains("\"name\"") || lower.contains("name:");
    let has_args = lower.contains("\"arguments\"") || lower.contains("arguments:");
    has_name && has_args
}

/// 在一个已闭合的工具区间里扫描全部调用。
///
/// 模型常见瑕疵：把多个调用写进同一段 `<tool>…</tool>`，中间的闭标签丢失；
/// 或把 `<tool>` 写成 `<toolname `。这里不依赖标签位置，扫描区间内每个平衡
/// JSON 对象并尝试解析，能得到几个就返回几个。
fn scan_tool_calls(span: &str, known: &[String]) -> Vec<ParsedToolCall> {
    let mut calls: Vec<ParsedToolCall> = Vec::new();
    let mut search = 0usize;
    while search < span.len() {
        let Some(rel) = span[search..].find('{') else {
            break;
        };
        let obj_start = search + rel;
        let Some(obj_len) = balanced_json_end(&span[obj_start..]) else {
            break;
        };
        let obj_end = obj_start + obj_len;
        if let Some(call) = parse_tool_block(&span[obj_start..obj_end], known) {
            calls.push(call);
            search = obj_end;
        } else {
            search = obj_start + 1;
        }
    }
    calls
}

/// 从 `<tool...` 畸形标签中恢复一次调用。返回 `(调用, 消费的 arguments 结束位置)`。
fn rescue_tagged_tool(fragment: &str, known: &[String]) -> Option<(ParsedToolCall, usize)> {
    let obj_rel = fragment.find('{')?;
    let prefix = &fragment[..obj_rel];

    // 从畸形标签前缀中确认已知工具名；这能处理 `<toolname "Bash"` 这类缺键形态。
    let mut name = String::new();
    for candidate in known {
        let lower_prefix = prefix.to_lowercase();
        let lower_candidate = candidate.to_lowercase();
        if lower_prefix.contains(&lower_candidate) {
            name = candidate.clone();
            break;
        }
    }
    if name.is_empty() {
        return None;
    }

    let obj_len = balanced_json_end(&fragment[obj_rel..])?;
    // 返回值相对 fragment[obj_rel..]，换算成相对 fragment 的结束位置。
    let obj_end = obj_rel + obj_len;
    let candidate = &fragment[obj_rel..obj_end];
    let parsed = loose_json_parse(candidate)?;
    let Value::Object(map) = parsed else {
        return None;
    };

    let body = if map.contains_key("name") && map.contains_key("arguments") {
        candidate.to_string()
    } else {
        let mut repaired = serde_json::Map::new();
        repaired.insert("name".to_string(), Value::String(name.clone()));
        repaired.insert("arguments".to_string(), Value::Object(map));
        serde_json::to_string(&Value::Object(repaired)).ok()?
    };
    let call = parse_tool_block(&body, known)?;
    Some((call, obj_end))
}

/// 返回从 `input[0]` 开始的第一个平衡 JSON 对象的结束字节下标（不含）。
fn balanced_json_end(input: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut started = false;
    for (rel, c) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
            }
            '{' => {
                started = true;
                depth += 1;
            }
            '}' => {
                if !started {
                    return None;
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(rel + c.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

/// 基于 Levenshtein 距离的相似度（difflib ratio 的近似）。
fn similarity(a: &str, b: &str) -> f64 {
    let x: Vec<char> = a.chars().collect();
    let y: Vec<char> = b.chars().collect();
    if x.is_empty() && y.is_empty() {
        return 1.0;
    }
    let max_len = x.len().max(y.len()) as f64;
    let dist = levenshtein(&x, &y) as f64;
    1.0 - dist / max_len
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    let (rows, cols) = (a.len() + 1, b.len() + 1);
    let mut prev: Vec<usize> = (0..cols).collect();
    let mut cur = vec![0usize; cols];
    for i in 1..rows {
        cur[0] = i;
        for j in 1..cols {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[cols - 1]
}

/// 宽松 JSON 解析：标准解析失败后做有限修复再试。
pub fn loose_json_parse(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Some(v);
    }
    let fixed = repair_json(text)?;
    serde_json::from_str::<Value>(&fixed).ok()
}

/// 对无法直接解析的工具块 JSON 做有限修复：补平衡括号、修复无效转义、
/// 插入缺失逗号、去尾逗号，最后再交给严格 parser。
fn repair_json(text: &str) -> Option<String> {
    let s = text.trim();
    if s.is_empty() {
        return None;
    }
    let balanced = balance_json_containers(s);
    let escaped = repair_json_escapes(&balanced);
    let commas = insert_missing_json_commas(&escaped);
    let chars: Vec<char> = commas.chars().collect();
    let mut no_trailing = String::with_capacity(commas.len());
    for i in 0..chars.len() {
        if chars[i] == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                continue;
            }
        }
        no_trailing.push(chars[i]);
    }
    let quoted = if !no_trailing.contains('"') {
        no_trailing.replace('\'', "\"")
    } else {
        no_trailing
    };
    let t = quoted.trim().to_string();
    let t = if (t.starts_with('{') && t.ends_with('}'))
        || (t.starts_with('[') && t.ends_with(']'))
    {
        t
    } else {
        format!("{{{t}}}")
    };
    Some(t)
}

/// 在字符串外补平衡 JSON 容器：丢弃没有开启器的右括号，补齐未关闭的左括号。
/// 这类 `...}}}` 多余右括号是大文本工具调用实测中出现的真实模型瑕疵。
fn balance_json_containers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                stack.push(c);
                out.push(c);
            }
            '}' | ']' => {
                let opener = if c == '}' { '{' } else { '[' };
                if stack.last() == Some(&opener) {
                    stack.pop();
                    out.push(c);
                }
                // 不匹配的右括号直接丢弃。
            }
            _ => out.push(c),
        }
    }
    // 修复无效转义时需要字符串边界完整；未关闭字符串先补引号。
    if in_string {
        out.push('"');
    }
    while let Some(opener) = stack.pop() {
        out.push(if opener == '{' { '}' } else { ']' });
    }
    out
}

/// 把字符串内部的非法 JSON 转义（如 Windows 路径里的 `\U`）修正为有效转义。
fn repair_json_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        let c = chars[i];
        if in_string {
            if escaped {
                out.push(c);
                escaped = false;
                continue;
            }
            if c == '\\' {
                let valid = matches!(
                    chars.get(i + 1),
                    Some('"') | Some('\\') | Some('/') | Some('b') | Some('f') | Some('n') | Some('r') | Some('t') | Some('u')
                );
                if valid {
                    out.push(c);
                    escaped = true;
                } else {
                    out.push('\\');
                    out.push('\\');
                }
            } else {
                out.push(c);
                if c == '"' {
                    in_string = false;
                }
            }
        } else {
            out.push(c);
            if c == '"' {
                in_string = true;
            }
        }
    }
    out
}

/// 在对象/数组成员之间补缺失逗号。只处理字符串边界外的明确相邻关系，
/// 不改动字符串内部。
fn insert_missing_json_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut last_meaningful = '\0';
    for c in text.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
                last_meaningful = c;
            }
            continue;
        }
        if c == '"' {
            // 新字符串开始：如果前一个成员值已结束，对象/数组缺少逗号。
            if !out.is_empty()
                && matches!(stack.last(), Some('{') | Some('['))
                && matches!(
                    last_meaningful,
                    '"' | '}' | ']' | '0'..='9' | 'e' | 'l' | 't'
                )
            {
                out.push(',');
            }
            in_string = true;
            out.push(c);
            continue;
        }
        match c {
            '{' | '[' => {
                stack.push(c);
                last_meaningful = c;
            }
            '}' | ']' => {
                stack.pop();
                last_meaningful = c;
            }
            ':' | ',' => last_meaningful = c,
            c if c.is_whitespace() => {}
            _ => last_meaningful = c,
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_extracts_tool_and_text() {
        let mut sp = ToolStreamSplitter::new(vec!["get_weather".to_string()]);
        let mut pieces = sp.feed("好的<tool>{\"name\":\"get_weather\",\"arguments\":{\"city\":\"北京\"}}</tool>还有");
        pieces.extend(sp.flush());
        let tools: Vec<&ParsedToolCall> = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
            .collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "get_weather");
        assert!(tools[0].arguments_json.contains("北京"));
        let text: String = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "好的还有");
    }

    #[test]
    fn splitter_handles_cross_chunk_tag() {
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        let a = sp.feed("abc<to");
        let b = sp.feed("ol>{\"name\":\"f\",\"arguments\":{}}</tool>xyz");
        let c = sp.flush();
        let all: Vec<SplitPiece> = [a, b, c].concat();
        let text: String = all
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "abcxyz");
        let tools = all.iter().filter(|p| matches!(p, SplitPiece::Tool(_))).count();
        assert_eq!(tools, 1);
    }

    #[test]
    fn splitter_does_not_leak_open_tag_before_close_arrives() {
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        // 第一片在完整开标签处截断：标签不得作为正文泄漏。
        let a = sp.feed("abc<tool>");
        let b = sp.feed("{\"name\":\"f\",\"arguments\":{}}</tool>xyz");
        let c = sp.flush();
        let all: Vec<SplitPiece> = [a, b, c].concat();
        for piece in &all {
            if let SplitPiece::Text(t) = piece {
                assert!(!t.contains("<tool>"), "开标签泄漏为正文: {t:?}");
            }
        }
        let text: String = all
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "abcxyz");
        let tools = all.iter().filter(|p| matches!(p, SplitPiece::Tool(_))).count();
        assert_eq!(tools, 1);
    }

    #[test]
    fn splitter_holds_split_close_tag_of_tool_call() {
        // 闭标签 </tool_call> 被分片截断：已缓冲的整块不得作为正文泄漏。
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        let a = sp.feed("<tool_call>{\"name\":\"f\",\"arguments\":{}}</tool_c");
        let b = sp.feed("all>xyz");
        let c = sp.flush();
        let all: Vec<SplitPiece> = [a, b, c].concat();
        for piece in &all {
            if let SplitPiece::Text(t) = piece {
                assert!(!t.contains("<tool_call"), "块体泄漏为正文: {t:?}");
            }
        }
        let text: String = all
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "xyz");
        let tools = all.iter().filter(|p| matches!(p, SplitPiece::Tool(_))).count();
        assert_eq!(tools, 1);
    }

    #[test]
    fn splitter_streams_plain_text_immediately() {
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        let a = sp.feed("hello");
        let b = sp.feed(" world");
        let c = sp.flush();
        let all: Vec<SplitPiece> = [a, b, c].concat();
        let text: String = all
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "hello world");
    }

    #[test]
    fn splitter_handles_every_character_boundary() {
        let raw = "前文<tool_call>{\"name\":\"get_weather\",\"arguments\":{\"city\":\"巴黎\"}}</tool_call>后文";
        for split in raw.char_indices().map(|(i, _)| i).chain(std::iter::once(raw.len())) {
            let mut sp = ToolStreamSplitter::new(vec!["get_weather".to_string()]);
            let mut all = sp.feed(&raw[..split]);
            all.extend(sp.feed(&raw[split..]));
            all.extend(sp.flush());
            let text: String = all
                .iter()
                .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
                .collect();
            assert_eq!(text, "前文后文", "split byte {split}");
            let tools: Vec<&ParsedToolCall> = all
                .iter()
                .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
                .collect();
            assert_eq!(tools.len(), 1, "split byte {split}");
            assert_eq!(tools[0].name, "get_weather");
            assert!(tools[0].arguments_json.contains("巴黎"));
        }
    }

    #[test]
    fn splitter_drops_unclosed_tool_draft_instead_of_leaking() {
        // 未闭合的调用块是草稿：收尾时必须丢弃，绝不能当正文泄漏。
        let raw = "<tool>{\"name\":\"f\",\"arguments\":{}";
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        assert!(sp.feed(raw).is_empty());
        assert!(sp.flush().is_empty(), "未闭合工具草稿不应进入正文");
    }

    #[test]
    fn splitter_still_emits_plain_text() {
        // 守卫：没有工具调用痕迹的普通正文必须原样交付（流式即时 + 收尾兜底）。
        let mut sp = ToolStreamSplitter::new(vec!["f".to_string()]);
        let first = sp.feed("hello");
        let tail = sp.flush();
        let all: Vec<SplitPiece> = [first, tail].concat();
        let text: String = all
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "hello");
        assert_eq!(
            all.iter().filter(|p| matches!(p, SplitPiece::Tool(_))).count(),
            0
        );
    }

    #[test]
    fn fuzzy_name_match() {
        assert_eq!(match_tool_name("get-weather", &["get_weather".to_string()]).is_some(), true);
        assert_eq!(match_tool_name("totally_other", &["get_weather".to_string()]).is_none(), true);
    }

    #[test]
    fn loose_parse_repairs_trailing_comma() {
        let v = loose_json_parse("{\"a\":1,}");
        assert!(v.is_some());
    }

    #[test]
    fn splitter_rescues_malformed_tool_tag() {
        let mut sp = ToolStreamSplitter::new(vec!["Bash".to_string()]);
        let raw = r#"先看配置<toolname "Bash", "arguments": {"command": "dir /s /b D:\Game", "description": "列出目录"}}} 后续"#;
        let mut pieces = sp.feed(raw);
        pieces.extend(sp.flush());
        let tools: Vec<&ParsedToolCall> = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
            .collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Bash");
        assert!(tools[0].arguments_json.contains("dir /s /b"));
    }

    #[test]
    fn splitter_rescues_untagged_tool_object() {
        let mut sp = ToolStreamSplitter::new(vec!["Bash".to_string()]);
        let raw = r#"说明文字 {"name":"Bash","arguments":{"command":"wmic qfe list","description":"查询补丁"}}"#;
        let mut pieces = sp.feed(raw);
        pieces.extend(sp.flush());
        let tools: Vec<&ParsedToolCall> = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
            .collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Bash");
        assert!(tools[0].arguments_json.contains("wmic qfe"));
    }

    #[test]
    fn loose_parse_repairs_extra_closing_brace() {
        let body = r#"{"name":"write_file","arguments":{"path":"C:\\test.txt"}}}"#;
        let call = parse_tool_block(body, &["write_file".to_string()]).expect("tool call");
        assert_eq!(call.name, "write_file");
        assert!(call.arguments_json.contains("C:\\\\test.txt"));
    }

    #[test]
    fn loose_parse_repairs_missing_comma_and_raw_windows_path() {
        let body = r#"{"name":"write_file","arguments":{"path":"C:\Users\me\a.txt" "content":"第一行\n第二行"}}"#;
        let call = parse_tool_block(body, &["write_file".to_string()]).expect("tool call");
        assert_eq!(call.name, "write_file");
        assert!(call.arguments_json.contains("C:\\\\Users\\\\me\\\\a.txt"));
        assert!(call.arguments_json.contains("第一行"));
    }

    #[test]
    fn rescue_does_not_panic_on_offset_confusion() {
        // 回归：balanced_json_end 返回相对偏移，曾被当作绝对下标使用，
        // 导致 obj_start > obj_end 的反向区间 panic，直接终止进程。
        let raw = r#"{"name":"Bash","arguments":{"command":"dir"}} {"name":"Bash","arguments":{"command":"cd /"}}"#;
        let pieces = rescue_tool_fragments(raw, &["Bash".to_string()]);
        let tools: Vec<&ParsedToolCall> = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
            .collect();
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn rescue_handles_multiple_calls_in_one_span() {
        // 回归：模型把多个调用塞进同一段 <tool>…</tool>，中间闭标签丢失。
        let raw = concat!(
            r#"<tool>{"name": "write_file", "arguments": {"file_path": "a.txt", "content": "甲"}}"#,
            r#" <tool>{"name": "Bash", "arguments": {"command": "dir", "description": "列出"}}</tool>"#
        );
        let calls = scan_tool_calls(raw, &["write_file".to_string(), "Bash".to_string()]);
        let names: Vec<&str> = calls.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["write_file", "Bash"]);
    }

    #[test]
    fn unknown_tool_name_is_dropped_not_fuzzy_bound() {
        // 清单外工具名不得被模糊绑定为相近的已知工具（误调防护回归）。
        let raw = "<tool>{\"name\":\"upload_image\",\"arguments\":{\"url\":\"https://x/y.png\"}}</tool>";
        let mut sp = ToolStreamSplitter::new(vec!["get_weather".to_string(), "read_image_file".to_string()]);
        let mut pieces = sp.feed(raw);
        pieces.extend(sp.flush());
        let tools = pieces
            .iter()
            .filter(|p| matches!(p, SplitPiece::Tool(_)))
            .count();
        assert_eq!(tools, 0, "未知工具名应整体丢弃");
    }

    #[test]
    fn upstream_builtin_edit_image_is_never_fuzzy_bound() {
        // 上游内置工具名（edit_image 等）即使客户端有 Edit/edit_file 也必须丢弃，
        // 否则会把上游误调伪装成客户端工具的真实调用。
        for name in ["edit_image", "Edit_Image", "edit-image", "EDIT_IMAGE", "search", "code_interpreter"] {
            assert!(is_upstream_builtin(name), "{name} 应识别为上游内置工具");
            assert!(
                match_tool_name(name, &["Edit".to_string(), "edit_file".to_string(), "Bash".to_string()]).is_none(),
                "{name} 不得被绑定到任何客户端工具"
            );
        }
        // 客户端真实工具精确匹配不受影响。
        assert_eq!(
            match_tool_name("Edit", &["Edit".to_string(), "edit_file".to_string()]),
            Some("Edit".to_string())
        );
    }

    #[test]
    fn splitter_rejects_builtin_tool_call_block_without_swallowing_following_text() {
        // 关键回归：上游 edit_image 误调必须即时丢弃，不能一直缓冲到流结束
        // 把后续正常回答一起吞掉（长程任务失声的根因）。
        let raw = "先修图<tool>{\"name\":\"edit_image\",\"arguments\":{\"prompt\":\"make it nicer\"}}</tool>后文正常回答";
        let mut sp = ToolStreamSplitter::new(vec!["Edit".to_string(), "Bash".to_string()]);
        let mut pieces = sp.feed(raw);
        pieces.extend(sp.flush());
        let tools: Vec<&ParsedToolCall> = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Tool(t) = p { Some(t) } else { None })
            .collect();
        assert_eq!(tools.len(), 0, "上游内置工具调用必须丢弃");
        assert_eq!(sp.rejected_foreign(), 1);
        let text: String = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "先修图后文正常回答", "后续正文不得被误调块吞掉");
    }

    #[test]
    fn splitter_bounds_unclosed_tool_buffer() {
        let mut sp = ToolStreamSplitter::new(vec!["Bash".to_string()]);
        let huge = "x".repeat(MAX_TOOL_BUFFER_BYTES + 1024);
        let raw = format!("<tool>{{\"name\":\"Bash\",\"arguments\":{{\"data\":\"{huge}\"");
        let mut pieces = sp.feed(&raw);
        pieces.extend(sp.feed("正常正文"));
        pieces.extend(sp.flush());
        let text: String = pieces
            .iter()
            .filter_map(|p| if let SplitPiece::Text(t) = p { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(text, "正常正文", "超限未闭合草稿应被丢弃且不吞后续正文");
        assert!(sp.dropped_drafts() > 0);
    }
}
