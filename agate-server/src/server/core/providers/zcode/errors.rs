//! ZCode 上游的**业务码表**与错误分类（对齐上游 3.6.2 的 `errors.rs`）。
//!
//! ── 为什么单独成模块 ────────────────────────────────────────
//! 适配器原先把「读业务码 → 判风控 → 选分类」三件事都写在 `classify_error`
//! 里，码表只有 3001 / 3007 / 3012 / 1005 那几档。上游 3.6.2 的码表已经长到
//! 十几个，且**每一档的处置不同**（有的该冷却换号、有的该原样透传、有的必须
//! 明确说「不是额度用完」）。继续塞在适配器里，分类动作与文案会缠在一起。
//!
//! 本模块只回答三件事，且每件都是纯函数：
//!   1. 上游业务码是多少（取值链见 [`upstream_code`]）；
//!   2. 这条响应属于哪一类（[`classify`] → `UpstreamErrorClass`）；
//!   3. 重置时刻是多少（[`reset_at`]，含从中文文案里解析那一档）。
//!
//! ── 风控优先（3012 不是额度不足）─────────────────────────────
//! 上游把「身份块不被接受」与「额度用完」用不同的码表达，但它们可能落在同一个
//! HTTP 状态上（3012 常与 405 一起回）。判错方向的代价不对称：把风控当限额会
//! 让账号被无谓冷却、把额度充足的家剔出选路；把限额当风控则只是多试一次。
//! 因此风控判定**先于**限额与凭证（上游同一处顺序）。
//!
//! ── 「版本被拒」这一档（上游 3.6.1 新增）──────────────────────
//! 上游抬客户端版本门槛时的表现**不是报错**，而是 `200` + `code: 0` + 空 `message`
//! + 响应体里没有任何业务字段。旧实现会把它当成「上游没给内容」，用户看到的是
//! 一句无意义的通用错误。判据见 [`version_refused`]：必须是 2xx 且 `code == 0`
//! 且 message 为空且八个业务字段一个都不在 —— 少一条都会把正常响应误判成被拒。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic，取值一律走 Option 链。

use chrono::TimeZone;
use serde_json::Value;

use super::super::adapter::UpstreamErrorClass;

/// 上游业务码的取值链（上游 3.6.2 逐字）。
///
/// 顶层与 `error` 下各认三种写法（`upstreamCode` / `upstream_code` / `code`）：
/// 上游在不同接口与版本里换过位置，只认一种会静默读到 `None` —— 那时整张码表
/// 都不会命中，错误退化成「上游错误」。
///
/// `integer` 兼容数字与字符串两种形态（上游有的接口把码写成字符串）。
pub(super) fn upstream_code(body: &Value) -> Option<i64> {
    [
        body.get("upstreamCode"),
        body.get("upstream_code"),
        body.get("code"),
        body.pointer("/error/upstreamCode"),
        body.pointer("/error/upstream_code"),
        body.pointer("/error/code"),
    ]
    .into_iter()
    .flatten()
    .find_map(integer)
}

/// 一个可能是数字或字符串的字段 → `i64`（字符串按十进制解析，失败给 None）
fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
}

/// 上游原文（`message` / `msg`，顶层与 `error` 下都认；整份是字符串时取它自己）
pub(super) fn message(body: &Value) -> String {
    let top = text(body, &["message", "msg"]);
    if !top.is_empty() {
        return top;
    }
    let nested = text(&body["error"], &["message", "msg"]);
    if !nested.is_empty() {
        return nested;
    }
    body.as_str().unwrap_or("").trim().to_string()
}

/// 从一个对象里按候选键取第一个非空字符串
fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

/// 上游**风控拒绝**（3012）。
///
/// 业务码命中即算；没有业务码时只有**上游明确的风控原文**才能补判 ——
/// 普通的 403 / 405 不能等同于账号受限（那是「这次请求被拒」，原因可能与账号无关）。
pub(super) fn is_risk_rejection(status: u16, body: &Value) -> bool {
    match upstream_code(body) {
        Some(code) => code == 3012,
        None => {
            matches!(status, 403 | 405)
                && message(body)
                    .to_ascii_lowercase()
                    .contains("request has been blocked due to unusual activity")
        }
    }
}

