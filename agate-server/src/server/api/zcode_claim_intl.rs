//! ZCode 限时套餐的领取接口（探测 + 领取）。
//!
//! ── 为什么单独成文件（不在 `api::accounts` 里）────────────────
//! `api::accounts` 已经是账号 CRUD + 十来个动作的入口（接近 550 行），
//! 而领取这条链路自带一段**协议知识**（biz code 分类、404 是正常状态、
//! 验证码由前端解），塞进去会让那个文件同时承担「账号簿记」与「套餐协议」
//! 两件事。与 `api::accounts_usage`（余额查询单独拆出去）同一处置。
//!
//! ── 三个接口 ────────────────────────────────────────────────
//! ```text
//!   POST /api/accounts/{id}/zcode-claim/preview   探测可领套餐（**不要验证码**）
//!   POST /api/accounts/{id}/zcode-claim/captcha-config 取风控配置（滑块要不要弹）
//!   POST /api/accounts/{id}/zcode-claim           领取（**要**验证码参数）
//! ```
//! 拆成两个而不是「一个接口两段」的理由：探测是幂等的只读动作，可以放心反复跑、
//! 也可以在界面上随便刷新；领取是有副作用的写动作，且必须等前端把验证码解出来
//! 才能发。两者的调用时机与失败语义完全不同。
//!
//! ── 「每天领一次」与「今天已领」的落点 ──────────────────────
//! 2026-09-28 起的那期活动（ZCode Trust Build）是**每天一个新套餐**
//! （`plan_id` 带日期段），所以领取这件事天然按自然日重复（见
//! `providers::zcode_intl::claim` 的模块头）。本文件是**国际版**那一份
//! （国内版是 `api::zcode_claim`，2026-12 分叉后两家的 `Discovery` /
//! `ClaimOutcome` / `CaptchaConfig` 是两套类型，因此 api 层也各一份）。
//! 本文件负责把结果写进账号记录
//! （`claimAt` / `claimPlanId`，见 `mark_zcode_claim`）：
//!   - **成功**要写；
//!   - **`already_claimed` 也要写** —— 上游说这一期的套餐已经领掉了
//!     （可能是另一台设备领的），界面同样该显示「今日已领」，
//!     否则用户会一直点那颗按钮、每次拿回同一句「该账号已领取过」。
//! 响应里带上落库后的状态，前端不必为了刷新那颗按钮再拉一次账号列表。
//!
//! ── 为什么**不接自动领取**（定时任务里没有这一条）──────────────
//! 领取通常要过阿里云无痕验证（`3007` 那档），而解它的唯一可行方式是 webview
//! 里跑官方 SDK（见 `providers::zcode_intl::claim` 的模块头）。定时任务没有那个环境，
//! 硬发只会稳定拿回「验证码校验未通过」—— 不如如实不做，由用户在界面上点。
//! （`zcode-switch` 的自动领取是靠**弹一个隐藏的验证码窗口**绕过去的：那需要一个
//! 常驻的桌面界面，本家的 headless 形态没有；这一点在那边是有意为之的取舍，
//! 本家不跟。）
//!
//! ── 激活事件：领取链上的**前置动作**（见 `report_activation`）────
//! 资格由上游的激活事件（`app_launch` / `app_daily_active`）发放，而本家不跑
//! 官方客户端、那一步不会自动发生。因此两个入口都会补报：
//!   · `claim`：领取前必报（失败不阻断）；
//!   · `preview`：**探测为空时**报一次再重探（列表非空时不报，读写分开的口径
//!     因此只在这一处被打破，理由写在那个分支上）。
//!
//! ── 出口要不要挂账号代理：**要**（与「余额查询直连」相反）────────
//! 小浣熊的余额查询刻意直连（照抄源实现的裸 fetch），本家**不照抄那个决定**：
//! 领取打的是 `zcode.z.ai`，而国内用户访问它通常需要代理；账号记录上的
//! 出口正是用户为这个账号配的（他配代理就是为了让这个账号能上网）。
//! 直连会让「配了代理的账号领不了套餐」，且报错是超时这种看不出原因的形状。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use std::time::Duration;

