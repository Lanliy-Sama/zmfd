//! 上游访问令牌管理：refresh_token 账号池轮转、自动刷新、游客回退。
//!
//! refresh_token（长期，浏览器 Cookie 里的 chatglm_refresh_token）
//!   │  POST /chatglm/user-api/user/refresh  (Authorization: Bearer <refresh_token>, body {})
//!   ▼
//! { access_token, refresh_token }  ← refresh_token 会轮换，必须写回
//!   │  Authorization: Bearer <access_token>
//!   ▼
//! /chatglm/backend-api/assistant/stream

use crate::error::GatewayError;
use crate::state::AppState;
use crate::upstream;
use crate::util::now_ms;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Account {
    pub refresh_token: String,
    pub access_token: String,
    /// access_token 过期时刻（Unix ms）。
    pub expires_at: u64,
    pub health: String,
    pub checked_at: u64,
    /// account = 用户导入的 refresh_token；guest = 游客令牌。
    pub source: &'static str,
    /// 该账号的并发闸门：每个账号独立限流，避免同一账号被并发打到风控。
    pub sem: Arc<Semaphore>,
    /// 该账号的冷却截止时刻（Unix ms）。被上游 429 后进入冷却，
    /// 冷却期内不再分配新请求，避免一直顶着风控重试、把限制时间越拖越长。
    pub cooldown_until: u64,
}

/// 一次请求占用的账号租约：持有该账号的一个并发许可，直到请求结束才释放。
/// 上游按账号做频率风控，闸门必须绑定账号而不是全局，否则多账号会被串成一队。
pub struct SlotLease {
    pub token: String,
    pub slot: usize,
    pub source: &'static str,
    /// 请求期间必须一直持有；丢弃即释放许可。
    _permit: OwnedSemaphorePermit,
}

struct Inner {
    accounts: Vec<Account>,
    index: usize,
    /// 每账号并发上限（随配置热更）。
    limit: usize,
}

pub struct TokenManager {
    inner: Mutex<Inner>,
}

fn new_sem(limit: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(limit.max(1)))
}

/// 全账号冷却时，请求最多等待这么久；超过就返回 429 让客户端自己退避，
/// 避免请求无限挂起。
const MAX_COOLDOWN_WAIT_MS: u64 = 5_000;

impl TokenManager {
    pub fn new() -> Self {
        TokenManager {
            inner: Mutex::new(Inner {
                accounts: Vec::new(),
                index: 0,
                limit: 1,
            }),
        }
    }

    /// 面板保存配置后同步账号池：保留已缓存的 access_token，删除失效槽位。
    pub async fn sync_accounts(&self, cfg_accounts: &[String], limit: usize) {
        let mut inner = self.inner.lock().await;
        let limit = limit.max(1);
        // 上限没变时复用原信号量：重建会让在途请求的许可失效，
        // 导致同一账号的实际并发短时突破上限。
        let reuse = inner.limit == limit;
        let mut next: Vec<Account> = Vec::new();
        for token in cfg_accounts {
            if let Some(existing) = inner
                .accounts
                .iter()
                .find(|a| a.source == "account" && a.refresh_token == *token)
            {
                let mut kept = existing.clone();
                if !reuse {
                    kept.sem = new_sem(limit);
                }
                next.push(kept);
            } else {
                next.push(Account {
                    refresh_token: token.clone(),
                    access_token: String::new(),
                    expires_at: 0,
                    health: "unknown".to_string(),
                    checked_at: 0,
                    source: "account",
                    sem: new_sem(limit),
                    cooldown_until: 0,
                });
            }
        }
        inner.accounts = next;
        inner.index = 0;
        inner.limit = limit;
    }

