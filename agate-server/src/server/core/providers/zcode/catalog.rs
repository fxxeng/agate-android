//! ZCode 的**远程官方模型目录**（对齐上游 3.6.2 的 `models.rs`）。
//!
//! ── 为什么从静态表改成远程目录 ──────────────────────────────
//! 旧实现是硬编码的静态表，`supports_model_refresh()` 如实报 `false` —— 理由是
//! 「上游没有列模型的公开接口」。那个前提在 3.6.x 被推翻了：官方客户端的模型
//! 配置由 `GET {zcode}/api/v1/client/configs` 下发的一个**固定 CDN 地址**给出
//! （国内 `cdn-zcode.z.ai`），里面按 `providerId` 列出当前套餐通道真正可用的
//! 模型与规格（上下文 / 输出上限 / 思考档位 / 图片视频能力）。
//!
//! 继续用静态表有两个代价：新模型发布要等我们发版；规格靠转录会被证伪（旧表的
//! `glm-5.1` 输出上限就标错过，见 `models.rs` 里 `Spec` 的说明）。
//!
//! ── 两个地区读两份不同的配置 ─────────────────────────────────
//!   · 国内：先取 `client/configs` 的 `configs.builtin_provider_config_json`
//!     （上游给的是一个 CDN 地址），校验它落在**固定 CDN** 上再下载；
//!   · 国际：直接读官方公开仓库 `zai-org/ZCode` 的
//!     `config/provider/zcode-builtin.json`（上游 intl 版的做法）。
//!
//! 两条路都只读**模型事实**：配置既不授予访问资格，也不能自选网络来源
//! （下载地址必须过 [`allowed_config_url`] 的白名单）。
//!
//! ── 按套餐通道取 providerId ─────────────────────────────────
//! 同一个账号走两条通道时可用模型不同（见 `zcode::plan` 的模块头），配置里按
//! `providerId` 分组：
//!   · 编码套餐（默认）→ `account:bigmodel-individual-coding-plan`
//!   · 套餐池（Start Plan）→ 先试 `account:bigmodel-start-plan`，空则退
//!     `account:zai-start-plan`
//!
//! ── 套餐池额外按**账单**收窄 ────────────────────────────────
//! 套餐池通道上，配置给的只是「这个通道理论上支持什么」；账号真正能用哪些由
//! 账单决定（`usage_billing`）。因此上游在拿到账单模型名后**只保留**账单里
//! 有的那些 —— 配置里多出来的模型对当前账号不可用，列出来只会让用户点了报错。
//! 账单为空而配置有模型时**不覆盖旧目录**（那意味着账单没读到，不是「这个账号
//! 一个模型都没有」）。
//!
//! ── 失败语义：保留上次成功拉取的缓存 ────────────────────────
//! 拉取失败（网络 / 上游没下发 / 格式认不出）时**保留上一次成功拉取的缓存**：
//! 没有静态兜底（见 `adapter::list_models`）—— 清单只有官方目录一个事实来源。
//! 区分两种「没拿到」：成功的空清单按空收，读取失败才算失败（上游同一处口径）。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic，取值一律走 Option 链。

use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};

use crate::server::core::auth_http::send_raw;
use crate::server::core::proxies::ResolvedProxy;
use crate::server::errors::GatewayError;

use super::site;

/// 官方模型配置的**固定 CDN**（国内版）。
///
/// 下载地址来自上游响应，因此必须钉住白名单：只认 `https`、无用户名密码、
/// origin 恰好是这个 CDN、无 fragment。少一条都可能让上游（或一个被玩坏的
/// 上游响应）把我们的下载指向任意地址。
const CDN_ORIGIN: &str = "https://cdn-zcode.z.ai";

/// 单次请求超时（上游 intl 版取 15 秒；国内版取配置与下载各一次）
const REQUEST_TIMEOUT_MS: u64 = 15_000;

/// 目录缓存 TTL（上游取 10 分钟）。
const CACHE_TTL_MS: i64 = 10 * 60_000;

/// 配置里的条目数上限（防御畸形或恶意的上游响应）
const MAX_ITEMS: usize = 4096;
/// 模型 id 数量上限
const MAX_MODELS: usize = 1024;
/// 全局匹配规则上限
const MAX_GLOBAL_RULES: usize = 256;

