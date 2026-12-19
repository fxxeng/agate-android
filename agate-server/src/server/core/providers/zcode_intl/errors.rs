//! ZCode **国际版**上游的业务码表与错误分类（对齐上游 3.6.2 的
//! `wasm/zcode-intl/src/errors.rs`）。
//!
//! ── 为什么这一份与 `zcode::errors` 不同（不是抄漏了）────────────
//! 上游两套包各有一份 `errors.rs`，去格式化后语义差异 151 行（291 行 vs
//! 197 行）—— **国际版根本没有国内版那套码表**。两处最要紧的差别直接改行为：
//!
//!   1. **3008 / 3009（并发已满）与 1302（短期速率）**：国内版归 `Fatal` + 429
//!      （明确说「不是额度用完」，因此**不**进 429 顺延池、不换号）；国际版归
//!      **`QuotaLimited` + 429** —— 上游 intl 就是这么分的，照抄它才与官方客户端
//!      的换号行为一致。共用一份码表会让国际版的并发满被当成「这家坏了」。
//!   2. **国内版独有的三档，国际版一律不认**：套餐/权限受限
//!      （1309/1311/1313/1314/1315）、凭证码 1000~1004、内容码 1301。上游 intl
//!      没有这些码，认了会把一条国际版上游根本没发过的码误判成别的处置。
//!
//! 另外两处口径也不同：
//!   · **重置时刻**：国际版多认 `nextResetTime`，且**只要求 > 0**（国内版还要求
//!     在未来 + 能落成合法时刻，并且对 1308/1310 额外从中文文案里解析东八区时刻）。
//!   · **3007**：国内版回 428，国际版原样透出上游状态（没有 428 那一档）。
//!
//! ── 处置顺序（与上游 intl 同序，改之前先读）────────────────────
//!   1. 风控 3012 → `Fatal`（停止重试；**不**冷却账号额度）
//!   2. 人机验证 3007 → `Fatal`（要用户去界面上过码，不是账号失效）
//!   3. 401 / 业务码 401 → `TokenExpired`（重新登录）
//!   4. 并发已满 3008 / 3009 → `QuotaLimited` + 429
//!   5. 裸 429 或 1005 / 1113 / 1302 / 1303 → `QuotaLimited` + 429
//!   6. 内容策略 → `ContentBlocked`（换中性提示词重试，不罚账号）
//!   7. 参数错误 3001 → `Fatal`
//!   8. 版本被拒 → `Fatal` + 400
//!   9. 其余 → `Fatal`
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic，取值一律走 Option 链。

use serde_json::Value;

use super::super::adapter::UpstreamErrorClass;

/// 上游业务码的取值链（上游 3.6.2 逐字）。
///
/// 顶层与 `error` 下各认三种写法（`upstreamCode` / `upstream_code` / `code`）：
/// 上游在不同接口与版本里换过位置，只认一种会静默读到 `None` —— 那时整张码表
/// 都不会命中，错误退化成「上游错误」。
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

/// 并发已满（3008 账号级 / 3009 模型级）。
///
/// **国际版把它们归 `QuotaLimited`**（上游 intl 逐字如此）—— 与国内版
/// `Fatal` 的处置正好相反，理由见模块头第 1 条。
fn is_concurrency_full(body: &Value) -> bool {
    matches!(upstream_code(body), Some(3008 | 3009))
}

/// 额度 / 速率窗口受限（裸 429，或 1005 / 1113 / 1302 / 1303）。
///
/// `1303` 是**国际版独有**的一档（国内版不认）；`1302` 在国内版是「临时繁忙」
/// 归 `Fatal`，国际版归这一档。
fn is_quota_limited(status: u16, body: &Value) -> bool {
    status == 429 || matches!(upstream_code(body), Some(1005 | 1113 | 1302 | 1303))
}

