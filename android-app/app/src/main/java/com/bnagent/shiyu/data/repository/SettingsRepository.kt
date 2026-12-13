package com.bnagent.shiyu.data.repository

import com.bnagent.shiyu.data.local.SettingsStore
import com.bnagent.shiyu.domain.model.AppSettings
import com.bnagent.shiyu.domain.model.ServerSettings
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map

/**
 * 设置仓库：服务器地址 / API Key / 聊天通知开关。
 *
 * 主题设置请继续使用 `LocalThemeController`（architect 的 DataStoreThemeController），
 * 这里不重复持久化。
 */
class SettingsRepository(
    private val store: SettingsStore,
) {
    val settings: Flow<AppSettings> = store.settings

    val serverSettings: Flow<ServerSettings> =
        store.settings.map { it.server }.distinctUntilChanged()

    val notificationsEnabled: Flow<Boolean> =
        store.settings.map { it.notificationsEnabled }.distinctUntilChanged()

    /** 通知明细（震动 / 提示音），供「我」页与消息提醒共用。 */
    val notificationPrefs: Flow<NotificationPrefs> = store.settings
        .map {
            NotificationPrefs(
                enabled = it.notificationsEnabled,
                vibrateEnabled = it.vibrateEnabled,
                vibrateStrength = it.vibrateStrengthLevel,
                soundEnabled = it.soundEnabled,
                soundUri = it.soundUri,
            )
        }
        .distinctUntilChanged()

    suspend fun currentServerSettings(): ServerSettings = serverSettings.first()

    suspend fun currentNotificationPrefs(): NotificationPrefs = notificationPrefs.first()

    suspend fun updateServerSettings(server: ServerSettings) {
        store.update { it.copy(server = server) }
    }

    suspend fun setNotificationsEnabled(enabled: Boolean) {
        store.update { it.copy(notificationsEnabled = enabled) }
    }

    suspend fun setVibrateEnabled(enabled: Boolean) {
        store.update { it.copy(vibrateEnabled = enabled) }
    }

    suspend fun setVibrateStrength(strength: com.bnagent.shiyu.domain.model.VibrateStrength) {
        store.update { it.copy(vibrateStrength = strength.ordinal) }
    }

    suspend fun setSoundEnabled(enabled: Boolean) {
        store.update { it.copy(soundEnabled = enabled) }
    }

    /** 传空串表示恢复系统默认通知音。 */
    suspend fun setSoundUri(uri: String) {
        store.update { it.copy(soundUri = uri.trim()) }
    }
}

/** 通知偏好的只读快照（UI 与提醒器都用它，避免直接依赖 AppSettings 全量字段）。 */
data class NotificationPrefs(
    val enabled: Boolean = true,
    val vibrateEnabled: Boolean = true,
    val vibrateStrength: com.bnagent.shiyu.domain.model.VibrateStrength =
        com.bnagent.shiyu.domain.model.VibrateStrength.MEDIUM,
    val soundEnabled: Boolean = true,
    /** 空串 = 系统默认通知音。 */
    val soundUri: String = "",
)