/// 上游**要求人机验证**（3007）—— 与风控一样不能当额度用完。
pub(super) fn is_captcha_challenge(body: &Value) -> bool {
    upstream_code(body) == Some(3007)
}

/// 上游说「并发/繁忙」的那几档（1302 / 1305 / 3008 / 3009 / 3010）。
///
/// 它们是**临时**状态而不是额度耗尽：上游此时并没有扣额度，把它们归到 `QuotaLimited`
/// 会让账号被冷却、用户看到「额度用完」。因此这一组按 `Fatal` + 429 透出，
/// 文案里明确写「不是额度用完」。
fn is_temporary(body: &Value) -> bool {
    matches!(upstream_code(body), Some(1302 | 1305 | 3008 | 3009 | 3010))
}

/// 上游说「套餐/权限受限」的那几档（1309 / 1311 / 1313 / 1314 / 1315）。
///
/// 同样是 429，但语义是「这个账号用不了这个模型」而不是「额度花完了」。
fn is_plan_restricted(body: &Value) -> bool {
    matches!(upstream_code(body), Some(1309 | 1311 | 1313 | 1314 | 1315))
}

/// 上游说「额度真的用完」的那几档（1005 / 1113 / 1308 / 1310）。
fn is_quota_exhausted(body: &Value) -> bool {
    matches!(upstream_code(body), Some(1005 | 1113 | 1308 | 1310))
}

/// 内容策略拦截（1301 / `content_filter` / 三条上游原文）。
fn is_content_blocked(body: &Value) -> bool {
    if body["code"] == "content_filter" || upstream_code(body) == Some(1301) {
        return true;
    }
    let lower = message(body).to_ascii_lowercase();
    [
        "blocked by security policy",
        "unapproved channel",
        "illegal api invocation",
    ]
    .iter()
    .any(|pattern| lower.contains(*pattern))
}

/// 「版本被拒」：2xx + `code == 0` + 空 message + 八个业务字段一个都不在。
///
/// 判据必须**全中**，少一条都会把正常响应误判成被拒（那是把一次成功的回复
/// 变成一条 400）。反过来漏判的代价只是用户看到一句通用错误 —— 方向不对称，
/// 因此从严。
pub(super) fn version_refused(status: u16, body: &Value) -> bool {
    if !(200..300).contains(&status) {
        return false;
    }
    let Some(map) = body.as_object() else {
        return false;
    };
    if body["success"] == false || upstream_code(body) != Some(0) || !message(body).is_empty() {
        return false;
    }
    ![
        "data",
        "error",
        "content",
        "choices",
        "result",
        "usage",
        "parts",
        "candidates",
    ]
    .iter()
    .any(|key| map.get(*key).is_some_and(|value| !value.is_null()))
}

/// 「版本被拒」那句可执行的提示（带当前用的版本号，让用户知道该往哪调）
pub(super) fn version_refused_message(version: Option<&str>) -> String {
    match version.map(str::trim).filter(|value| !value.is_empty()) {
        Some(version) => format!(
            "ZCode 上游返回空响应（200 code=0），当前请求的客户端版本（{version}）可能已不被上游接受；\
             请在设置里把「ZCode 客户端版本号」改成上游当前要求的版本后重试"
        ),
        None => "ZCode 上游返回空响应（200 code=0），当前请求的客户端版本可能已不被上游接受；\
                 请在设置里把「ZCode 客户端版本号」改成上游当前要求的版本后重试"
            .to_string(),
    }
}

