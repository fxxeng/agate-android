//! ZCode **国内版**的站点身份：provider id、kind、上游取值、四个平面基址、
//! 环境变量前缀与账号 id 前缀。
//!
//! ── 为什么这一份是常量而不是一个 `Region` 枚举 ─────────────────
//! 2026-12 起国内版与国际版是**两套独立的 provider 模块**（`zcode/` 与
//! `zcode_intl/`），不再共用一份带 `Region` 分支的代码。依据是上游 3.6.2 的
//! `wasm/zcode` 与 `wasm/zcode-intl` —— 那 28 个 `.rs` 文件去格式化后**语义零
//! 相同**（`quota.rs` 只有国内有、`i18n.rs` 只有国际有；`models.rs` 改动 489 行、
//! `errors.rs` 改动 151 行），两地不是「同一套协议 + 两张常量表」，而是真分叉。
//!
//! 因此本文件只服务**国内版**：每个模块各读自己那一份，不再有 `match region`。
//!
//! ── 这一家是什么 ────────────────────────────────────────────
//! ZCode 是智谱 / Z.AI 的编码代理客户端（`zcode.z.ai`），它的「编码套餐」
//! （Coding Plan / Start Plan）在客户端里可以用**订阅登录态**调用，而不必
//! 去开放平台申请 API Key。本模块复刻的正是这条登录态链路：
//!
//! ```text
//!              zcode 平面（登录 / 领取 / 客户端配置）      推理平面
//!   国内版  https://zcode.z.ai                       https://open.bigmodel.cn
//! ```
//!
//! ── 为什么 zcode 平面两地**相同**、推理平面两地不同 ─────────
//! 登录、领取与余额查询都发生在 ZCode 自己的服务端（`zcode.z.ai`），
//! 两地客户端用的是**同一个** `zcode.z.ai`（OAuth 的 `provider` 字段区分
//! `bigmodel` / `zai`，见 `oauth.rs`）。而真正跑推理的网关是各自开放平台的
//! 编码套餐端点：国内 `open.bigmodel.cn`、国际 `api.z.ai`。
//!
//! 也就是说「地区」在这一家**只影响推理平面与账号归属**，不影响 zcode 平面 ——
//! 这与 AutoClaw（两地各自一整套域名）不同，是照抄参考实现时最容易搞错的一处。
//!
//! ── 为什么是两个 provider 而不是「一家的一个选项」──────────
//! 与 Cline 的两个额度池、AutoClaw / Accio 的两个地区同一思路：做成「一个
//! provider 上的 `region` 字段」会让地区变成**账号的属性**，界面上混在一起、
//! 「哪个账号走哪个站点」看不出来，账号记录也无法按地区隔离。
//! 按两个 provider 建模之后各自有独立的账号、清单、启停与映射。
//!
//! ── 与 `preset-providers.js` 里既有两项的关系（别重复建设）──
//! 前端预设里已经有 `glm`（`api.z.ai/api/anthropic`）与 `glm-cn`
//! （`open.bigmodel.cn/api/coding/paas/v4`）两个**自定义提供商** —— 那两条路
//! 要用户自己提供 API Key，走的是开放平台计费。本模块补的是**另一条通道**：
//! 用 ZCode 的订阅登录态（OAuth → JWT）转发，不需要 API Key。
//! 两者可以并存：想用 API Key 的继续用预设，想用订阅额度的用本模块。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use crate::server::core::providers::ProviderKind;

/// 本模块对应的 provider kind（国内版）。
pub const KIND: ProviderKind = ProviderKind::Zcode;

/// 本模块的 provider id（`"zcode"`）。注册表、账号记录、清单里用的都是它。
pub const PROVIDER_ID: &str = "zcode";

/// 展示名（界面上跟在 `ZCode` 后面的那一段）。
pub const LABEL: &str = "国内版";