use axum::body::Bytes;
use serde_json::{json, Value};

use crate::server::core::providers::zcode_intl::activation;
use crate::server::core::providers::zcode_intl::claim::{self, ClaimFailure, ClaimOutcome};
use crate::server::core::providers::zcode_intl::claim_verification;
use crate::server::core::providers::zcode_intl::site;
use crate::server::core::proxies::ResolvedProxy;
use crate::server::errors::management_error;
use crate::server::http::{ok_json, parse_body};
use crate::server::logging;
use crate::server::ServerState;

/// 从账号记录里取出领取链路要的几样东西。
///
/// `jwt` 与 `deviceMid` **不走投影列**（它们是本家独有的字段，账号存储的
/// 列只认各家共用的那几个），因此这里读的是记录的 JSON 形态而不是会话形态。
/// `accessToken` 那条路（转发）才走会话（见 `providers::zcode_intl::adapter`）。
struct ClaimTarget {
    /// 套餐令牌（领取的必要条件）
    jwt: String,
    /// 设备标识（上游硬要求，UUID 形态；缺失时已由存储层生成并落盘）
    device_mid: Option<String>,
    /// 上游用户 id（激活事件上报用；手工粘贴凭证建的账号没有这一项）
    user_id: String,
    /// 账号展示名（日志与错误文案用）
    name: String,
}

/// 载入目标账号；缺账号或缺 jwt 时返回一句给用户的话
///
/// 状态码用 `i32`（与 `management_error` 同型），避免在每个调用点反复转换。
///
/// ── 设备标识为什么在这里「补齐」而不是报错 ────────────────────
/// 上游把它当**硬参数**（缺了就是 3001，见 `providers::zcode_intl::claim` 的模块头），
/// 而手工粘贴凭证建的老账号可能没有这个字段。这不是用户能自己修的东西
/// （他不知道该填什么，也不该被要求填一个 UUID），所以由存储层生成一次并落盘
/// （`zcode_device_mid_or_create`），此后一直复用同一个值。
fn load_target(state: &ServerState, account_id: &str) -> Result<ClaimTarget, (i32, String)> {
    let record = state
        .store()
        .zcode_account_record(account_id)
        .ok_or_else(|| (404, "找不到该 ZCode 国际版账号".to_string()))?;
    let provider_id = record.get("provider").and_then(Value::as_str).unwrap_or("");
    if provider_id != site::PROVIDER_ID {
        return Err((400, "该账号不是 ZCode 国际版账号".to_string()));
    }
    let text = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let jwt = text("jwt");
    let name = text("name");
    if jwt.is_empty() {
        // 明确说清是哪一样缺了：本家有两个互不替代的凭证，用户很容易以为
        // 「填了一个就够」（见 `credentials.rs` 的模块头）
        return Err((
            400,
            format!(
                "该 ZCode {}账号没有套餐令牌（jwt），无法领取。请重新用「网页登录」添加，\
                 或在账号里补填 Coding Plan JWT",
                site::LABEL
            ),
        ));
    }
    let id = text("id");
    let device_mid = state
        .store()
        .zcode_device_mid_or_create(if id.is_empty() { account_id } else { &id })
        .filter(|value| !value.trim().is_empty());
    Ok(ClaimTarget {
        jwt,
        device_mid,
        user_id: text("userId"),
        name,
    })
}