/// 上游给的**重置时刻**（毫秒时间戳）。
///
/// 两条来路：
///   1. 显式字段（`resetAt` / `reset_at` / `error.resetAt`）：上游给秒就乘 1000，
///      且必须是**未来**且能落成合法时刻（上游偶尔给 0 或一个离谱的值）；
///   2. 从文案里解析：只有 1308 / 1310（窗口/周期额度用尽）才试，且文案里必须
///      含「重置」或 `reset` —— 那两档的上游原文带 `YYYY-MM-DD HH:MM:SS`
///      （东八区），解析出来才能给用户一个准确的恢复时间。
pub(super) fn reset_at(body: &Value) -> Option<i64> {
    let now = crate::server::logging::now_ms();
    let explicit = [
        body.get("resetAt"),
        body.get("reset_at"),
        body.pointer("/error/resetAt"),
    ]
    .into_iter()
    .flatten()
    .find_map(integer)
    .and_then(|at| {
        if at > 0 && at < 100_000_000_000 {
            at.checked_mul(1000)
        } else {
            Some(at)
        }
    });
    if let Some(at) = explicit.filter(|at| {
        *at > now
            && *at <= (1_i64 << 53) - 1
            && chrono::DateTime::from_timestamp_millis(*at).is_some()
    }) {
        return Some(at);
    }
    if !matches!(upstream_code(body), Some(1308 | 1310)) {
        return None;
    }
    let raw = message(body);
    if !raw.contains("重置") && !raw.to_ascii_lowercase().contains("reset") {
        return None;
    }
    let zone = chrono::FixedOffset::east_opt(8 * 3600)?;
    let bytes = raw.as_bytes();
    // ── 为什么不能裸用 `windows(19)` ────────────────────────────
    // 滑动窗口会切出**被截断**的时间戳：`" 2099-01-02 03:04:0"`（前面多一个空格、
    // 秒只剩一位）同样能被 chrono 解析成 03:04:00，而它排在完整窗口**前面**，
    // 于是「取第一个」拿到的是早 5 秒的错值。因此这里要求窗口**首尾都是数字**、
    // 且紧接着的下一个字节**不是**数字 —— 只有完整的 `YYYY-MM-DD HH:MM:SS` 才算。
    (0..=bytes.len().saturating_sub(19))
        .filter(|start| {
            let window = &bytes[*start..*start + 19];
            let head_is_digit = window.first().is_some_and(u8::is_ascii_digit);
            let tail_is_digit = window.last().is_some_and(u8::is_ascii_digit);
            let next_is_digit = bytes
                .get(*start + 19)
                .is_some_and(|byte| byte.is_ascii_digit());
            head_is_digit && tail_is_digit && !next_is_digit
        })
        .filter_map(|start| std::str::from_utf8(&bytes[start..start + 19]).ok())
        .filter_map(|text| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
                .ok()
                .or_else(|| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok())
        })
        .filter_map(|time| {
            zone.from_local_datetime(&time)
                .single()
                .map(|time| time.timestamp_millis())
        })
        .find(|at| *at > now)
}

/// 上游风控拒绝（3012）的文案：**带上当前请求的客户端版本号**（上游 0.1.8 新增），
/// 提示用户去检查版本设置 —— 3012 最常见的成因就是客户端版本被拒。
pub(super) fn risk_message(version: Option<&str>) -> String {
    match version.map(str::trim).filter(|value| !value.is_empty()) {
        Some(version) => format!(
            "ZCode 上游风控拒绝（3012，当前客户端版本 {version}），不是额度耗尽；已停止本次重试，请检查版本设置是否与最新官方客户端一致或到官方客户端核对"
        ),
        None => "ZCode 上游风控拒绝（3012），不是额度耗尽；已停止本次重试，请检查版本设置是否与最新官方客户端一致或到官方客户端核对".to_string(),
    }
}

