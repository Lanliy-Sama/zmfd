//! 请求管线：规范请求 -> 上传双附件（上下文+工具定义）-> 新建上游会话（conversation_id 留空）
//! -> 消费 SSE -> 工具块拆分 -> 结构化事件流。
//!
//! 每次调用都新建上游对话；得到回复后即结束（下次调用又是全新会话），
//! 上游并发由信号量限制（默认最高 3）。

use crate::context;
use crate::error::GatewayError;
use crate::proto::{CanonRequest, CanonToolCall};
use crate::state::AppState;
use crate::tools::{SplitPiece, ToolStreamSplitter};
use crate::upstream::{self, SseDecoder, UploadedFile, UpstreamParser};
use crate::util::{estimate_tokens, now_ms, uuid_hex};
use futures_util::StreamExt;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// 账号被上游 429 后的冷却秒数。
///
/// 上游风控对持续重试会延长限制窗口，冷却期内停止向该账号派发请求，
/// 让它自然恢复；有多账号时请求会转到其他账号。
const RATE_LIMIT_COOLDOWN_SECS: u64 = 60;

/// 管线产物事件。协议层负责把事件渲染为各协议的 SSE / JSON。
#[derive(Debug, Clone)]
pub enum StreamItem {
    Text(String),
    Reasoning(String),
    ToolCall(CanonToolCall),
    Done(PipelineDone),
}