    /// 账号池里没有任何槽位时，按配置补一个游客槽位。
    ///
    /// 游客令牌要先发网络请求，必须在锁外取到再入池，否则一次慢请求会卡住
    /// 所有对话与面板查询。
    async fn ensure_nonempty(&self, state: &AppState) -> Result<(), GatewayError> {
        if !self.inner.lock().await.accounts.is_empty() {
            return Ok(());
        }
        let cfg = state.config();
        if !cfg.guest_fallback {
            return Err(GatewayError::unavailable(
                "没有可用的上游账号：请先在面板（/）导入 refresh_token，或开启游客回退",
            ));
        }
        let (access, refresh) = upstream::guest_access(state).await?;
        let mut inner = self.inner.lock().await;
        // 锁外期间可能有别的请求已经补建了槽位，先复查。
        if inner.accounts.is_empty() {
            let limit = inner.limit;
            inner.accounts.push(Account {
                refresh_token: refresh,
                access_token: access,
                expires_at: now_ms() + TOKEN_TTL_MS,
                health: "healthy".to_string(),
                checked_at: now_ms(),
                source: "guest",
                sem: new_sem(limit),
                cooldown_until: 0,
            });
        }
        Ok(())
    }

    /// 取该槽位可用的 access_token（必要时刷新），不涉及并发许可。
    ///
    /// 网络刷新绝不能持有全局锁：一次慢刷新会让所有对话请求与面板查询
    /// 全部卡住。这里只把账号快照取出（锁内），刷新在锁外完成，再回写。
    async fn token_for_slot(
        &self,
        state: &AppState,
        idx: usize,
    ) -> Result<(String, &'static str), GatewayError> {
        let snapshot = {
            let inner = self.inner.lock().await;
            let Some(a) = inner.accounts.get(idx) else {
                return Err(GatewayError::unavailable("账号槽位已不存在"));
            };
            if !a.access_token.is_empty() && a.expires_at > now_ms() + 10_000 {
                return Ok((a.access_token.clone(), a.source));
            }
            a.clone()
        };

        let mut account = snapshot;
        match refresh_account(state, &mut account).await {
            Ok((token, rotated)) => {
                let mut inner = self.inner.lock().await;
                if idx >= inner.accounts.len() {
                    return Err(GatewayError::unavailable("账号槽位已不存在"));
                }
                let mut rotated_changed = false;
                {
                    let a = &mut inner.accounts[idx];
                    a.access_token = token.clone();
                    a.expires_at = now_ms() + TOKEN_TTL_MS;
                    a.health = "healthy".to_string();
                    a.checked_at = now_ms();
                    if a.source == "account" {
                        if let Some(new_refresh) = rotated {
                            if !new_refresh.is_empty() && new_refresh != a.refresh_token {
                                a.refresh_token = new_refresh;
                                rotated_changed = true;
                            }
                        }
                    }
                }
                let src = inner.accounts[idx].source;
                if rotated_changed {
                    persist_accounts(state, &inner.accounts);
                }
                Ok((token, src))
            }
            Err(e) => {
                let mut inner = self.inner.lock().await;
                if let Some(a) = inner.accounts.get_mut(idx) {
                    a.health = "refresh_failed".to_string();
                    a.checked_at = now_ms();
                }
                Err(e)
            }
        }
    }