/// 缓存条目：按「套餐通道」分开存（两条通道的可用模型不同）。
#[derive(Clone)]
struct Snapshot {
    models: Arc<Vec<Value>>,
    fetched_at: i64,
}

static SNAPSHOTS: OnceLock<RwLock<Vec<(&'static str, Snapshot)>>> = OnceLock::new();

fn snapshots() -> &'static RwLock<Vec<(&'static str, Snapshot)>> {
    SNAPSHOTS.get_or_init(|| RwLock::new(Vec::new()))
}

fn read_snapshot(plan: &'static str) -> Option<Snapshot> {
    let guard = match snapshots().read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard
        .iter()
        .find(|(key_plan, _)| *key_plan == plan)
        .map(|(_, snapshot)| snapshot.clone())
}

fn write_snapshot(plan: &'static str, models: Vec<Value>) {
    let mut guard = match snapshots().write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let snapshot = Snapshot {
        models: Arc::new(models),
        fetched_at: crate::server::logging::now_ms(),
    };
    if let Some(slot) = guard.iter_mut().find(|(key_plan, _)| *key_plan == plan) {
        slot.1 = snapshot;
    } else {
        guard.push((plan, snapshot));
    }
}

/// 当前缓存的目录（没有缓存时给 `None`，调用方返回空清单 —— 没有静态兜底）。
///
/// `plan` 是账号的通道（`zcode::PLAN_CODING` / `PLAN_START`）—— 两条通道的
/// 可用模型不同，缓存必须分开，否则切通道后模型页会显示另一条通道的清单。
pub fn cached(plan: &str) -> Option<Vec<Value>> {
    let key = plan_key(plan);
    read_snapshot(key).map(|snapshot| snapshot.models.as_ref().clone())
}

/// 最近一次成功刷新落在哪个通道（进程级）。
///
/// `list_models()` 是同步函数、也没有账号上下文，无法知道界面上点的是哪一家账号的
/// 哪条通道；但一次「获取模型」只刷新一条通道，把那次落地的通道记下来，列表就讀
/// 同一个槽。否则活动套餐账号刷新后模型存进 `PLAN_START`、列表却去读 `PLAN_CODING`，
/// 表现就是「提示拉取到了但清单是空的」。
static LAST_PLAN: OnceLock<RwLock<&'static str>> = OnceLock::new();

fn last_plan() -> &'static RwLock<&'static str> {
    LAST_PLAN.get_or_init(|| RwLock::new(super::PLAN_CODING))
}

/// 列表读的缓存槽：跟随最近一次刷新；从未刷新过时按编码套餐（与缺省通道一致）。
pub fn cached_current() -> Option<Vec<Value>> {
    let plan = last_plan()
        .read()
        .map(|value| *value)
        .unwrap_or(super::PLAN_CODING);
    cached(plan)
}

/// 通道名 → 缓存键（只认那两个常量，其余按编码套餐收，与 `plan_of` 同口径）
fn plan_key(plan: &str) -> &'static str {
    if plan.trim() == super::PLAN_START {
        super::PLAN_START
    } else {
        super::PLAN_CODING
    }
}

/// 配置里本通道的 `providerId`（按通道二选一，见模块头）。
fn provider_ids(plan: &str) -> &'static [&'static str] {
    if plan_key(plan) == super::PLAN_START {
        // 套餐池：先试国内那个，空则退国际那个（上游同序）
        &["account:bigmodel-start-plan", "account:zai-start-plan"]
    } else {
        &["account:bigmodel-individual-coding-plan"]
    }
}

