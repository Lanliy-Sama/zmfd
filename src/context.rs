//! 把协议层的规范消息序列化为「上下文文件」（Markdown）。
//!
//! 上游对话模式的入口是单条 user 消息 + 可选文件附件。这里把完整多轮历史
//! （含工具调用与工具结果）压平成一个 Markdown 文档作为附件上传，模型无沙箱、
//! 附件内容直接可见；消息正文只放任务说明与工具调用格式约定。
//!
//! 上游读取窗口（实测）：单附件约 21.5 万字符，超出部分从**尾部**开始丢弃；
//! 多附件合计配额约 20 万字符，且中文与 ASCII 都按字符计。因此文档必须把
//! 任务指令与格式约定放在最前面，历史按「越近越靠前」排列，保证被截掉的
//! 永远是最旧的历史而不是当前任务。

use crate::proto::{CanonRequest, Role};

/// 构建上下文文档。超过 max_chars 时从尾部丢弃最旧的历史。
pub fn build_context_document(canon: &CanonRequest, max_chars: usize) -> String {
    // 「下一步」在前：上游超限只丢尾部，把任务指令放在文首才不会被截掉。
    // 此前把它放在文末并做「保头保尾」截断，大上下文下任务指令整段丢失。
    let mut doc = String::new();
    doc.push_str("# 对话上下文\n\n");
    doc.push_str("> 本文件是一次 API 调用传入的完整对话历史（可能包含多轮）。请通读全部内容。\n");
    doc.push_str("> 文末为对话历史，按时间倒序排列：越靠前的段落越新。\n\n");
    doc.push_str("## 下一步\n");
    doc.push_str("请基于以下对话历史，以 assistant 身份生成下一条回复：\n");
    doc.push_str("1. 直接输出回复内容本身，不要复述历史，不要解释本文件的机制。\n");
    doc.push_str("2. 最新的一条消息是 [user] 时，回复该消息；是 [tool 结果] 时，基于结果继续。\n");
    doc.push_str("3. 若消息正文中有 [TOOL USE INSTRUCTIONS] 且本次确实需要调用工具，按其约定的 <tool> 块格式输出；否则正常作答。\n\n");
    doc.push_str("---\n\n");
    doc.push_str("## 对话历史（新 → 旧）\n\n");

    // 历史倒序：最近的轮次紧跟在任务指令之后，确保落在可见窗口内。
    for msg in canon.messages.iter().rev() {
        let head = match msg.role {
            Role::System => "[system]".to_string(),
            Role::User => "[user]".to_string(),
            Role::Assistant => "[assistant]".to_string(),
            Role::Tool => format!(
                "[tool 结果 call_id={} name={}]",
                msg.tool_call_id, msg.name
            ),
        };
        let mut body = String::new();
        body.push_str(&msg.content);
        if msg.role == Role::Assistant && !msg.tool_calls.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            for call in &msg.tool_calls {
                body.push_str(&format!(
                    "> 调用工具 {name} (call_id={id}) 入参: {args}\n",
                    name = call.name,
                    id = call.id,
                    args = call.arguments
                ));
            }
        }
        doc.push_str(&format!("## {head}\n{body}\n\n", head = head, body = body.trim_end()));
    }

    truncate_tail(&doc, max_chars)
}

/// 超长时丢弃尾部：上游只保证前约 21 万字符可见，且被截断的是尾部。
/// 保留量按上限的 96%：配置默认 18 万已在上游窗口内，这里只留少量余量
/// （省略标记 + 分片包装），不再额外砍掉可用内容。
fn truncate_tail(doc: &str, max_chars: usize) -> String {
    let chars: Vec<char> = doc.chars().collect();
    if chars.len() <= max_chars {
        return doc.to_string();
    }
    let keep = max_chars * 96 / 100;
    let mut out = String::with_capacity(max_chars + 128);
    out.extend(chars[..keep].iter());
    out.push_str("\n\n[……更早的对话历史因长度限制已省略……]\n");
    out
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
        let doc = build_context_document(&canon, 100_000);
        let step = doc.find("## 下一步").expect("缺少下一步段");
        let hist = doc.find("## 对话历史").expect("缺少对话历史段");
        assert!(step < hist, "任务指令必须排在对话历史之前");
        assert!(step < doc.len() / 4, "任务指令应落在文档前 1/4");
    }

    #[test]
    fn newest_messages_come_first() {
        // 历史倒序排列：最新一轮紧跟在任务指令之后，保证落在可见窗口内。
        let canon = request_with(&[
            ("最早的消息", Role::User),
            ("中间的消息", Role::Assistant),
            ("最新的消息", Role::User),
        ]);
        let doc = build_context_document(&canon, 100_000);
        let newest = doc.find("最新的消息").expect("缺少最新消息");
        let middle = doc.find("中间的消息").expect("缺少中间消息");
        let oldest = doc.find("最早的消息").expect("缺少最早消息");
        assert!(newest < middle && middle < oldest, "历史必须按新到旧排列");
    }

    #[test]
    fn truncation_drops_tail_and_keeps_instruction() {
        // 超长文档：只保留前缀并丢弃尾部，且文首任务指令与最新消息不被截掉。
        let big = "填充内容".repeat(60_000);
        let canon = request_with(&[(&big, Role::User), ("最新的问题", Role::User), ("最旧的问题", Role::User)]);
        let doc = build_context_document(&canon, 50_000);
        assert!(doc.chars().count() <= 50_000, "文档必须受上限约束");
        assert!(doc.contains("## 下一步"), "截断后任务指令仍须存在");
        assert!(doc.contains("最新的问题"), "截断后最新消息仍须存在");
        assert!(!doc.contains("最旧的问题"), "截断应丢弃最旧的内容");
        assert!(doc.contains("更早的对话历史因长度限制已省略"), "缺少省略标记");
    }

    #[test]
    fn short_context_is_not_truncated() {
        let canon = request_with(&[("短问题", Role::User)]);
        let doc = build_context_document(&canon, 100_000);
        assert!(!doc.contains("已省略"), "未超限不应出现省略标记");
        assert!(doc.contains("短问题"));
    }
}
