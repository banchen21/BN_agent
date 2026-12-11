package com.bnagent.shiyu.ui.me

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.bnagent.shiyu.data.repository.ConversationRepository
import com.bnagent.shiyu.data.repository.NotificationPrefs
import com.bnagent.shiyu.data.repository.SettingsRepository
import com.bnagent.shiyu.domain.model.ServerSettings
import com.bnagent.shiyu.domain.model.UserProfile
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

/** 「我」页状态：本人资料、通知开关、当前服务器地址、本地缓存。 */
class MeViewModel(
    private val context: android.content.Context,
    private val repository: ConversationRepository,
    private val settingsRepository: SettingsRepository,
) : ViewModel() {

    val profile: StateFlow<UserProfile> = repository.profile
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), UserProfile())

    val notificationsEnabled: StateFlow<Boolean> = settingsRepository.notificationsEnabled
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), true)

    /** 通知明细：震动开关/强度、提示音开关/铃声。 */
    val notificationPrefs: StateFlow<NotificationPrefs> = settingsRepository.notificationPrefs
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), NotificationPrefs())

    val serverSettings: StateFlow<ServerSettings> = settingsRepository.serverSettings
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), ServerSettings())

    private val _cacheBytes = MutableStateFlow(repository.cacheSizeBytes())
    val cacheBytes: StateFlow<Long> = _cacheBytes.asStateFlow()

    /** 试听 / 收到消息时的提醒器（应用内，不走通知栏）。 */
    private val notifier = com.bnagent.shiyu.data.local.MessageNotifier(context.applicationContext)

    fun setNotificationsEnabled(enabled: Boolean) {
        viewModelScope.launch { settingsRepository.setNotificationsEnabled(enabled) }
    }

    fun setVibrateEnabled(enabled: Boolean) {
        viewModelScope.launch { settingsRepository.setVibrateEnabled(enabled) }
    }

    fun setVibrateStrength(strength: com.bnagent.shiyu.domain.model.VibrateStrength) {
        viewModelScope.launch { settingsRepository.setVibrateStrength(strength) }
    }

    fun setSoundEnabled(enabled: Boolean) {
        viewModelScope.launch { settingsRepository.setSoundEnabled(enabled) }
    }

    /** 传空串 = 恢复系统默认通知音。 */
    fun setSoundUri(uri: String) {
        viewModelScope.launch { settingsRepository.setSoundUri(uri) }
    }

    /** 试听：按当前配置立刻震一下 + 响一声，让用户确认效果。 */
    fun previewNotification() {
        viewModelScope.launch {
            val prefs = settingsRepository.currentNotificationPrefs()
            notifier.notifyIncoming(prefs.copy(enabled = true))
        }
    }

    /**
     * 本次「编辑资料」里选过、但还没点保存的自定义头像文件。
     * 只装临时文件，绝不把已落盘的头像放进来（取消编辑不能把它删了）。
     */
    private val pendingAvatarFiles = java.util.concurrent.ConcurrentHashMap.newKeySet<String>()

    fun updateProfile(name: String, signature: String, avatar: String) {
        viewModelScope.launch {
            val previous = repository.profile.first().avatar
            repository.updateProfile(name, signature, avatar)
            // 旧头像文件只在「确认保存」之后才删：以前选新图时就删，用户取消编辑会把
            // 已保存的头像一起弄丢，资料里仍指向那个路径，各处只能回退成默认头像。
            withContext(kotlinx.coroutines.Dispatchers.IO) {
                if (previous != avatar) deleteAvatarFile(previous)
                pendingAvatarFiles.forEach { path -> if (path != avatar) deleteAvatarFile(path) }
                pendingAvatarFiles.clear()
            }
        }
    }

    /**
     * 自定义头像：把相册选中的图片拷进应用私有目录，返回 `file://` 路径；失败返回 null。
     * 这里只清掉本次编辑里被换掉的临时图，已落盘的旧头像留给 [updateProfile] 处理。
     */
    suspend fun saveCustomAvatar(uri: android.net.Uri, previous: String): String? =
        withContext(kotlinx.coroutines.Dispatchers.IO) {
            runCatching {
                val dir = File(context.filesDir, "profile").apply { mkdirs() }
                val file = File(dir, "avatar_${System.currentTimeMillis()}.jpg")
                context.contentResolver.openInputStream(uri)?.use { input ->
                    file.outputStream().use { output -> input.copyTo(output) }
                } ?: error("openInputStream null")
                check(file.length() > 0) { "empty image" }
                val path = "file://${file.absolutePath}"
                pendingAvatarFiles.add(path)
                if (pendingAvatarFiles.remove(previous)) deleteAvatarFile(previous)
                path
            }.getOrNull()
        }

    /** 取消编辑：丢掉这次选过但没保存的临时头像文件，已落盘的头像不受影响。 */
    fun discardAvatarPicks() {
        viewModelScope.launch(kotlinx.coroutines.Dispatchers.IO) {
            pendingAvatarFiles.forEach { path -> deleteAvatarFile(path) }
            pendingAvatarFiles.clear()
        }
    }

    /** 只删 files/profile 下的 file:// 头像，避免误删任意路径。 */
    private fun deleteAvatarFile(path: String) {
        if (!path.startsWith("file://")) return
        val file = File(android.net.Uri.parse(path).path.orEmpty())
        val dir = File(context.filesDir, "profile")
        if (file.parentFile?.absolutePath == dir.absolutePath) {
            runCatching { file.delete() }
        }
    }

    /** 清理缓存：删完重新统计（不能直接拿「释放量」当剩余量）。 */
    fun clearCache() {
        viewModelScope.launch {
            withContext(kotlinx.coroutines.Dispatchers.IO) {
                repository.clearCache()
                _cacheBytes.value = repository.cacheSizeBytes()
            }
        }
    }

    /** 刷新缓存占用（进入「我」页时调用）。 */
    fun refreshCacheSize() {
        viewModelScope.launch {
            withContext(kotlinx.coroutines.Dispatchers.IO) {
                _cacheBytes.value = repository.cacheSizeBytes()
            }
        }
    }

    companion object {
        fun factory(
            context: android.content.Context,
            repository: ConversationRepository,
            settingsRepository: SettingsRepository,
        ) = viewModelFactory {
            initializer { MeViewModel(context.applicationContext, repository, settingsRepository) }
        }
    }
}
