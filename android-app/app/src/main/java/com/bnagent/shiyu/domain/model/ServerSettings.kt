package com.bnagent.shiyu.domain.model

import com.bnagent.shiyu.BuildConfig
import kotlinx.serialization.Serializable

/**
 * BN_agent 后端连接设置。
 *
 * - `baseUrl`：如 `http://192.168.0.101:18080`，可带或不带结尾 `/`；
 * - `apiKey`：可空；非空时请求同时携带 `Authorization: Bearer <key>` 与 `X-API-Key`。
 *
 * 默认地址指向本机启动的 BN_agent（HTTP_BIND 默认 18080，手机走局域网 IP）。
 * 若换机器 / 换端口，在「服务器设置」里改即可。
 */
@Serializable
data class ServerSettings(
    val baseUrl: String = DEFAULT_BASE_URL,
    /** debug 包可由 local.properties 的 `shiyu.apiKey` 预置；release 恒为空。 */
    val apiKey: String = BuildConfig.DEFAULT_API_KEY,
) {
    /** 去掉首尾空白与结尾斜杠，供拼 URL 使用。 */
    val normalizedBaseUrl: String
        get() = baseUrl.trim().trimEnd('/')

    val hasApiKey: Boolean
        get() = apiKey.isNotBlank()

    companion object {
        const val DEFAULT_BASE_URL = "http://192.168.0.101:18080"
    }
}

/** 应用级设置（服务器 + 通知）。主题设置见 ui/theme/ThemeSettings。 */
@Serializable
data class AppSettings(
    val server: ServerSettings = ServerSettings(),
    /** 设计规格 4.6：聊天通知默认开（本地演示开关）。总开关，关掉后震动与提示音都不响。 */
    val notificationsEnabled: Boolean = true,
    /** 收到消息时震动。 */
    val vibrateEnabled: Boolean = true,
    /** 震动强度：0 轻 / 1 中 / 2 强（对应 [VibrateStrength]）。 */
    val vibrateStrength: Int = 1,
    /** 收到消息时响提示音。 */
    val soundEnabled: Boolean = true,
    /** 提示音 URI（空字符串 = 系统默认通知音）。 */
    val soundUri: String = "",
) {
    /** 震动强度枚举（设置页展示与落库都用这个序数，避免字符串漂移）。 */
    val vibrateStrengthLevel: VibrateStrength
        get() = VibrateStrength.entries.getOrElse(vibrateStrength) { VibrateStrength.MEDIUM }

    companion object {
        const val DEFAULT_NOTIFICATION_URI = ""
    }
}

/** 三档震动强度；毫秒数用于 `VibrationEffect.createOneShot`。 */
enum class VibrateStrength(val label: String, val durationMs: Long) {
    LIGHT("轻", 25L),
    MEDIUM("中", 60L),
    STRONG("强", 140L),
}
