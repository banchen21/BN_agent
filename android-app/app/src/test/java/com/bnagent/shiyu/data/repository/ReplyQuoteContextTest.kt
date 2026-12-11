package com.bnagent.shiyu.data.repository

import com.bnagent.shiyu.domain.model.MessageQuote
import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 回复引用与模型上下文：
 * - 发给模型的内容必须带被引用原文（否则「这是什么」没有指代对象）；
 * - 服务端历史回填时必须把前缀剥掉（气泡里不能出现用户没打过的引用行）。
 */
class ReplyQuoteContextTest {

    private val quote = MessageQuote(
        messageId = "m1",
        name = "齐悦",
        text = "衬衫解开了 就这样 你看嘛",
    )

    @Test
    fun quoteContextIsSentToTheModel() {
        assertEquals(
            "（引用齐悦：衬衫解开了 就这样 你看嘛）\n这是什么",
            withQuoteContext("这是什么", quote),
        )
    }

    @Test
    fun multiLineQuoteIsFlattenedToOneLine() {
        val multiLine = quote.copy(text = "第一行\n第二行")

        val message = withQuoteContext("继续", multiLine)

        assertEquals("（引用齐悦：第一行 第二行）\n继续", message)
        assertEquals(1, message.count { it == '\n' })
    }

    @Test
    fun plainMessageIsUnchanged() {
        assertEquals("在吗", withQuoteContext("在吗", null))
        assertEquals("在吗", withQuoteContext("在吗", quote.copy(text = "   ")))
    }

    @Test
    fun historyRefillStripsTheQuotePrefix() {
        assertEquals(
            "这是什么",
            stripQuoteContext("（引用齐悦：衬衫解开了 就这样 你看嘛）\n这是什么"),
        )
    }

    @Test
    fun normalHistoryTextIsNotTouched() {
        assertEquals("这是什么", stripQuoteContext("这是什么"))
        assertEquals("（引用不是前缀）", stripQuoteContext("（引用不是前缀）"))
    }
}