    /// 取一个账号租约：优先选有空闲许可的账号，全部占满时按轮转顺序排队等待。
    /// 上游风控是按账号计频率，因此闸门必须绑定账号，超出该账号上限的请求排队。
    ///
    /// 冷却中的账号（刚被 429）不参与分配；若全部账号都在冷却，则等到最早的
    /// 冷却结束再试，避免顶着风控持续加压。
    pub async fn acquire_slot(&self, state: &AppState) -> Result<SlotLease, GatewayError> {
        self.ensure_nonempty(state).await?;
        let mut excluded: Vec<usize> = Vec::new();
        let mut last_err: Option<GatewayError> = None;
        loop {
            // 0. 处理冷却：若有账号在冷却且没有可用账号，等到最早解冻的时刻。
            //    注意不能只在「全部冷却」时才等：部分冷却 + 其余占满时，
            //    直接进排队分支会因为跳过冷却账号而立刻报「全部不可用」。
            let soonest = {
                let inner = self.inner.lock().await;
                let now = now_ms();
                let mut earliest: Option<u64> = None;
                let mut ready = 0usize;
                for (i, a) in inner.accounts.iter().enumerate() {
                    if excluded.contains(&i) {
                        continue;
                    }
                    if a.cooldown_until > now {
                        earliest = Some(match earliest {
                            Some(v) => v.min(a.cooldown_until),
                            None => a.cooldown_until,
                        });
                    } else if a.sem.available_permits() > 0 {
                        ready += 1;
                    }
                }
                if ready == 0 { earliest } else { None }
            };
            if let Some(until) = soonest {
                let wait_ms = until.saturating_sub(now_ms()) + 200;
                // 全部账号冷却时不能让请求无限挂着：超过上限直接返回限流错误，
                // 让客户端按自己的退避策略重试。
                if wait_ms > MAX_COOLDOWN_WAIT_MS {
                    let secs = wait_ms / 1000;
                    return Err(GatewayError::rate_limited(format!(
                        "所有上游账号都在限流冷却中，约 {secs}s 后恢复；请稍后重试"
                    )));
                }
                eprintln!("[zmfd] 账号全部处于限流冷却，等待 {wait_ms}ms 后重试分配");
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            }
            // 1. 找空闲槽位（非阻塞）——别的账号排队时不应让本请求白等。
            let picked = {
                let mut inner = self.inner.lock().await;
                let len = inner.accounts.len();
                let now = now_ms();
                let mut got: Option<(usize, OwnedSemaphorePermit)> = None;
                for _ in 0..len {
                    let idx = inner.index % len;
                    inner.index += 1;
                    if excluded.contains(&idx) {
                        continue;
                    }
                    if inner.accounts[idx].cooldown_until > now {
                        continue;
                    }
                    if let Ok(p) = inner.accounts[idx].sem.clone().try_acquire_owned() {
                        got = Some((idx, p));
                        break;
                    }
                }
                got
            };
            let (idx, permit) = match picked {
                Some(v) => v,
                None => {
                    // 2. 所有可试账号都满：按轮转挑一个排队等待。
                    let wait = {
                        let mut inner = self.inner.lock().await;
                        let len = inner.accounts.len();
                        if len == 0 {
                            return Err(GatewayError::unavailable("没有可用的上游账号"));
                        }
                        let now = now_ms();
                        let mut found = None;
                        for _ in 0..len {
                            let idx = inner.index % len;
                            inner.index += 1;
                            if excluded.contains(&idx) || inner.accounts[idx].cooldown_until > now {
                                continue;
                            }
                            found = Some((idx, inner.accounts[idx].sem.clone()));
                            break;
                        }
                        found
                    };
                    let Some((idx, sem)) = wait else {
                        return Err(last_err.unwrap_or_else(|| {
                            GatewayError::unavailable("所有上游账号都不可用")
                        }));
                    };
                    let permit = sem
                        .acquire_owned()
                        .await
                        .map_err(|_| GatewayError::upstream("账号并发闸门已关闭"))?;
                    (idx, permit)
                }
            };
            match self.token_for_slot(state, idx).await {
                Ok((token, source)) => {
                    // 观测：闸门是否真的在生效。取到许可时打印该账号占用/上限，
                    // 没有这行日志无法区分「排队中」和「闸门失效」。
                    let (used, cap) = {
                        let inner = self.inner.lock().await;
                        match inner.accounts.get(idx) {
                            Some(a) => (
                                inner.limit.saturating_sub(a.sem.available_permits()),
                                inner.limit,
                            ),
                            None => (0, inner.limit),
                        }
                    };
                    eprintln!("[zmfd] 账号并发 slot={} {used}/{cap}", idx + 1);
                    return Ok(SlotLease {
                        token,
                        slot: idx,
                        source,
                        _permit: permit,
                    })
                }
                Err(e) => {
                    // 该账号令牌不可用：释放许可，换下一个账号。
                    drop(permit);
                    excluded.push(idx);
                    last_err = Some(e);
                    let total = self.inner.lock().await.accounts.len();
                    if excluded.len() >= total {
                        return Err(last_err.unwrap_or_else(|| {
                            GatewayError::unavailable("所有上游账号都不可用")
                        }));
                    }
                }
            }
        }
    }

