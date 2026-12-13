package com.bnagent.shiyu.data

import com.bnagent.shiyu.data.local.decodeMessageCache
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageQuote
import com.bnagent.shiyu.domain.model.MessageSender
import com.bnagent.shiyu.domain.model.MessageStatus
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.builtins.MapSerializer
import kotlinx.serialization.builtins.serializer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 聊天记录本地缓存的往返测试。
 *
 * 缓存用 `Map<会话ID, List<Message>>` 直接序列化（[com.bnagent.shiyu.data.local.ChatStore]），
 * 图片 / 语音通话 / 视频通话这些气泡一旦序列化不回来，重启后就会凭空消失，
 * 所以这里把六种气泡都过一遍，并验证读缓存时坏数据只跳过自己。
 */
class MessageCacheRoundTripTest {

    private val json = ShiYuJson
    private val serializer = MapSerializer(String.serializer(), ListSerializer(Message.serializer()))

    private val messages = listOf(
        Message.Text(
            id = "t1",
            sender = MessageSender.ME,
            content = "在吗",
            time = "09:12",
            status = MessageStatus.READ,
            quote = MessageQuote(
                messageId = "t0",
                name = "齐悦",
                text = "我到家啦",
            ),
        ),
        Message.Image(
            id = "i1",
            sender = MessageSender.THEM,
            asset = "file:///data/data/com.bnagent.shiyu/files/chat_images/her_1.png",
            alt = "窗边的白衬衫",
            time = "09:13",
        ),
        Message.Image(
            id = "i2",
            sender = MessageSender.THEM,
            asset = "http://192.168.0.101:18080/api/chat/image/abc.png",
            alt = null,
            time = "09:14",
        ),
        Message.Voice(
            id = "v1",
            sender = MessageSender.ME,
            durationSeconds = 7,
            filePath = "/data/user/0/com.bnagent.shiyu/files/voice/reply.wav",
            transcript = "晚安",
            time = "09:15",
            status = MessageStatus.SENT,
        ),
        Message.Call(
            id = "c1",
            sender = MessageSender.ME,
            video = false,
            durationSeconds = 233,
            time = "09:20",
        ),
        Message.Call(
            id = "c2",
            sender = MessageSender.THEM,
            video = true,
            durationSeconds = 0,
            time = "09:40",
        ),
        Message.File(
            id = "f1",
            sender = MessageSender.THEM,
            fileName = "行程.pdf",
            sizeLabel = "2.4 MB",
            time = "09:50",
        ),
        Message.System(id = "s1", text = "今天 09:12"),
    )

    @Test
    fun everyBubbleSurvivesCacheRoundTrip() {
        val encoded = json.encodeToString(serializer, mapOf("yueyue" to messages))
        val decoded = decodeMessageCache(json, encoded)

        assertEquals(messages, decoded["yueyue"])
    }

    @Test
    fun callAndImageTypesAreTaggedExplicitly() {
        val encoded = json.encodeToString(serializer, mapOf("yueyue" to messages))

        // 判别字段必须写进 JSON，否则旧缓存/新版本之间无法区分气泡类型。
        assertEquals(8, Regex("\"type\":\"(text|image|voice|call|file|system)\"").findAll(encoded).count())
        assertTrue(encoded.contains("\"type\":\"call\""))
        assertTrue(encoded.contains("\"type\":\"image\""))
        assertTrue(encoded.contains("\"video\":true"))
    }

    @Test
    fun oneCorruptedMessageDoesNotWipeTheWholeCache() {
        // 老版本缓存里留了一条未知 type / 坏字段：只能跳过这一条，
        // 不能像 getOrDefault(emptyMap()) 那样把其它会话的图片、通话气泡全清掉。
        val encoded = json.encodeToString(serializer, mapOf("yueyue" to messages))
        val broken = encoded.replace(
            "\"type\":\"call\",\"id\":\"c1\"",
            "\"type\":\"nope\",\"id\":\"c1\"",
        )
        require(broken != encoded) { "测试样本替换失败，检查序列化后的字段顺序" }

        val decoded = decodeMessageCache(json, broken)

        assertEquals(messages.filterNot { it.id == "c1" }, decoded["yueyue"])
        assertEquals(1, decoded.size)
    }

    @Test
    fun corruptConversationDoesNotWipeOtherConversations() {
        val good = json.encodeToString(serializer, mapOf("yueyue" to messages))
        val mixed = good.dropLast(1) + ",\"other\":{\"not\":\"an array\"}}"

        val decoded = decodeMessageCache(json, mixed)

        assertEquals(messages, decoded["yueyue"])
        assertTrue(decoded["other"].isNullOrEmpty())
    }

    @Test
    fun totallyBrokenCacheDecodesToEmptyInsteadOfCrashing() {
        assertTrue(decodeMessageCache(json, "{not json").isEmpty())
        assertTrue(decodeMessageCache(json, "[]").isEmpty())
    }
}
