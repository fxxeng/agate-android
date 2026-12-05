//! ZCode 领取验证 broker 的**界面侧**端点：
//! `GET /api/zcode/claim-verification`、
//! `POST /api/zcode/claim-verification/poll`、
//! `POST /api/zcode/claim-verification/complete`。
//!
//! ── 谁在用 ──────────────────────────────────────────────────
//! 打开着的管理面板（WebView）里的验证器：它按 `pollMs` 心跳领任务、在页面里
//! 跑官方阿里云 SDK、把结果交回来。**领取侧**（`api::zcode_claim` /
//! `api::zcode_claim_intl`）挂起等待时登记的任务就在
//! `core::providers::zcode::claim_verification`（及 `zcode_intl` 的同名模块）
//! 各自的两张表里，本模块只是那三个函数的 HTTP 外壳 + **按 provider 分派**。
//!
//! ── 2026-12 分叉：两家各有一份 broker ────────────────────────
//! 领取链分叉后，`prepare` 是两家的 `claim_verification::prepare`，登记的任务
//! 落在各自模块的静态表里 —— 因此 `poll` / `complete` 必须先知道是哪一家。
//! 判据是界面**自己声明**的 `provider`（与任务里的 `provider` 同一个字段）：
//!   · 给了 → 只进那一家；
//!   · 没给（不限范围的界面）→ 两家都登记，取**有任务**的那一家的回执，
//!     都没有就回国内版的空回执。
//! 「两家都登记」是必要的：不限范围的界面的语义就是「任何任务都接」，而两家的
//! 任务表是两份；只登记一家会让它漏掉另一家正在等的领取。
//!
//! ── 与 `api::zcode_captcha`（令牌池）不是一回事 ───────────────
//! 那条是**推理请求**要用的令牌池：界面预先铸好一堆推过来，转发层按请求取用，
//! 与「哪一次领取」无关。本模块是**领取**的一次性验证：一次任务只交给领走它的
//! 那个界面，结果只交给正在等它的那一次领取（判据见 broker 模块头）。
//! 两条并存、互不替代 —— 别把这里的 `poll` 当成「去池里拿令牌」。
//!
//! ── 三条端点都不打上游、不读账号凭证 ─────────────────────────
//! 它们只在本机两张表之间倒手（broker 模块头的原话），因此可以按 `pollMs`
//! 频繁调。也正因如此，**不得**在这里顺手加任何上游调用：那会让一次心跳变成
//! 一次上游往返。
//!
//! ── 鉴权 ────────────────────────────────────────────────────
//! 三条都挂 `protected`：它们会**交出任务**（含 accountId / planId）并**接受
//! 回传的验证凭据**，等于领取链路的门禁。免鉴权会让任何能连到本机端口的人替
//! 用户完成领取。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use axum::body::Bytes;
use axum::response::Response;
use serde_json::Value;

use crate::server::core::providers::{zcode, zcode_intl};
use crate::server::errors::management_error;
use crate::server::http::{ok_json, parse_body};

/// `GET /api/zcode/claim-verification` —— broker 的能力声明。
///
/// 界面用它决定「要不要起验证器」：`supported` 之外的字段是协议版本与范围口径
/// （`accountScoped`），见 broker 的 `capabilities`。两家逐字相同，读国内版那份。
pub async fn get_capabilities() -> Response {
    ok_json(zcode::claim_verification::capabilities())
}

/// 界面声明的 `provider` 是不是国际版（认不出的 id 一律 `None`，不猜）。
fn intl_scope(payload: &Value) -> Option<bool> {
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    if provider == zcode_intl::site::PROVIDER_ID {
        Some(true)
    } else if provider == zcode::site::PROVIDER_ID {
        Some(false)
    } else {
        None
    }
}

/// `POST /api/zcode/claim-verification/poll` —— 界面心跳 + 领任务。
///
/// body `{clientId, ready, provider?, accountId?, …}`。
///
/// broker 报的错一律 400：它们全是「这条心跳不合法」（标识缺失、范围半声明、
/// 界面太多），不是服务故障 —— 界面据此应当修正自己的请求而不是退避重试。
pub async fn poll(body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return management_error(400, error.message),
    };
    match intl_scope(&payload) {
        Some(true) => reply(zcode_intl::claim_verification::poll(&payload)),
        Some(false) => reply(zcode::claim_verification::poll(&payload)),
        // 没声明 provider：两家都登记（不限范围的界面「任何任务都接」），取有
        // 任务的那一家；都没有就回国内版的空回执。
        None => {
            let intl = zcode_intl::claim_verification::poll(&payload);
            let cn = zcode::claim_verification::poll(&payload);
            // 任一家有任务就回它；都没有就回国内版的空回执；两家都报错才报
            // （一家报错、另一家正常时不报 —— 那条心跳本身是合法的）
            match (intl, cn) {
                (Ok(reply), _) if reply["active"] == true => ok_json(reply),
                (_, Ok(reply)) if reply["active"] == true => ok_json(reply),
                (Ok(reply), _) => ok_json(reply),
                (_, Ok(reply)) => ok_json(reply),
                (Err(message), Err(_)) => management_error(400, message),
            }
        }
    }
}

/// `POST /api/zcode/claim-verification/complete` —— 界面回传验证结果。
///
/// body `{requestId, clientId, accountId, planId, provider?, status, param?, message?}`。
///
/// 注意 `accepted: false` + `reason: "expired"` 是**成功响应**（任务已过期或
/// 已被摘掉，界面无需重试），不是错误 —— 过期回传不该让界面以为网络坏了。
///
/// 没声明 `provider` 时**两家都试**：任务 id 在两家各自唯一，而每一家都会逐字段
/// 比对（clientId / accountId / planId / provider），因此试错的那一家只会回
/// `expired` 或「不匹配」，不会把结果交给错误的领取。
pub async fn complete(body: Bytes) -> Response {
    let payload = match parse_body(&body) {
        Ok(value) => value,
        Err(error) => return management_error(400, error.message),
    };
    match intl_scope(&payload) {
        Some(true) => reply(zcode_intl::claim_verification::complete(&payload)),
        Some(false) => reply(zcode::claim_verification::complete(&payload)),
        None => {
            let intl = zcode_intl::claim_verification::complete(&payload);
            let cn = zcode::claim_verification::complete(&payload);
            match (intl, cn) {
                // 任一家真的收下了，就回它
                (Ok(reply), _) if reply["accepted"] == true => ok_json(reply),
                (_, Ok(reply)) if reply["accepted"] == true => ok_json(reply),
                // 两家都没收下：优先回「不匹配」那句（那是界面的真问题），
                // 否则回国内版的 expired
                (_, Err(message)) => management_error(400, message),
                (Err(message), _) => management_error(400, message),
                (Ok(reply), _) => ok_json(reply),
            }
        }
    }
}

fn reply(result: Result<Value, String>) -> Response {
    match result {
        Ok(value) => ok_json(value),
        Err(message) => management_error(400, message),
    }
}
