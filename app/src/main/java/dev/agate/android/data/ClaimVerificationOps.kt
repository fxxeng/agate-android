package dev.agate.android.data

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject

/**
 * ZCode 领取验证 **broker** 的客户端侧（`/api/zcode/claim-verification*`）。
 *
 * ── 这条链路在解决什么 ────────────────────────────────────────
 * 存量领取是「前端先过阿里云滑块、把 `captchaVerifyParam` 交给内核再发领取」。
 * 那条路有个漏洞：前端手里那枚 param 可以被拿去领**别的**套餐，而阿里云的
 * proof 是**一次一用**的。上游 3.6.2 换成了 broker：领取请求**挂起**并登记
 * 一条待验证任务，界面按心跳轮询领走它、在页面里跑官方 SDK、把结果交回来，
 * 领取才继续 —— 验证结果因此**只交给正在等它的那一次领取**。
 *
 * ── 三个入口的分工 ────────────────────────────────────────────
 *   · [capabilities] —— broker 的能力声明（界面据此决定要不要起验证器）。
 *   · [poll] —— 界面心跳 + 领任务。**不查上游、不读账号凭证**，只在本机两张表
 *     之间倒手，因此可以按 `pollMs` 频繁调。
 *   · [complete] —— 回传验证结果。只接受**独占领取本任务**的那个界面
 *     （clientId / accountId / planId / provider 逐条比对）。
 *
 * ── `provider` 从哪来（判据只有一处）──────────────────────────
 * 内核按账号记录上的 `provider` 决定这条领取属于哪家，而本层的账号对象
 * （`CheckinCenter.PlanAccount`）没有 provider 字段 —— 用**账号 id 前缀**推：
 * 内核生成 id 时按 `site::ACCOUNT_ID_PREFIX` 加前缀（国内 `zcode-user-`、
 * 国际 `zcode-intl-user-`），这是那条链上唯一稳定的事实来源。
 * 认不出的前缀按国内版收（与内核端点的缺省口径一致）。
 *
 * ── 与 `CheckinOps.planCaptchaConfig` 的关系 ──────────────────
 * 那条取的是**上游**的风控配置（`prefix` / `sceneId` / `region`，弹滑块要用）。
 * broker 任务里也带一份（`task.config`），两者同源；界面优先用任务里那份，
 * 拿不到再回落到 `planCaptchaConfig` 的结果。
 */
object ClaimVerificationOps {

    /** broker 的能力声明（`{accountScoped, schema}`）。 */
    suspend fun capabilities(): JSONObject? = withContext(Dispatchers.IO) {
        CheckinOps.getData("/api/zcode/claim-verification")
    }

    /**
     * 界面心跳 + 领任务。
     *
     * `accountId` 与 `provider` 是界面声明的**服务范围**，两者必须同时给或同时
     * 空（半声明的范围会被内核拒）。返回的 `task` 非 null 时要记下它的
     * `requestId`，回传时要用。
     */
    suspend fun poll(
        clientId: String,
        ready: Boolean,
        accountId: String = "",
        provider: String = "",
    ): JSONObject? = withContext(Dispatchers.IO) {
        val body = JSONObject().apply {
            put("clientId", clientId)
            put("ready", ready)
            if (accountId.isNotBlank() && provider.isNotBlank()) {
                put("accountId", accountId)
                put("provider", provider)
            }
        }
        val r = CheckinOps.post("/api/zcode/claim-verification/poll", body)
        if (r.ok) r.data else null
    }

    /**
     * 回传验证结果。
     *
     * `status` 取 `verified` / `cancelled` / `timeout` / `failed`；`param` 只在
     * `verified` 时给（它会被内核原样写进请求头，所以内核会拒掉带 CR/LF/NUL 的值）。
     *
     * 返回的 `accepted: false` + `reason: "expired"` 是**成功响应**（任务已过期或
     * 已被摘掉），不是错误 —— 过期回传不该让界面以为网络坏了。
     */
    suspend fun complete(
        requestId: String,
        clientId: String,
        accountId: String,
        planId: String,
        provider: String,
        status: String,
        param: String = "",
        message: String = "",
    ): JSONObject? = withContext(Dispatchers.IO) {
        val body = JSONObject().apply {
            put("requestId", requestId)
            put("clientId", clientId)
            put("accountId", accountId)
            put("planId", planId)
            if (provider.isNotBlank()) put("provider", provider)
            put("status", status)
            if (param.isNotBlank()) put("param", param)
            if (message.isNotBlank()) put("message", message)
        }
        val r = CheckinOps.post("/api/zcode/claim-verification/complete", body)
        if (r.ok) r.data else null
    }

    /** 账号 id → provider id（判据见类头的「provider 从哪来」）。 */
    fun providerOf(accountId: String): String =
        if (accountId.startsWith("zcode-intl-user-")) "zcode-intl" else "zcode"
}
