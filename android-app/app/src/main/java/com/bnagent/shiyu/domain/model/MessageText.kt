package com.bnagent.shiyu.domain.model

/**
 * 把模型吐出来的文本收拾成「像人发微信」的样子。
 *
 * 模型很爱写「一段话空一行再一段话」，气泡里就是一道突兀的空隙，
 * 一点都不像聊天。这里统一处理一遍，客户端不再依赖模型自觉：
 *
 * 1. 换行统一成 `\n`，行尾空白去掉；
 * 2. **连续空行压成单个换行**（这是「奇怪换行」的主因）；
 * 3. 首尾空白、连续空格去掉；
 * 4. 顺手剥掉模型把工具调用当正文写出来的残留（`<tool_call>…</tool_call>`）。
 *
 * 只在**从后端拿到文本**的地方调用（回复、主动消息、系统通知），
 * 用户自己输入的内容保持原样。
 */
fun normalizeAgentText(raw: String): String {
    if (raw.isBlank()) return ""
    var text = raw.replace("\r\n", "\n").replace('\r', '\n')
    // 完整闭合的工具调用块：整块删掉。
    text = TOOL_BLOCK.replace(text, " ")
    // 只有左标签、没有闭合（被截断）：从标签起到结尾全删。
    text = TOOL_OPEN.replace(text, " ")
    // 行尾空白 + 连续空行。
    text = text.replace(TRAILING_SPACES, "")
    text = text.replace(BLANK_LINES, "\n")
    // 纯空白行（含全角空格）也别留。
    text = text.lines().joinToString("\n") { it.trimEnd() }.trim('\n')
    return text.trim()
}

private val TOOL_BLOCK = Regex(
    "(?is)<\\s*/?\\s*(antml:)?(tool_calls?|function_call|tool_use)\\b[^>]*>.*?<\\s*/\\s*(antml:)?(tool_calls?|function_call|tool_use)\\s*>",
)
private val TOOL_OPEN = Regex(
    "(?is)<\\s*(antml:)?(tool_calls?|function_call|tool_use)\\b[^>]*>.*$",
)
private val TRAILING_SPACES = Regex("[ \\t\\u3000]+\\n")
private val BLANK_LINES = Regex("\\n[ \\t\\u3000]*\\n+")

/**
 * 消息气泡里真正要显示的文本：主动消息 / 回复都走这里。
 * 目前和 [normalizeAgentText] 同义，单独留一个名字是为了以后要分叉时只改一处。
 */
fun bubbleText(raw: String): String = normalizeAgentText(raw)

// ── 分段发送（像真人连发几条短消息）─────────────────────────────────────────

/**
 * 把一条回复按**模型自己写的换行**拆成多条气泡。
 *
 * 只按换行切：哪一句单独发、哪几句连在一起，由模型自己决定。客户端不再按长度
 * 硬切、不再按标点重排、也不再合并短句——那样会把一句完整的话拦腰截断，
 * 标点也跟着丢。文风由人设和系统提示里的文风提醒引导，这里只负责分条，
 * 不改变模型写出来的任何一个字。
 */
fun splitReplySegments(raw: String): List<String> {
    val text = normalizeAgentText(raw)
    if (text.isEmpty()) return emptyList()
    return text.split('\n').map { it.trim() }.filter { it.isNotEmpty() }
}