/// 内容策略拦截（`content_filter` / 三条上游原文）。
///
/// 国际版**不认**业务码 1301（国内版认）—— 上游 intl 没有这个码。
fn is_content_blocked(body: &Value) -> bool {
    if body["code"] == "content_filter" {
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
/// 与国内版的三处不同（都照上游 intl）：
///   1. 多认 `nextResetTime`；
///   2. **只要求 > 0**，不校验「必须在未来」也不校验能否落成合法时刻；
///   3. **不**从文案里解析时刻（那是国内版对 1308 / 1310 的特殊处理）。
///
/// 单位判据与国内版相反：国内版是「小于 1e11 才乘 1000」，国际版是
/// 「大于 1e11 就是毫秒、否则是秒」—— 两者在 1e11 两侧的结果一致，
/// 但边界值（恰好 1e11）不同，照抄上游各自的口径。
pub(super) fn reset_at(body: &Value) -> Option<i64> {
    [
        body.get("reset_at"),
        body.get("resetAt"),
        body.get("nextResetTime"),
        body.pointer("/error/reset_at"),
        body.pointer("/error/resetAt"),
    ]
    .into_iter()
    .flatten()
    .find_map(integer)
    .filter(|at| *at > 0)
    .map(|at| {
        if at > 100_000_000_000 {
            at
        } else {
            at.saturating_mul(1000)
        }
    })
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

/// 上游错误 → 本项目的分类（`UpstreamErrorClass`）。处置顺序见模块头。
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
        // 国际版**没有** 428 那一档（国内版才有），原样透出上游状态。
        return fatal(
            failed,
            "ZCode 国际版上游要求新的官方人机验证（3007）；这不是账号失效或额度不足，\
             请在打开着的界面里完成验证后重试"
                .to_string(),
        );
    }
    if status == 401 || code == Some(401) {
        // 国际版**不认** 1000~1004 那几个凭证码（国内版认）。
        return UpstreamErrorClass::TokenExpired {
            message: format!(
                "ZCode 当前套餐通道的凭据已被拒绝：{raw}（请在「账号」页重新登录该账号）"
            ),
        };
    }
    if is_concurrency_full(body) {
        return UpstreamErrorClass::QuotaLimited {
            reset_at: reset_at(body),
            message: concurrency_message(code).to_string(),
            upstream_code: code,
            status: 429,
        };
    }
    if is_quota_limited(status, body) {
        return UpstreamErrorClass::QuotaLimited {
            reset_at: reset_at(body),
            message: format!(
                "ZCode 当前套餐通道额度或速率窗口受限：{raw}；\
                 Coding Plan 与 Start Plan 的额度不能互相替代"
            ),
            upstream_code: code,
            status: 429,
        };
    }
    if is_content_blocked(body) {
        return UpstreamErrorClass::ContentBlocked {
            status: failed,
            message: format!("ZCode 上游内容策略拒绝：{raw}"),
            upstream_code: code,
        };
    }
    if code == Some(3001) {
        return fatal(
            failed,
            "ZCode 上游参数校验失败（3001），请核对设备标识与请求格式；常见成因是设备标识缺失"
                .to_string(),
        );
    }
    if version_refused(status, body) {
        return fatal(400, version_refused_message(version));
    }
    fatal(failed, format!("ZCode 上游请求未成功：{raw}"))
}

/// 并发已满那两档的文案（都写明「不代表套餐额度耗尽」，与上游 intl 同措辞）
fn concurrency_message(code: Option<i64>) -> &'static str {
    match code {
        Some(3008) => "ZCode 账号当前并发请求已满（3008），不代表套餐额度耗尽，请稍后重试",
        _ => "ZCode 当前模型并发请求已满（3009），不代表套餐额度耗尽，请稍后重试",
    }
}

#[cfg(test)]
mod vectors {
    //! 钉住**国际版与国内版故意不同**的那几处 —— 这些用例失败意味着两地码表
    //! 又被合并回去了（那会直接改掉国际版的换号行为）。

    use super::*;
    use serde_json::json;