/// 拉取并落地官方目录。
///
/// `account` 是账号会话（要 `auth.accessToken` 与 `zcodePlan`）；`force` 跳过
/// TTL。返回 `Ok(条目数)`；上游没给可用清单时返回 `Ok(0)`（调用方保留上次缓存）。
pub async fn refresh(
    account: &Value,
    proxy: Option<&ResolvedProxy>,
    force: bool,
) -> Result<usize, GatewayError> {
    let plan = super::plan_of(account);
    let key = plan_key(plan);
    if !force {
        if let Some(snapshot) = read_snapshot(key) {
            if snapshot.fetched_at > 0
                && crate::server::logging::now_ms().saturating_sub(snapshot.fetched_at)
                    < CACHE_TTL_MS
            {
                return Ok(snapshot.models.len());
            }
        }
    }
    // 国内版：先问 `client/configs` 要 CDN 地址，再下载（国际版直接读公开仓库，
    // 见 `zcode_intl::catalog`）。
    let document = released_via_configs(proxy).await?;
    let (mut models, global_rules) = configured(&document, provider_ids(plan))?;
    if key == super::PLAN_START {
        // 套餐池：按账单收窄（见模块头）。账单读不到就不收窄 —— 那不是
        // 「这个账号一个模型都没有」，而是「我们没读到账单」。
        if let Ok(data) = super::balance::billing_plans(account, proxy).await {
            let names = billing_model_names(&data);
            if !names.is_empty() {
                // 2026-12 上游 0.1.8：账单里有、目录没列的模型要**补进来**
                // （静态规格 + 全局规则），而不是直接滤掉；再把不在账单里的清掉。
                for name in &names {
                    if models.iter().any(|model| {
                        model
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| id.eq_ignore_ascii_case(name))
                    }) {
                        continue;
                    }
                    let base = super::models::static_item(name);
                    let display = base
                        .as_ref()
                        .and_then(|model| model.get("name").and_then(Value::as_str))
                        .filter(|_| name.chars().all(|ch| !ch.is_ascii_uppercase()))
                        .unwrap_or(name.as_str())
                        .to_string();
                    let mut extra = base.unwrap_or_else(|| json!({ "supportsToolCall": true }));
                    extra["id"] = json!(name.to_ascii_lowercase());
                    extra["name"] = json!(display);
                    for (matcher, config) in &global_rules {
                        if matcher.is_match(name) {
                            apply_spec(&mut extra, config);
                        }
                    }
                    models.push(extra);
                }
                models.retain(|model| {
                    model
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| names.iter().any(|name| name.eq_ignore_ascii_case(id)))
                });
            }
        }
    }
    let count = models.len();
    write_snapshot(key, models);
    // 列表与这次刷新读同一个槽（理由见 `LAST_PLAN`）。
    if let Ok(mut guard) = last_plan().write() {
        *guard = key;
    }
    Ok(count)
}

/// 国内版：先问 `client/configs` 要 CDN 地址，再下载（见模块头）。
async fn released_via_configs(proxy: Option<&ResolvedProxy>) -> Result<Value, GatewayError> {
    let url = format!(
        "{}/api/v1/client/configs?app_version={}&platform={}",
        site::ZCODE_ORIGIN,
        super::claim::urlencode(&super::claim::app_version()),
        super::claim::urlencode(super::claim::platform()),
    );
    let headers = super::adapter::identity_headers(None);
    let response = send_raw("GET", &url, None, &headers, proxy, Some(REQUEST_TIMEOUT_MS))
        .await
        .map_err(|error| {
            if error.is_timeout() {
                GatewayError::with_status(504, "ZCode 模型配置查询超时")
            } else {
                GatewayError::with_status(502, format!("ZCode 模型配置查询失败: {error}"))
            }
        })?;
    if !(200..300).contains(&response.status) {
        return Err(GatewayError::with_status(
            502,
            format!("ZCode 模型配置查询失败: HTTP {}", response.status),
        ));
    }
    let payload = response.payload.unwrap_or(Value::Null);
    let raw = payload
        .pointer("/data/configs/builtin_provider_config_json")
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 未返回官方模型配置地址"))?;
    let target = allowed_config_url(raw)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 模型配置地址超出固定官方 CDN"))?;
    download_json(&target, proxy).await
}

/// 下载并解析一份 JSON 配置。
async fn download_json(url: &str, proxy: Option<&ResolvedProxy>) -> Result<Value, GatewayError> {
    let response = send_raw("GET", url, None, &[], proxy, Some(REQUEST_TIMEOUT_MS))
        .await
        .map_err(|error| {
            if error.is_timeout() {
                GatewayError::with_status(504, "ZCode 官方模型配置下载超时")
            } else {
                GatewayError::with_status(502, format!("ZCode 官方模型配置下载失败: {error}"))
            }
        })?;
    if !(200..300).contains(&response.status) {
        return Err(GatewayError::with_status(
            502,
            format!("ZCode 官方模型配置下载失败: HTTP {}", response.status),
        ));
    }
    response
        .payload
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 官方模型配置不是有效 JSON"))
}

