# agentmore2api

`agentmore.chatglm.cn`（智谱清言 AgentMore · 网页端对话模式）反向网关。把网页端聊天封装成标准 API：

- **POST `/v1/responses`** — OpenAI Responses（流式 / 非流式）
- **POST `/v1/messages`** — Anthropic Messages（流式 / 非流式）
- **POST `/v1/messages/count_tokens`** — Anthropic token 计数（本地估算）
- **GET `/`** — 浏览器配置面板（运行后直接打开配置）

> OpenAI Chat Completions（`/v1/chat/completions`、`/v1/models`）已移除。

## 工作方式

1. 每次网关调用都会**新建一次上游对话**（`conversation_id` 留空，由上游自动建会话）；
2. 客户端传入的完整多轮上下文（含工具调用与工具结果）序列化为 Markdown，**强制以附件形式上传**（`POST /chatglm/productivity-api/file/chat_upload`）。有工具时上传**两个附件**：附件 1 = 对话上下文（先读），附件 2 = 可用工具定义（后读）；消息正文只携带引导提示词。没有内联模式；上下文附件上传失败会继续重试附件，最终返回明确错误，不会构造无附件请求；
3. 上游是普通对话分支：`POST /chatglm/backend-api/assistant/stream`。思考强度映射为正文 `chat_mode`（low/fast → 空串，high → `thinking`，max → `deep_thinking`），`reasoning_effort` 固定 `max`。网关**不使用** `chat_agent` / `engine_agent` 这类消耗积分的任务链路；
4. 收到回复后本次会话即结束（可选自动删除上游会话），**下一次调用又是全新会话**；
5. 上游并发由信号量限制，**最高 3**（面板可调 1~3），超限排队而非报错。

### 工具调用桥

上游没有结构化工具调用通道，网关通过提示词约定让模型用文本输出调用块：

```
<tool>{"name": "<工具名>", "arguments": { ... }}</tool>
```

网关流式解析这些块并还原为协议原生的 `function_call`（Responses）/ `tool_use`（Anthropic）；客户端回传的工具结果会在下一次调用的上下文文件中渲染为 `[tool 结果]` 段落，形成多轮工具循环。工具名支持精确 / 忽略大小写 / 相似度 ≥ 0.72 的模糊匹配。

## 运行

```bash
# Windows
agentmore2api.exe --host 127.0.0.1 --port 8795 --config config.json
# Linux
./agentmore2api --host 0.0.0.0 --port 8795
```

首次运行会生成默认 `config.json`，浏览器打开 `http://127.0.0.1:8795/` 即为配置面板。

## 配置账号

两种方式（面板「账号凭据」页可在线维护）：

1. **refresh_token（推荐）**：浏览器登录 agentmore.chatglm.cn 后，DevTools → Application → Cookies → 复制 `chatglm_refresh_token`，粘贴进面板账号列表。令牌轮换会自动写回配置文件；支持多账号轮转。
2. **游客回退**：不配置账号时自动走 `POST /chatglm/user-api/guest/access` 免登录令牌（配置 `guest_fallback: true`，默认开启）。

