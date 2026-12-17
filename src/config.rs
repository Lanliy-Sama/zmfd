//! 网关配置：持久化到 config.json，面板可在线修改并热生效。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const DEFAULT_SIGN_SECRET: &str = "8a1317a7468aa3ad86e997d08f3f31cb";
pub const DEFAULT_ASSISTANT_ID: &str = "65940acff94777010aa6b796";
pub const DEFAULT_BASE_URL: &str = "https://chatglm.cn";
/// 旧版默认上游基址（AgentMore 子域）。加载旧配置时自动迁移到主站。
pub const LEGACY_BASE_URL: &str = "https://agentmore.chatglm.cn";

/// 并发硬上限：上游对并发敏感，最高 3。
pub const MAX_CONCURRENCY_CAP: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamConfig {
    /// 上游站点基址（不带末尾斜杠）。
    pub base_url: String,
    /// X-Sign 协议指纹密钥（官方网页端 JS 公开常量）。
    pub sign_secret: String,
    /// 对话模式使用的 assistant_id（网页 URL /chat/<agent_id>/<conversation_id> 里的 agent_id）。
    pub assistant_id: String,
    /// 普通对话路由标记，固定为 chat（兼容读取旧 chat_agent 配置并自动迁移）。
    pub chat_mode: String,
    /// 默认思考强度：low | high | max（客户端未指定时使用）
    pub default_effort: String,
    /// 强制思考强度：非空时覆盖客户端请求的 reasoning_effort。
    pub effort_override: String,
    /// 是否允许上游联网搜索。
    pub is_networking: bool,
    /// 默认上游模型（selected_model）。
    pub selected_model: String,
    /// 请求结束后删除上游会话（保持服务端干净）。
    pub delete_conversation: bool,
    /// 上传文件时的 from 字段（官方前端固定为 claw）。
    pub upload_from: String,
    /// 上下文文件最大字符数（超出拆分为多个附件）。
    pub max_context_chars: usize,
    /// 单个附件最大字符数：超过时拆分为多个附件按顺序上传。
    /// 上游对超大附件会拒绝或超时（实测 10 万字符开始不稳定）。
    pub max_attachment_chars: usize,
    /// SSE 相邻数据包最大空闲秒数（超时判定流已死）。
    pub stream_idle_timeout_secs: u64,
    /// 单次请求总时长上限秒数。
    pub total_timeout_secs: u64,
}

impl Default for UpstreamConfig {
    /// 与 with_defaults 保持一致：`#[serde(default)]` 会用它填充旧配置里
    /// 缺失的字段，若两者不一致（例如 delete_conversation 默认 false），
    /// 老配置文件里的自动删除会静默失效。
    fn default() -> Self {
        UpstreamConfig::with_defaults()
    }
}

impl UpstreamConfig {
    pub fn with_defaults() -> Self {
        UpstreamConfig {
            base_url: DEFAULT_BASE_URL.to_string(),
            sign_secret: DEFAULT_SIGN_SECRET.to_string(),
            assistant_id: DEFAULT_ASSISTANT_ID.to_string(),
            chat_mode: "chat".to_string(),
            default_effort: "high".to_string(),
            effort_override: String::new(),
            is_networking: true,
            selected_model: "glm-5.3".to_string(),
            delete_conversation: true,
            upload_from: "claw".to_string(),
            // 上游读取窗口实测（2026-12 真机盲测，单附件埋唯一标记 + 不给候选提问）：
            // 单附件约 21.5 万字符后开始丢尾部；两个附件合计约 20 万字符即丢尾部
            // （多附件共用可见配额）。取 131072（128K）作为上下文总上限，
            // 留足余量，避免中英混排 + 分片包装叠加后压到上游边界。
            max_context_chars: 131_072,
            // 单附件上传上限远大于此（实测 100 万字符仍可上传），但多附件会
            // 共享可见配额，所以尽量用少量大附件：默认整份上下文装进一个附件。
            max_attachment_chars: 131_072,
            stream_idle_timeout_secs: 90,
            total_timeout_secs: 900,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 监听地址。
    pub host: String,
    /// 监听端口。
    pub port: u16,
    /// 本网关 API Key（Bearer / x-api-key 任一匹配）。空列表 = 不鉴权。
    pub api_keys: Vec<String>,
    /// 面板访问密码。空 = 不鉴权（仅建议本机监听时使用）。
    pub panel_password: String,
    /// 上游最大并发（1..=3）。
    pub max_concurrency: usize,
    /// 上游参数。
    pub upstream: UpstreamConfig,
    /// refresh_token 账号池（浏览器 Cookie chatglm_refresh_token）。
    pub accounts: Vec<String>,
    /// 无账号时是否回退到游客令牌。
    pub guest_fallback: bool,
    /// 模型别名映射：客户端模型名 -> 上游 selected_model。
    pub model_aliases: BTreeMap<String, String>,
    /// 未知模型策略：default = 映射到 selected_model；passthrough = 原样传给上游。
    pub unknown_model_policy: String,
    /// 发往上游使用的代理（可选），如 http://127.0.0.1:7897。
    pub proxy: String,
    /// 调试日志：打印上游原始 SSE 行（截断）。
    pub debug_log: bool,
    /// 上游请求使用的稳定设备 ID（自动生成）。
    pub device_id: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            host: "127.0.0.1".to_string(),
            port: 8795,
            api_keys: Vec::new(),
            panel_password: String::new(),
            max_concurrency: MAX_CONCURRENCY_CAP,
            upstream: UpstreamConfig::with_defaults(),
            accounts: Vec::new(),
            guest_fallback: true,
            model_aliases: BTreeMap::new(),
            unknown_model_policy: "default".to_string(),
            proxy: String::new(),
            debug_log: false,
            device_id: String::new(),
        }
    }
}