/// 配置地址白名单（见 [`CDN_ORIGIN`] 的说明）。
///
/// 只认 `https`、无用户名密码、origin 恰好等于固定 CDN、无 fragment。
/// 解析不出或任一条不满足都返回 `None` —— 那时**不下载**，而不是「退而求其次
/// 试一下」。
fn allowed_config_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.origin().ascii_serialization() != CDN_ORIGIN
    {
        return None;
    }
    Some(parsed.to_string())
}

/// 从配置里取本通道的模型清单（按 `providerId` 分组，见模块头）。
///
/// 规则与上游逐条相同：
///   · `providerConfigRules.providerRules[]` 的 `builtinModelIds` 给出通道级清单；
///   · `modelConfigRules.builtinProviderModelRules[]` 按模型逐条覆盖，
///     `config.enabled == false` 的**剔除**；
///   · `modelConfigRules.modelRules[]` 是全局匹配规则（正则），命中的补规格；
///   · 通道在配置里**完全没出现**时报错（那意味着我们认错了通道名，
///     拿一份空清单覆盖旧目录会把用户的模型页清空）。
fn configured(
    document: &Value,
    provider_ids: &[&str],
) -> Result<(Vec<Value>, Vec<(regex::Regex, Value)>), GatewayError> {
    let config = &document["config"];
    if !config.is_object() {
        return Err(GatewayError::with_status(502, "ZCode 模型配置缺少 config"));
    }
    let rules = items(&config["providerConfigRules"]["providerRules"], true)?;
    let model_rules = &config["modelConfigRules"];
    let per_model = items(&model_rules["builtinProviderModelRules"], true)?;

    let mut ids: Vec<String> = Vec::new();
    let mut found = false;
    for rule in rules
        .iter()
        .filter(|rule| provider_ids.contains(&rule["providerId"].as_str().unwrap_or("")))
    {
        found = true;
        for value in items(
            rule.get("builtinModelIds")
                .unwrap_or(&rule["config"]["builtinModelIds"]),
            false,
        )? {
            add_id(&mut ids, model_id(value)?);
        }
    }
    let mut disabled: Vec<String> = Vec::new();
    for rule in per_model
        .iter()
        .filter(|rule| provider_ids.contains(&rule["providerId"].as_str().unwrap_or("")))
    {
        found = true;
        let name = model_id(&rule["modelId"])?;
        if rule["config"]["enabled"] == false {
            add_id(&mut disabled, name);
        } else {
            add_id(&mut ids, name);
        }
    }
    if !found {
        return Err(GatewayError::with_status(
            502,
            "ZCode 官方配置未包含当前套餐通道",
        ));
    }
    ids.retain(|name| !disabled.iter().any(|id| id.eq_ignore_ascii_case(name)));
    if ids.len() > MAX_MODELS {
        return Err(GatewayError::with_status(502, "ZCode 当前套餐模型数量过多"));
    }

    // 全局匹配规则：正则按 `^(?:pattern)$` 锚定、大小写不敏感，且限制编译尺寸
    // （上游同一处，防止一个恶意正则把我们的内存吃光）
    let global_rules = items(&model_rules["modelRules"], false)?;
    if global_rules.len() > MAX_GLOBAL_RULES {
        return Err(GatewayError::with_status(502, "ZCode 官方模型匹配规则过多"));
    }
    // 全局规则的 `config` 取 owned：它要在账单收窄时再套到「目录没列、账单单列」的
    // 模型上（见 `refresh`），不能借 `document` 的引用。
    let mut matchers: Vec<(regex::Regex, Value)> = Vec::new();
    let mut pattern_bytes = 0usize;
    for rule in global_rules {
        let pattern = rule["modelMatch"]
            .as_str()
            .filter(|pattern| pattern.len() <= 2048)
            .ok_or_else(|| GatewayError::with_status(502, "ZCode 官方模型匹配规则无效"))?;
        pattern_bytes = pattern_bytes.saturating_add(pattern.len());
        if pattern_bytes > 64 * 1024 {
            return Err(GatewayError::with_status(
                502,
                "ZCode 官方模型匹配规则超过总量限制",
            ));
        }
        let matcher = regex::RegexBuilder::new(&format!("^(?:{pattern})$"))
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .dfa_size_limit(256 * 1024)
            .build()
            .map_err(|_| GatewayError::with_status(502, "ZCode 官方模型匹配规则无法安全解析"))?;
        matchers.push((matcher, rule["config"].clone()));
    }

    let models = ids
        .into_iter()
        .map(|name| {
            // 本地规格表里有这个模型就以它为底（保住有依据的规格与思考档位），
            // 没有就只给工具调用能力 —— 规格由下面的规则补
            let mut model = super::models::static_item(&name)
                .unwrap_or_else(|| json!({ "supportsToolCall": true }));
            model["id"] = json!(name.to_ascii_lowercase());
            model["name"] = json!(name);
            for (matcher, config) in &matchers {
                if matcher.is_match(&name) {
                    apply_spec(&mut model, config);
                }
            }
            for rule in per_model.iter().filter(|rule| {
                provider_ids.contains(&rule["providerId"].as_str().unwrap_or(""))
                    && rule["modelId"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&name))
            }) {
                apply_spec(&mut model, &rule["config"]);
            }
            model
        })
        .collect();
    Ok((models, matchers))
}

