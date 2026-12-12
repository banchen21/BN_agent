package com.bnagent.shiyu.data.repository

import com.bnagent.shiyu.data.local.ChatState
import com.bnagent.shiyu.domain.model.Conversation
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageSender
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Test

/**
 * 长按「删除」的本地状态变换：
 * - 删掉最后一条后，会话列表预览必须回退到上一条，而不是继续显示已删内容；
 * - 删空后回到「还没有消息」；
 * - 删一条不存在的消息不能改动任何状态（避免误触发落盘 / 刷新）。
 */
class MessageDeletionTest {

    private val conversation = Conversation(
        id = "yueyue",
        name = "齐悦",
        handle = "yueyue",
        role = "朋友",
        avatar = "avatar_yueyue",
        preview = "第二句",
        timeLabel = "09:12",
    )
    private val divider = Message.System(id = "s1", text = "今天 09:12")
    private val first = Message.Text(id = "m1", sender = MessageSender.ME, content = "第一句")
    private val second = Message.Text(id = "m2", sender = MessageSender.THEM, content = "第二句")

    private fun stateWith(vararg messages: Message) = ChatState(
        conversations = listOf(conversation),
        messages = mapOf("yueyue" to messages.toList()),
    )

    @Test
    fun deletingLastMessageFallsBackToPreviousPreview() {
        val next = stateWith(divider, first, second).removeMessage("yueyue", "m2")

        assertEquals(listOf(divider, first), next.messages["yueyue"])
        assertEquals("第一句", next.conversation("yueyue")?.preview)
    }

    @Test
    fun deletingEverythingResetsPreviewToEmpty() {
        val next = stateWith(divider, first, second)
            .removeMessage("yueyue", "m2")
            .removeMessage("yueyue", "m1")

        // 日期分隔不是聊天内容，删空后预览必须回到空态。
        assertEquals(listOf(divider), next.messages["yueyue"])
        assertEquals(Conversation.EMPTY_PREVIEW, next.conversation("yueyue")?.preview)
        assertEquals("", next.conversation("yueyue")?.timeLabel)
    }

    @Test
    fun deletingUnknownMessageIsANoOp() {
        val state = stateWith(divider, first, second)

        assertSame(state, state.removeMessage("yueyue", "missing"))
    }
}