/// 上游错误 → 本项目的分类（`UpstreamErrorClass`）。
///
/// 处置顺序（与上游 3.6.2 同序，改之前先读）：
///   1. 风控 3012 → `Fatal`（停止重试；**不**冷却账号额度，那不是额度问题）
///   2. 人机验证 3007 → `Fatal` + 428（要用户去界面上过码，不是账号失效）
///   3. 401 / 1000~1004 → `TokenExpired`（重新登录）
///   4. 参数错误 3001 → `Fatal`
///   5. 内容策略 → `ContentBlocked`（换中性提示词重试，不罚账号）
///   6. 并发/繁忙 → `Fatal` + 429（**不**标记额度用完）
///   7. 套餐/权限受限 → `Fatal` + 429（同上）
///   8. 额度真的用完 → `QuotaLimited` + 429 + `reset_at`
///   9. 裸 429（没有明确业务码）→ `Fatal` + 429（不猜成额度用完）
///   10. 版本被拒 → `Fatal` + 400
///   11. 其余 → `Fatal`
///
/// `version` 是当前请求用的客户端版本号，只在「版本被拒」那一档进文案。
pub(super) fn classify(status: u16, body: &Value, version: Option<&str>) -> UpstreamErrorClass {
    let code = upstream_code(body);
    let raw = message(body);
    // 被响应头检查拒掉的 2xx JSON 必须产生失败状态（上游成功状态不能透给客户端）
    let failed = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let fatal = |status: u16, message: String| UpstreamErrorClass::Fatal {
        status,
        message,
        upstream_code: code,
    };

    if is_risk_rejection(status, body) {
        return fatal(failed, risk_message(version).to_string());
    }
    if is_captcha_challenge(body) {
        return fatal(
            if status == 429 || status < 400 {
                428
            } else {
                failed
            },
            "ZCode 上游要求新的官方人机验证（3007）；这不是账号失效或额度不足，\
             请在打开着的界面里完成验证后重试"
                .to_string(),
        );
    }
    if status == 401 || matches!(code, Some(401 | 1000 | 1001 | 1002 | 1003 | 1004)) {
        return UpstreamErrorClass::TokenExpired {
            message: format!(
                "ZCode 当前套餐通道的凭据已被拒绝：{raw}（请在「账号」页重新登录该账号）"
            ),
        };
    }
    if code == Some(3001) {
        return fatal(
            failed,
            "ZCode 上游参数校验失败（3001），请核对设备标识与请求格式；常见成因是设备标识缺失"
                .to_string(),
        );
    }
    if is_content_blocked(body) {
        return UpstreamErrorClass::ContentBlocked {
            status: failed,
            message: format!("ZCode 上游内容策略拒绝：{raw}"),
            upstream_code: code,
        };
    }
    if is_temporary(body) {
        return fatal(429, temporary_message(code).to_string());
    }
    if is_plan_restricted(body) {
        return fatal(429, plan_restricted_message(code).to_string());
    }
    if is_quota_exhausted(body) {
        return UpstreamErrorClass::QuotaLimited {
            reset_at: reset_at(body),
            message: quota_message(code, &raw),
            upstream_code: code,
            status: 429,
        };
    }
    if status == 429 {
        return fatal(
            429,
            "ZCode 上游返回 429，但没有明确的额度耗尽业务码；未把账号标记为额度用完，请核对上游限制原因".to_string(),
        );
    }
    if version_refused(status, body) {
        return fatal(400, version_refused_message(version));
    }
    fatal(failed, format!("ZCode 上游请求未成功：{raw}"))
}

/// 并发/繁忙那几档的文案（每档都明确「不是额度用完」）
fn temporary_message(code: Option<i64>) -> &'static str {
    match code {
        Some(3008) => "ZCode 账号当前并发请求已满（3008），请等待正在运行的请求结束；不是额度用完",
        Some(3009) => "ZCode 当前模型并发请求已满（3009），请等待正在运行的请求结束；不是额度用完",
        Some(3010) => "ZCode 套餐池当前请求暂时繁忙（3010），请稍后重试；未判定额度用完",
        Some(1302) => "ZCode 账号触发短期速率限制（1302），请降低并发或请求频率；不是套餐额度用完",
        _ => "ZCode 上游模型暂时繁忙（1305），请稍后重试；不是账号额度用完",
    }
}

/// 套餐/权限受限那几档的文案
fn plan_restricted_message(code: Option<i64>) -> &'static str {
    match code {
        Some(1309) => "ZCode 编码套餐已到期（1309），请在官方页面核对订阅；未自动切换或购买套餐",
        Some(1311) => "ZCode 当前订阅未开放所选模型权限（1311），不是余额不足",
        Some(1313) => "ZCode 上游公平使用策略限制（1313），请到官方页面核对；已停止重复请求",
        Some(1314) => "ZCode 企业套餐已失效（1314），请联系企业管理员",
        _ => "ZCode 当前套餐无所选模型的使用权限（1315），请核对订阅与模型",
    }
}