/// 一个数组字段（`required` = 不允许缺失/null）
fn items(value: &Value, required: bool) -> Result<&[Value], GatewayError> {
    if value.is_null() && !required {
        return Ok(&[]);
    }
    value
        .as_array()
        .filter(|items| items.len() <= MAX_ITEMS)
        .map(Vec::as_slice)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 官方模型规则格式或数量无效"))
}

/// 一个模型 id（拒绝空串 / 控制字符 / 超长）
fn model_id(value: &Value) -> Result<String, GatewayError> {
    value
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))
        .map(str::to_string)
        .ok_or_else(|| GatewayError::with_status(502, "ZCode 官方模型标识无效"))
}

/// 大小写不敏感地去重加入
fn add_id(ids: &mut Vec<String>, name: String) {
    if !ids.iter().any(|id| id.eq_ignore_ascii_case(&name)) {
        ids.push(name);
    }
}

/// 把配置里的规格写进一条目录项（只写**上游给了**的字段）。
///
/// 三条取值口径照上游：
///   · 能力位（图片 / 视频 / 工具调用）只在上游明确给布尔值时写；
///   · 上下限要 > 0 且 <= 1600 万（防一个离谱的值让下游按它堆历史）；
///   · 思考档位要过白名单（`disabled` → `none`、`enabled` → `high`），
///     且只在拿到非空列表时才写 `supportsReasoning`。
fn apply_spec(model: &mut Value, source: &Value) {
    let properties = &source["properties"];
    for (field, pointer) in [
        ("supportsImages", "/inputFormat/supportsImage"),
        ("supportsVideo", "/inputFormat/supportsVideo"),
        ("supportsToolCall", "/supportsToolCall"),
    ] {
        if let Some(value) = properties.pointer(pointer).and_then(Value::as_bool) {
            model[field] = json!(value);
        }
    }
    for (field, value) in [
        ("maxInputTokens", &properties["contextWindow"]),
        (
            "maxOutputTokens",
            &source["optionSpecs"]["maxOutputTokens"]["max"],
        ),
    ] {
        if let Some(value) = value
            .as_u64()
            .filter(|value| *value > 0 && *value <= 16_000_000)
        {
            model[field] = json!(value);
        }
    }
    if let Some(levels) = source["optionSpecs"]["reasoningLevel"]["values"]
        .as_array()
        .filter(|levels| levels.len() <= 16)
    {
        let mut known: Vec<&str> = Vec::new();
        for level in levels.iter().filter_map(Value::as_str) {
            let mapped = match level {
                "disabled" => "none",
                "enabled" => "high",
                other => other,
            };
            if ["none", "minimal", "low", "medium", "high", "xhigh", "max"].contains(&mapped)
                && !known.contains(&mapped)
            {
                known.push(mapped);
            }
        }
        if !known.is_empty() {
            model["supportsReasoning"] = json!(known.iter().any(|level| *level != "none"));
            model["reasoningLevels"] = json!(known);
        }
    }
}