> **实测结论（2026-11-11，基于官方前端逆向 + 真实探针）**：
> - 对话模式会话 URL 形如 `/chat/general/<会话id>`（`general` = 普通对话，区别于 claw 智能体的 `agent` 类型）；URL 中不含 agent_id，消息体使用的 `assistant_id` 内置默认值已实测可用。
> - 游客令牌能通过签名鉴权（令牌/上传接口均 200），但**没有对话积分**——流式请求会被上游以 `status:-1001「剩余积分不足」` 拒绝，无法实际对话。真实对话必须导入带积分的账号 refresh_token。
> - 旧探针曾观察到游客流式请求拒绝附件；v1.0.13 起不再按槽位记忆/降级，附件是唯一上下文通道，失败会继续重试附件并返回错误。
> - 上游错误帧有两种形态：SSE `data:` 帧与 HTTP 200 内的裸 JSON 行（如 -1001），网关两者都能解析并转成明确错误信息。
> - `available_models` 接口确认：游客默认模型 `glm-5.3-flash`，思考档位 `low/high/max`。
> - **内容帧语义实测**：普通对话分支的内容帧是「增量 + 累积快照」混合推送（`if_increase_push=true` 追加，`false` 为累积全量）。v1.0.13 按已发送前缀只追加缺失后缀，实时转发；快照收缩/改写不回放，避免尾部残留。
> - 真实账号端到端验证通过：刷新令牌 → 流式对话（思考链增量帧与网关解析器逐字段吻合），glm-5.3 与 glm-5.3-flash 均正常。
> - **v1.0.9 全量逐行审查修复（2026-11-13）**：① 流结束时衔接 decoder 残余行——上游错误体常不带换行结尾，此前整体丢失，是「上游连接结束但未收到完成标记」的根因；② 工具定义附件上传失败时 Schema 退回正文内联（此前只带格式约定不带 Schema）；③ 字符串形态数字 status 同样提取错误消息；④ 快照收缩对齐已发送计数，防快照变短后后续文本被吞；⑤ 流拆分器持留 `` 分片前缀，防工具块被分片截断时泄漏为正文；⑥ Anthropic 流式内容块 index 唯一化（thinking/text/tool_use 不再复用索引互相覆盖）；⑦ Responses 允许无 user 消息的工具续跑请求；⑧ 面板配置先落盘再改内存。
> - **v1.0.10 修正（2026-11-28）**：此前请求误用了 `agent-api/chat/stream + chat_mode=chat_agent` 任务链路，已按官方前端改为普通对话 `backend-api/assistant/stream`，旧 `chat_agent` 配置自动迁移为 `chat`。同时修复流式工具块跨分片泄漏、普通正文延迟输出，并强化工具调用提示词（参数必须保留用户原始值、指定工具必须调用、调用时只输出调用块）。
> - **v1.0.11 截断/错位修正（2026-11-28）**：修复等长/缩短快照被只增差分吞掉的问题；当时改为收尾统一重放，v1.0.13 已按实时流要求取代该策略。
> - **v1.0.12 尝试固定内联（2026-11-28）**：该方案与附件-only 要求冲突，v1.0.13 已回退并彻底删除内联模式。
> - **v1.0.13 附件-only + 实时流（2026-11-28）**：彻底删除 `context_send_mode` 和内联降级；上下文附件上传失败重试附件，对话请求 HTTP 400 也继续附件重试。解析器改为实时转发增量，快照只在延长已发送前缀时补齐缺失后缀；过滤 `execution_output` / `code` 内部输出，避免尾部残留。移除 OpenAI Chat 与 `/v1/models`，仅保留 Responses 和 Anthropic Messages。
> - **v1.0.14 工具块 JSON 修复（2026-11-28）**：大文本工具调用实测中模型会输出多余右括号（`...}}}`），部分客户端样例还有缺逗号和 Windows 路径未转义。此前解析失败会把整个 `<tool>` 块按正文泄漏；现在专用修复器会补平衡括号、插入对象/数组缺失逗号、修复非法转义后再严格解析，并新增回归测试。
> - **v1.0.15 多工具抢救（2026-11-28）**：针对畸形/丢失标签的多工具输出增加抢救层——`<toolname "Bash", "arguments": {...}}}` 会按已知工具名还原；标签完全丢失的 `{"name":...,"arguments":...}` 也会在收尾抢救为结构化调用。提示词同时明确：工具定义附件里的外部工具真实可用，不要用上游内置工具替代，多工具连续输出多块。
> - **v1.0.16 工具名直述（2026-11-28）**：连续真实回归发现上游偶发把工具定义附件当作“外部注入”并拒绝调用。附件模式下消息契约现在显式列出本次真实可用工具名；完整 Schema 仍在工具定义附件中。该改动不影响附件-only 上下文投递。
> - **v1.0.18 控制台美化（2026-11-29）**：配置面板重写为侧边导航 + 状态总览 + 分区表单的控制台界面，加入运行指标、未保存标记、Ctrl/⌘+S、开关控件、测试日志与响应式布局；所有配置字段、ID 和 `/api/config` 协议保持不变。
> - **v1.0.19 崩溃修复（2026-11-29）**：工具块抢救路径把 `balanced_json_end` 返回的相对偏移当绝对下标使用，畸形工具块会构造首尾颠倒的区间并 panic（`byte range starts at 31 but ends at 17`），直接终止整个网关进程。已换算为绝对下标，并补回归测试。
> - **v1.0.20 泄漏修复（2026-11-29）**：畸形工具块无法解析时不再作为正文回吐（此前客户端会看到 `<toolname ...` 残片）；正文与调用块严格分流，草稿一律丢弃。
> - **v1.0.27 失败路径也清理会话（2026-11-30）**：「请求结束后删除上游会话」此前只在成功收尾时执行——流式转发中客户端断开、上游错误/超时等提前 return 的路径都会留下孤儿会话。现在收尾判定抽为独立函数，成功与所有失败路径统一经过后再删除会话（面板开关 `upstream.delete_conversation` 不变，默认开启）。同轮完整严格矩阵复测 16/16。
> - **v1.0.26 帧丢失根因修复（2026-11-30）**：管线行处理循环此前每个网络分块只立即处理首行，其余行积压到流关闭才补处理；而上游 [DONE] 一到就跳出循环，分块边界恰好落在 [DONE] 上时，队列里所有未处理帧被整体丢弃——工具块只剩零碎片段、正文随机丢失（时好时坏的真正根因）。现在每轮先消化队列再等分块，[DONE] 之前的帧保证全部处理。
> - **v1.0.25 残缺调用块抢救（2026-11-29）**：上游限流或提前收流时常把调用块写到 `}}}` 就断（无闭标签）。此前整块被丢弃，强制工具调用因此静默失败；现在只要块内 JSON 完整仍还原为调用，并复测速率限制下的行为。
> - **v1.0.24 无工具透明与草稿记账（2026-11-29）**：请求未带工具时拆分器完全透明，正文里的 `<tool>` 字面量不再被拦截或丢弃（修复 tool_choice=none 时正文被切断）；同时记录被丢弃的残缺调用草稿字节数，只剩草稿时返回 502 明确错误。
> - **v1.0.23 静默失败可见化（2026-11-29）**：强制工具调用（tool_choice=required/any/指定工具）时，若上游只写到一半调用块就停止，网关不再返回「空正文 + stop」的假成功，而是返回 502 明确错误，便于客户端重试。
> - **v1.0.22 分片自描述（2026-11-29）**：大上下文分片附件在文件头写入「第 N/M 段、请按 1..M 拼接」的自描述，避免上游只读到部分分片时把单段误当成完整历史。
> - **v1.0.21 大上下文分片（2026-11-29）**：实测单附件在 5 万字符以上不稳定、10 万字符会超时。上下文现按 `max_attachment_chars`（默认 40000）切分为多个附件顺序上传，上游已验证支持单条消息多附件；附件引导文案会标明分段顺序，避免多段被误当成独立历史。

