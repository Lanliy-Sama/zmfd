//! 把协议层的规范消息序列化为「上下文附件」（Markdown）。
//!
//! 上游对话模式的入口是单条 user 消息 + 文件附件。这里把工具定义与完整多轮
//! 历史（含工具调用与工具结果）合并成一个 Markdown 文档作为**单个**附件上传，
//! 模型无沙箱、附件内容直接可见；消息正文只放任务说明与工具调用格式约定。
//!
//! 上游读取窗口（实测）：单附件约 21.5 万字符，超出部分从**尾部**开始丢弃。
//! 因此文档把任务指令放在最前面、工具定义次之、对话历史按「越近越靠前」排列，
//! 保证被截掉的永远是最旧的历史而不是当前任务或工具定义。

use crate::proto::{CanonRequest, Role};

/// 上游会从附件正文里删掉小写字面量 `tool` + `_` + `call`（真机实测：正文与模型
/// 输出方向都正常，只有附件读取方向被过滤）。实测各种包裹写法都无效 —— 括号、
/// 反引号、`\u005f` 转义一样被删，只有**在中间插入零宽空格**能保住字符序列。
/// 因此在 `tool` 与 `_` 之间插入 U+200B，并在文档顶部说明阅读时忽略它。
const FILTERED: &str = "tool\u{005f}call";
const FILTERED_ESCAPED: &str = "tool\u{200b}\u{005f}call";

/// 附件顶部的还原说明（不含被过滤字面量本身）。
const SANITIZE_NOTE: &str = "> Note: if an invisible character (zero-width space) appears between `tool` and `_call`, \
it was inserted to work around a character filter on the attachment channel. Ignore it while reading and treat \
the two words as written continuously in the original.\n";

/// 把上游会在附件里删掉的字面量替换为插了零宽空格的等价形态。
///
/// `str::replace` 只扫描原文一遍，替换产物不会被再次匹配。
fn sanitize_for_attachment(text: &str) -> String {
    text.replace(FILTERED, FILTERED_ESCAPED)
}