/// 账单里当前可用的模型名（套餐池收窄用，见模块头）。
///
/// 直接扫 billing 的**原始 `data`**（`plans[].entitlements[]` 与 `balances[]`），
/// 不依赖任何中间投影形状 —— 本项目的余额归一化（`balance::normalize`）会丢掉
/// `capabilities`，因此这里自己读。
///
/// 模型名**不在**一个 `models` 字段里，而是从 `capabilities[]` 读出来的
/// （上游 `usage_sources::models` 的口径）：
///   · `model:glm-5.3` → 取冒号后面那段；
///   · 不含冒号的裸值（`glm-5.3`）→ 整段就是模型名；
///   · 含冒号但不是 `model:` 前缀（`region:cn` 这类）→ 不是模型名，跳过。
/// 一条权益拿不到任何名字时，用它的 `show_name` 兜底（`GLM-5.3 Flash` →
/// `glm-5.3-flash`），且只认 `glm-` 开头的 —— 那才是模型名而不是活动名。
///
/// 只收**未过期**的套餐（`ends_at` 为 0 / 缺失 / 未来都算未过期）；拿不到任何
/// 名字就返回空，调用方因此**不收窄**（那意味着账单没读到，不是「一个模型都没有」）。
fn billing_model_names(data: &Value) -> Vec<String> {
    let now = crate::server::logging::now_ms();
    let mut names: Vec<String> = Vec::new();
    for plan in data["plans"].as_array().into_iter().flatten() {
        // `ends_at` 是 unix **秒**（与领取链路同口径，见 `claim::ClaimablePlan`）
        let ended = plan["ends_at"]
            .as_i64()
            .is_some_and(|at| at > 0 && at * 1000 <= now);
        if ended {
            continue;
        }
        for entitlement in plan["entitlements"].as_array().into_iter().flatten() {
            let mut found = capability_models(entitlement);
            if found.is_empty() {
                let fallback = entitlement["show_name"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .replace(' ', "-");
                if fallback.starts_with("glm-") {
                    found.push(fallback);
                }
            }
            for name in found {
                add_id(&mut names, name);
            }
        }
    }
    names
}

/// 一条权益 / 余额桶的 `capabilities[]` → 模型名（口径见 [`billing_model_names`]）
fn capability_models(value: &Value) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for capability in value["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let capability = capability.trim();
        let model = if capability
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("model:"))
        {
            capability[6..].trim()
        } else if !capability.contains(':') {
            capability
        } else {
            continue;
        };
        let model = model.to_ascii_lowercase();
        if !model.is_empty() && !found.contains(&model) {
            found.push(model);
        }
    }
    found
}

#[cfg(test)]
mod vectors {
    //! 远程目录的判据，钉在**上游配置的真实形状**上（不是手写的想象响应）。
    //!
    //! 三条最要紧的：
    //!   · 下载地址不在固定 CDN 上就**不下载**（那是唯一能让我们被指向任意地址
    //!     的口子）；
    //!   · 通道在配置里没出现要**报错**而不是落地一份空清单（那会把模型页清空）；
    //!   · 套餐池按账单收窄时，账单读不到**不能**把目录清空。

    use super::*;

    #[test]
    fn cn_provider_ids_are_bigmodel_first() {
        // 国内官方配置的通道名（上游 zcode/models.rs 逐字）；套餐池先 bigmodel
        // 再 zai，与国际版只有 zai 那一套刻意不同。
        assert_eq!(
            provider_ids(super::super::PLAN_CODING),
            &["account:bigmodel-individual-coding-plan"]
        );
        assert_eq!(
            provider_ids(super::super::PLAN_START),
            &["account:bigmodel-start-plan", "account:zai-start-plan"]
        );
    }

    #[test]
    fn only_the_fixed_cdn_is_downloadable() {
        assert!(allowed_config_url("https://cdn-zcode.z.ai/a/b.json").is_some());
        // 换协议 / 带凭据 / 带 fragment / 换域 —— 一律不下载
        assert!(allowed_config_url("http://cdn-zcode.z.ai/a.json").is_none());
        assert!(allowed_config_url("https://user:pw@cdn-zcode.z.ai/a.json").is_none());
        assert!(allowed_config_url("https://cdn-zcode.z.ai/a.json#frag").is_none());
        assert!(allowed_config_url("https://evil.example.com/a.json").is_none());
        // 看着像但不是同一个 origin（子域 / 后缀）
        assert!(allowed_config_url("https://cdn-zcode.z.ai.evil.com/a.json").is_none());
        assert!(allowed_config_url("https://x.cdn-zcode.z.ai/a.json").is_none());
    }