/// 上报一次客户端激活事件（`app_launch` / `app_daily_active`），返回响应里那两个
/// 字段的取值。
///
/// ── 为什么这件事挂在领取链上（而不是一个独立按钮）────────────────
/// 资格由激活事件发放（见 `providers::zcode_intl::activation` 的模块头），因此它是
/// **领取的前置动作**：领取前补一次，等于把「官方客户端开着的那些账号本来就
/// 会发生的事」补上。界面上不再多一颗按钮，用户也不必知道有这一步。
///
/// 返回值 `(activated, activationError)`：
///   · `Some(true)` —— 两条事件都上报成功；
///   · `Some(false)` + 原因 —— 上报失败（网络 / 上游拒绝）；
///   · `None` —— **没上报**（账号没有 `userId`：手工粘贴 API Key 建的账号）。
/// 失败不阻断调用方：领取仍有它自己的路径（验证码 → claim），
/// 这里如实把原因带出去（日志 + 响应字段）即可。
async fn report_activation(
    target: &ClaimTarget,
    proxy: Option<&ResolvedProxy>,
) -> (Option<bool>, Option<String>) {
    if target.user_id.trim().is_empty() {
        logging::verbose(
            "[Claim]",
            &format!(
                "ZCode {}账号「{}」没有 userId，跳过激活事件上报",
                site::LABEL,
                target.name
            ),
        );
        return (None, None);
    }
    let device_mid = target.device_mid.as_deref().unwrap_or("");
    match activation::report(&target.user_id, device_mid, proxy).await {
        Ok(()) => {
            logging::verbose(
                "[Claim]",
                &format!(
                    "ZCode {}账号「{}」已上报激活事件（app_launch / app_daily_active）",
                    site::LABEL,
                    target.name
                ),
            );
            (Some(true), None)
        }
        Err(error) => {
            logging::log(
                "[Claim]",
                &format!(
                    "ZCode {}账号「{}」激活事件上报失败：{error}",
                    site::LABEL,
                    target.name
                ),
            );
            (Some(false), Some(error))
        }
    }
}

/// 取该账号配置的出口代理（理由见模块头：领取**要**挂代理）
fn account_proxy(
    state: &ServerState,
    account_id: &str,
) -> Option<crate::server::core::proxies::ResolvedProxy> {
    let session = state.store().get_session_by_id(account_id)?.session;
    crate::server::core::proxies::session_proxy(&session)
}

/// `POST /api/accounts/{id}/zcode-claim/preview`：探测当前可领的套餐。
///
/// 成功响应的形状（前端据此渲染列表与「领取」按钮）：
/// ```json
/// { "plans": [ { "planId", "name", "description", "priority",
///                "startsAt", "endsAt", "entitlements": [...],
///                "marketingCampaignIds": [...] } ],
///   "deployed": true, "activated": true, "activationError": null,
///   "billingError": null, "marketingError": null }
/// ```
/// `deployed: false` 表示两条发现链路都没成功返回（活动开抢前 / 都没部署）——
/// **这不是错误**，前端据此显示「当前没有可领套餐」而不是报错。
/// `billingError` / `marketingError` 各自记录一条链路的失败原因：一条挂了另一条
/// 仍可能给出套餐，两个字段并存才能解释「为什么这次看到 / 没看到某个活动」。
///
/// ── `activated` / `activationError` 的取值 ────────────────────
/// 它们回答「这次有没有补报激活事件」（资格的前置动作，见
/// `providers::zcode_intl::activation` 的模块头）：
///   · `null` —— 没报（探测到了套餐：不必报；接口未部署：报也无从解锁；
///     账号没有 `userId`：报不出去）。**也没出错**；
///   · `true` / `false` —— 报了 / 报失败（原因在第二个字段里）。
/// 前端不读它就什么也不影响（老界面照样工作）；只为把「为什么这次是空的」
/// 留一条可查的线索。
///
/// ── 一处**有副作用**的分支（别当成纯只读）────────────────────
/// **探测结果为空时**：先补报激活事件、再重探一次 —— 空列表可能只是资格没
/// 登记，而那是本家不跑官方客户端的必然结果（理由见上）。列表非空时不报。
pub async fn preview(state: &ServerState, account_id: &str) -> axum::response::Response {
    let target = match load_target(state, account_id) {
        Ok(target) => target,
        Err((status, message)) => return management_error(status, message),
    };
    let proxy = account_proxy(state, account_id);
    let discovery =
        claim::discover(&target.jwt, target.device_mid.as_deref(), proxy.as_ref()).await;
    // 五个字段：探测到的套餐、接口是否在线、这次有没有补报激活事件，以及两条
    // 发现链路各自的错误（`activated` / `activationError` 语义见 `report_activation`）。
    let (mut discovery, activated, activation_error) = match discovery {
        // 有套餐：不必补报激活，读写分开的既有口径不变。
        Ok(d) if !d.plans.is_empty() => (d, None, None),
        // ── 空列表：补报激活再探测一遍（本函数唯一一处会写上游的地方）──
        // 空列表**可能**只是资格没登记（见 `providers::zcode_intl::activation` 的模块头：
        // 资格由激活事件发放，而本家不跑官方客户端，那一步不会自动发生）。
        Ok(d) => {
            let (activated, activation_error) = report_activation(&target, proxy.as_ref()).await;
            match claim::discover(&target.jwt, target.device_mid.as_deref(), proxy.as_ref()).await {
                Ok(again) => {
                    if !again.plans.is_empty() {
                        logging::verbose(
                            "[Claim]",
                            &format!(
                                "ZCode {}账号「{}」补报激活事件后重探：{} 份可领套餐",
                                site::LABEL,
                                target.name,
                                again.plans.len()
                            ),
                        );
                    }
                    // 重探的错误覆盖首探的（它们描述同一件事的更新一次尝试）。
                    (again, activated, activation_error)
                }
                // 重探整体失败：不把首探那次「在线但空」降级成错误。保留首探的
                // 错误信息，只把重探失败记进日志（理由同旧的 preview handler）。
                Err(error) => {
                    logging::log(
                        "[Claim]",
                        &format!(
                            "ZCode {}账号「{}」补报激活后的重探失败：{}",
                            site::LABEL,
                            target.name,
                            error.message
                        ),
                    );
                    (d, activated, activation_error)
                }
            }
        }
        Err(error) => return management_error(error.status_code, error.message),
    };
    // 首探在线但空、重探也空时 `billing_error`/`marketing_error` 已在 discovery 里；
    // 若重探把错误清掉了（例如首探网络抖一下、重探成功），以重探为准。
    let deployed = discovery.deployed;
    let billing_error = discovery.billing_error.take();
    let marketing_error = discovery.marketing_error.take();
    let plans = std::mem::take(&mut discovery.plans);
    ok_json(json!({
        "plans": plans.iter().map(plan_to_json).collect::<Vec<Value>>(),
        "deployed": deployed,
        "activated": activated,
        "activationError": activation_error,
        "billingError": billing_error,
        "marketingError": marketing_error,
    }))
}