X-Sign 签名密钥是官方网页端 JS 中的公开协议指纹常量，已内置默认值，可在面板覆盖。

## 主要配置项

| 字段 | 说明 | 默认 |
|---|---|---|
| `host` / `port` | 监听地址端口（改后需重启） | `127.0.0.1:8795` |
| `api_keys` | 本网关鉴权 Key（Bearer / x-api-key），留空不鉴权 | 空 |
| `panel_password` | 面板访问密码，留空不鉴权 | 空 |
| `max_concurrency` | 上游并发上限，硬性 1~3 | 3 |
| `accounts` | refresh_token 账号池 | 空 |
| `guest_fallback` | 无账号时游客回退 | true |
| `upstream.base_url` | 上游基址 | `https://agentmore.chatglm.cn` |
| `upstream.assistant_id` | 对话模式 assistant_id | 内置默认值 |
| `upstream.max_context_chars` | 上下文附件最大字符数 | 200000 |
| `upstream.delete_conversation` | 用完删除上游会话 | true |
| `upstream.default_effort` | 默认思考强度 low/high/max（客户端未指定时） | high |
| `upstream.effort_override` | 强制思考强度：非空时覆盖客户端请求的 reasoning_effort | 空（跟随客户端） |
| `upstream.is_networking` | 上游联网开关 | true |
| `model_aliases` | 客户端模型名 → 上游 selected_model | 空 |
| `unknown_model_policy` | 未知模型映射策略 default / passthrough | default |

## 面板功能

- 运行状态：版本、并发占用、账号健康度（8 秒轮询）
- 在线修改全部配置并**热生效**（监听地址/端口除外）
- 连通性测试：**测试令牌**（逐账号刷新）与**测试对话**（一次最小上游往返）

## 构建

推送到 GitHub 后由 `.github/workflows/build.yml` 自动构建：

- `agentmore2api-linux-x64.tar.gz`
- `agentmore2api-windows-x64.zip`

**构建后端：Rust Nightly 并行前端 + Cranelift**（`rustc-codegen-cranelift-preview` 组件 + `--jobs-frontend=0 -Zcodegen-backend=cranelift`），`--jobs-frontend=0` 按可用核心数自动选择并行度，`opt-level = "s"` 对应 Cranelift 的 `OptLevel::SpeedAndSize` 档，兼顾运行速度与产物体积。注意 LTO 是 LLVM 专属优化，Cranelift 下必须保持关闭。Actions 会先运行 `cargo test`，再构建 release。

提交信息带 `[release]` 标记或推送 `v*` 标签时会自动创建 GitHub Release，附件可直接公开下载（Actions 页面的 artifact 需要 GitHub 登录才能下载，Release 附件不需要）。

## 调试

`debug_log: true` 时会把上游原始 SSE 行（截断）打印到 stderr，便于上游协议漂移时定位。所有请求与响应状态都会记录到控制台日志。

> 注意：这是面向个人自动化使用的网关工具，上游接口随官方前端版本可能变化；签名密钥、端点、请求体均已做成配置项，漂移时无需改代码。