#[derive(Debug, Clone)]
pub struct PipelineDone {
    /// stop | tool_calls | content_filter
    pub finish_reason: String,
    pub usage_in: u32,
    pub usage_out: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Collected {
    pub text: String,
    pub reasoning: String,
    pub calls: Vec<CanonToolCall>,
    pub finish_reason: String,
    pub usage_in: u32,
    pub usage_out: u32,
}

/// 运行完整管线，把事件发入 tx。函数返回即代表管线结束（Done / Err 已发出）。
pub async fn run_pipeline(
    state: Arc<AppState>,
    canon: CanonRequest,
    tx: mpsc::Sender<Result<StreamItem, GatewayError>>,
) {
    let result = pipeline_inner(&state, &canon, &tx).await;
    match result {
        Ok(done) => {
            let _ = tx.send(Ok(StreamItem::Done(done))).await;
        }
        Err(e) => {
            let _ = tx.send(Err(e)).await;
        }
    }
}

/// 非流式路径：运行管线并聚合结果。
pub async fn collect_pipeline(
    state: Arc<AppState>,
    canon: CanonRequest,
) -> Result<Collected, GatewayError> {
    let (tx, mut rx) = mpsc::channel::<Result<StreamItem, GatewayError>>(64);
    tokio::spawn(run_pipeline(state, canon, tx));
    let mut out = Collected::default();
    while let Some(item) = rx.recv().await {
        match item {
            Ok(StreamItem::Text(t)) => out.text.push_str(&t),
            Ok(StreamItem::Reasoning(t)) => out.reasoning.push_str(&t),
            Ok(StreamItem::ToolCall(c)) => out.calls.push(c),
            Ok(StreamItem::Done(d)) => {
                out.finish_reason = d.finish_reason;
                out.usage_in = d.usage_in;
                out.usage_out = d.usage_out;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

async fn pipeline_inner(
    state: &Arc<AppState>,
    canon: &CanonRequest,
    tx: &mpsc::Sender<Result<StreamItem, GatewayError>>,
) -> Result<PipelineDone, GatewayError> {
    let cfg = state.config();

    let tool_instr = crate::tools::instructions(
        &canon.tools,
        &canon.tool_choice_kind,
        &canon.tool_choice_name,
    );
    // 附件模式下的格式约定（仅格式，Schema 在工具定义附件中）。
    let tool_format_rules = if canon.tools.is_empty() {
        String::new()
    } else {
        crate::tools::format_rules(
            &canon.tools,
            &canon.tool_choice_kind,
            &canon.tool_choice_name,
        )
    };
    let tools_doc = if canon.tools.is_empty() {
        String::new()
    } else {
        crate::tools::tools_document(&canon.tools)
    };
    let doc = context::build_context_document(canon, cfg.upstream.max_context_chars);
    let selected_model = cfg.resolve_model(&canon.model);
    // 思考强度优先级：面板强制覆盖 > 客户端显式请求 > 面板默认。
    let effort = if !cfg.upstream.effort_override.is_empty() {
        cfg.upstream.effort_override.clone()
    } else if canon.effort.is_empty() {
        cfg.upstream.default_effort.clone()
    } else {
        canon.effort.clone()
    };

    // 1+2. 取账号租约：每个账号独立限流（上游风控按账号计频率），
    //      该账号占满时排队，而不是所有账号被一个全局闸门串成一队。
    //
    // 租约持有 Semaphore 许可，随本函数作用域结束才释放（带 Drop 的值不会在
    // 最后一次使用处提前析构），因此覆盖整个请求生命周期。
    let lease = state.tokens.acquire_slot(state).await?;
    let token = lease.token.clone();
    let slot = lease.slot;
    let source = lease.source;
    let _lease = lease;
    eprintln!("[zmfd] upstream slot={slot} source={source} model={selected_model} effort={effort}");

    // 3. 上下文投递（强制附件）：上下文按 max_attachment_chars 分片上传，
    //    工具定义单独作为**前置**附件。没有内联模式；上传失败重试附件后返回错误。
    //
    //    顺序很重要：上游可见窗口约 18 万字符且超出部分从**尾部**丢弃，
    //    所以工具定义必须排在上下文之前，否则会被最先截掉。
    let ts = now_ms();
    let mut uploaded: Vec<UploadedFile> = Vec::new();
    let mut tools_doc_attached = true;
    if !tools_doc.is_empty() {
        match upload_attachment(
            state,
            &token,
            &format!("tools-{ts}.md"),
            tools_doc.clone().into_bytes(),
            2,
        )
        .await
        {
            Ok(f) => uploaded.push(f),
            Err(e) => {
                // 仅工具 Schema 退回正文；对话上下文仍必须走附件。
                tools_doc_attached = false;
                eprintln!("[zmfd] 上传工具定义文件失败，Schema 随正文携带: {e}");
            }
        }
    }
    let context_parts = split_by_chars(&doc, cfg.upstream.max_attachment_chars);
    let part_total = context_parts.len();
    // 可观测性：记录实际投递规模。上游可见窗口约 18-21.5 万字符且丢尾部，
    // 没有这行日志时无法判断「模型没读到」是截断还是模型自身问题。
    eprintln!(
        "[zmfd] 上下文投递: doc_chars={} 分片={} 上限={} 工具定义附件={}",
        doc.chars().count(),
        part_total,
        cfg.upstream.max_attachment_chars,
        !tools_doc.is_empty() && tools_doc_attached
    );
    for (index, chunk) in context_parts.into_iter().enumerate() {
        if chunk.trim().is_empty() {
            continue;
        }
        let part_name = if index == 0 {
            format!("context-{ts}.md")
        } else {
            format!("context-{ts}-part{}.md", index + 1)
        };
        // 分片内部写入显式编号与拼接说明：模型只读单个附件时也能知道
        // 它属于同一份对话历史，避免把后续分片当成另一段独立对话。
        let body = if part_total > 1 {
            format!(
                "<!-- conversation context, part {cur} of {total} -->\n\
                 > This file is part {cur} of {total} of the same conversation history. \
                 Concatenate all parts in order 1..{total}, then follow the \"Next step\" section at the top. \
                 Do not treat a single part as the complete history.\n\n{chunk}",
                cur = index + 1,
                total = part_total,
                chunk = chunk,
            )
        } else {
            chunk
        };
        let file = upload_attachment(state, &token, &part_name, body.into_bytes(), 3).await?;
        uploaded.push(file);
    }

    // 3b. 客户端提交的多媒体附件（图片 / PDF / 文本文件）单独上传并挂在用户消息上。
    //     失败不影响主流程：正文里会留下说明，模型知道有附件没传上去。
    let media = upload_media_attachments(state, &token, &canon, &ts).await;

    let instruction = if tools_doc_attached {
        build_instruction_with_files(&uploaded, &tool_format_rules, &media)
    } else {
        // 工具定义附件上传失败：Schema 退回正文（完整指令段），上下文仍走附件。
        let mut s = tool_instr.clone();
        s.push_str("\n\n");
        s.push_str(&build_instruction_with_files(&uploaded, "", &media));
        s
    };
    let body = upstream::build_chat_body(
        &cfg.upstream,
        &instruction,
        &uploaded,
        &media,
        &effort,
        &selected_model,
    );

    // 4. 发起对话流。附件是唯一上下文通道：瞬时 HTTP 400 只重试附件请求，
    //    绝不构造无附件的内联请求。
    //
    //    429 不在此重试：立即重试等于把一次限流放大成两次上游请求，正是
    //    「被风控后越试越久」的原因。限流应向上抛出，由客户端按退避重来。
    let mut resp_slot: Option<reqwest::Response> = None;
    let mut chat_err: Option<GatewayError> = None;
    for attempt in 1..=2 {
        match upstream::chat_stream(state, &token, body.clone()).await {
            Ok(r) => {
                resp_slot = Some(r);
                chat_err = None;
                break;
            }
            Err(e) => {
                let rate_limited = e.status == 429;
                chat_err = Some(e);
                if rate_limited {
                    // 被限流的账号立刻进入冷却，避免后续请求轮到它又撞一次，
                    // 把上游的限流时间越拖越长。
                    state.tokens.mark_rate_limited(slot, RATE_LIMIT_COOLDOWN_SECS).await;
                    break;
                }
                if attempt == 2 {
                    break;
                }
                eprintln!(
                    "[zmfd] 附件对话请求失败，继续使用附件重试: {}",
                    chat_err.as_ref().unwrap().message
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    if let Some(e) = chat_err {
        return Err(e);
    }
    // 拿到流就说明该账号已恢复：清除可能残留的限流冷却标记。
    state.tokens.clear_rate_limit(slot).await;

    let idle = Duration::from_secs(cfg.upstream.stream_idle_timeout_secs);
    let deadline = Instant::now() + Duration::from_secs(cfg.upstream.total_timeout_secs);
    let debug = cfg.debug_log;

    let mut full_text = String::new();
    // 真正写给客户端的正文字符数（与 full_text 区分：草稿会被丢弃而不计数）。
    let mut emitted_chars: usize = 0;
    let mut full_reasoning = String::new();
    let mut calls: Vec<CanonToolCall> = Vec::new();
    let mut conversation_id = String::new();
    let mut finish_reason = String::from("stop");
    let mut got_finish = false;
    let mut upstream_error: Option<GatewayError> = None;
    // 流异常结束时的原始帧样本（前 3 行），随错误信息透出便于定位。
    let mut raw_sample: Vec<String> = Vec::new();

    // 5. 统一的行处理循环：先逐块读流，流结束后衔接 decoder.finish() 的残余行
    //    （上游错误体可能不带换行结尾），所有行走同一套解析 / 重试 / 样本逻辑。
    let mut parser = UpstreamParser::new();
    let mut splitter = ToolStreamSplitter::new(canon.known_tool_names());
    let mut decoder = SseDecoder::new();
    let mut stream = resp_slot.take().unwrap().bytes_stream();
    let mut drained: VecDeque<String> = VecDeque::new();
    let mut stream_done = false;

    'outer: loop {
        if Instant::now() > deadline {
            upstream_error = Some(GatewayError::timeout("上游响应超过总时长上限"));
            break 'outer;
        }
        // 每轮优先消化队列中未处理的行，再等待下一个网络分块。
        // 此前只有每个分块的首行会被立即处理，其余行全部积压在队列里，
        // 直到流关闭才补处理；而上游的 `data: [DONE]` 一到就整段跳出，
        // 分块边界落在 [DONE] 上时，队列里所有尚未处理的帧会被整体丢弃
        // （表现为工具块只剩零碎片段、正文丢失，且随分块边界随机出现）。
        let line: String = if let Some(l) = drained.pop_front() {
            l
        } else if !stream_done {
            match tokio::time::timeout(idle, stream.next()).await {
                Err(_) => {
                    upstream_error = Some(GatewayError::timeout("上游流空闲超时"));
                    break 'outer;
                }
                Ok(None) => {
                    // 流关闭：先把 decoder 里残余的无换行尾巴并入待处理队列
                    // （上游错误体常不带换行结尾，漏掉会导致「未收到完成标记」
                    // 且错误帧整体丢失），再切换到残余行处理阶段。
                    for l in decoder.finish() {
                        drained.push_back(l);
                    }
                    stream_done = true;
                    continue 'outer;
                }
                Ok(Some(Err(e))) => {
                    upstream_error = Some(GatewayError::upstream(format!("上游连接中断: {e}")));
                    break 'outer;
                }
                Ok(Some(Ok(bytes))) => {
                    for l in decoder.push(&bytes) {
                        drained.push_back(l);
                    }
                    continue 'outer;
                }
            }
        } else {
            // 流已结束且队列已清空：正常收尾。
            break 'outer;
        };

        if raw_sample.len() < 3 {
            let t: String = line.chars().take(200).collect();
            raw_sample.push(t);
        }
        if debug {
            debug_line(&line);
        }
        let Some(ev) = parser.parse_line(&line) else {
            continue;
        };
        if let Some(cid) = ev.conversation_id {
            conversation_id = cid;
        }
        // 实时流式输出：增量帧到达即转发。快照的等长/收缩修正无法在标准
        // SSE 中撤回，解析器只允许快照向后拼接缺失后缀，不追加旧段。
        if !ev.reasoning.is_empty() {
            full_reasoning.push_str(&ev.reasoning);
            if tx
                .send(Ok(StreamItem::Reasoning(ev.reasoning.clone())))
                .await
                .is_err()
            {
                // 统一走循环出口：错误路径同样要先清理上游会话。
                upstream_error = Some(client_closed());
                break 'outer;
            }
        }
        if !ev.text.is_empty() {
            full_text.push_str(&ev.text);
            for piece in splitter.feed(&ev.text) {
                match piece {
                    SplitPiece::Text(t) => {
                        if !t.is_empty() {
                            emitted_chars += t.chars().count();
                            if tx.send(Ok(StreamItem::Text(t))).await.is_err() {
                                upstream_error = Some(client_closed());
                                break 'outer;
                            }
                        }
                    }
                    SplitPiece::Tool(c) => {
                        let call = CanonToolCall {
                            id: format!("call_{}", &uuid_hex()[..12]),
                            name: c.name,
                            arguments: c.arguments_json,
                        };
                        calls.push(call.clone());
                        if tx.send(Ok(StreamItem::ToolCall(call))).await.is_err() {
                            upstream_error = Some(client_closed());
                            break 'outer;
                        }
                    }
                }
            }
        }
        if let Some((ended, reason)) = upstream::status_reason(&ev.status) {
            if ended {
                if reason == "error" {
                    let code = ev.error_code.unwrap_or(0);
                    upstream_error = Some(GatewayError::upstream(format!(
                        "上游返回错误（code={code}）: {}",
                        ev.error_text
                    )));
                    got_finish = true;
                    break 'outer;
                }
                finish_reason = reason.to_string();
                got_finish = true;
                // 结束状态后上游可能还有快照帧，继续排空到流关闭或 [DONE]。
            }
        }
        if ev.done {
            got_finish = true;
            break 'outer;
        }
    }

    // 实时增量已全部转发；这里只冲刷跨分片工具块残留的缓冲。
    for piece in splitter.flush() {
        match piece {
            SplitPiece::Text(t) => {
                if !t.is_empty() {
                    emitted_chars += t.chars().count();
                    let _ = tx.send(Ok(StreamItem::Text(t))).await;
                }
            }
            SplitPiece::Tool(c) => {
                let call = CanonToolCall {
                    id: format!("call_{}", &uuid_hex()[..12]),
                    name: c.name,
                    arguments: c.arguments_json,
                };
                calls.push(call.clone());
                let _ = tx.send(Ok(StreamItem::ToolCall(call))).await;
            }
        }
    }

    // 6. 收尾：错误路径与成功路径统一经过这里，确保「调用后自动删除上游
    //    会话」在失败时同样生效（此前失败提前 return 会留下孤儿会话）。
    let result = build_pipeline_result(
        upstream_error,
        got_finish,
        &raw_sample,
        &splitter,
        emitted_chars,
        calls.is_empty(),
        &canon,
        finish_reason,
        &instruction,
        &doc,
        &full_text,
        &full_reasoning,
    );

    if cfg.upstream.delete_conversation && !conversation_id.is_empty() {
        let st = state.clone();
        let tok = token.clone();
        let cid = conversation_id.clone();
        tokio::spawn(async move {
            upstream::delete_conversation(&st, &tok, &cid).await;
        });
    }

    result
}

/// 收尾判定：把成功/各类失败映射为 PipelineDone 或 GatewayError。
/// 与主循环分离，错误路径也统一经过（不再提前 return 跳过会话清理）。
#[allow(clippy::too_many_arguments)]
fn build_pipeline_result(
    upstream_error: Option<GatewayError>,
    got_finish: bool,
    raw_sample: &[String],
    splitter: &ToolStreamSplitter,
    emitted_chars: usize,
    calls_empty: bool,
    canon: &CanonRequest,
    finish_reason: String,
    instruction: &str,
    doc: &str,
    full_text: &str,
    full_reasoning: &str,
) -> Result<PipelineDone, GatewayError> {
    let raw_tail = if raw_sample.is_empty() {
        String::new()
    } else {
        format!("（上游响应前几行: {}）", raw_sample.join(" | "))
    };

    if let Some(e) = upstream_error {
        return Err(e);
    }
    if !got_finish {
        return Err(GatewayError::upstream(format!(
            "上游连接结束但未收到完成标记{raw_tail}"
        )));
    }

    // 只剩「残缺工具草稿」而没有完整调用：若同时也没有任何正文发给客户端，
    // 说明本次上游什么有效内容都没产出，明确报错以便客户端重试；
    // 若正文已经发出，则保留正文，仅丢弃尾部草稿（不毁掉已成功的回答）。
    if calls_empty && splitter.dropped_drafts() > 0 && emitted_chars == 0 {
        return Err(GatewayError::upstream(format!(
            "上游返回了残缺工具调用块（已丢弃 {} 字节），请重试{raw_tail}",
            splitter.dropped_drafts()
        )));
    }

    let finish = if !calls_empty {
        "tool_calls"
    } else if finish_reason == "content_filter" {
        "content_filter"
    } else if canon.tool_choice_kind == "required"
        || (canon.tool_choice_kind == "named" && !canon.tool_choice_name.is_empty())
    {
        // 客户端强制要求调用工具，但上游没有产出任何完整调用块。
        // 即便它改写成一段散文，也满足不了调用方的契约，明确报错。
        return Err(GatewayError::upstream(format!(
            "上游要求强制工具调用，但未返回完整调用块{raw_tail}"
        )));
    } else {
        "stop"
    };

    // usage 为本地估算（上游不返回真实值）。
    let mut input_text = instruction.to_string();
    input_text.push_str(doc);
    let usage_in = estimate_tokens(&input_text);
    let mut output_text = full_text.to_string();
    output_text.push_str(full_reasoning);
    let usage_out = estimate_tokens(&output_text);

    Ok(PipelineDone {
        finish_reason: finish.to_string(),
        usage_in,
        usage_out,
    })
}

fn client_closed() -> GatewayError {
    GatewayError::new(499, "client_closed", "客户端已断开，已中止上游读取")
}

/// Message body for attachment mode: tool-call format rules + attachment manifest
/// and reading order. The tool-definition file (named tools-*.md) comes first,
/// followed by the context parts, then any user media attachments.
fn build_instruction_with_files(
    files: &[UploadedFile],
    tool_format_rules: &str,
    media: &[UploadedFile],
) -> String {
    let mut s = String::new();
    if !tool_format_rules.is_empty() {
        s.push_str(tool_format_rules);
        s.push_str("\n\n");
    }
    s.push_str(&format!(
        "This request carries {} attached file(s). Read them in the order below:\n",
        files.len()
    ));
    // Context parts = everything that is not a tools-* file, numbered in order.
    let context_total = files
        .iter()
        .filter(|f| !f.file_name.starts_with("tools-"))
        .count();
    let mut context_index = 0usize;
    for (i, f) in files.iter().enumerate() {
        if f.file_name.starts_with("tools-") {
            s.push_str(&format!(
                "{}. 《{}》 — available tool definitions: names, descriptions and input schemas of every callable tool\n",
                i + 1,
                f.file_name
            ));
            continue;
        }
        context_index += 1;
        if context_total > 1 {
            s.push_str(&format!(
                "{}. 《{}》 — conversation context, part {} of {}: concatenate all parts in order to get the full history\n",
                i + 1,
                f.file_name,
                context_index,
                context_total
            ));
        } else {
            s.push_str(&format!(
                "{}. 《{}》 — conversation context: the complete history of this call; the \"Next step\" section at the top states the current task\n",
                i + 1,
                f.file_name
            ));
        }
    }
    if !media.is_empty() {
        s.push_str(&format!(
            "\nThe user also attached {} media file(s) (images / documents). Read their actual content and answer based on it:\n",
            media.len()
        ));
        for f in media {
            s.push_str(&format!("- 《{}》 ({} bytes)\n", f.file_name, f.file_size));
        }
    }
    s.push_str(
        "\nReading order: first consult the \"available tool definitions\" file (if present) to learn each tool's input schema; then read every \"conversation context\" file in order (concatenate the parts if there are several — one part alone is not the full history) and identify the current task from the \"Next step\" section at the top; then either answer directly or emit tool call blocks as specified above.\nThere is no context beyond these files.\n",
    );
    s
}

/// 上传客户端提交的多媒体附件，返回可直接挂到用户消息上的文件块。
///
/// 上游按扩展名识别类型，所以文件名必须带正确后缀；URL 形态的附件由网关
/// 先下载再上传（上游不保证能直接访问客户端给的地址）。
/// 失败不阻断主流程：跳过该附件并留日志，模型仍能看到其余内容。
async fn upload_media_attachments(
    state: &Arc<AppState>,
    token: &str,
    canon: &CanonRequest,
    ts: &u64,
) -> Vec<UploadedFile> {
    // 附件数量与单文件大小都设上限：上游对一条消息的附件数有限制，
    // 太多附件还会挤占上下文可见窗口。
    const MAX_MEDIA_FILES: usize = 8;
    const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;
    let mut out: Vec<UploadedFile> = Vec::new();
    let mut index = 0usize;
    for msg in &canon.messages {
        for att in &msg.attachments {
            index += 1;
            if out.len() >= MAX_MEDIA_FILES {
                eprintln!(
                    "[zmfd] 多媒体附件超过 {MAX_MEDIA_FILES} 个，其余跳过（避免挤占上下文窗口）"
                );
                return out;
            }
            if att.data.as_ref().map(|d| d.len()).unwrap_or(0) > MAX_MEDIA_BYTES {
                eprintln!("[zmfd] 多媒体附件过大，跳过: {}", att.file_name);
                continue;
            }
            let bytes = match (&att.data, &att.url) {
                (Some(data), _) => data.clone(),
                (None, Some(url)) => match fetch_remote_media(state, url).await {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("[zmfd] 多媒体附件下载失败（忽略）: {url}: {e}");
                        continue;
                    }
                },
                (None, None) => continue,
            };
            // 给文件名加请求级前缀，避免多轮历史里同名附件在面板里难以区分。
            let name = format!("media-{ts}-{index}-{}", att.file_name);
            match upload_attachment(state, token, &name, bytes, 2).await {
                Ok(f) => {
                    eprintln!(
                        "[zmfd] 多媒体附件已上传: {} ({}, {} bytes)",
                        f.file_name, att.mime, f.file_size
                    );
                    out.push(f);
                }
                Err(e) => eprintln!("[zmfd] 多媒体附件上传失败（忽略）: {}: {e}", att.file_name),
            }
        }
    }
    out
}

/// 下载客户端以 URL 形式给出的多媒体内容。
async fn fetch_remote_media(state: &Arc<AppState>, url: &str) -> Result<Vec<u8>, String> {
    let client = state.http();
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("读取失败: {e}"))?;
    Ok(bytes.to_vec())
}

async fn upload_attachment(
    state: &Arc<AppState>,
    token: &str,
    file_name: &str,
    bytes: Vec<u8>,
    attempts: u32,
) -> Result<UploadedFile, GatewayError> {
    let mut last: Option<GatewayError> = None;
    for attempt in 1..=attempts.max(1) {
        match upstream::upload_context_file(state, token, file_name, bytes.clone()).await {
            Ok(f) => return Ok(f),
            Err(e) => {
                last = Some(e);
                if attempt < attempts.max(1) {
                    eprintln!(
                        "[zmfd] 附件上传失败（第 {attempt} 次），继续重试附件: {}",
                        last.as_ref().unwrap().message
                    );
                    tokio::time::sleep(Duration::from_millis(500 * u64::from(attempt))).await;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| GatewayError::upstream("附件上传失败")))
}

fn debug_line(line: &str) {
    let trimmed: String = line.chars().take(240).collect();
    eprintln!("[zmfd][debug] {trimmed}");
}

/// 按字符数切分文本；尽量在换行处断开，避免把一行拦腰截断。
fn split_by_chars(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;

    for ch in text.chars() {
        if count >= max_chars && ch == '\n' {
            current.push(ch);
            parts.push(std::mem::take(&mut current));
            count = 0;
            continue;
        }
        if count >= max_chars {
            parts.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::split_by_chars;

    #[test]
    fn split_keeps_all_content_and_respects_limit() {
        let text: String = (0..500).map(|i| format!("第{i}行内容\n")).collect();
        let parts = split_by_chars(&text, 100);
        assert!(parts.len() > 1);
        let rejoined: String = parts.concat();
        assert_eq!(rejoined, text, "分片必须无损重组");
        for part in &parts {
            assert!(
                part.chars().count() <= 100 + 1,
                "分片超限: {}",
                part.chars().count()
            );
        }
    }

    #[test]
    fn split_handles_no_newline_and_empty() {
        let parts = split_by_chars("abcdefghij", 3);
        assert_eq!(parts.concat(), "abcdefghij");
        assert!(split_by_chars("", 10).len() <= 1);
        assert_eq!(split_by_chars("abc", 0), vec!["abc".to_string()]);
    }
}