/// `POST /api/accounts/{id}/zcode-claim/captcha-config`：取阿里云风控配置。
///
/// 前端拿它去初始化滑块 SDK（`prefix` / `region` / `sceneId` 三样缺一不可）。
/// 与 AutoClaw OAuth 的 `/api/session/login/oauth/captcha-config` 是同一个位置
/// 的同一件事，只是来源不同 —— 那边从 AutoClaw 的登录接口取，这边从 ZCode
/// 的 `/api/v1/client/configs` 取（见 `claim::captcha_config`）。
///
/// ── 不缓存 ──────────────────────────────────────────────────
/// 领取是低频动作（一次领一次），不值得在这里维护带 TTL 的进程级缓存 ——
/// 参考实现在进程里缓存 60 秒，是因为它还要在转发热路径上反复取。
pub async fn captcha_config(state: &ServerState, account_id: &str) -> axum::response::Response {
    // 这一支**不要求账号有 jwt**：风控配置是「上游此刻要不要验证码」的公共
    // 信息，与哪个账号无关。提前报「缺 jwt」会让用户以为账号有问题，
    // 而真正的原因是他还没登录过。
    let record = match state.store().zcode_account_record(account_id) {
        Some(record) => record,
        None => return management_error(404, "找不到该 ZCode 国际版账号"),
    };
    if record.get("provider").and_then(Value::as_str) != Some(site::PROVIDER_ID) {
        return management_error(400, "该账号不是 ZCode 国际版账号");
    }
    let proxy = account_proxy(state, account_id);
    match claim::captcha_config(proxy.as_ref()).await {
        // `enabled: false` 或配置不全 → 前端不弹滑块（见 claim::captcha_config 的说明）
        Ok(None) => ok_json(json!({ "enabled": false })),
        Ok(Some(config)) => ok_json(json!({
            "enabled": config.enabled,
            "prefix": config.prefix,
            "sceneId": config.scene_id,
            "region": config.region,
            // 推理侧那一格单独给出去：它与 `enabled` 是两件事（后者管领取的滑块），
            // 界面/排障要能看出「上游此刻只免推理码」
            "skipModelRequest": config.skip_model_request,
        })),
        Err(error) => management_error(error.status_code, error.message),
    }
}

