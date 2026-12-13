package com.bnagent.shiyu.domain.model

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 回复分段：只按模型自己写的换行拆气泡。
 *
 * 客户端不再按长度硬切、不再按标点重排、不再合并短句——正文和标点必须原样上屏。
 * 文风由人设和系统提示里的文风提醒引导，代码只负责分条。
 */
class ReplySegmentsTest {

    @Test
    fun `empty reply yields no segment`() {
        assertEquals(emptyList<String>(), splitReplySegments("   \n\n "))
    }

    @Test
    fun `single short line stays one bubble`() {
        assertEquals(listOf("喏，就这张"), splitReplySegments("喏，就这张"))
    }

    @Test
    fun `blank lines are dropped and each line becomes its own bubble`() {
        val raw = "刚洗完澡\n\n头发还湿着\n\n你等会儿再打来"
        assertEquals(listOf("刚洗完澡", "头发还湿着", "你等会儿再打来"), splitReplySegments(raw))
    }

    @Test
    fun `long paragraph is never hard cut`() {
        val raw = "今天下午去了趟超市买了一堆东西回来以后才发现忘了买酱油，然后又下楼跑了一趟便利店，累死了真的。"
        assertEquals(listOf(raw), splitReplySegments(raw))
    }

    @Test
    fun `punctuation is preserved verbatim`() {
        val raw = "人家解开了，就这么靠床头，你看。"
        assertEquals(listOf(raw), splitReplySegments(raw))
    }

    @Test
    fun `each short line keeps its own bubble`() {
        // 模型自己换行 = 她想分成多条说，不能因为「太短」就并回去。
        val raw = "我在呢。\n嗯。\n你说。"
        assertEquals(listOf("我在呢。", "嗯。", "你说。"), splitReplySegments(raw))
    }

    @Test
    fun `two separate 爸爸 lines are never glued into 爸爸爸爸`() {
        // 真实回归：「叫两声爸爸」→ 原文是「爸爸\n\n爸爸」，曾被拼成一个「爸爸爸爸」气泡。
        val raw = "爸爸\n\n爸爸\n\n叫两声了 满意了吧\n\n你发的啥图啊\n\n我这边看不清"
        assertEquals(
            listOf("爸爸", "爸爸", "叫两声了 满意了吧", "你发的啥图啊", "我这边看不清"),
            splitReplySegments(raw),
        )
    }

    @Test
    fun `tool call residue never reaches bubbles`() {
        val raw = "等我一下<tool_call>{\"name\":\"send_photo\"}</tool_call>好了"
        val out = splitReplySegments(raw)
        assertTrue("工具标签应被剥掉，实际 $out", out.none { it.contains("tool_call") })
    }

    @Test
    fun `many lines are not capped or packed`() {
        // 以前超过 6 条会把尾巴拼成一坨；现在模型写几行就显示几行。
        val raw = (1..12).joinToString("\n") { "第${it}句她说的话" }
        val out = splitReplySegments(raw)
        assertEquals(12, out.size)
        assertEquals(raw.replace("\n", ""), out.joinToString(""))
    }

    @Test
    fun `segmentation is deterministic`() {
        val raw = "第一句。\n第二句！\n第三句很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长。"
        assertEquals(splitReplySegments(raw), splitReplySegments(raw))
    }
}