/// 额度真的用完那几档的文案。
///
/// `1005` 有一档特殊：上游在响应里带了 `providerCode` / `code` 说明「哪个池子
/// 不可用」（`zcode_start_plan_unavailable` 等）时，**原样透出上游原文** ——
/// 那种情况下上游自己已经说清了原因，我们再套一层通用文案只会把它盖掉。
fn quota_message(code: Option<i64>, raw: &str) -> String {
    if code == Some(1005) && diagnosed(raw) {
        return raw.to_string();
    }
    let hint = match code {
        Some(1005) => "ZCode 套餐池当前模型没有可用额度（1005）：套餐可能未生效、已到期或模型额度已用完；未切换到付费通道",
        Some(1113) => "ZCode 当前通道没有可用余额或资源包（1113），请核对套餐通道、密钥及有效期；未自动切换或充值",
        Some(1308) => "ZCode 编码套餐当前使用窗口已达到上限（1308），请等待官方重置时间",
        _ => "ZCode 编码套餐每周或每月额度已达到上限（1310），请等待官方重置时间",
    };
    // 上游原文一律带在后面（上游 3.6.2 的国内版只给固定文案、不带原文，
    // 这里刻意不同）：`provider_loop` 的用例钉住「上游原文要透出」，
    // 而原文常常比我们的通用文案更具体（"exceed quota limit" / 带 logid）。
    if raw.trim().is_empty() {
        hint.to_string()
    } else {
        format!("{hint}（上游原文：{raw}）")
    }
}

/// 上游是否已经说清了「哪个池子不可用」（那几档用原文，不套通用文案）
fn diagnosed(raw: &str) -> bool {
    [
        "zcode_start_plan_unavailable",
        "zcode_start_plan_pending",
        "zcode_start_model_unavailable",
        "zcode_start_model_exhausted",
    ]
    .iter()
    .any(|marker| raw.contains(*marker))
}

#[cfg(test)]
mod vectors {
    //! 码表的判据，钉在**每一档的处置**上（不是钉文案）。
    //!
    //! 这里最要紧的两条是「不误判」：3012 风控绝不能落进 `QuotaLimited`（那会让
    //! 额度充足的家被冷却），并发/繁忙那几档也不能（那会让用户看到「额度用完」
    //! 而实际一分没扣）。

    use serde_json::json;

    use super::*;