/// `POST /api/accounts/{id}/zcode-claim`：领取一个套餐。
///
/// 请求体：
/// ```json
/// { "planId": "...", "captchaVerifyParam": "...", "captchaRegion": "..." }
/// ```
/// `planId` 省略或为空时取**优先级最高**的那个可领套餐（与参考实现的
/// `claim.planId` 配置为空的语义一致）。因此前端可以「先探测、用户直接点
/// 领取」，也可以「探测后让用户选一个再领」。
///
/// ── 失败也返回 HTTP 200（业务结果不是 HTTP 错误）─────────────
/// 「已领过」「额度用尽」「验证码没过」都是**正常的业务结果**，前端要靠
/// `failure` 字段给不同提示。只有「请求本身没打成」（账号不存在、缺 jwt、
/// 网络故障）才用非 2xx。
pub async fn claim_plan(
    state: &ServerState,
    account_id: &str,
    body: &Bytes,
) -> axum::response::Response {
    let target = match load_target(state, account_id) {
        Ok(target) => target,
        Err((status, message)) => return management_error(status, message),
    };
    let payload = parse_body(body).ok().unwrap_or(Value::Null);
    let field = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let captcha_verify_param = field("captchaVerifyParam");
    // 空值**放行**（不再 400）：上游的风控配置可能是「此刻不要验证码」，
    // 那时前端不会弹滑块、也就没有参数可给 —— 拦在这里会让「不需要验证码」
    // 的那一刻反而领不了。有没有值交给上游判：要就回 3007（我们分类成
    // 「验证码校验未通过」），不要就放行。头部只在有值时添加，
    // 见 `claim::claim` 的那段注释（发空头会被当成无效验证串）。
    let captcha_region = {
        let value = field("captchaRegion");
        (!value.is_empty()).then_some(value)
    };

    let proxy = account_proxy(state, account_id);
    // ── 领取前补报激活事件（资格的前置动作，见 `report_activation`）──
    // 位置在这一步而不是 claim 调用之前：下面这段「没点名就先探测一次」也要
    // 受益（资格登记之后探测才看得见套餐）。失败不阻断 —— 如实进日志与响应。
    let (activated, activation_error) = report_activation(&target, proxy.as_ref()).await;
    let requested_plan_id = field("planId");
    // 目标套餐的营销 campaign id（供领取 settle 后回执）。客户端点名领取时不带
    // 这个字段，所以无论是否点名都探测一次：一来兜底挑优先级最高的套餐，二来
    // 拿到该套餐来源的活动 id。探测失败不阻断点名领取（领取本身才是资格判据）。
    let mut campaign_ids: Vec<String> = Vec::new();
    // 套餐展示名（broker 挂起时任务里要给界面看；点名却探测不到时退化成 id）
    let mut plan_name = String::new();
    let plan_id = if requested_plan_id.is_empty() {
        // 没点名就探测一次，取优先级最高的那个
        match claim::discover(&target.jwt, target.device_mid.as_deref(), proxy.as_ref()).await {
            Ok(discovery) => match claim::pick_target(&discovery.plans, "") {
                Some(plan) => {
                    campaign_ids = plan.marketing_campaign_ids.clone();
                    plan_name = plan.name.clone();
                    plan.plan_id.clone()
                }
                None => {
                    return ok_json(json!({
                        "ok": false,
                        "failure": "unavailable",
                        "message": if discovery.deployed { "当前没有可领取的套餐" }
                                   else { "活动尚未开始（上游接口未部署）" },
                        "activated": activated,
                        "activationError": activation_error,
                        "marketingError": discovery.marketing_error,
                    }))
                }
            },
            Err(error) => return management_error(error.status_code, error.message),
        }
    } else {
        // 点名领取：也做一次只取的发现，把 campaign id 捞出来用于回执；失败就
        // 跳过回执（套餐额度仍由 claim 决定），不让额外一趟拖累主流程。
        if let Ok(discovery) =
            claim::discover(&target.jwt, target.device_mid.as_deref(), proxy.as_ref()).await
        {
            if let Some(plan) = discovery
                .plans
                .iter()
                .find(|plan| plan.plan_id == requested_plan_id)
            {
                campaign_ids = plan.marketing_campaign_ids.clone();
                plan_name = plan.name.clone();
            }
        }
        requested_plan_id
    };

    // ── 不带验证码串 → 走 broker：挂起等界面把验证结果交回来 ────────
    // 带 `captchaVerifyParam` 的存量路**逐字不变**（前端先过码、再发领取）。
    // 不带时改走 broker：领取请求挂起，界面按 `pollMs` 心跳领走任务、在页面里跑
    // 官方 SDK、把结果交回来，领取才继续 —— 验证结果因此**只交给正在等它的那
    // 一次领取**（存量路里前端手里那枚 param 可以被拿去领别的套餐，而阿里云
    // proof 是一次一用的）。
    //
    // `Ok(None)` = 上游此刻不要验证码，照旧空着发（`claim::claim` 只在有值时
    // 加头）。`Err`（428：没可用界面 / 预算不足 / 超时）如实透出，客户端据此
    // 回落到存量路（先过码再提交）—— 两条并存。
    let (captcha_verify_param, captcha_region) = if !captcha_verify_param.is_empty() {
        (captcha_verify_param, captcha_region)
    } else {
        let name = if plan_name.is_empty() {
            plan_id.clone()
        } else {
            plan_name
        };
        match claim_verification::prepare(
            account_id,
            &plan_id,
            &name,
            proxy.as_ref(),
            Duration::from_secs(45),
        )
        .await
        {
            Ok(Some(verification)) => (verification.param, Some(verification.region)),
            Ok(None) => (String::new(), None),
            Err(error) => return management_error(error.status_code, error.message),
        }
    };

    let outcome = claim::claim(
        &target.jwt,
        &plan_id,
        &captcha_verify_param,
        captcha_region.as_deref(),
        target.device_mid.as_deref(),
        proxy.as_ref(),
    )
    .await;

    match outcome {
        Err(error) => management_error(error.status_code, error.message),
        Ok(ClaimOutcome::Claimed {
            plan_id,
            starts_at,
            ends_at,
        }) => {
            crate::server::logging::log(
                "[Claim]",
                &format!(
                    "✅ ZCode {}账号「{}」领取成功：{plan_id}",
                    site::LABEL,
                    target.name
                ),
            );
            let claimed_at = record_claim(state, account_id, &plan_id);
            // 领取成功：按来源活动逐个回执（失败只记日志，不改领取结果）
            let marketing_errors = claim::confirm_campaigns(
                &target.jwt,
                target.device_mid.as_deref(),
                proxy.as_ref(),
                &campaign_ids,
            )
            .await;
            for error in &marketing_errors {
                logging::log(
                    "[Claim]",
                    &format!("ZCode 营销回执未完成（套餐已领取）：{error}"),
                );
            }
            let marketing_error = marketing_errors.join("；");
            ok_json(json!({
                "ok": true,
                "planId": plan_id,
                "startsAt": starts_at,
                "endsAt": ends_at,
                "claimedAt": claimed_at,
                "activated": activated,
                "activationError": activation_error,
                "marketingError": if marketing_error.is_empty() { Value::Null } else { Value::String(marketing_error) },
            }))
        }
        Ok(ClaimOutcome::Failed {
            plan_id,
            failure,
            code,
            message,
            failure_ends_at,
        }) => {
            // 失败也如实记一行：这个功能的排障全在「为什么没领到」上，
            // 而 `failure` 的分类正是给人看的那一句话
            crate::server::logging::log(
                "[Claim]",
                &format!(
                    "ZCode {}账号「{}」领取失败：{}（{code}）—— {message}",
                    site::LABEL,
                    target.name,
                    failure.label()
                ),
            );
            // 「上游说已领过」也是「今天领到了」：落一次状态，界面从此显示
            // 「今日已领」而不是让用户反复点（见模块头）。其余失败不落 ——
            // 验证码没过、额度耗尽这些都不意味着这一期的套餐已经到手。
            let already_claimed = failure == ClaimFailure::AlreadyClaimed;
            let claimed_at = if already_claimed {
                record_claim(state, account_id, &plan_id)
            } else {
                0
            };
            // 上游口径：Claimed 与「已领过 1003」都算 settle，都要回执活动按钮；
            // 其余失败（验证码 / 额度 / 未登录）不回执。回执失败只记日志。
            let marketing_errors = if already_claimed {
                claim::confirm_campaigns(
                    &target.jwt,
                    target.device_mid.as_deref(),
                    proxy.as_ref(),
                    &campaign_ids,
                )
                .await
            } else {
                Vec::new()
            };
            for error in &marketing_errors {
                logging::log(
                    "[Claim]",
                    &format!("ZCode 营销回执未完成（套餐已领取）：{error}"),
                );
            }
            let marketing_error = marketing_errors.join("；");
            ok_json(json!({
                "ok": false,
                "planId": plan_id,
                "failure": failure_key(failure),
                "failureLabel": failure.label(),
                "code": code,
                "message": message,
                "failureEndsAt": failure_ends_at,
                "claimedAt": claimed_at,
                "activated": activated,
                "activationError": activation_error,
                "marketingError": if marketing_error.is_empty() { Value::Null } else { Value::String(marketing_error) },
            }))
        }
    }
}

