//! ZCode 领取专用的**一次性验证 broker**（对齐上游 3.6.2 的 `claim_verification`）。
//!
//! ── 为什么需要它 ────────────────────────────────────────────
//! 本地原先的领取是「前端先过阿里云滑块、把 `captchaVerifyParam` 传回后端」——
//! 那条路要求**调用方自己**先跑一遍验证再发起领取。上游 3.6.2 换成了 broker：
//! 领取请求**挂起**并登记一条待验证任务，打开着的界面按心跳轮询领走它、在页面里
//! 跑官方 SDK、把结果交回来，领取才继续。
//!
//! 换成 broker 的收益是账号维度：**验证结果只交给正在等它的那一次领取**，不会
//! 被别的领取拿走（上游 beta.1 专门补了按 `account + provider` 收窄，见
//! [`poll`] 的 `matches_scope`）。旧模式下前端手里那枚 param 可以被拿去领别的
//! 套餐，而阿里云的 proof 是一次一用的。
//!
//! ── 两处与上游刻意不同 ──────────────────────────────────────
//!   1. **领取侧不改**：本模块只提供 broker（`poll` / `complete` / `capabilities`）
//!      与「按需发起一次验证」的 [`prepare`]，**不**接进 `api::zcode_claim` 的既有
//!      同步链路 —— 那条路（有 param 就带、没有就让上游判）仍是存量行为。
//!      broker 是给「界面愿意托管验证」的部署多一条路，两条并存。
//!   2. **不接 `tokio::sync::oneshot` 的超时预算裁剪**：上游按「整轮签到的剩余
//!      时间」裁剪等待上限，本模块的 [`prepare`] 直接收一个 `budget`，由调用方
//!      决定（本项目没有「整轮签到」那个概念）。
//!
//! ── 三条硬性质（别当成可优化）───────────────────────────────
//!   · **独占**：一条任务一旦被某个界面领走（`client_id` 落位），别的界面就拿不到
//!     它，回传也只认领走它的那个（[`complete`] 逐字段比对）。
//!   · **有寿命**：界面心跳 40 秒过期、任务按 `budget` 到期，到期的自动清掉
//!     （[`prune`]）；过期的回传如实回 `expired`，不交给领取。
//!   · **有上限**：界面 32 个、待验证任务 32 条 —— 超了如实报错，不静默丢任务。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic；锁中毒退化成
//! 「服务暂不可用」而不是 panic。

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::server::core::proxies::ResolvedProxy;
use crate::server::errors::GatewayError;

use super::claim::{self, CaptchaConfig};
use super::site;

/// 界面心跳的存活时间（上游 `CLIENT_TTL`）
const CLIENT_TTL: Duration = Duration::from_secs(40);
/// 一次验证等待的默认上限（上游 `VERIFY_TIMEOUT`）
const VERIFY_TIMEOUT: Duration = Duration::from_secs(50);
/// 同时连接的界面数上限
const MAX_CLIENTS: usize = 32;
/// 同时等待验证的领取数上限
const MAX_PENDING: usize = 32;
/// 建议的界面轮询间隔（毫秒）
const POLL_MS: u64 = 5_000;
/// 验证凭据的长度上限（上游同值）
const MAX_PARAM_LEN: usize = 16_384;
/// 失败原因的长度上限（上游取 240 字符）
const MAX_DETAIL_CHARS: usize = 240;

/// 一个连着的验证界面
struct Client {
    seen_at: Instant,
    /// 此刻能不能接任务（刚完成一次验证就绪、失败或取消后转 false）
    ready: bool,
    /// 界面声明自己服务的 provider / 账号（空 = 不限，见 [`poll`]）
    provider: String,
    account: String,
}