    /// 记录某账号被上游限流，进入冷却期。
    ///
    /// 上游风控是「越撞越久」：429 后继续用同一账号重试，恢复时间会被不断延长。
    /// 冷却期内该账号不参与分配，请求要么排在其他账号上，要么等冷却结束。
    pub async fn mark_rate_limited(&self, slot: usize, secs: u64) {
        let mut inner = self.inner.lock().await;
        if let Some(a) = inner.accounts.get_mut(slot) {
            a.cooldown_until = now_ms() + secs.saturating_mul(1_000);
            a.health = "rate_limited".to_string();
            a.checked_at = now_ms();
            eprintln!(
                "[zmfd] 账号 slot={} 被限流，冷却 {}s",
                slot + 1,
                secs
            );
        }
    }

    /// 清除某账号的冷却与限流标记（一次成功请求即可证明已恢复）。
    pub async fn clear_rate_limit(&self, slot: usize) {
        let mut inner = self.inner.lock().await;
        if let Some(a) = inner.accounts.get_mut(slot) {
            if a.cooldown_until != 0 {
                a.cooldown_until = 0;
                a.health = "healthy".to_string();
                a.checked_at = now_ms();
            }
        }
    }

    /// 各账号并发占用视图：(每账号上限, 总空闲许可, [(槽位, 使用中, 上限)])。
    pub async fn concurrency_view(&self) -> (usize, usize, Vec<(usize, usize, usize)>) {
        let inner = self.inner.lock().await;
        let mut rows = Vec::new();
        let mut free_total = 0usize;
        for (i, a) in inner.accounts.iter().enumerate() {
            let cap = inner.limit;
            let free = a.sem.available_permits();
            free_total += free;
            rows.push((i + 1, cap.saturating_sub(free), cap));
        }
        (inner.limit, free_total, rows)
    }

    /// 立即刷新指定槽位（面板测试用）。返回 (是否成功, 错误信息)。
    pub async fn refresh_slot(&self, state: &AppState, slot: usize) -> (bool, String) {
        // 先把待刷新的账号快照取出并释放锁：网络请求绝不能在持有全局锁时进行，
        // 否则一次慢刷新会阻塞所有对话请求与面板状态查询。
        let snapshot = {
            let inner = self.inner.lock().await;
            match inner.accounts.get(slot) {
                Some(acct) => acct.clone(),
                None => return (false, "槽位不存在".to_string()),
            }
        };
        let mut account = snapshot;
        match refresh_account(state, &mut account).await {
            Ok((token, rotated)) => {
                let mut inner = self.inner.lock().await;
                if slot >= inner.accounts.len() {
                    return (false, "槽位已不存在".to_string());
                }
                let mut rotated_changed = false;
                {
                    let a = &mut inner.accounts[slot];
                    a.access_token = token;
                    a.expires_at = now_ms() + TOKEN_TTL_MS;
                    a.health = "healthy".to_string();
                    a.checked_at = now_ms();
                    if a.source == "account" {
                        if let Some(new_refresh) = rotated {
                            if !new_refresh.is_empty() && new_refresh != a.refresh_token {
                                a.refresh_token = new_refresh;
                                rotated_changed = true;
                            }
                        }
                    }
                }
                if rotated_changed {
                    persist_accounts(state, &inner.accounts);
                }
                (true, String::new())
            }
            Err(e) => {
                let mut inner = self.inner.lock().await;
                if let Some(a) = inner.accounts.get_mut(slot) {
                    a.health = "refresh_failed".to_string();
                    a.checked_at = now_ms();
                }
                (false, e.message)
            }
        }
    }

    /// 面板状态视图。
    pub async fn snapshot(&self) -> Vec<serde_json::Value> {
        let inner = self.inner.lock().await;
        let now = now_ms();
        inner
            .accounts
            .iter()
            .enumerate()
            .map(|(i, a)| {
                serde_json::json!({
                    "slot": i + 1,
                    "source": a.source,
                    "health": a.health,
                    "token_masked": mask_token(&a.refresh_token),
                    "cached": !a.access_token.is_empty() && a.expires_at > now,
                    "checked_at": a.checked_at,
                })
            })
            .collect()
    }