impl Config {
    /// 加载配置文件；不存在时写入默认配置。
    pub fn load_or_create(path: &PathBuf) -> Result<Config, String> {
        if path.exists() {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("读取配置失败: {e}"))?;
            let mut cfg: Config = serde_json::from_str(&raw)
                .map_err(|e| format!("解析配置失败: {e}"))?;
            cfg.normalize();
            Ok(cfg)
        } else {
            let cfg = Config::default();
            cfg.save_to(path)?;
            Ok(cfg)
        }
    }

    /// 规范化字段值（截断/钳制/去重），保存前与加载后都要调用。
    pub fn normalize(&mut self) {
        self.host = self.host.trim().to_string();
        if self.host.is_empty() {
            self.host = "127.0.0.1".to_string();
        }
        if self.port == 0 {
            self.port = 8795;
        }
        if self.max_concurrency < 1 {
            self.max_concurrency = 1;
        }
        if self.max_concurrency > MAX_CONCURRENCY_CAP {
            self.max_concurrency = MAX_CONCURRENCY_CAP;
        }
        self.api_keys = clean_lines(&self.api_keys);
        self.accounts = clean_lines(&self.accounts);
        self.model_aliases.retain(|k, v| !k.trim().is_empty() && !v.trim().is_empty());
        let p = self.unknown_model_policy.as_str();
        if p != "default" && p != "passthrough" {
            self.unknown_model_policy = "default".to_string();
        }
        let e = self.upstream.default_effort.as_str();
        if e != "low" && e != "high" && e != "max" {
            self.upstream.default_effort = "high".to_string();
        }
        let eo = self.upstream.effort_override.as_str();
        if eo != "low" && eo != "high" && eo != "max" {
            self.upstream.effort_override = String::new();
        }
        if self.upstream.base_url.trim().is_empty() {
            self.upstream.base_url = DEFAULT_BASE_URL.to_string();
        }
        let base_trimmed = self.upstream.base_url.trim().trim_end_matches('/').to_string();
        if base_trimmed.eq_ignore_ascii_case(LEGACY_BASE_URL) {
            // 旧配置默认值迁移到 chatglm.cn 主站（AgentMore 子域已不再作为默认上游）。
            self.upstream.base_url = DEFAULT_BASE_URL.to_string();
        }
        if self.upstream.sign_secret.trim().is_empty() {
            self.upstream.sign_secret = DEFAULT_SIGN_SECRET.to_string();
        }
        if self.upstream.assistant_id.trim().is_empty() {
            self.upstream.assistant_id = DEFAULT_ASSISTANT_ID.to_string();
        }
        // 只允许普通对话模式：旧配置里的 chat_agent 会在加载/保存时迁移，
        // 避免误触发消耗积分的任务链路。上下文固定附件投递，没有内联模式。
        self.upstream.chat_mode = "chat".to_string();
        if self.upstream.upload_from.trim().is_empty() {
            self.upstream.upload_from = "claw".to_string();
        }
        if self.upstream.max_context_chars < 2_000 {
            self.upstream.max_context_chars = 2_000;
        }
        // 缺失或非法的旧配置会得到 0：必须钳制到安全区间，否则分片会除零。
        // 默认 131072（128K）：上游单附件约 21.5 万字符后丢尾部、多附件合计
        // 约 20 万字符即丢尾部（真机盲测），再大也不会真的送进模型。
        if self.upstream.max_attachment_chars < 2_000 {
            self.upstream.max_attachment_chars = 131_072;
        }
        if self.upstream.max_attachment_chars > self.upstream.max_context_chars {
            self.upstream.max_attachment_chars = self.upstream.max_context_chars;
        }
        if self.upstream.stream_idle_timeout_secs < 10 {
            self.upstream.stream_idle_timeout_secs = 10;
        }
        if self.upstream.total_timeout_secs < 30 {
            self.upstream.total_timeout_secs = 30;
        }
        self.upstream.base_url = self.upstream.base_url.trim_end_matches('/').to_string();
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<(), String> {
        // normalize 需要 &mut；对快照做规范化，保持 &self 签名不变。
        let mut snapshot = self.clone();
        snapshot.normalize();
        let json = serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json.as_bytes()).map_err(|e| format!("写入配置失败: {e}"))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换配置失败: {e}"))?;
        Ok(())
    }

    /// 把客户端模型名解析为上游 selected_model。
    pub fn resolve_model(&self, model: &str) -> String {
        let model = model.trim();
        if let Some(v) = self.model_aliases.get(model) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
        if model.starts_with("glm-") {
            return model.to_string();
        }
        if self.unknown_model_policy == "passthrough" && !model.is_empty() {
            return model.to_string();
        }
        self.upstream.selected_model.clone()
    }
}

/// 清理字符串列表：trim、去空、去重。
fn clean_lines(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let t = item.trim().to_string();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}