/// 一条挂起等待验证的领取
struct Request {
    provider: &'static str,
    account: String,
    plan_id: String,
    plan_name: String,
    config: CaptchaConfig,
    /// 给界面看的到期时刻（毫秒时间戳）
    expires_at: i64,
    /// 本地判超时用
    deadline: Instant,
    /// 领走它的界面（`None` = 还没人领）
    client_id: Option<String>,
    reply: oneshot::Sender<Result<Verification, String>>,
}

#[derive(Default)]
struct Broker {
    clients: BTreeMap<String, Client>,
    requests: BTreeMap<String, Request>,
}

/// 一次验证的结果（交给等待它的那次领取）
#[derive(Clone, Debug)]
pub struct Verification {
    /// 阿里云 proof（进 `X-Aliyun-Captcha-Verify-Param`）
    pub param: String,
    /// proof 属于哪个阿里云站点（进 `X-Aliyun-Captcha-Verify-Region`）
    pub region: String,
}

fn broker() -> &'static Mutex<Broker> {
    static BROKER: OnceLock<Mutex<Broker>> = OnceLock::new();
    BROKER.get_or_init(|| Mutex::new(Broker::default()))
}

/// 清掉过期的界面与任务（每次读写前都做，见模块头「有寿命」）。
///
/// 任务被清掉的两个条件：到期了、或者等它的那次领取已经不要了
/// （`reply.is_closed()` —— 领取侧超时/取消后通道就关了）。
fn prune(broker: &mut Broker) {
    let now = Instant::now();
    broker
        .clients
        .retain(|_, client| now.duration_since(client.seen_at) < CLIENT_TTL);
    broker
        .requests
        .retain(|_, request| request.deadline > now && !request.reply.is_closed());
}

/// 任务守卫：无论 [`prepare`] 怎么退出（成功 / 超时 / 被取消），登记的那条任务
/// 都会被摘掉 —— 否则一次异常退出会让一条任务永远占着 `MAX_PENDING` 的名额。
struct RequestGuard(String);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if let Ok(mut broker) = broker().lock() {
            broker.requests.remove(&self.0);
        }
    }
}

/// 为一次领取发起验证（上游 `prepare` 的等价物）。
///
/// 返回 `Ok(None)` = 上游此刻**不要**验证（`captcha.enabled == false`），领取
/// 直接发；`Ok(Some(_))` = 拿到了一枚只属于这次领取的凭据。
///
/// `budget` 是这次等待的上限：给界面留出「轮询发现任务 → 跑 SDK → 回传」的
/// 时间，因此调用方不该给一个比界面轮询间隔还短的预算（上游为此设了 5 秒下限，
/// 低于它就直接回 428）。
///
/// `plan_id` / `plan_name` 而不是 `&ClaimablePlan`：调用方（`api::zcode_claim`）
/// 在「点名领取但探测失败」时手里只有 plan_id，伪造一个完整套餐对象只为传两个
/// 字符串不划算 —— broker 只用这两样（任务里给界面看的标识与展示名）。
pub async fn prepare(
    account: &str,
    plan_id: &str,
    plan_name: &str,
    proxy: Option<&ResolvedProxy>,
    budget: Duration,
) -> Result<Option<Verification>, GatewayError> {
    // 配置的 `enabled` 管**领取**、`skip_model_request` 只管模型调用，不能借后者
    // 免除领取验证（上游同一处注释）。
    let config = claim::captcha_config(proxy)
        .await?
        .ok_or_else(|| GatewayError::with_status(502, "领取验证配置不完整，未发送领取请求"))?;
    if !config.enabled {
        return Ok(None);
    }
    let budget = budget.min(VERIFY_TIMEOUT);
    if budget < Duration::from_secs(5) {
        return Err(GatewayError::with_status(
            428,
            "本轮剩余时间不足以完成验证，请在套餐明细中重新领取",
        ));
    }
    request(account, plan_id, plan_name, config, budget)
        .await
        .map(Some)
        .map_err(|message| GatewayError::with_status(428, message))
}

