//! ZCode CLI 轮询登录任务与通用 start / wait / cancel 状态表的衔接。
//!
//! ── 与 Qoder 那支的两处结构差异（都源自「init 是异步的」）────────
//! Qoder 的 `DeviceLogin::new` 是**同步**的（设备授权码由本地随机数先定，
//! 再去问上游），所以它能在 `start_*` 里就把 `auth_url` 写进任务状态、
//! 按 `flow.state` 登记任务表。ZCode 不是：它的授权地址**只能从上游 init
//! 拿**（`POST /oauth/cli/init` 返回 `flow_id` + `authorize_url`），
//! 而 `start_*` 是同步函数（API 层的分派是同步 match），不能 await。
//!
//! 因此这里：
//!   1. 先把任务登记进状态表，state 用**本地生成的关联串**（上游的 flow_id
//!      此刻还不存在）—— 任务表的用途是「按 state 找到 handle 以便取消」，
//!      这个串在本机唯一即可；
//!   2. `auth_url` 在 spawn 出去的任务里 init 成功后回填。★ 所以 `start_*`
//!      返回时它**必定还是空的**：调用方（`api::session::login_start`）要用
//!      `wait_for_auth_url` 等到它落地再响应，不能直接把快照发出去 —— 壳侧
//!      只读一次 start 响应，读到 `authUrl: null` 就直接报「后端未返回登录
//!      链接」，不会去轮询补取。init 通常几十毫秒，等待上限与 WorkBuddy
//!      那条同为 `AUTH_URL_WAIT_MS`。
//!
//! ── 超时取「本地 5 分钟」与「上游 expires_at」的更早者 ────────
//! 上游到点会作废 flow，再轮询只是白打上游；本地超时则兜住「上游没给
//! expires_at」的情形（`CliLogin::expires_at()` 此时为 0，取 min 会变成
//! 一个已过去的时刻，所以只在它非 0 时参与取min）。
//!
//! ── 2026-12 分叉：按 kind 分派到两套独立模块 ─────────────────
//! `zcode`（国内）与 `zcode_intl`（国际）各自有完整的 `oauth` / `coding_key` /
//! `credentials`。本文件是**登录编排**（任务表、超时、取消、落账号），它不属于
//! 任何一家，因此保留一份、按 `ProviderKind` 分派 —— 分叉的是 provider 模块，
//! 不是登录编排。两家的类型不同（`CliLogin` / `ZcodeCredentials` 各有两个），
//! 所以 poll 拿到凭证后立刻归一成 [`Raw`]，之后的换取与落库只看这个中立结构。

use std::time::Duration;

use serde_json::json;

use crate::server::core::account_store::{ZcodeAccountInput, ZcodePatInput};
use crate::server::core::providers::{kind_id, zcode, zcode_intl, ProviderKind};
use crate::server::errors::GatewayError;
use crate::server::logging;

use super::{finish_task_error, LoginService, LoginTaskHandle, LOGIN_TIMEOUT_MS};

/// 一条已发起的登录流程（两家各一个类型，接口同形）。
enum Flow {
    Cn(zcode::oauth::CliLogin),
    Intl(zcode_intl::oauth::CliLogin),
}

impl Flow {
    /// 发起登录（按 kind 走对应那一套 `oauth`）
    async fn start(kind: ProviderKind) -> Result<Self, GatewayError> {
        match kind {
            ProviderKind::ZcodeIntl => Ok(Self::Intl(zcode_intl::oauth::CliLogin::start().await?)),
            _ => Ok(Self::Cn(zcode::oauth::CliLogin::start().await?)),
        }
    }

    fn auth_url(&self) -> &str {
        match self {
            Self::Cn(flow) => flow.auth_url(),
            Self::Intl(flow) => flow.auth_url(),
        }
    }

    fn expires_at(&self) -> i64 {
        match self {
            Self::Cn(flow) => flow.expires_at(),
            Self::Intl(flow) => flow.expires_at(),
        }
    }

    fn poll_interval(&self) -> Duration {
        match self {
            Self::Cn(flow) => flow.poll_interval(),
            Self::Intl(flow) => flow.poll_interval(),
        }
    }