    fn kind(class: &UpstreamErrorClass) -> &'static str {
        match class {
            UpstreamErrorClass::QuotaLimited { .. } => "quota",
            UpstreamErrorClass::TokenExpired { .. } => "token",
            UpstreamErrorClass::ContentBlocked { .. } => "content",
            UpstreamErrorClass::Fatal { .. } => "fatal",
        }
    }

    #[test]
    fn risk_rejection_is_fatal_not_quota() {
        let class = classify(
            405,
            &json!({"code": 3012, "msg": "request has been blocked"}),
            None,
        );
        assert_eq!("fatal", kind(&class), "风控不是额度用完，账号不该被冷却");
        // 没有业务码时只认上游明确的风控原文
        let vague = classify(405, &json!({"msg": "method not allowed"}), None);
        assert_eq!("fatal", kind(&vague), "普通 405 不能等同于账号受限");
        let explicit = classify(
            403,
            &json!({"msg": "Request has been blocked due to unusual activity"}),
            None,
        );
        assert_eq!("fatal", kind(&explicit));
        assert!(
            is_risk_rejection(
                403,
                &json!({"msg": "Request has been blocked due to unusual activity"})
            ),
            "上游原文命中即算风控"
        );
    }

    #[test]
    fn captcha_challenge_is_428_and_not_token_expiry() {
        // 3007 的状态码规则（上游 3.6.2 逐字）：上游自己回 429 或 2xx 时翻成 428
        // （要用户去界面过码，比 429/200 更贴近语义），其余原样透出。
        for upstream_status in [429u16, 200] {
            match classify(
                upstream_status,
                &json!({"code": 3007, "msg": "captcha verify failed"}),
                None,
            ) {
                UpstreamErrorClass::Fatal { status, .. } => {
                    assert_eq!(428, status, "上游 {upstream_status} 时翻成 428")
                }
                other => panic!("3007 应为 Fatal，实际 {}", kind(&other)),
            }
        }
        // 上游已经给了 4xx 就别改写它（那是上游自己的判据）
        match classify(
            400,
            &json!({"code": 3007, "msg": "captcha verify failed"}),
            None,
        ) {
            UpstreamErrorClass::Fatal { status, .. } => assert_eq!(400, status),
            other => panic!("3007 应为 Fatal，实际 {}", kind(&other)),
        }
        // 且绝不是 TokenExpired（那会让用户白重新登录一次）
        assert!(!matches!(
            classify(400, &json!({"code": 3007}), None),
            UpstreamErrorClass::TokenExpired { .. }
        ));
    }

    #[test]
    fn credential_codes_are_token_expired() {
        for code in [1000, 1001, 1002, 1003, 1004] {
            assert_eq!(
                "token",
                kind(&classify(200, &json!({"code": code}), None)),
                "{code} 是凭据被拒，该让用户重新登录"
            );
        }
        assert_eq!("token", kind(&classify(401, &json!({}), None)));
    }

    #[test]
    fn concurrency_and_busy_never_look_like_exhausted_quota() {
        for code in [1302, 1305, 3008, 3009, 3010] {
            let class = classify(429, &json!({"code": code}), None);
            assert_eq!("fatal", kind(&class), "{code} 不是额度用完，不能冷却账号");
        }
        // 套餐/权限受限同理
        for code in [1309, 1311, 1313, 1314, 1315] {
            assert_eq!("fatal", kind(&classify(429, &json!({"code": code}), None)));
        }
    }

    #[test]
    fn real_quota_codes_carry_the_reset_time() {
        for code in [1005, 1113, 1308, 1310] {
            assert_eq!(
                "quota",
                kind(&classify(429, &json!({"code": code}), None)),
                "{code} 才是额度真的用完"
            );
        }
        let class = classify(
            429,
            &json!({"code": 1308, "resetAt": 4_000_000_000i64}),
            None,
        );
        match class {
            UpstreamErrorClass::QuotaLimited { reset_at, .. } => {
                assert_eq!(Some(4_000_000_000_000), reset_at, "秒要换算成毫秒")
            }
            other => panic!("应为 QuotaLimited，实际 {}", kind(&other)),
        }
    }

    #[test]
    fn a_bare_429_without_a_business_code_is_not_quota() {
        assert_eq!(
            "fatal",
            kind(&classify(429, &json!({"msg": "too many requests"}), None)),
            "没有明确业务码的 429 不能猜成额度用完"
        );
    }

    #[test]
    fn version_refusal_needs_every_condition() {
        let empty = json!({"code": 0, "msg": ""});
        assert!(version_refused(200, &empty), "这正是上游抬门槛时的形状");
        // 少一条都不算（否则会把一次正常回复判成被拒）
        assert!(!version_refused(200, &json!({"code": 0, "msg": "ok"})));
        assert!(!version_refused(200, &json!({"code": 0, "data": {}})));
        assert!(!version_refused(200, &json!({"code": 0, "choices": []})));
        assert!(!version_refused(404, &empty));
        let class = classify(200, &empty, Some("4.0.0"));
        match class {
            UpstreamErrorClass::Fatal {
                status, message, ..
            } => {
                assert_eq!(400, status);
                assert!(message.contains("4.0.0"), "文案要带上当前版本号：{message}");
            }
            other => panic!("应为 Fatal，实际 {}", kind(&other)),
        }
    }

    #[test]
    fn content_policy_keeps_the_shared_classification() {
        assert_eq!(
            "content",
            kind(&classify(400, &json!({"code": 1301}), None)),
            "内容拦截不罚账号，走共用的 ContentBlocked"
        );
        assert_eq!(
            "content",
            kind(&classify(
                400,
                &json!({"msg": "blocked by security policy"}),
                None
            ))
        );
    }

    #[test]
    fn the_reset_time_can_be_read_out_of_the_upstream_wording() {
        // 1308/1310 的上游原文带东八区时刻，没有显式字段时从文案里解析
        let body = json!({"code": 1308, "msg": "当前窗口已用完，重置时间 2099-01-02 03:04:05"});
        let at = reset_at(&body).expect("文案里有重置时刻");
        let expected = chrono::FixedOffset::east_opt(8 * 3600)
            .and_then(|zone| {
                chrono::NaiveDateTime::parse_from_str("2099-01-02 03:04:05", "%Y-%m-%d %H:%M:%S")
                    .ok()
                    .and_then(|time| zone.from_local_datetime(&time).single())
            })
            .map(|time| time.timestamp_millis())
            .expect("测试自身的时间换算");
        assert_eq!(expected, at);
        // 不含「重置 / reset」的文案不解析（避免把别的时刻当成恢复时间）
        assert!(reset_at(&json!({"code": 1308, "msg": "2099-01-02 03:04:05"})).is_none());
        // 别的码不解析
        assert!(reset_at(&json!({"code": 1005, "msg": "重置时间 2099-01-02 03:04:05"})).is_none());
    }
}
