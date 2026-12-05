package dev.agate.android.ui.tasks

import android.widget.Toast
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.agate.android.data.CheckinCenter
import dev.agate.android.data.CheckinOps
import dev.agate.android.data.ClaimVerificationOps
import dev.agate.android.data.PresetRegistry
import dev.agate.core.GatewayPrefs
import dev.agate.android.ui.components.AgateBadge
import dev.agate.android.ui.components.AgateSubPageHeader
import dev.agate.android.ui.components.BadgeTone
import dev.agate.android.ui.components.StatCell
import dev.agate.android.ui.components.AgateStatRow
import dev.agate.android.ui.theme.AgateType
import dev.agate.android.ui.theme.agateColors
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/* ── 活动福利 ── */

/** 一次待领取任务：账号 + 指定套餐 id（空 = 内核挑最高优先级）。 */
private data class PendingClaim(val accountId: String, val name: String, val planId: String)

/** 一份已取到的风控配置（弹滑块所需）。 */
private data class CaptchaCfg(val prefix: String, val region: String, val sceneId: String)

/**
 * 一次 broker 领取会话（`/api/zcode/claim-verification*`）。
 *
 * ── 为什么需要它 ──────────────────────────────────────────────
 * 走 broker 时领取请求会**挂起**（内核 `prepare` 在等界面把验证结果交回来），
 * 所以「发领取」与「跑滑块」是并发的两件事，需要一个共享的小状态把两边接起来：
 * `requestId`（回传时要用）、`live`（领取返回后心跳就该停）。
 *
 * `clientId` 必须在整个会话里**稳定**：内核按它认「谁领走了这条任务」，
 * 换了就等于换了个界面，回传会被判成不匹配。
 */
private class BrokerSession {
    val clientId: String = "android-" + UUID.randomUUID().toString()

    /** 领到的任务 id（回传时要用；null = 还没领到）。 */
    var requestId: String? = null

    /** 领取请求已返回（或会话结束）后置 false，心跳协程据此退出。 */
    var live: Boolean = true
}