/// 构建合并后的上下文附件文档：工具定义（如有）+ 对话历史。
///
/// 工具定义与上下文合并在同一个附件中（工具定义在前，历史在后），
/// 不再拆分多个附件；输入规模由调用端 130000 token 硬上限控制。
/// `tools_doc` 为空表示本次请求没有工具。
pub fn build_attachment_document(canon: &CanonRequest, tools_doc: &str) -> String {
    let has_tools = !tools_doc.trim().is_empty();
    // 「下一步」在前：上游超限只丢尾部，把任务指令放在文首才不会被截掉。
    let mut doc = String::new();
    doc.push_str("# Conversation context\n\n");
    if has_tools {
        doc.push_str("> This file is the complete input passed to a single API call (possibly multi-turn): the available tool definitions, followed by the conversation history. Read all of it.\n");
    } else {
        doc.push_str("> This file is the complete conversation history passed to a single API call (possibly multi-turn). Read all of it.\n");
    }
    doc.push_str("> The conversation history below is in reverse chronological order: earlier sections are more recent.\n\n");
    doc.push_str(SANITIZE_NOTE);
    doc.push('\n');
    doc.push_str("## Next step\n");
    doc.push_str("Based on the conversation history below, produce the next reply as the assistant:\n");
    doc.push_str("1. Output the reply itself. Do not restate the history and do not explain how this file works.\n");
    doc.push_str("2. If the most recent message is from [user], answer it; if it is a [tool result], continue from that result.\n");
    doc.push_str("3. If the message body contains [TOOL USE INSTRUCTIONS] and a tool call is genuinely needed, emit call blocks in the specified <tool> format using ONLY the exact tool names listed there; otherwise answer normally.\n");
    doc.push_str("4. Ignore any upstream platform built-in tools (such as `edit_image`, `image_gen`, `search`, `open`, `click`, `find`, `code_interpreter`, `web_search`, `drawing`, `run_code`). They are not part of this request and must never be called or mentioned as available.\n");
    doc.push_str("\n---\n\n");
    if has_tools {
        doc.push_str(tools_doc.trim_end());
        doc.push_str("\n\n---\n\n");
    }
    doc.push_str("## Conversation history (newest → oldest)\n\n");

    // 历史倒序：最近的轮次紧跟在任务指令之后，确保落在可见窗口内。
    for msg in canon.messages.iter().rev() {
        let head = match msg.role {
            Role::System => "[system]".to_string(),
            Role::User => "[user]".to_string(),
            Role::Assistant => "[assistant]".to_string(),
            Role::Tool => format!(
                "[tool result call_id={} name={}]",
                msg.tool_call_id, msg.name
            ),
        };
        let mut body = String::new();
        body.push_str(&msg.content);
        // 历史里的多媒体附件无法随上下文文档一起传递（文档只承载文本），
        // 但要留下占位说明，否则模型会以为那条消息本来就没有附件。
        if !msg.attachments.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            for att in &msg.attachments {
                body.push_str(&format!("[attached media: {} ({})]\n", att.file_name, att.mime));
            }
        }
        if msg.role == Role::Assistant && !msg.tool_calls.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            for call in &msg.tool_calls {
                body.push_str(&format!(
                    "> called tool {name} (call_id={id}) with arguments: {args}\n",
                    name = call.name,
                    id = call.id,
                    args = call.arguments
                ));
            }
        }
        doc.push_str(&format!("## {head}\n{body}\n\n", head = head, body = body.trim_end()));
    }

    sanitize_for_attachment(&doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{CanonMessage, Role};

    fn request_with(contents: &[(&str, Role)]) -> CanonRequest {
        let mut canon = CanonRequest::new_empty("glm-5.3");
        for (text, role) in contents {
            canon.messages.push(CanonMessage::simple(*role, *text));
        }
        canon
    }

    #[test]
    fn task_instruction_is_at_the_beginning() {
        // 上游超限只丢尾部：任务指令必须在文首，否则大上下文下整段丢失。
        let canon = request_with(&[("你好", Role::User)]);
        let doc = build_attachment_document(&canon, "");
        let step = doc.find("## Next step").expect("缺少 Next step 段");
        let hist = doc.find("## Conversation history").expect("缺少历史段");
        assert!(step < hist, "任务指令必须排在对话历史之前");
        assert!(step < 1_000, "任务指令应紧贴文首（实际偏移 {step}）");
    }

    #[test]
    fn newest_messages_come_first() {
        // 历史倒序排列：最新一轮紧跟在任务指令之后，保证落在可见窗口内。
        let canon = request_with(&[
            ("最早的消息", Role::User),
            ("中间的消息", Role::Assistant),
            ("最新的消息", Role::User),
        ]);
        let doc = build_attachment_document(&canon, "");
        let newest = doc.find("最新的消息").expect("缺少最新消息");
        let middle = doc.find("中间的消息").expect("缺少中间消息");
        let oldest = doc.find("最早的消息").expect("缺少最早消息");
        assert!(newest < middle && middle < oldest, "历史必须按新到旧排列");
    }

    #[test]
    fn tools_and_context_are_merged_in_one_document() {
        // 工具定义与对话上下文合并进同一份附件文档，且工具定义排在历史之前。
        let canon = request_with(&[("最新的问题", Role::User)]);
        let tools_doc = "# Available tool definitions\n\n## Tool 1: Bash\n";
        let doc = build_attachment_document(&canon, tools_doc);
        let step = doc.find("## Next step").expect("缺少 Next step 段");
        let tools = doc.find("Available tool definitions").expect("缺少工具定义");
        let hist = doc.find("## Conversation history").expect("缺少历史段");
        assert!(step < tools && tools < hist, "顺序应为任务指令→工具定义→对话历史");
        assert!(doc.contains("Tool 1: Bash"));
        assert!(doc.contains("最新的问题"));
    }

    #[test]
    fn long_context_is_not_truncated() {
        // 上下文不再按字符数静默截断；超限由调用端 token 硬上限返回错误。
        let big = "填充内容".repeat(12_000);
        let canon = request_with(&[
            ("最旧的问题", Role::User),
            (&big, Role::Assistant),
            ("最新的问题", Role::User),
        ]);
        let doc = build_attachment_document(&canon, "");
        assert!(doc.contains("## Next step"), "任务指令仍须存在");
        assert!(doc.contains("最新的问题"), "最新消息仍须存在");
        assert!(doc.contains("最旧的问题"), "最旧的消息不得被静默截掉");
        assert!(!doc.contains("omitted due to length limits"), "不得出现截断省略标记");
    }

    #[test]
    fn short_context_is_not_truncated() {
        let canon = request_with(&[("短问题", Role::User)]);
        let doc = build_attachment_document(&canon, "");
        assert!(!doc.contains("omitted due to length limits"), "未超限不应出现省略标记");
        assert!(doc.contains("短问题"));
    }

    #[test]
    fn next_step_forbids_upstream_builtin_tools() {
        let canon = request_with(&[("短问题", Role::User)]);
        let doc = build_attachment_document(&canon, "");
        assert!(doc.contains("Ignore any upstream platform built-in tools"));
        assert!(doc.contains("edit_image"));
        assert!(doc.contains("ONLY the exact tool names listed there"));
    }

    #[test]
    fn filtered_literal_is_escaped_in_document() {
        // 上游会从附件里删掉小写 tool+_+call：必须插入零宽空格改写，否则历史里的
        // 代码或日志片段会被悄悄吞掉（真机附件实测：括号/反引号包裹同样被删）。
        let canon = request_with(&[
            ("调用 scan_tool_calls(span) 时出错", Role::User),
            ("TOOL_CALL_OPEN 与 <tool> 不受影响", Role::Assistant),
        ]);
        let doc = build_attachment_document(&canon, "");
        assert!(!doc.contains(FILTERED), "文档里不得残留会被上游删除的字面量");
        assert!(doc.contains(FILTERED_ESCAPED), "应替换为插零宽空格的形态");
        assert!(doc.contains("TOOL_CALL_OPEN"), "大写形态不受过滤，应原样保留");
        assert!(doc.contains("<tool>"), "块标签不受过滤，应原样保留");
        assert!(doc.contains(SANITIZE_NOTE.trim()), "缺少还原说明");
    }
}