/// 登记一条任务并等它的结果。
async fn request(
    account: &str,
    plan_id: &str,
    plan_name: &str,
    config: CaptchaConfig,
    budget: Duration,
) -> Result<Verification, String> {
    let request_id = new_request_id();
    let (reply, receive) = oneshot::channel();
    {
        let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用")?;
        prune(&mut broker);
        // 有没有界面能接这条任务：界面可以声明自己只服务某个账号 + 某个地区
        // （`account` 为空 = 不限），两者都对得上才算可用。
        if !broker.clients.values().any(|client| {
            client.ready
                && (client.account.is_empty()
                    || (client.account == account && client.provider == site::PROVIDER_ID))
        }) {
            return Err(
                "没有可用的验证界面，请打开管理面板后重新领取；若界面正忙，请先完成当前验证"
                    .to_string(),
            );
        }
        if broker.requests.len() >= MAX_PENDING {
            return Err("已有领取正在等待验证，请稍后重试".to_string());
        }
        broker.requests.insert(
            request_id.clone(),
            Request {
                provider: site::PROVIDER_ID,
                account: account.to_string(),
                plan_id: plan_id.to_string(),
                plan_name: plan_name.to_string(),
                config,
                expires_at: crate::server::logging::now_ms()
                    + i64::try_from(budget.as_millis())
                        .unwrap_or(VERIFY_TIMEOUT.as_millis() as i64),
                deadline: Instant::now() + budget,
                client_id: None,
                reply,
            },
        );
    }
    let _guard = RequestGuard(request_id);
    match tokio::time::timeout(budget, receive).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("领取验证已中断，请在套餐明细中重新领取".to_string()),
        Err(_) => Err("领取验证等待超时，请在套餐明细中完成验证后领取".to_string()),
    }
}

/// 界面的心跳 + 领任务（上游 `poll`）。
///
/// 这个短请求**不查上游、不读账号凭证** —— 它只在本机的两张表之间倒手，
/// 因此可以按 `pollMs` 频繁调。
///
/// `accountId` / `provider` 是界面声明的**服务范围**：两者都为空 = 任何任务都接；
/// 给了账号就必须连 provider 一起给且认得出（只给一个、或 provider 不是 ZCode 系
/// 都算无效）—— 半声明的范围会让「界面以为只接自己那个账号、实际接了别人的」。
pub fn poll(payload: &Value) -> Result<Value, String> {
    let client_id = text(payload, "clientId");
    if client_id.is_empty() || client_id.len() > 128 || client_id.chars().any(char::is_control) {
        return Err("验证界面标识不完整".to_string());
    }
    let account = text(payload, "accountId");
    let provider = text(payload, "provider");
    if account.len() > 512
        || account.chars().any(char::is_control)
        || (!account.is_empty() && provider != site::PROVIDER_ID)
        || (account.is_empty() && !provider.is_empty())
    {
        return Err("领取验证账号或提供商无效".to_string());
    }
    let matches_scope = |request: &Request| {
        account.is_empty() || (request.account == account && request.provider == provider)
    };
    let ready = payload.get("ready").and_then(Value::as_bool) == Some(true);
    let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用")?;
    prune(&mut broker);
    if !broker.clients.contains_key(client_id) && broker.clients.len() >= MAX_CLIENTS {
        return Err("连接的验证界面过多，请关闭多余面板".to_string());
    }
    broker.clients.insert(
        client_id.to_string(),
        Client {
            seen_at: Instant::now(),
            ready,
            provider: provider.to_string(),
            account: account.to_string(),
        },
    );
    // 已经领着的任务优先（保持独占）；领着的任务若不在自己声明的范围内就
    // **不**继续给它（那是范围变了，不该继续握着别人的任务）。
    let owned = broker.requests.iter().find_map(|(id, request)| {
        (request.client_id.as_deref() == Some(client_id))
            .then(|| (id.clone(), matches_scope(request)))
    });
    let selected = match owned {
        Some((id, true)) => Some(id),
        Some((_, false)) => None,
        None if ready => broker.requests.iter().find_map(|(id, request)| {
            (request.client_id.is_none() && matches_scope(request)).then(|| id.clone())
        }),
        None => None,
    };
    let active = selected.is_some();
    let mut task = Value::Null;
    if let Some(id) = selected {
        if let Some(request) = broker.requests.get_mut(&id) {
            request.client_id = Some(client_id.to_string());
            task = json!({
                "requestId": id,
                "provider": request.provider,
                "accountId": request.account,
                "planId": request.plan_id,
                "planName": request.plan_name,
                "expiresAt": request.expires_at,
                "remainingMs": request
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
                "config": {
                    "enabled": true,
                    "prefix": request.config.prefix,
                    "sceneId": request.config.scene_id,
                    "region": request.config.region,
                },
            });
        }
    }
    Ok(json!({ "supported": true, "pollMs": POLL_MS, "active": active, "task": task }))
}