    pub async fn account_count(&self) -> usize {
        self.inner.lock().await.accounts.len()
    }
}

/// access_token 缓存时长。上游未稳定返回 expires_in，用保守值避免缓存过期令牌。
const TOKEN_TTL_MS: u64 = 300_000;

async fn refresh_account(
    state: &AppState,
    acct: &mut Account,
) -> Result<(String, Option<String>), GatewayError> {
    if acct.source == "guest" {
        let (access, _refresh) = upstream::guest_access(state).await?;
        return Ok((access, None));
    }

    let cfg = state.config();
    let base = cfg.upstream.base_url.clone();
    let secret = cfg.upstream.sign_secret.clone();
    let device_id = cfg.device_id.clone();
    let mut last_err = GatewayError::upstream("未尝试任何刷新端点");

    for url in [
        format!("{base}/chatglm/user-api/user/refresh"),
        "https://chatglm.cn/chatglm/user-api/user/refresh".to_string(),
    ] {
        let headers = upstream::upstream_headers(&secret, &device_id, &base, None, false, true, Some(&acct.refresh_token));
        let client = state.http();
        let resp = match client
            .post(&url)
            .headers(headers)
            .json(&serde_json::json!({}))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = GatewayError::upstream(format!("刷新请求失败（{url}）: {e}"));
                continue;
            }
        };
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if status != 200 {
            last_err = crate::error::map_upstream_status(status, &body);
            continue;
        }
        let parsed: serde_json::Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => {
                last_err = GatewayError::upstream("令牌刷新返回非 JSON");
                continue;
            }
        };
        let access = crate::util::deep_find_str(&parsed, "access_token");
        let Some(access) = access else {
            last_err = GatewayError::upstream("令牌刷新响应缺少 access_token");
            continue;
        };
        let rotated = crate::util::deep_find_str(&parsed, "refresh_token");
        return Ok((access, rotated));
    }
    Err(last_err)
}

/// 把账号池当前 refresh_token 写回配置文件（发生轮换时调用）。
fn persist_accounts(state: &AppState, accounts: &[Account]) {
    let mut cfg = state.config();
    cfg.accounts = accounts
        .iter()
        .filter(|a| a.source == "account" && !a.refresh_token.is_empty())
        .map(|a| a.refresh_token.clone())
        .collect();
    if let Err(e) = state.persist_config_with(cfg) {
        eprintln!("[zmfd] 写回轮换后的 refresh_token 失败: {e}");
    }
}

pub fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 指定上限下该信号量的占用数。
    fn sem_used(sem: &Arc<Semaphore>, limit: usize) -> usize {
        limit.saturating_sub(sem.available_permits())
    }

    #[test]
    fn each_account_has_its_own_gate() {
        // 每账号独立信号量：一个账号被打满不应占用另一个账号的额度。
        let a = new_sem(3);
        let b = new_sem(3);
        let p1 = a.clone().try_acquire_owned().expect("a1");
        let p2 = a.clone().try_acquire_owned().expect("a2");
        let p3 = a.clone().try_acquire_owned().expect("a3");
        assert!(a.clone().try_acquire_owned().is_err(), "同一账号第 4 个应被拒绝");
        assert_eq!(sem_used(&a, 3), 3);
        assert_eq!(sem_used(&b, 3), 0, "另一个账号不应被占用");
        let pb = b.clone().try_acquire_owned().expect("b1");
        assert_eq!(sem_used(&b, 3), 1);
        drop((p1, p2, p3, pb));
        assert_eq!(sem_used(&a, 3), 0, "丢弃租约应释放许可");
        assert_eq!(sem_used(&b, 3), 0);
    }

    #[test]
    fn limit_is_clamped_to_at_least_one() {
        // 上限为 0 会让闸门永远拿不到许可、所有请求永久排队；
        // new_sem 必须钳制到 1。
        let sem = new_sem(0);
        assert_eq!(sem.available_permits(), 1);
        let p = sem.clone().try_acquire_owned().expect("至少应有一个许可");
        drop(p);
        assert_eq!(sem.available_permits(), 1);
    }
}