    #[test]
    fn a_channel_absent_from_the_config_is_an_error_not_an_empty_catalog() {
        let document = json!({
            "config": {
                "providerConfigRules": {"providerRules": [
                    {"providerId": "account:zai-start-plan", "builtinModelIds": ["glm-5.3"]}
                ]},
                "modelConfigRules": {"builtinProviderModelRules": [], "modelRules": []}
            }
        });
        // 编码套餐的 providerId 不在配置里：报错，绝不落地空清单
        assert!(configured(&document, &["account:bigmodel-individual-coding-plan"]).is_err());
        // 套餐池的两个候选里有一个在，就拿得到
        let models = configured(
            &document,
            &["account:bigmodel-start-plan", "account:zai-start-plan"],
        )
        .expect("套餐池的第二个候选在配置里")
        .0;
        assert_eq!(1, models.len());
    }

    #[test]
    fn disabled_models_are_dropped_and_specs_come_from_the_config() {
        let document = json!({
            "config": {
                "providerConfigRules": {"providerRules": [
                    {"providerId": "account:bigmodel-individual-coding-plan",
                     "builtinModelIds": ["glm-5.3", "glm-4.6"]}
                ]},
                "modelConfigRules": {
                    "builtinProviderModelRules": [
                        {"providerId": "account:bigmodel-individual-coding-plan",
                         "modelId": "glm-4.6", "config": {"enabled": false}}
                    ],
                    "modelRules": [
                        {"modelMatch": "glm-.*", "config": {
                            "properties": {"contextWindow": 128000, "supportsToolCall": true},
                            "optionSpecs": {"maxOutputTokens": {"max": 64000},
                                            "reasoningLevel": {"values": ["disabled", "enabled", "max"]}}
                        }}
                    ]
                }
            }
        });
        let models = configured(&document, &["account:bigmodel-individual-coding-plan"])
            .expect("配置形状正确")
            .0;
        assert_eq!(1, models.len(), "被禁用的模型不出现");
        let model = &models[0];
        assert_eq!("glm-5.3", model["id"]);
        assert_eq!(128000, model["maxInputTokens"]);
        assert_eq!(64000, model["maxOutputTokens"]);
        // 档位过白名单：`disabled` → `none`、`enabled` → `high`
        assert_eq!(json!(["none", "high", "max"]), model["reasoningLevels"]);
        assert_eq!(true, model["supportsReasoning"], "含非 none 档即支持思考");
    }

    #[test]
    fn billing_narrowing_reads_capabilities_and_skips_expired_plans() {
        let data = json!({"plans": [
            {"ends_at": 0, "entitlements": [
                {"capabilities": ["model:glm-5.3", "region:cn", "glm-5.3-flash"]}
            ]},
            // 已过期（unix 秒）：整条套餐不算
            {"ends_at": 1, "entitlements": [{"capabilities": ["model:glm-4.6"]}]},
            // 没有 capabilities：show_name 兜底，且只认 glm- 开头
            {"ends_at": 0, "entitlements": [{"show_name": "GLM-5.2"}]},
            {"ends_at": 0, "entitlements": [{"show_name": "周末活动"}]},
        ]});
        let names = billing_model_names(&data);
        assert!(
            names.contains(&"glm-5.3".to_string()),
            "`model:` 前缀取后段"
        );
        assert!(
            names.contains(&"glm-5.3-flash".to_string()),
            "裸值整段是模型名"
        );
        assert!(names.contains(&"glm-5.2".to_string()), "show_name 兜底");
        assert!(!names.contains(&"glm-4.6".to_string()), "过期套餐不算");
        assert!(
            !names.iter().any(|name| name.contains("周末")),
            "活动名不是模型名"
        );
        assert!(
            !names.contains(&"region:cn".to_string()),
            "非 model: 前缀跳过"
        );
        // 没有 plans 字段 → 空（调用方因此不收窄，而不是清空目录）
        assert!(billing_model_names(&json!({})).is_empty());
    }
}