/// 界面回传验证结果（上游 `complete`）。
///
/// **只接受独占领取本任务的界面**：clientId / accountId / planId / provider 四项
/// 逐条比对，对不上就报错（不交给领取）。超时、重复回传都不交给领取 —— 过期的
/// 任务如实回 `expired`。
pub fn complete(payload: &Value) -> Result<Value, String> {
    let mut broker = broker().lock().map_err(|_| "领取验证服务暂不可用")?;
    prune(&mut broker);
    let request_id = text(payload, "requestId");
    let Some(request) = broker.requests.get(request_id) else {
        return Ok(json!({ "accepted": false, "reason": "expired" }));
    };
    let client_id = text(payload, "clientId");
    if request.client_id.as_deref() != Some(client_id)
        || request.account != text(payload, "accountId")
        || request.plan_id != text(payload, "planId")
        || (!text(payload, "provider").is_empty() && request.provider != text(payload, "provider"))
    {
        return Err("验证结果与领取任务不匹配".to_string());
    }
    let result = match text(payload, "status") {
        "verified" => {
            let param = text(payload, "param");
            // 换行与 NUL 一律拒：param 会被原样写进请求头，CR/LF 能拆头、
            // NUL 会让上游解析失败（上游 beta.1 专门补了 NUL）。
            if param.is_empty() || param.len() > MAX_PARAM_LEN || param.contains(['\r', '\n', '\0'])
            {
                return Err("领取验证凭据不完整".to_string());
            }
            Ok(Verification {
                param: param.to_string(),
                region: request.config.region.clone(),
            })
        }
        "cancelled" => Err("领取验证已取消，请在套餐明细中重新领取".to_string()),
        "timeout" => Err("领取验证等待超时，请在套餐明细中完成验证后领取".to_string()),
        "failed" => {
            let detail: String = text(payload, "message")
                .chars()
                .take(MAX_DETAIL_CHARS)
                .collect();
            Err(if detail.is_empty() {
                "领取验证未通过，请在套餐明细中重新领取".to_string()
            } else {
                format!("领取验证未通过：{detail}")
            })
        }
        _ => return Err("领取验证结果类型无效".to_string()),
    };
    if let Some(client) = broker.clients.get_mut(client_id) {
        // 这次验证成功了界面才继续接任务；失败/取消/超时都让它歇一下
        client.ready = result.is_ok();
        client.seen_at = Instant::now();
    }
    let accepted = broker
        .requests
        .remove(request_id)
        .is_some_and(|request| request.reply.send(result).is_ok());
    Ok(json!({ "accepted": accepted }))
}

/// broker 的能力声明（上游 beta.1 新增的 `claim.verification.capabilities`）。
///
/// `accountScoped: true` = 任务按账号隔离（界面只能领自己声明范围内的任务）。
pub fn capabilities() -> Value {
    json!({ "accountScoped": true, "schema": 1 })
}

