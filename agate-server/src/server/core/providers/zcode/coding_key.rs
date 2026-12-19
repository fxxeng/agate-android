//! ZCode 国内版 编码套餐凭证换取 + 项目访问令牌（PAT）续期（对齐上游 0.1.8）。
//!
//! ── 为什么必须有这一步（曾经漏掉的根因）─────────────────────
//! OAuth 轮询给的 `access_token` **不是**推理凭证：直接拿它去
//! `{openai_base}/chat/completions` 会被上游按「OAuth 令牌」那条路校验并回
//! 401（`token expired or incorrect` / `Authentication Failed`）。官方客户端与
//! 参考实现都先做一次换取，拿到的才是编码套餐的 API Key：
//!
//! ```text
//!   查默认机构/项目 → 找或建名为 zcode-api-key 的密钥
//!     → 优先按 ZCode 4.0 协议换取短期项目访问令牌（access_tokens）
//!     → 该接口不存在 / 开关关闭时回落 legacy：取 secretKey 拼成 {apiKey}.{secret}
//!       （拿不到 secret 则单段 {apiKey}）
//! ```
//!
//! ── 0.1.8 起：优先 PAT，且能自动续期 ────────────────────────
//! 上游 0.1.8 把「短期项目访问令牌」（PAT，`/access_tokens`）作为首选凭证，
//! 并在账号里记下位置信息（机构 / 项目 / 密钥 id / 过期时刻）与续期用的
//! 业务令牌（`oauthAccessToken`）：
//!
//!   - 换取成功 → 账号写 `codingKeyMode = "project-access-token"` 等五个字段；
//!   - 转发取 token 时（`ensure_pat`）：离过期不足 2 分钟（`PAT_RENEW_LEAD_MS`）
//!     就用位置信息 + 业务令牌**再换一枚**，比较-再写回账号；
//!   - 401 后的强制刷新（`force = true`）同一条链路，不看临期窗口。
//!
//! 回退 legacy（`copy` 接口）只在「PAT 接口不存在 / 开关关闭」时发生：上游
//! 注释说 `copy` 已停用，直接只走它会在新账号上落半条坏凭证。
//!
//! ── 国内版与 `zcode_intl::coding_key` 的差别 ─────────────────
//!   1. 国际版多一步 `POST {host}/api/auth/z/login`（用 OAuth 令牌换 biz 令牌），
//!      国内版**直接拿 OAuth 令牌当 biz 令牌用**（本文件因此没有那一步）；
//!   2. 业务接口的 `Authorization` 头：国内版是**裸令牌**，国际版是
//!      `Bearer {bizToken}`（参考实现逐字如此，实测两者都被上游接受）；
//!   3. 国内版拿不到 secretKey 就退回单段 `apiKey`，国际版必须拿到；
//!   4. PAT 接口在两地都用 `Bearer` 前缀（上游注释逐字）。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic；持锁不做网络
//! （本模块不发锁，纯网络 + 纯计算）。

use serde_json::Value;

use crate::server::core::account_store::AccountStore;
use crate::server::core::auth_http::send_raw;
use crate::server::core::proxies::ResolvedProxy;
use crate::server::errors::GatewayError;

use super::site;

/// 换取链路里每个请求的超时。
///
/// 与 `claim` 的 15 秒同量级：这条链最多 4~5 次往返，每次都是轻量 JSON
/// 接口（没有流式、没有大 body）。给 30 秒是给「国内网络 + 首次建密钥」
/// 留余量，同时兜住「某个接口挂住」——登录任务本身还有 5 分钟总超时，
/// 但那是**轮询**的兜底，不该让一次换取把整个登录拖到那时。
const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// 网关在用户账号里认的密钥名（参考实现 `ZAI_API_KEY_NAME`）。
///
/// 它同时是「复用」的判据：同名密钥已存在就直接用，不存在才新建 ——
/// 于是重复登录不会在用户账号里堆出一串同名密钥。
const KEY_NAME: &str = "zcode-api-key";