@Composable
internal fun PlanCard(
    snap: CheckinCenter.Snap,
    busyKey: String?,
    onBusy: (String?) -> Unit,
    onToast: (String) -> Unit,
) {
    val C = agateColors()
    val scope = rememberCoroutineScope()
    val previews = remember { mutableStateMapOf<String, JSONArray>() }
    // 待弹滑块的任务 + 其配置：非 null 时才显示 ZcodeCaptchaSheet
    var pending by remember { mutableStateOf<Pair<PendingClaim, CaptchaCfg>?>(null) }
    // 非 null = 这次领取走 broker（领取请求挂起等界面回传）；null = 走存量路
    var broker by remember { mutableStateOf<BrokerSession?>(null) }

    fun preview(acc: CheckinCenter.PlanAccount) {
        val key = "${acc.id}:preview"
        if (busyKey != null) return
        onBusy(key)
        scope.launch {
            val r = CheckinOps.planPreview(acc.id)
            onBusy(null)
            if (r.ok) {
                val plans = r.data?.optJSONArray("plans") ?: JSONArray()
                previews[acc.id] = plans
                if (plans.length() == 0) {
                    val deployed = r.data?.optBoolean("deployed") ?: true
                    val marketingError = r.data?.optString("marketingError").orEmpty()
                    onToast(
                        if (!deployed) "发现套餐失败：${marketingError.ifBlank { "本区未部署" }}"
                        else "${acc.name} 当前没有可领套餐"
                    )
                }
            } else {
                onToast("${acc.name} 探测失败：${r.error ?: "未知"}")
            }
        }
    }

    /** 领取结果的处理（存量路与 broker 路共用）。 */
    fun settleClaim(task: PendingClaim, r: CheckinOps.OpResult) {
            // 失败也是 HTTP 200，靠 ok / failure 字段判；
            // already_claimed = 这份套餐已经到手（可能别处领的），与成功等价落定。
            val ok = r.data?.optBoolean("ok") ?: false
            val failure = r.data?.optString("failure").orEmpty()
            val settled = ok || failure == "already_claimed"
            if (settled) {
                val marketingError = r.data?.optString("marketingError").orEmpty()
                onToast(
                    if (ok) "${task.name} 已领取套餐"
                    else "${task.name} 这份今天已领过" +
                        if (marketingError.isNotBlank()) "（回执待补：$marketingError）" else ""
                )
                CheckinCenter.refreshOnce()
            } else {
                val label = r.data?.optString("failureLabel").orEmpty()
                val message = r.data?.optString("message").orEmpty()
                onToast(
                    "${task.name} 未领到：" +
                        (label.ifBlank { message }.ifBlank { r.error ?: "未知原因" })
                )
            }
    }

    /**
     * broker 的心跳协程：按内核给的 `pollMs` 轮询领任务。
     *
     * 领到任务时把它的 `requestId` 记进会话，并**用任务自带的风控配置**刷新滑块
     * 弹层（那份与内核登记时用的是同一份，比 `planCaptchaConfig` 更权威）。
     */
    suspend fun pollBroker(task: PendingClaim, session: BrokerSession) {
        var waitMs = 5_000L
        while (session.live) {
            val data = ClaimVerificationOps.poll(
                clientId = session.clientId,
                ready = true,
                accountId = task.accountId,
                provider = ClaimVerificationOps.providerOf(task.accountId),
            )
            if (data != null) {
                data.optLong("pollMs", 5_000L).let { waitMs = it.coerceIn(1_000L, 15_000L) }
                data.optJSONObject("task")?.let { item ->
                    session.requestId = item.optString("requestId")
                    item.optJSONObject("config")?.let { cfg ->
                        val p = cfg.optString("prefix")
                        val s = cfg.optString("sceneId")
                        if (p.isNotBlank() && s.isNotBlank()) {
                            pending = task to CaptchaCfg(p, cfg.optString("region"), s)
                        }
                    }
                }
            }
            delay(waitMs)
        }
    }

    /**
     * 发领取（**不带**验证码串）—— 内核会在 `prepare` 里挂起等界面回传。
     *
     * 返回后无论成败都要把会话收掉（`live = false` 停心跳、`broker = null` 让
     * 后续的滑块结果回落到存量路）：broker 这条路只在「领取还挂着的这段时间」
     * 有意义。
     */
    suspend fun claimViaBroker(task: PendingClaim, session: BrokerSession) {
        val r = CheckinOps.planClaim(task.accountId, task.planId)
        session.live = false
        broker = null
        onBusy(null)
        settleClaim(task, r)
    }

    /** 真正发领取请求。`param` / `region` 来自滑块；空串 = 上游此刻不要验证码。 */
    fun doClaim(task: PendingClaim, param: String, region: String) {
        val key = "${task.accountId}:claim"
        onBusy(key)
        scope.launch {
            val r = CheckinOps.planClaim(
                task.accountId,
                task.planId,
                captchaVerifyParam = param,
                captchaRegion = region,
            )
            onBusy(null)
            settleClaim(task, r)
        }
    }


    /** 领取前置：取风控配置，决定直接领还是先弹滑块。 */
    fun prepareClaim(acc: CheckinCenter.PlanAccount, planId: String) {
        if (busyKey != null) return
        val task = PendingClaim(acc.id, acc.name, planId)
        val key = "${acc.id}:config"
        onBusy(key)
        scope.launch {
            val r = CheckinOps.planCaptchaConfig(acc.id)
            onBusy(null)
            if (!r.ok) {
                // 配置取不到不该堵死领取：空码发一次，让内核/上游给最终判据
                doClaim(task, "", "")
                return@launch
            }
            val data = r.data
            val enabled = data?.optBoolean("enabled") ?: false
            val prefix = data?.optString("prefix").orEmpty()
            val region = data?.optString("region").orEmpty()
            val sceneId = data?.optString("sceneId").orEmpty()
            if (enabled && prefix.isNotBlank() && sceneId.isNotBlank()) {
                // ── 走 broker：领取请求挂起，界面领任务跑滑块再回传 ──────
                // 顺序有讲究：**先起心跳把界面登记成 ready，再发领取** ——
                // 内核 `prepare` 登记任务时要找得到一个 ready 且范围对得上的界面，
                // 反过来发会稳定拿到 428（没有可用的验证界面）。
                val session = BrokerSession()
                broker = session
                pending = task to CaptchaCfg(prefix, region, sceneId)
                onBusy("${task.accountId}:claim")
                scope.launch { pollBroker(task, session) }
                scope.launch { claimViaBroker(task, session) }
            } else {
                // 上游说不用码，或配置不全（弹也弹不出来）：直接空码领取
                doClaim(task, "", "")
            }
        }
    }



    /** 今天领过几份：本地台账 `claimPlans` 按北京时间日界逐份比对。 */
    fun claimedToday(acc: CheckinCenter.PlanAccount): Int {
        val today = beijingDateKey(System.currentTimeMillis())
        return acc.claimPlans.values.count { beijingDateKey(it) == today }
    }

    TaskCard {
        TaskCardHeader(
            title = "活动福利",
            subtitle = "限时体验套餐 · 逐份查看与领取",
        )
        if (snap.plans.isEmpty()) {
            Spacer(Modifier.height(6.dp))
            Text("没有 ZCode 账号", style = AgateType.BodyS, color = C.textDim)
        }
        snap.plans.forEach { acc ->
            val claimed = claimedToday(acc)
            TaskRow(
                title = acc.name,
                avatarColorKey = "zcode",
                letters = "ZC",
                providerId = "zcode",
                label = PresetRegistry.labelOf("zcode"),
                subtitle = PresetRegistry.labelOf("zcode") + " · " +
                    if (claimed > 0) "今天已领 $claimed 份" else "今天未领",
            ) {
                TaskBtn(
                    if (busyKey == "${acc.id}:preview") "…" else "套餐明细",
                    outlined = true,
                    enabled = busyKey == null,
                ) { preview(acc) }
                TaskBtn(
                    if (busyKey == "${acc.id}:claim" || busyKey == "${acc.id}:config") "…" else "去领取",
                    primary = true,
                    enabled = busyKey == null,
                ) { prepareClaim(acc, "") }
            }
            previews[acc.id]?.let { plans ->
                if (plans.length() > 0) {
                    Column(
                        verticalArrangement = Arrangement.spacedBy(5.dp),
                        modifier = Modifier.padding(start = 8.dp, bottom = 4.dp, end = 2.dp),
                    ) {
                        for (i in 0 until plans.length()) {
                            val plan = plans.optJSONObject(i) ?: continue
                            val ents = plan.optJSONArray("entitlements")
                            val first = ents?.optJSONObject(0)
                            TaskSubRow {
                                Column(Modifier.weight(1f)) {
                                    Text(
                                        plan.optString("name").ifBlank { plan.optString("planId") },
                                        color = C.textMain,
                                        fontSize = 12.sp,
                                    )
                                    if (first != null) {
                                        Text(
                                            first.optString("showName") + " " +
                                                "${first.optInt("grantUnits")} ${first.optString("unitType")}",
                                            style = AgateType.Caption,
                                            color = C.textDim,
                                        )
                                    }
                                }
                                TaskTag("优先级 ${plan.optInt("priority")}", C.blue)
                                val source = plan.optJSONArray("marketingCampaignIds")
                                if (source != null && source.length() > 0) {
                                    TaskTag("活动", C.amber)
                                }
                                val planId = plan.optString("planId")
                                Text(
                                    if (busyKey == "${acc.id}:claim") "…" else "领",
                                    color = C.accent,
                                    fontSize = 12.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    modifier = Modifier
                                        .padding(start = 6.dp)
                                        .clickable(enabled = busyKey == null) {
                                            prepareClaim(acc, planId)
                                        },
                                )
                            }
                        }
                    }
                }
            }
        }
        Spacer(Modifier.height(6.dp))
        TaskFold(
            "按钮始终可点，不按「今天领过没」堵死入口 —— 上游是按**套餐**判已领取的" +
                "（领了 A 之后 B 照样能领）。「去领取」领当前最高优先级的一份，套餐明细里每份可单独领。" +
                "领取要过阿里云滑块时会弹官方验证，验证串只用于本次领取；上游说不用码时直接领。"
        )
    }

    // 滑块弹层：解出不透明验证串后交给 broker 回传（会话已结束则回落到存量路
    // 「带着 param 再发一次领取」）；取消则如实回 cancelled。
    pending?.let { (task, cfg) ->
        ZcodeCaptchaSheet(
            prefix = cfg.prefix,
            region = cfg.region,
            sceneId = cfg.sceneId,
            onDismiss = {
                pending = null
                val session = broker
                val requestId = session?.requestId
                if (session != null && requestId != null) {
                    broker = null
                    session.live = false
                    scope.launch {
                        ClaimVerificationOps.complete(
                            requestId = requestId,
                            clientId = session.clientId,
                            accountId = task.accountId,
                            planId = task.planId,
                            provider = ClaimVerificationOps.providerOf(task.accountId),
                            status = "cancelled",
                        )
                    }
                }
            },
            onParam = { param ->
                pending = null
                val session = broker
                val requestId = session?.requestId
                if (session != null && requestId != null) {
                    // broker 还活着：回传给正在等它的那次领取（不再自己发领取）
                    scope.launch {
                        ClaimVerificationOps.complete(
                            requestId = requestId,
                            clientId = session.clientId,
                            accountId = task.accountId,
                            planId = task.planId,
                            provider = ClaimVerificationOps.providerOf(task.accountId),
                            status = "verified",
                            param = param,
                        )
                    }
                } else {
                    // 会话已结束（内核 428 / 领取已返回）：回落到存量路
                    doClaim(task, param, cfg.region)
                }
            },
        )
    }
}