/// 落一次领取状态，返回落库的时刻（毫秒；0 = 没落成，界面按「未领取」处理）。
///
/// 写盘失败只记日志、不改领取结果：额度在上游已经到账，因为一次落盘失败把
/// 成功的领取报成失败是本末倒置（与 `billing::checkin::run_checkin` 同一口径）。
fn record_claim(state: &ServerState, account_id: &str, plan_id: &str) -> i64 {
    let at = crate::server::logging::now_ms();
    if state.store().mark_zcode_claim(account_id, plan_id, at) {
        at
    } else {
        crate::server::logging::verbose(
            "[Claim]",
            &format!("账号 {account_id} 的领取时间未能落盘（账号可能已被删除）"),
        );
        0
    }
}

/// 一条可领套餐 → 前端 JSON（字段名与后端结构体同名，便于对照）
fn plan_to_json(plan: &claim::ClaimablePlan) -> Value {
    json!({
        "planId": plan.plan_id,
        "name": plan.name,
        "description": plan.description,
        "priority": plan.priority,
        "startsAt": plan.starts_at,
        "endsAt": plan.ends_at,
        // 来源活动 id 非空 = 这份套餐（也）由 marketing/touch 下发；界面据此
        // 标注「活动福利」来源，排障时也能看出双链路是否都给出了同一份套餐。
        "marketingCampaignIds": plan.marketing_campaign_ids,
        "entitlements": plan
            .entitlements
            .iter()
            .map(|item| json!({
                "showName": item.show_name,
                "unitType": item.unit_type,
                "grantUnits": item.grant_units,
                "period": item.period,
                "effectiveAt": item.effective_at,
            }))
            .collect::<Vec<Value>>(),
    })
}

/// 失败语义 → 前端用的稳定字符串（前端按它选文案，不按中文 label 匹配）
///
/// 与参考实现的 `ClaimFailureKind` 逐字同名：那套名字已经是这条链路的事实
/// 标准，前端将来要对齐别的实现时不用做一层翻译。
fn failure_key(failure: ClaimFailure) -> &'static str {
    match failure {
        ClaimFailure::NotFound => "not_found",
        ClaimFailure::Unavailable => "unavailable",
        ClaimFailure::AlreadyClaimed => "already_claimed",
        ClaimFailure::Ineligible => "ineligible",
        ClaimFailure::QuotaExhausted => "quota_exhausted",
        ClaimFailure::InvalidRequest => "invalid_request",
        ClaimFailure::Captcha => "captcha",
        ClaimFailure::LoginRequired => "login_required",
        ClaimFailure::HttpError => "http_error",
        ClaimFailure::Unknown => "unknown",
    }
}