/// 默认机构 / 默认项目的名字片段（参考实现的 `DEFAULT_ORG_MARKER` 等）。
///
/// 上游会返回该账号下的全部机构与项目；官方客户端用的是「默认机构 / 默认项目」
/// 那一个，所以优先按名字片段找，找不到就退回第一个（与参考实现同序）。
const DEFAULT_ORG_MARKER: &str = "默认机构";
const DEFAULT_PROJECT_MARKER: &str = "默认项目";

/// 账号记录里标记「这条账号用的是短期项目访问令牌（PAT）」（上游 `PAT_MODE`）。
pub const PAT_MODE: &str = "project-access-token";

/// PAT 的临期窗口：离过期不足 2 分钟就主动续（上游 `PAT_RENEW_LEAD_MS`）。
pub const PAT_RENEW_LEAD_MS: i64 = 120_000;

/// 项目访问令牌的位置与过期时刻（上游 `PatLocation`）。
#[derive(Clone, Debug)]
pub struct PatLocation {
    pub org_id: String,
    pub project_id: String,
    pub api_key_id: String,
    pub expires_at_ms: i64,
}

/// 登录时换取的结果。
pub struct ResolvedKey {
    /// 能直接用于推理的访问令牌（PAT，或 legacy 的 `{apiKey}.{secret}` / `{apiKey}`）
    pub access_token: String,
    /// 续期用的业务令牌（国内 = OAuth 访问令牌裸串）
    pub oauth_access_token: String,
    /// 走的是 PAT 时给出位置信息；legacy 凭证为 `None`
    pub pat: Option<PatLocation>,
}

/// 换取编码套餐凭证：成功返回**直接可用的**推理凭证串。
///
/// 返回值就是发给推理端点的 `Authorization: Bearer <它>`：
/// 国内版有 secret 时是两段 `{apiKey}.{secret}`、否则单段 `{apiKey}`；
/// 走 PAT 时是短期项目访问令牌（并把位置信息一并交回，供自动续期）。
///
/// 失败一律返回可读中文（带上游 `msg`），由调用方决定怎么落 ——
/// 登录链上它是「登录失败」的原因，而不是一条静默的半成品账号。
pub async fn resolve(access_token: &str) -> Result<ResolvedKey, GatewayError> {
    let oauth_token = access_token.trim();
    if oauth_token.is_empty() {
        return Err(GatewayError::with_status(
            401,
            "ZCode 登录响应里没有可换取推理凭证的登录态",
        ));
    }
    let host = site::BIZ_HOST;
    // 国内版：OAuth 令牌**直接当** biz 令牌（国际版要先走一次 `z/login`，
    // 见 `zcode_intl::coding_key`），业务接口的 `Authorization` 用**裸令牌**。
    let authorization = oauth_token.to_string();

    let (org_id, project_id) = customer_info(host, &authorization).await?;
    let api_key = find_or_create_api_key(host, &authorization, &org_id, &project_id).await?;
    let (token, pat) =
        exchange_secret_or_pat(host, &authorization, &org_id, &project_id, &api_key, None).await?;
    Ok(ResolvedKey {
        access_token: token,
        oauth_access_token: oauth_token.to_string(),
        pat,
    })
}