    /// 轮询一次；拿到凭证时立刻归一成 [`Raw`]（两家的 `ZcodeCredentials` 是
    /// 两个不同类型，之后只认这个中立结构）。
    async fn poll(&self) -> Result<Option<Raw>, GatewayError> {
        match self {
            Self::Cn(flow) => flow.poll().await.map(|item| {
                item.map(|credentials| Raw {
                    provider: zcode::site::PROVIDER_ID,
                    label: zcode::site::LABEL,
                    access_token: credentials.access_token.clone(),
                    jwt: credentials.jwt.clone(),
                    user_id: credentials.user_id.clone(),
                    device_mid: credentials.device_mid.clone(),
                    account_id: credentials.account_id(),
                    display_name: credentials.display_name(),
                    expires_at_ms: zcode::credentials::expires_at_ms(&credentials),
                    oauth_access_token: String::new(),
                    pat: None,
                })
            }),
            Self::Intl(flow) => flow.poll().await.map(|item| {
                item.map(|credentials| Raw {
                    provider: zcode_intl::site::PROVIDER_ID,
                    label: zcode_intl::site::LABEL,
                    access_token: credentials.access_token.clone(),
                    jwt: credentials.jwt.clone(),
                    user_id: credentials.user_id.clone(),
                    device_mid: credentials.device_mid.clone(),
                    account_id: credentials.account_id(),
                    display_name: credentials.display_name(),
                    expires_at_ms: zcode_intl::credentials::expires_at_ms(&credentials),
                    oauth_access_token: String::new(),
                    pat: None,
                })
            }),
        }
    }
}

/// poll 拿到的凭证归一化后的样子（两家同形；派生值各按本家规则算好）。
struct Raw {
    provider: &'static str,
    label: &'static str,
    access_token: String,
    jwt: String,
    user_id: String,
    device_mid: String,
    account_id: String,
    display_name: String,
    expires_at_ms: Option<f64>,
    /// 续期用的业务令牌（换取编码凭据时回填；国内 = OAuth 令牌、国际 = biz 令牌）
    oauth_access_token: String,
    /// PAT 位置信息（走 PAT 时回填；legacy 凭证为 None）
    pat: Option<ZcodePatInput>,
}

/// 换取结果归一化（两家的 `ResolvedKey` / `PatLocation` 是不同类型）。
struct Exchanged {
    access_token: String,
    oauth_access_token: String,
    pat: Option<ZcodePatInput>,
}

impl LoginService {
    /// 发起 ZCode 登录（按 `kind` 分派到国内 / 国际两套模块）。
    ///
    /// 地区由调用方直接给定 kind，不在这里解析字符串：API 层的来源是
    /// **provider id**（`zcode` / `zcode-intl`）—— 中间插一层「转成 edition 串、
    /// 再解析回来」只会在取值漂移时静默落到国内版，而落错家的账号会稳定打错
    /// 域名（转发时才暴露，且不像登录那样一眼可见）。
    ///
    /// 传入非 ZCode 系的 kind 直接报错（调用方 `api::session` 的 match 已经只
    /// 会传那两个，这里是防御）。
    pub fn start_zcode_login(&self, kind: ProviderKind) -> Result<LoginTaskHandle, String> {
        if !matches!(kind, ProviderKind::Zcode | ProviderKind::ZcodeIntl) {
            return Err("该提供商不是 ZCode 系".to_string());
        }
        let provider_id = kind_id(kind);
        // `edition` 传给任务表只影响日志与前端回显（登录窗口标题等）：
        // 用上游认得的那两个取值（cn / intl），而不是 provider id
        let info = crate::server::core::endpoints::resolve_edition(Some(match kind {
            ProviderKind::ZcodeIntl => "intl",
            _ => "cn",
        }));
        let handle = self.new_handle_for_provider(info, provider_id);
        // 本地关联串（上游 flow_id 要到 init 之后才有，见模块头）
        let state = format!("zcode-{provider_id}-{}", logging::now_ms());
        handle.update(|task| {
            task.state = Some(state.clone());
        });
        self.tasks.register(&state, handle.clone());
        let service = self.clone();
        let task = handle.clone();
        crate::spawn_task(async move {
            service.run_zcode_login(task, kind).await;
        });
        logging::log(
            "[Login]",
            &format!(
                "发起 ZCode {}网页登录（等待授权…）",
                if kind == ProviderKind::ZcodeIntl {
                    zcode_intl::site::LABEL
                } else {
                    zcode::site::LABEL
                }
            ),
        );
        Ok(handle)
    }