    #[test]
    fn concurrency_full_is_quota_limited_here_but_fatal_in_cn() {
        // 这是两地码表最大的行为差：国际版进 429 顺延池（换号重试），
        // 国内版不换号。两边共用一份码表时这条用例会红。
        for code in [3008, 3009] {
            let body = json!({ "code": code, "message": "concurrency limit" });
            match classify(429, &body, None) {
                UpstreamErrorClass::QuotaLimited { status, .. } => assert_eq!(429, status),
                other => panic!("{code} 必须是 QuotaLimited，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn rate_limit_1302_is_quota_limited_and_1303_is_recognised() {
        // 1302 国内版是「临时繁忙」→ Fatal；1303 国内版根本不认。
        for code in [1302, 1303] {
            let body = json!({ "code": code });
            assert!(
                matches!(
                    classify(200, &body, None),
                    UpstreamErrorClass::QuotaLimited { .. }
                ),
                "{code} 必须归 QuotaLimited"
            );
        }
    }

    #[test]
    fn cn_only_codes_are_not_recognised_here() {
        // 套餐/权限受限（1309/1311/1313/1314/1315）、凭证码 1000~1004 —
        // 上游 intl 一个都没有，认了就是凭空多出处置。
        for code in [1309, 1311, 1313, 1314, 1315, 1000, 1001, 1002, 1003, 1004] {
            let body = json!({ "code": code });
            assert!(
                matches!(classify(200, &body, None), UpstreamErrorClass::Fatal { .. }),
                "{code} 在国际版必须退化成 Fatal（不是 TokenExpired / 套餐受限）"
            );
        }
        assert!(
            !is_content_blocked(&json!({ "code": 1301 })),
            "1301 是国内版的内容码，国际版不认"
        );
    }

    #[test]
    fn a_credential_code_only_counts_as_401() {
        // 国际版只认 status 401 与业务码 401
        assert!(matches!(
            classify(401, &json!({}), None),
            UpstreamErrorClass::TokenExpired { .. }
        ));
        assert!(matches!(
            classify(200, &json!({ "code": 401 }), None),
            UpstreamErrorClass::TokenExpired { .. }
        ));
        assert!(matches!(
            classify(200, &json!({ "code": 1002 }), None),
            UpstreamErrorClass::Fatal { .. }
        ));
    }

    #[test]
    fn captcha_challenge_has_no_428_here() {
        // 国内版对 3007 回 428；国际版原样透出上游状态。
        match classify(429, &json!({ "code": 3007 }), None) {
            UpstreamErrorClass::Fatal { status, .. } => assert_eq!(429, status),
            other => panic!("3007 必须是 Fatal，实际 {other:?}"),
        }
    }

    #[test]
    fn risk_rejection_never_becomes_quota_limited() {
        assert!(matches!(
            classify(405, &json!({ "code": 3012 }), None),
            UpstreamErrorClass::Fatal { .. }
        ));
    }

    #[test]
    fn reset_reads_next_reset_time_and_needs_no_future_check() {
        // `nextResetTime` 是国际版独有的字段；秒自动 ×1000
        assert_eq!(
            Some(1_700_000_000_000),
            reset_at(&json!({ "nextResetTime": 1_700_000_000 }))
        );
        // 只要求 > 0：一个「已经过去」的时刻照收（国内版会拒）
        assert_eq!(Some(1_000_000), reset_at(&json!({ "resetAt": 1_000 })));
        assert_eq!(None, reset_at(&json!({ "resetAt": 0 })));
        assert_eq!(None, reset_at(&json!({ "reset_at": -5 })));
        // 单位判据：> 1e11 是毫秒，否则是秒
        assert_eq!(
            Some(1_700_000_000_000),
            reset_at(&json!({ "reset_at": 1_700_000_000_000i64 }))
        );
    }

    #[test]
    fn version_refused_needs_every_condition_and_names_the_version() {
        let empty = json!({ "code": 0, "message": "" });
        assert!(version_refused(200, &empty));
        // 少一条都不算
        assert!(!version_refused(500, &empty), "非 2xx 不算");
        assert!(!version_refused(200, &json!({ "code": 0, "message": "x" })));
        assert!(!version_refused(200, &json!({ "code": 1, "message": "" })));
        assert!(!version_refused(
            200,
            &json!({ "code": 0, "message": "", "data": {} })
        ));
        assert!(version_refused_message(Some("4.0.0")).contains("4.0.0"));
    }
}
