package com.bnagent.shiyu.data.local

import com.bnagent.shiyu.domain.model.Conversation
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.UserProfile
import kotlinx.serialization.Serializable
import kotlinx.serialization.Transient

/**
 * 会话数据聚合（DataStore 里只存元数据 JSON）。
 *
 * 消息正文由 [ChatStore] 单独写 `chat_messages` 键落盘缓存：服务端
 * `/api/chat/history` 只有 role/content 文本，图片、语音、通话气泡都恢复不了，
 * 所以本地缓存才是气泡类型的权威，服务端只在本地为空时兜底。
 *
 * - [conversations] 保持存储顺序（lin/team/chen/zhao/wu），含未读、置顶、预览等元数据；
 * - [messages] 标 [Transient]：不进元数据 JSON，避免同一份消息写两遍；
 * - [orderSeq] 设计稿 5.4 的全局排序序号，初值 5。
 */
@Serializable
data class ChatState(
    val conversations: List<Conversation> = emptyList(),
    @Transient val messages: Map<String, List<Message>> = emptyMap(),
    val profile: UserProfile = UserProfile(),
    val orderSeq: Long = 5L,
) {
    /** 消息列表展示顺序：置顶优先，同组按 order 降序（设计规格 4.1 / 5.4）。 */
    fun sortedConversations(): List<Conversation> =
        conversations.sortedWith(
            compareByDescending<Conversation> { it.pinned }.thenByDescending { it.order },
        )

    /** tabbar 未读总数：静音会话不计入（设计规格 3.2 / 5.4）。 */
    fun unreadTotal(): Int = conversations.filterNot { it.muted }.sumOf { it.unread }

    fun conversation(id: String): Conversation? = conversations.firstOrNull { it.id == id }

    companion object {
        const val INITIAL_ORDER_SEQ = 5L
    }
}
