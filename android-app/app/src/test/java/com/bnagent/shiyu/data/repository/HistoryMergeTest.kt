package com.bnagent.shiyu.data.repository

import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageSender
import com.bnagent.shiyu.domain.model.MessageStatus
import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 服务端历史回填与本地缓存的合并规则。
 *
 * 回归点：老实现「服务端历史整份替换本地，只保留 call/system/failed」，
 * 会把本地图片、语音气泡一起抹掉 —— 用户看到的就是「重进软件后图片不见了」。
 * 更早的实现按「条数」对齐，图片、通话、通知会让计数错位，导致重复或永远不回填。
 * 现在本地缓存为权威，服务端只在本地完全没有记录时兜底。
 */
class HistoryMergeTest {

    private fun text(
        id: String,
        sender: MessageSender = MessageSender.THEM,
        content: String = id,
        status: MessageStatus? = null,
    ) = Message.Text(id = id, sender = sender, content = content, status = status)

    @Test
    fun `local cache is authoritative when it has messages`() {
        val local = listOf(
            text("old1", MessageSender.ME, "旧的我", MessageStatus.READ),
            text("old2", MessageSender.THEM, "旧的她"),
        )
        val mapped = listOf(
            text("s1", MessageSender.ME, "新的我", MessageStatus.READ),
            text("s2", MessageSender.THEM, "新的她"),
        )

        assertEquals(local, mergeHistoryWithLocal(mapped, local))
    }

    @Test
    fun `image voice call and failed bubbles all survive server history`() {
        val image = Message.Image(
            id = "local-img",
            sender = MessageSender.THEM,
            asset = "file:///data/user/0/com.bnagent.shiyu/files/chat_images/her_1.png",
        )
        val voice = Message.Voice(
            id = "voice1",
            sender = MessageSender.THEM,
            durationSeconds = 7,
            transcript = "晚安",
        )
        val call = Message.Call(
            id = "call1",
            sender = MessageSender.ME,
            video = true,
            durationSeconds = 233,
        )
        val failed = text("failed1", MessageSender.ME, "没发出去的", MessageStatus.FAILED)
        val separator = Message.System(id = "sys1", text = "今天 09:12")
        val local = listOf(separator, text("delivered", MessageSender.ME, "已送达的我"), image, voice, call, failed)
        val mapped = listOf(text("s1", MessageSender.THEM, "服务端的她"))

        assertEquals(local, mergeHistoryWithLocal(mapped, local))
    }

    @Test
    fun `empty local cache falls back to server history`() {
        val serverImage = Message.Image(
            id = "server-img",
            sender = MessageSender.THEM,
            asset = "http://192.168.0.101:18080/api/chat/image/abc.png",
            alt = "窗边的白衬衫",
        )
        val mapped = listOf(text("s1", MessageSender.THEM, "服务端的她"), serverImage)

        assertEquals(mapped, mergeHistoryWithLocal(mapped, emptyList()))
    }

    @Test
    fun `date separators are kept when falling back to server history`() {
        val separator = Message.System(id = "sys1", text = "今天 09:12")
        val mapped = listOf(text("s1", MessageSender.THEM, "服务端的她"))

        assertEquals(mapped + separator, mergeHistoryWithLocal(mapped, listOf(separator)))
    }

    @Test
    fun `empty server history leaves local messages untouched`() {
        val local = listOf(
            text("m1", MessageSender.ME, "本地消息", MessageStatus.SENT),
            Message.Image(id = "i1", sender = MessageSender.THEM, asset = "file:///x.png"),
        )

        assertEquals(local, mergeHistoryWithLocal(emptyList(), local))
    }
}
