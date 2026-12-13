package com.bnagent.shiyu.domain.model

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 长按菜单用到的两条派生规则：
 * - 回复引用摘要必须能认出气泡类型（图片 / 语音 / 文件 / 通话）；
 * - 复制只取真正可复制的文字，没有就返回 null（UI 据此提示，而不是复制空串）。
 */
class MessageQuoteTest {

    @Test
    fun quotePreviewDescribesEveryBubbleType() {
        assertEquals(
            "在吗",
            Message.Text(id = "1", sender = MessageSender.ME, content = "在吗").quotePreview(),
        )
        assertEquals(
            "[图片] 窗边的白衬衫",
            Message.Image(id = "2", sender = MessageSender.THEM, asset = "x", alt = "窗边的白衬衫")
                .quotePreview(),
        )
        assertEquals(
            "[文件] 行程.pdf",
            Message.File(
                id = "3",
                sender = MessageSender.THEM,
                fileName = "行程.pdf",
                sizeLabel = "2.4 MB",
            ).quotePreview(),
        )
        assertEquals(
            "[语音] 晚安",
            Message.Voice(
                id = "4",
                sender = MessageSender.THEM,
                durationSeconds = 7,
                transcript = "晚安",
            ).quotePreview(),
        )
        assertEquals(
            "语音通话：03:53",
            Message.Call(
                id = "5",
                sender = MessageSender.ME,
                video = false,
                durationSeconds = 233,
            ).quotePreview(),
        )
    }

    @Test
    fun copyableTextOnlyReturnsRealText() {
        assertEquals(
            "在吗",
            Message.Text(id = "1", sender = MessageSender.ME, content = "在吗").copyableText(),
        )
        assertEquals(
            "晚安",
            Message.Voice(
                id = "2",
                sender = MessageSender.THEM,
                durationSeconds = 3,
                transcript = "晚安",
            ).copyableText(),
        )
        // 没有转写的语音 / 没有说明的图片：没有可复制文字。
        assertNull(
            Message.Voice(id = "3", sender = MessageSender.ME, durationSeconds = 3).copyableText(),
        )
        assertNull(
            Message.Image(id = "4", sender = MessageSender.THEM, asset = "x").copyableText(),
        )
        assertNull(Message.System(id = "5", text = "今天 09:12").copyableText())
    }
}
