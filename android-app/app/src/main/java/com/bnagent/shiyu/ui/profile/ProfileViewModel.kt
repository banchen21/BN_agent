package com.bnagent.shiyu.ui.profile

import android.content.Context
import android.net.Uri
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.data.repository.ConversationRepository
import com.bnagent.shiyu.domain.model.Conversation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.withContext
import java.io.File

/** 个人资料页状态：按会话 id 订阅会话资料。 */
class ProfileViewModel(
    private val context: Context,
    private val repository: ConversationRepository,
    private val conversationId: String,
) : ViewModel() {

    val conversation: StateFlow<Conversation?> = repository.conversation(conversationId)
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), null)

    /** 相册选图 → 拷进应用私有目录 → 只更新本机会话头像。 */
    suspend fun saveCustomAvatar(uri: Uri): Boolean = withContext(Dispatchers.IO) {
        runCatching {
            val previous = repository.conversation(conversationId).first()?.avatar
            val dir = File(context.filesDir, "agent_avatars").apply { mkdirs() }
            val safeId = conversationId.replace(Regex("[^A-Za-z0-9_.-]"), "_")
            val file = File(dir, "${safeId}_${System.currentTimeMillis()}.jpg")
            context.contentResolver.openInputStream(uri)?.use { input ->
                file.outputStream().use { output -> input.copyTo(output) }
            } ?: error("openInputStream null")
            check(file.length() > 0) { "empty image" }
            repository.updateConversationAvatar(conversationId, "file://${file.absolutePath}")
            deleteCustomAvatar(previous)
            true
        }.getOrDefault(false)
    }

    /** 恢复后端默认形象；只删除本机 agent_avatars 目录里的旧文件。 */
    suspend fun resetAvatar(): Boolean = withContext(Dispatchers.IO) {
        runCatching {
            val previous = repository.conversation(conversationId).first()?.avatar
            repository.updateConversationAvatar(conversationId, StockMedia.AGENT_YUEYUE)
            deleteCustomAvatar(previous)
            true
        }.getOrDefault(false)
    }

    private fun deleteCustomAvatar(path: String?) {
        if (path == null || !path.startsWith("file://")) return
        val file = File(Uri.parse(path).path.orEmpty())
        val dir = File(context.filesDir, "agent_avatars")
        if (file.parentFile?.absolutePath == dir.absolutePath) {
            runCatching { file.delete() }
        }
    }

    companion object {
        fun factory(
            context: Context,
            repository: ConversationRepository,
            conversationId: String,
        ) = viewModelFactory {
            initializer { ProfileViewModel(context.applicationContext, repository, conversationId) }
        }
    }
}