/// 一条任务 id（`zcode_claim_` 前缀 + 随机串）。
///
/// 随机源不可用时回落到时间戳：任务 id 只在本机两张表之间用（不发给上游），
/// 可预测性不构成风险，而 `panic=abort` 下绝不能在这里 panic。
fn new_request_id() -> String {
    let mut bytes = [0u8; 12];
    if getrandom::getrandom(&mut bytes).is_err() {
        return format!("zcode_claim_{:x}", crate::server::logging::now_ms());
    }
    format!(
        "zcode_claim_{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn text<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

#[cfg(test)]
mod vectors {
    //! broker 的三条硬性质（独占 / 有寿命 / 按账号隔离），钉在**纯协议**上。
    //!
    //! 这些用例不跑 `prepare`（那要起异步任务与假界面），只驱动 `poll` /
    //! `complete` —— 它们是 broker 与界面之间的全部协议面。

    use super::*;

    /// 挂起任务的接收端必须**活着**：`prune` 会把 `reply.is_closed()` 的任务当场摘掉
    /// （领取侧超时/取消后通道就关了）。所以这里把接收端存进静态表保活，
    /// 否则 `seed` 刚登记完、下一行 `poll` 就发现任务没了。
    static KEEP_ALIVE: Mutex<Vec<oneshot::Receiver<Result<Verification, String>>>> =
        Mutex::new(Vec::new());

    // broker 是**模块级单例**，上面的 4 条用例都调 `clear()` / `seed()` 改同一张表。
    // libtest 默认并行跑，彼此会清掉对方刚登记的任务 —— CI 上随机红（本地单跑全过）。
    // 用一个测试专用的全局锁把这一组串行化（与 `readiness::lock_for_tests` 同手法）。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 造一条挂起的任务（不经过 `prepare`：那个入口要真网络取配置）。
    fn seed(provider: &'static str, account: &str, plan_id: &str) -> String {
        let id = new_request_id();
        let (reply, receive) = oneshot::channel();
        KEEP_ALIVE.lock().expect("测试里锁不该中毒").push(receive);
        let mut broker = broker().lock().expect("测试里锁不该中毒");
        broker.requests.insert(
            id.clone(),
            Request {
                provider,
                account: account.to_string(),
                plan_id: plan_id.to_string(),
                plan_name: "测试套餐".to_string(),
                config: CaptchaConfig {
                    enabled: true,
                    prefix: "no8xfe".to_string(),
                    scene_id: "11xygtvd".to_string(),
                    region: "cn".to_string(),
                    skip_model_request: true,
                },
                expires_at: crate::server::logging::now_ms() + 60_000,
                deadline: Instant::now() + Duration::from_secs(60),
                client_id: None,
                reply,
            },
        );
        id
    }

    fn clear() {
        let mut broker = broker().lock().expect("测试里锁不该中毒");
        broker.clients.clear();
        broker.requests.clear();
    }

    #[test]
    fn a_scoped_client_never_sees_another_accounts_task() {
        let _slot = TEST_LOCK.lock().expect("测试里锁不该中毒");
        clear();
        let mine = seed("zcode-intl", "zcode-intl-user-1", "plan-a");
        let _theirs = seed("zcode-intl", "zcode-intl-user-2", "plan-b");

        // 声明只服务 user-1 的界面：只该看到自己的那条
        let reply = poll(&json!({
            "clientId": "panel-1", "ready": true,
            "accountId": "zcode-intl-user-1", "provider": "zcode-intl"
        }))
        .expect("范围声明合法");
        assert!(reply["active"] == true);
        assert_eq!(mine, reply["task"]["requestId"]);

        // 不声明范围的界面：两条都可能被领（这里断言它拿到的是某一条，不是 null）
        let wide = poll(&json!({"clientId": "panel-2", "ready": true})).expect("不限范围合法");
        assert!(
            wide["task"]["requestId"].is_string(),
            "不限范围的界面应当领得到任务"
        );
        clear();
    }

    #[test]
    fn a_half_declared_scope_is_rejected() {
        let _slot = TEST_LOCK.lock().expect("测试里锁不该中毒");
        clear();
        // 只给账号不给 provider、只给 provider 不给账号、provider 不是 ZCode 系
        assert!(poll(&json!({"clientId": "p", "accountId": "zcode-intl-user-1"})).is_err());
        assert!(poll(&json!({"clientId": "p", "provider": "zcode"})).is_err());
        assert!(poll(&json!({"clientId": "p", "accountId": "a", "provider": "trae"})).is_err());
        // clientId 缺失 / 带控制字符
        assert!(poll(&json!({"ready": true})).is_err());
        assert!(poll(&json!({"clientId": "a\nb", "ready": true})).is_err());
        clear();
    }

    #[test]
    fn only_the_owning_panel_can_complete_a_task() {
        let _slot = TEST_LOCK.lock().expect("测试里锁不该中毒");
        clear();
        let id = seed("zcode-intl", "zcode-intl-user-1", "plan-a");
        poll(&json!({"clientId": "panel-1", "ready": true,
                     "accountId": "zcode-intl-user-1", "provider": "zcode-intl"}))
        .expect("界面领走任务");

        // 别的界面回传：不匹配，如实报错
        let stolen = complete(&json!({
            "requestId": id, "clientId": "panel-2",
            "accountId": "zcode-intl-user-1", "planId": "plan-a", "status": "verified",
            "param": "proof-12345"
        }));
        assert!(stolen.is_err(), "非独占界面回传必须被拒");
        // 套餐对不上同样拒
        assert!(complete(&json!({
            "requestId": id, "clientId": "panel-1",
            "accountId": "zcode-intl-user-1", "planId": "plan-b", "status": "verified",
            "param": "proof-12345"
        }))
        .is_err());

        // 凭据带 CR/LF/NUL 一律拒（它会进请求头）
        for bad in ["proof\r\nX: 1", "proof\nx", "proof\0x"] {
            assert!(
                complete(&json!({
                    "requestId": id, "clientId": "panel-1",
                    "accountId": "zcode-intl-user-1", "planId": "plan-a",
                    "status": "verified", "param": bad
                }))
                .is_err(),
                "{bad:?} 必须被拒"
            );
        }

        // 独占界面回传：被接受
        let ok = complete(&json!({
            "requestId": id, "clientId": "panel-1",
            "accountId": "zcode-intl-user-1", "planId": "plan-a",
            "status": "verified", "param": "proof-12345"
        }))
        .expect("独占界面回传合法");
        assert_eq!(true, ok["accepted"]);
        // 重复回传：任务已摘掉，如实回 expired
        let again = complete(&json!({
            "requestId": id, "clientId": "panel-1",
            "accountId": "zcode-intl-user-1", "planId": "plan-a",
            "status": "verified", "param": "proof-12345"
        }))
        .expect("过期回传不是错误");
        assert_eq!(false, again["accepted"]);
        assert_eq!("expired", again["reason"]);
        clear();
    }

    #[test]
    fn an_unknown_status_is_rejected_rather_than_guessed() {
        let _slot = TEST_LOCK.lock().expect("测试里锁不该中毒");
        clear();
        let id = seed("zcode-intl", "zcode-intl-user-1", "plan-a");
        poll(&json!({"clientId": "panel-1", "ready": true,
                     "accountId": "zcode-intl-user-1", "provider": "zcode-intl"}))
        .expect("界面领走任务");
        assert!(complete(&json!({
            "requestId": id, "clientId": "panel-1",
            "accountId": "zcode-intl-user-1", "planId": "plan-a", "status": "whatever"
        }))
        .is_err());
        clear();
    }
}