/// 查默认机构与默认项目。
async fn customer_info(host: &str, authorization: &str) -> Result<(String, String), GatewayError> {
    let url = format!("{host}/api/biz/customer/getCustomerInfo");
    let payload = biz_request("GET", &url, authorization, None).await?;
    let orgs = payload
        .get("organizations")
        .or_else(|| payload.get("orgs"))
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| {
            GatewayError::with_status(502, "ZCode 登录换取失败：该账号下没有可用机构")
        })?;
    let org = orgs
        .iter()
        .find(|item| {
            org_name(item)
                .map(|name| name.contains(DEFAULT_ORG_MARKER))
                .unwrap_or(false)
        })
        .or_else(|| orgs.first())
        .ok_or_else(|| {
            GatewayError::with_status(502, "ZCode 登录换取失败：该账号下没有可用机构")
        })?;
    let org_id = pick_id(org, &["organizationId", "id", "orgId"])
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 登录换取失败：机构缺少标识"))?;
    let projects = org
        .get("projects")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| {
            GatewayError::with_status(502, "ZCode 登录换取失败：默认机构下没有可用项目")
        })?;
    let project = projects
        .iter()
        .find(|item| {
            project_name(item)
                .map(|name| name.contains(DEFAULT_PROJECT_MARKER))
                .unwrap_or(false)
        })
        .or_else(|| projects.first())
        .ok_or_else(|| {
            GatewayError::with_status(502, "ZCode 登录换取失败：默认机构下没有可用项目")
        })?;
    let project_id = pick_id(project, &["projectId", "id"])
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 登录换取失败：项目缺少标识"))?;
    Ok((org_id, project_id))
}

/// 找同名密钥，没有就建一个（见 [`KEY_NAME`] 的说明）。
async fn find_or_create_api_key(
    host: &str,
    authorization: &str,
    org_id: &str,
    project_id: &str,
) -> Result<String, GatewayError> {
    let url = format!("{host}/api/biz/v1/organization/{org_id}/projects/{project_id}/api_keys");
    // 列表失败不致命（参考实现同样是 `catch { /* will create */ }`）：
    // 没有列表权限但能建密钥的账号依然可用。真正的失败留给「建也失败」那一步。
    if let Ok(payload) = biz_request("GET", &url, authorization, None).await {
        let found = payload
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| {
                item.get("name").and_then(Value::as_str) == Some(KEY_NAME)
                    && item
                        .get("apiKey")
                        .and_then(Value::as_str)
                        .map(|key| !key.trim().is_empty())
                        .unwrap_or(false)
            })
            .and_then(|item| item.get("apiKey").and_then(Value::as_str))
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty());
        if let Some(key) = found {
            return Ok(key);
        }
    }
    let body = serde_json::json!({ "name": KEY_NAME });
    let created = biz_request("POST", &url, authorization, Some(&body)).await?;
    created
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 登录换取失败：上游未返回新建密钥"))
}

