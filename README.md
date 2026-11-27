# agentmore2api

`agentmore.chatglm.cn`（智谱清言 AgentMore · 网页端对话模式）反向网关。把网页端聊天封装成标准 API：

- **POST `/v1/chat/completions`** — OpenAI Chat Completions（流式 / 非流式）
- **POST `/v1/responses`** — OpenAI Responses（流式 / 非流式）
- **POST `/v1/messages`** — Anthropic Messages（流式 / 非流式）
- **POST `/v1/messages/count_tokens`** — Anthropic token 计数（本地估算）
- **GET `/v1/models`** — 模型列表
- **GET `/`** — 浏览器配置面板（运行后直接打开配置）

## 工作方式

1. 每次网关调用都会**新建一次上游对话**（`conversation_id` 留空，由上游自动建会话）；
2. 客户端传入的完整多轮上下文（含工具调用与工具结果）序列化为 Markdown，**以附件形式上传**（`POST /chatglm/productivity-api/file/chat_upload`）。有工具时上传**两个附件**：附件 1 = 对话上下文（先读），附件 2 = 可用工具定义（后读）；消息正文只携带引导提示词（说明两个文件的内容、阅读顺序与工具调用回复格式）。上游拒绝附件或上传失败时自动改用内联文本（按槽位记忆能力，不重复尝试）；
3. 上游是普通对话分支：`POST /chatglm/backend-api/assistant/stream`。思考强度映射为正文 `chat_mode`（low/fast → 空串，high → `thinking`，max → `deep_thinking`），`reasoning_effort` 固定 `max`。网关**不使用** `chat_agent` / `engine_agent` 这类消耗积分的任务链路；
4. 收到回复后本次会话即结束（可选自动删除上游会话），**下一次调用又是全新会话**；
5. 上游并发由信号量限制，**最高 3**（面板可调 1~3），超限排队而非报错。

### 工具调用桥

上游没有结构化工具调用通道，网关通过提示词约定让模型用文本输出调用块：

```
<tool>{"name": "<工具名>", "arguments": { ... }}</tool>
```

网关流式解析这些块并还原为协议原生的 `tool_calls`（OpenAI）/ `function_call`（Responses）/ `tool_use`（Anthropic）；客户端回传的工具结果会在下一次调用的上下文文件中渲染为 `[tool 结果]` 段落，形成多轮工具循环。工具名支持精确 / 忽略大小写 / 相似度 ≥ 0.72 的模糊匹配。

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
> - 游客身份的流式请求**不允许携带文件附件**（HTTP 400），网关会自动降级为内联文本；账号槽位若也被上游拒绝附件，会记忆该能力并自动切换内联。
> - 上游错误帧有两种形态：SSE `data:` 帧与 HTTP 200 内的裸 JSON 行（如 -1001），网关两者都能解析并转成明确错误信息。
> - `available_models` 接口确认：游客默认模型 `glm-5.3-flash`，思考档位 `low/high/max`。
> - **文件附件实测（2026-11-13）**：无论游客还是登录账号，流式请求携带 `{type:"file"}` 块都会被上游拒绝（HTTP 400 数组体，或 HTTP 200 + 裸 JSON `{"status":400,"message":"invalid param"}`）。网关对两种形态都会自动降级为内联文本并按槽位记忆，不再重复尝试。上下文内容不受影响（内联全文与附件等价）。
> - **内容帧语义实测**：`agent-api/chat/stream` 的内容帧 `meta_data` 为空 `{}`，帧内容是「增量 + 累积快照」混合推送（如 "测试"→"成功"→"测试成功"→"测试成功"）。网关用启发式解析：新帧以已累积内容为前缀且不短于它 → 快照替换（差分增量）；否则 → 追加。避免旧实现的文本翻倍问题。
> - 真实账号端到端验证通过：刷新令牌 → 流式对话（思考链增量帧与网关解析器逐字段吻合），glm-5.3 与 glm-5.3-flash 均正常。
> - **v1.0.9 全量逐行审查修复（2026-11-13）**：① 流结束时衔接 decoder 残余行——上游错误体常不带换行结尾，此前整体丢失，是「上游连接结束但未收到完成标记」的根因；② 工具定义附件上传失败时 Schema 退回正文内联（此前只带格式约定不带 Schema）；③ 字符串形态数字 status 同样提取错误消息；④ 快照收缩对齐已发送计数，防快照变短后后续文本被吞；⑤ 流拆分器持留 `</tool_call>` 分片前缀，防工具块被分片截断时泄漏为正文；⑥ Anthropic 流式内容块 index 唯一化（thinking/text/tool_use 不再复用索引互相覆盖）；⑦ Responses 允许无 user 消息的工具续跑请求；⑧ 面板配置先落盘再改内存。
> - **v1.0.10 修正（2026-11-28）**：此前请求误用了 `agent-api/chat/stream + chat_mode=chat_agent` 任务链路，已按官方前端改为普通对话 `backend-api/assistant/stream`，旧 `chat_agent` 配置自动迁移为 `chat`。同时修复流式工具块跨分片泄漏、普通正文延迟输出，并强化工具调用提示词（参数必须保留用户原始值、指定工具必须调用、调用时只输出调用块）。
> - **v1.0.11 截断/错位修正（2026-11-28）**：普通对话上游是「增量 + 最终快照修正」混合推送；等长或缩短的模型重写不能按只增差分吞掉。网关改为维护权威全文并在流收尾后统一重放正文/工具块，避免尾部标点被挪到开头、回复被截断或工具块损坏。为保证标准协议下的最终正确性，正文不再是逐 token 推送。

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
| `upstream.context_send_mode` | `file` 上传附件 / `inline` 内联 | file |
| `upstream.max_context_chars` | 上下文文件最大字符数 | 200000 |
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