/// OAuth / 领取链路里的 `provider` 取值（参考实现的 `ProviderId`）。
///
/// 它同时是 `/oauth/cli/init` 请求体里的 `provider`、`/oauth/cli/poll`
/// 响应里那个分支键（国内版读 `data.bigmodel.access_token`）。
/// **不是**我们的 provider id —— 这两个命名空间别混。
pub const UPSTREAM_PROVIDER: &str = "bigmodel";

/// zcode 平面基址（登录 / 领取 / 客户端配置；**两地相同**）。
pub const ZCODE_ORIGIN: &str = "https://zcode.z.ai";

/// 推理平面：OpenAI 兼容基址（**不含**尾斜杠）。
pub const OPENAI_BASE_URL: &str = "https://open.bigmodel.cn/api/coding/paas/v4";

/// 推理平面：Anthropic 兼容基址（**不含**尾斜杠）。
pub const ANTHROPIC_BASE_URL: &str = "https://open.bigmodel.cn/api/anthropic";

/// 开放平台**监控平面**基址（额度窗口读数用，见 `monitor.rs`）。
///
/// ── 为什么是这个域 ──────────────────────────────────────────
/// `/api/monitor/usage/quota/limit` 是**未公开**端点，第三方实现给出的是
/// 一对域，且多个独立项目完全一致：国际 `api.z.ai`、国内 `open.bigmodel.cn`
/// （CodexBar 的 z.ai 文档、opencode-glm-quota 的 `PI_ZAI_CODING_CN_USAGE_ENDPOINT`、
/// zai-limits 的说明）。国内那个正是本模块 `OPENAI_BASE_URL` 的域 ——
/// 也就是说监控平面与**推理平面同域**，只是路径不同（`/api/monitor/...`
/// vs `/api/coding/paas/v4/...`）。
///
/// `ZCODE_MONITOR_BASE_URL` 可覆盖（与 `OPENAI_BASE_URL` 同一个口子：上游改域
/// 时用户能自己救急，不必等发版）。
pub const MONITOR_BASE_URL: &str = "https://open.bigmodel.cn";

/// 编码套餐业务域（凭证换取用，见 `coding_key.rs`）。
///
/// ── 国内版为什么是 `bigmodel.cn` 而不是 `open.bigmodel.cn` ──
/// 参考实现里这两个域是分开的：它的 `ProviderDef.bizHost` 字段是
/// `open.bigmodel.cn`（那是给另一处「API Key 解析」用的），而真正跑登录
/// 换取的 `resolver.resolveCodingPlanCredential` **硬编码**了
/// `https://bigmodel.cn`。本常量服务的正是后者那条链，因此取后者。
/// 两个域实测都能响应 `/api/biz/*`（假令牌下返回同一种 401 文案），
/// 但既然有实测跑通的那一个，就没有理由去猜另一个。
pub const BIZ_HOST: &str = "https://bigmodel.cn";

/// 本模块的环境变量前缀（国内 `ZCODE_`、国际 `ZCODE_INTL_`）。
///
/// 两家都带前缀：不能两地共用一个名字，那会让「只想给一家配代理」变成
/// 「两地一起改」（与 AutoClaw 同一条理由）。
pub const ENV_PREFIX: &str = "ZCODE_";

/// 本模块账号记录 id 的**前缀**（id 生成用）。
///
/// 带前缀能让两地的记录天然不相交 —— 同一个人在国内 / 国际两套系统里的
/// userId 完全可能相同（与 AutoClaw 国际版同一处境），撞了的话存储层的撞 id
/// 保护会拒绝写入，而「两地账号并存」正是两个 provider 建模的意义之一。
pub const ACCOUNT_ID_PREFIX: &str = "zcode-user-";

/// 读本模块的环境变量覆盖（空值视为未设置）。
///
/// 返回 None 表示没有覆盖 —— 调用方回落到上面那几个常量基址。
pub fn env_override(name: &str) -> Option<String> {
    let key = format!("{ENV_PREFIX}{name}");
    std::env::var(key)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}