/// 取密钥的 secret（`api_keys/copy/{apiKey}`，legacy 回落路）。
///
/// 走不通返回 `Err`（由 [`exchange_secret_or_pat`] 决定能不能回落单段）；
/// 成功但上游没给 secret 返回 `Ok("")`。
async fn copy_secret_key(
    host: &str,
    authorization: &str,
    org_id: &str,
    project_id: &str,
    api_key: &str,
) -> Result<String, GatewayError> {
    let url = format!(
        "{host}/api/biz/v1/organization/{org_id}/projects/{project_id}/api_keys/copy/{}",
        encode_path_segment(api_key)
    );
    let payload = biz_request("GET", &url, authorization, None).await?;
    Ok(payload
        .get("secretKey")
        .or_else(|| payload.get("secret_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string())
}

/// 按 ZCode 4.0 协议换取短期项目访问令牌（PAT）。
///
/// `oauth_token` 传**裸令牌**（OAuth 访问令牌；带了 `Bearer ` 也会被剥掉）。
/// 注意：`access_tokens` 接口在国内外都用 `Bearer` 前缀鉴权（上游注释逐字），
/// 与其它业务接口的裸令牌不同。
///
/// 失败时的 `code` 约定（供 [`exchange_secret_or_pat`] 判定是否回落 legacy）：
///   - `zcode_pat_disabled`：403，该项目的访问令牌开关关闭；
///   - `pat_endpoint_unavailable`：接口不存在 / 方法不支持（404/405/501 或文案）；
///   - `refresh_token_expired`：401/403，业务令牌失效需重新登录。
pub async fn mint_project_token(
    host: &str,
    org_id: &str,
    project_id: &str,
    api_key_id: &str,
    oauth_token: &str,
    proxy: Option<&ResolvedProxy>,
) -> Result<(String, i64), GatewayError> {
    if !valid_id(org_id) || !valid_id(project_id) || !valid_id(api_key_id) {
        return Err(GatewayError::with_status(502, "ZCode 项目密钥位置信息无效"));
    }
    let bare = strip_bearer(oauth_token);
    if !valid_token(&bare) {
        return Err(GatewayError::with_status(
            401,
            "ZCode 缺少有效的业务登录令牌",
        ));
    }
    let url = format!(
        "{host}/api/biz/v1/organization/{}/projects/{}/api_keys/{}/access_tokens",
        encode_path_segment(org_id),
        encode_path_segment(project_id),
        encode_path_segment(api_key_id),
    );
    let body = serde_json::json!({
        "clientType": "zcode",
        "clientVersion": super::claim::app_version(),
    });
    let headers = vec![("Authorization".to_string(), format!("Bearer {bare}"))];
    let response = send_raw(
        "POST",
        &url,
        Some(&body),
        &headers,
        proxy,
        Some(REQUEST_TIMEOUT_MS),
    )
    .await
    .map_err(|error| {
        if error.is_timeout() {
            GatewayError::with_status(504, "ZCode 项目访问令牌换取超时，请重试")
        } else {
            GatewayError::with_status(502, format!("ZCode 项目访问令牌换取失败: {error}"))
        }
    })?;

    let status = response.status;
    let payload = response.payload.unwrap_or(Value::Null);
    let detail = message_of(&payload);
    let code_number = payload
        .get("code")
        .or_else(|| payload.get("status"))
        .and_then(|value| integer_of(Some(value)));
    let failed = !(200..300).contains(&status)
        || code_number.is_some_and(|code| code != 0 && code != 200)
        || payload.get("success") == Some(&Value::Bool(false));
    if failed {
        if matches!(status, 401 | 403) || matches!(code_number, Some(401) | Some(403)) {
            return Err(GatewayError::with_status(
                401,
                "ZCode 登录态已失效，无法换取项目访问令牌，请重新登录",
            )
            .with_code("refresh_token_expired"));
        }
        let message = match detail {
            Some(text) => format!("ZCode 项目访问令牌换取失败（HTTP {status}：{text}）"),
            None => format!("ZCode 项目访问令牌换取失败（HTTP {status}）"),
        };
        let error = GatewayError::with_status(502, message);
        if matches!(status, 404 | 405 | 501) || looks_like_endpoint_unavailable(&error.message) {
            return Err(error.with_code("pat_endpoint_unavailable"));
        }
        return Err(error);
    }

    let data = payload.get("data").cloned().unwrap_or(payload);
    if data.get("enable") == Some(&Value::Bool(false)) {
        return Err(GatewayError::with_status(
            403,
            "ZCode 该项目的访问令牌开关已关闭，请在智谱开放平台控制台核对套餐后重试",
        )
        .with_code("zcode_pat_disabled"));
    }
    let token = data
        .get("accessToken")
        .or_else(|| data.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if !valid_token(&token) {
        return Err(GatewayError::with_status(
            502,
            "ZCode 未返回有效的项目访问令牌",
        ));
    }
    let asked_ms = crate::server::logging::now_ms();
    let expires_at_ms = parse_pat_expiry_ms(&data, asked_ms)
        .filter(|expires| *expires > asked_ms)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 未返回有效的项目访问令牌有效期"))?;
    Ok((token, expires_at_ms))
}

/// 拿可用的推理凭证：**PAT 优先**，接口不存在 / 开关关闭才回落 legacy copy secret。
///
/// 返回 `(access_token, pat_location)`；走 legacy 时第二个是 `None`。
async fn exchange_secret_or_pat(
    host: &str,
    authorization: &str,
    org_id: &str,
    project_id: &str,
    api_key: &str,
    proxy: Option<&ResolvedProxy>,
) -> Result<(String, Option<PatLocation>), GatewayError> {
    match mint_project_token(host, org_id, project_id, api_key, authorization, proxy).await {
        Ok((token, expires_at_ms)) => Ok((
            token,
            Some(PatLocation {
                org_id: org_id.to_string(),
                project_id: project_id.to_string(),
                api_key_id: api_key.to_string(),
                expires_at_ms,
            }),
        )),
        Err(pat_error) => {
            let disabled = is_pat_disabled(&pat_error);
            if !disabled && !is_pat_endpoint_unavailable(&pat_error) {
                return Err(pat_error);
            }
            // ── 回落 legacy：GET .../api_keys/copy/{apiKey} 取 secretKey ──
            // 国内版拿不到 secret 也能用（单段 API Key）；但「开关被关」时
            // 上游把原错误抛回（对齐上游 `exchange_secret_or_pat` 的分支）。
            match copy_secret_key(host, authorization, org_id, project_id, api_key).await {
                Ok(secret) if !secret.trim().is_empty() => {
                    Ok((format!("{api_key}.{}", secret.trim()), None))
                }
                Ok(_) if disabled => Err(pat_error),
                Ok(_) => Ok((api_key.to_string(), None)),
                Err(_) if disabled => Err(pat_error),
                Err(_) => Ok((api_key.to_string(), None)),
            }
        }
    }
}

/// 取可用令牌（转发链路 `ensure_access_token` 的实现）。
///
/// 非 PAT 账号（legacy 静态密钥）直接返回现令牌 —— 没有续期手段。
/// PAT 账号在 `force` 或临期 / 缺失时用位置信息 + 业务令牌再换一枚，写回账号。
pub async fn ensure_pat(
    store: &AccountStore,
    account_id: &str,
    force: bool,
) -> Result<String, GatewayError> {
    let (id, session) = session_for(store, account_id).ok_or_else(|| {
        GatewayError::with_status(401, "没有可用的 ZCode 账号，请先在「账号」页添加")
    })?;
    let access = access_token_of(&session);
    let Some(fields) = pat_fields(&session) else {
        if force {
            // 401 后的强制刷新：legacy 静态密钥没有续期手段，如实报错（不能回落到
            // 「再读一次会话」—— 那会让重试退化成同一个坏 token 再打一次）。
            return Err(GatewayError::with_status(
                401,
                "ZCode 的登录态无法自动续期，请在「账号」页重新登录该账号",
            ));
        }
        return if access.is_empty() {
            Err(GatewayError::with_status(
                401,
                "ZCode 账号缺少推理凭证，请重新登录",
            ))
        } else {
            Ok(access)
        };
    };
    let now = crate::server::logging::now_ms();
    let due = force
        || access.is_empty()
        || fields
            .expires_at_ms
            .map_or(true, |exp| exp.saturating_sub(PAT_RENEW_LEAD_MS) <= now);
    if !due {
        return Ok(access);
    }
    let proxy = crate::server::core::proxies::session_proxy(&session);
    match mint_project_token(
        site::BIZ_HOST,
        &fields.org_id,
        &fields.project_id,
        &fields.api_key_id,
        &fields.oauth_token,
        proxy.as_ref(),
    )
    .await
    {
        Ok((token, expires_at_ms)) => {
            // 比较-再写：只覆盖「还是我们读到那个 token」的记录（并发续期 / 重新
            // 登录时不误写；写没写上都把新 token 交回本次请求）。
            store.update_zcode_pat_token(&id, &access, &token, expires_at_ms);
            Ok(token)
        }
        Err(error) => {
            // 硬失败（开关关闭 / 登录态失效）必须报错让用户重新登录；其它临时
            // 故障沿用尚未过期的旧令牌（对齐上游 `account::ensure` 的处置）。
            let hard = is_pat_disabled(&error)
                || error.status_code == 401
                || error.code.as_deref() == Some("refresh_token_expired");
            if !hard && !access.is_empty() && fields.expires_at_ms.is_some_and(|exp| exp > now) {
                Ok(access)
            } else {
                Err(error)
            }
        }
    }
}

/// 该账号此刻是否「PAT 临期 / 已过期 / 缺令牌」（后台凭证维护的判据）。
///
/// 非 PAT 账号恒为 `false`（没有续期手段，别让维护任务白打上游）。
pub fn pat_expiring(store: &AccountStore, account_id: &str) -> bool {
    let Some((_, session)) = session_for(store, account_id) else {
        return false;
    };
    let Some(fields) = pat_fields(&session) else {
        return false;
    };
    if access_token_of(&session).is_empty() {
        return true;
    }
    let now = crate::server::logging::now_ms();
    match fields.expires_at_ms {
        Some(exp) => exp.saturating_sub(PAT_RENEW_LEAD_MS) <= now,
        None => true,
    }
}

/// PAT 续期需要的四个字段（位置信息 + 业务令牌）与过期时刻。
struct PatFields {
    org_id: String,
    project_id: String,
    api_key_id: String,
    oauth_token: String,
    expires_at_ms: Option<i64>,
}

/// 从会话里读 PAT 字段；不是 PAT 账号（或位置不全）返回 `None`。
fn pat_fields(session: &Value) -> Option<PatFields> {
    if session.get("codingKeyMode").and_then(Value::as_str) != Some(PAT_MODE) {
        return None;
    }
    let text = |key: &str| {
        session
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let org_id = text("codingKeyOrgId");
    let project_id = text("codingKeyProjectId");
    let api_key_id = text("codingKeyId");
    let oauth_token = strip_bearer(&text("oauthAccessToken"));
    if org_id.is_empty() || project_id.is_empty() || api_key_id.is_empty() || oauth_token.is_empty()
    {
        return None;
    }
    let expires_at_ms = integer_of(session.get("codingPatExpiresAt"))
        .filter(|raw| *raw > 0)
        .map(|raw| {
            if raw > 100_000_000_000 {
                raw
            } else {
                raw.saturating_mul(1000)
            }
        });
    Some(PatFields {
        org_id,
        project_id,
        api_key_id,
        oauth_token,
        expires_at_ms,
    })
}

/// 取账号会话（`account_id` 空 = 本地区组内当前账号）。
fn session_for(store: &AccountStore, account_id: &str) -> Option<(String, Value)> {
    if account_id.trim().is_empty() {
        store
            .current_entry_for_provider(site::PROVIDER_ID)
            .map(|entry| (entry.id, entry.session))
    } else {
        store
            .get_session_by_id(account_id)
            .map(|entry| (account_id.to_string(), entry.session))
    }
}

fn access_token_of(session: &Value) -> String {
    session
        .get("auth")
        .and_then(|auth| auth.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// 解析 PAT 有效期（毫秒）：`expiresAt`/`expires_at`（秒或毫秒）与
/// `expiresIn`/`expires_in`（秒，相对 `asked_ms`）取最小正数。
fn parse_pat_expiry_ms(data: &Value, asked_ms: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    for key in ["expiresAt", "expires_at"] {
        if let Some(raw) = integer_of(data.get(key)).filter(|value| *value > 0) {
            let ms = if raw > 100_000_000_000 {
                raw
            } else {
                raw.saturating_mul(1000)
            };
            best = Some(best.map_or(ms, |cur| cur.min(ms)));
        }
    }
    for key in ["expiresIn", "expires_in"] {
        if let Some(raw) = integer_of(data.get(key)).filter(|value| *value > 0) {
            let ms = asked_ms.saturating_add(raw.saturating_mul(1000));
            best = Some(best.map_or(ms, |cur| cur.min(ms)));
        }
    }
    best
}

fn integer_of(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|v| v as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_pat_disabled(error: &GatewayError) -> bool {
    error.code.as_deref() == Some("zcode_pat_disabled")
}

fn is_pat_endpoint_unavailable(error: &GatewayError) -> bool {
    error.code.as_deref() == Some("pat_endpoint_unavailable")
        || looks_like_endpoint_unavailable(&error.message)
}

/// 上游判据逐字：文案里出现这些片段就当「接口不存在」，回退 legacy。
fn looks_like_endpoint_unavailable(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "接口不存在",
        "路由不存在",
        "方法不支持",
        "not found",
        "no route",
        "route not found",
        "does not exist",
        "unknown api",
        "unknown endpoint",
        "not implemented",
        "method not allowed",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

/// 信封的提示文案（`msg` / `message` / `error.msg` / `error.message`）。
fn message_of(payload: &Value) -> Option<String> {
    let raw = [
        payload.get("msg"),
        payload.get("message"),
        payload.pointer("/error/msg"),
        payload.pointer("/error/message"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .map(str::trim)
    .filter(|text| !text.is_empty())?;
    Some(raw.chars().take(160).collect())
}

fn strip_bearer(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        if let Some(rest) = trimmed.get(7..) {
            return rest.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id != "."
        && id != ".."
        && !id.chars().any(char::is_control)
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 32 * 1024 && !token.contains(['\r', '\n', '\0'])
}

/// 一次业务接口调用：按参考实现 `requestBizApi` 的信封语义解包。
///
/// `authorization` 为空表示**不发这个头**（`z/login` 是匿名接口，
/// 发一个空 Authorization 会让部分网关直接判 401）。
async fn biz_request(
    method: &str,
    url: &str,
    authorization: &str,
    body: Option<&Value>,
) -> Result<Value, GatewayError> {
    let mut headers: Vec<(String, String)> = Vec::new();
    if !authorization.trim().is_empty() {
        headers.push(("Authorization".to_string(), authorization.to_string()));
    }
    let response = send_raw(method, url, body, &headers, None, Some(REQUEST_TIMEOUT_MS))
        .await
        .map_err(|error| {
            if error.is_timeout() {
                GatewayError::with_status(504, "ZCode 登录换取超时，请重试")
            } else {
                GatewayError::with_status(502, format!("ZCode 登录换取失败: {error}"))
            }
        })?;
    let payload = response
        .payload
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 登录换取失败：上游响应不是 JSON"))?;
    // 信封判定与参考实现同序：`code` 缺失视为成功（有的接口直接回数据体），
    // 取值 0 / 200（数字或字符串）都算成功。
    if let Some(code) = payload.get("code").or_else(|| payload.get("status")) {
        if !biz_code_ok(code) {
            let message = payload
                .get("msg")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("上游未说明原因");
            return Err(GatewayError::with_status(
                502,
                format!("ZCode 登录换取被拒：{message}"),
            ));
        }
    }
    Ok(payload.get("data").cloned().unwrap_or(payload))
}

/// `code` 是不是成功值（0 / 200，数字与字符串两种写法都认）
fn biz_code_ok(code: &Value) -> bool {
    if let Some(number) = code.as_i64() {
        return number == 0 || number == 200;
    }
    matches!(
        code.as_str().map(str::trim),
        Some("0") | Some("200") | Some("")
    )
}

/// 机构/项目的展示名（上游不同版本用过 `organizationName` / `name` 等）
fn org_name(item: &Value) -> Option<&str> {
    item.get("organizationName")
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
}

fn project_name(item: &Value) -> Option<&str> {
    item.get("projectName")
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
}

/// 从候选键里取第一个非空字符串（上游的 id 字段名换过几轮）
fn pick_id(item: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 路径段编码：密钥里可能带 `.`（两段形式）与其它保留字符，直接拼进 URL
/// 会让 `copy/{apiKey}` 断在第一个非法字符上。
///
/// 只放行 RFC 3986 的 unreserved 集合 —— 与 `claim::urlencode` 同一套规则，
/// 但那条是查询值编码（`&`/`=` 必须转义），路径段要的更少，因此这里不复用，
/// 免得哪天有人把查询值的宽松规则挪到路径上。
fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod vectors {
    //! PAT 相关纯函数单测（对齐上游 0.1.8 的判据）。

    use super::*;

    #[test]
    fn parse_pat_expiry_reads_seconds_millis_and_relative() {
        // 秒级时间戳 → 毫秒
        let data = serde_json::json!({ "expiresAt": 1_800_000_000 });
        assert_eq!(
            parse_pat_expiry_ms(&data, 1_000),
            Some(1_800_000_000_000i64)
        );
        // 已是毫秒的时间戳不动
        let data = serde_json::json!({ "expires_at": 1_800_000_000_000i64 });
        assert_eq!(
            parse_pat_expiry_ms(&data, 1_000),
            Some(1_800_000_000_000i64)
        );
        // expiresIn 是相对当前时刻的秒
        let data = serde_json::json!({ "expiresIn": 3600 });
        assert_eq!(parse_pat_expiry_ms(&data, 5_000), Some(3_605_000));
        // 同时给两个取更早的（保守）
        let data = serde_json::json!({ "expiresAt": 1_800_000_000, "expiresIn": 60 });
        assert_eq!(parse_pat_expiry_ms(&data, 0), Some(60_000));
        // 非法 / 缺失 / 非正 → None
        assert_eq!(parse_pat_expiry_ms(&serde_json::json!({}), 0), None);
        assert_eq!(
            parse_pat_expiry_ms(&serde_json::json!({ "expiresAt": 0 }), 0),
            None
        );
        assert_eq!(
            parse_pat_expiry_ms(&serde_json::json!({ "expiresAt": "abc" }), 0),
            None
        );
    }

    #[test]
    fn endpoint_unavailable_matches_upstream_phrases() {
        assert!(looks_like_endpoint_unavailable(
            "ZCode 项目访问令牌换取失败（HTTP 502：接口不存在：/api/biz/.../access_tokens）"
        ));
        assert!(looks_like_endpoint_unavailable("route not found"));
        assert!(looks_like_endpoint_unavailable("Method Not Allowed"));
        assert!(!looks_like_endpoint_unavailable("ZCode 登录态已失效"));
        assert!(!looks_like_endpoint_unavailable("quota exceeded"));
    }

    #[test]
    fn strip_bearer_is_case_insensitive_and_safe_on_short_input() {
        assert_eq!(strip_bearer("Bearer abc.def"), "abc.def");
        assert_eq!(strip_bearer("bearer  x  "), "x");
        assert_eq!(strip_bearer("abc"), "abc");
        assert_eq!(strip_bearer(""), "");
        // 非 ASCII 前缀不 panic（`get` 按字节边界返回 None）
        assert_eq!(strip_bearer("令牌 abc"), "令牌 abc");
    }

    #[test]
    fn pat_fields_requires_mode_and_complete_location() {
        let ok = serde_json::json!({
            "codingKeyMode": PAT_MODE,
            "codingKeyOrgId": "org-1",
            "codingKeyProjectId": "proj-1",
            "codingKeyId": "key-1",
            "oauthAccessToken": "oauth-1",
            "codingPatExpiresAt": 1_800_000_000_000i64,
        });
        let fields = pat_fields(&ok).expect("完整 PAT 字段应被认出");
        assert_eq!(fields.org_id, "org-1");
        assert_eq!(fields.project_id, "proj-1");
        assert_eq!(fields.api_key_id, "key-1");
        assert_eq!(fields.oauth_token, "oauth-1");
        assert_eq!(fields.expires_at_ms, Some(1_800_000_000_000));

        // 模式不对（legacy / 缺失）→ 不是 PAT
        let mut legacy = ok.clone();
        legacy["codingKeyMode"] = serde_json::json!("");
        assert!(pat_fields(&legacy).is_none());
        // 位置缺一件 → 不当作可续期的 PAT（宁可走静态令牌也不猜）
        let mut missing = ok.clone();
        missing["codingKeyId"] = serde_json::json!("");
        assert!(pat_fields(&missing).is_none());
        let mut no_oauth = ok.clone();
        no_oauth["oauthAccessToken"] = serde_json::json!("");
        assert!(pat_fields(&no_oauth).is_none());
    }
}