    async fn run_zcode_login(&self, handle: LoginTaskHandle, kind: ProviderKind) {
        // init：失败就直接结束（这一步拿不到授权地址，没有可等的东西）
        let flow = match Flow::start(kind).await {
            Ok(flow) => flow,
            Err(error) => {
                finish_task_error(&handle, &error.message);
                return;
            }
        };
        if handle.snapshot().canceled {
            return;
        }
        // 回填授权地址：前端轮询到它就把用户送去浏览器授权
        let auth_url = flow.auth_url().to_string();
        handle.update(|task| {
            task.auth_url = Some(auth_url.clone());
        });

        let local_deadline = tokio::time::Instant::now() + Duration::from_millis(LOGIN_TIMEOUT_MS);
        // 上游的 expires_at 更权威（到点 flow 作废），但它可能没给（0）
        let upstream_deadline = match flow.expires_at() {
            0 => None,
            seconds => {
                let now_sec = logging::now_ms() / 1000;
                let remaining = (seconds - now_sec).max(0) as u64;
                Some(tokio::time::Instant::now() + Duration::from_secs(remaining))
            }
        };
        let deadline = match upstream_deadline {
            Some(value) => value.min(local_deadline),
            None => local_deadline,
        };

        loop {
            if handle.snapshot().canceled {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                finish_task_error(&handle, "ZCode 网页登录超时，请重新发起");
                return;
            }
            tokio::time::sleep(flow.poll_interval()).await;
            if handle.snapshot().canceled {
                return;
            }
            match flow.poll().await {
                // 还没授权完 —— 继续等
                Ok(None) => continue,
                Ok(Some(mut raw)) => {
                    // ── 先把 OAuth 令牌换成推理凭证 ────────────────────
                    // 轮询给的 `access_token` **不能直接用于推理**（拿它发出去
                    // 必 401），要先换一把编码套餐的 API Key —— 这一步是网络
                    // 动作，因此放在**拿任务锁之前**：持锁等网络会把取消与
                    // 状态查询一起挡住，而它可能耗时数秒（见 `coding_key` 的
                    // 模块头）。换取失败即登录失败：不落半条「能领套餐但发不出
                    // 请求」的账号（理由同参考实现，见那边模块头）。
                    //
                    // 两家的换取链不同（国际版多一步 `z/login`、且必须拿到
                    // secret），因此按 provider 分派到各自的 `coding_key`。
                    let exchanged = if raw.provider == zcode_intl::site::PROVIDER_ID {
                        zcode_intl::coding_key::resolve(&raw.access_token)
                            .await
                            .map(|key| Exchanged {
                                access_token: key.access_token,
                                oauth_access_token: key.oauth_access_token,
                                pat: key.pat.map(|pat| ZcodePatInput {
                                    org_id: pat.org_id,
                                    project_id: pat.project_id,
                                    api_key_id: pat.api_key_id,
                                    expires_at_ms: pat.expires_at_ms,
                                }),
                            })
                    } else {
                        zcode::coding_key::resolve(&raw.access_token)
                            .await
                            .map(|key| Exchanged {
                                access_token: key.access_token,
                                oauth_access_token: key.oauth_access_token,
                                pat: key.pat.map(|pat| ZcodePatInput {
                                    org_id: pat.org_id,
                                    project_id: pat.project_id,
                                    api_key_id: pat.api_key_id,
                                    expires_at_ms: pat.expires_at_ms,
                                }),
                            })
                    };
                    match exchanged {
                        Ok(key) => {
                            raw.access_token = key.access_token;
                            raw.oauth_access_token = key.oauth_access_token;
                            raw.pat = key.pat;
                        }
                        Err(error) => {
                            logging::log(
                                "[Login]",
                                &format!(
                                    "❌ ZCode {}登录换取推理凭证失败: {}",
                                    raw.label, error.message
                                ),
                            );
                            finish_task_error(&handle, &error.message);
                            return;
                        }
                    }
                    // 与取消共用任务锁：取消先发生就绝不落账号，落盘先发生则视为已完成
                    // （与 Qoder 那支逐字相同的处置）
                    let mut task = handle.lock();
                    if task.done || task.canceled {
                        return;
                    }
                    let input = ZcodeAccountInput {
                        provider: raw.provider,
                        access_token: &raw.access_token,
                        jwt: &raw.jwt,
                        user_id: &raw.user_id,
                        device_mid: &raw.device_mid,
                        account_id: raw.account_id.clone(),
                        display_name: raw.display_name.clone(),
                        expires_at_ms: raw.expires_at_ms,
                        oauth_access_token: &raw.oauth_access_token,
                        pat: raw.pat.clone(),
                    };
                    match self.store.add_zcode_account(input, None, "web") {
                        Ok(account) => {
                            task.session = Some(json!({
                                "accountUid": account.get("id"),
                                "nickname": account.get("name"),
                                "edition": raw.provider,
                                "provider": raw.provider,
                            }));
                            logging::log(
                                "[Login]",
                                &format!("✅ ZCode {}网页登录完成，账号已加入列表", raw.label),
                            );
                        }
                        Err(error) => task.error = Some(error.message),
                    }
                    task.done = true;
                    task.finished_at = Some(logging::now_ms());
                    return;
                }
                Err(error) => {
                    finish_task_error(&handle, &error.message);
                    return;
                }
            }
        }
    }
}
