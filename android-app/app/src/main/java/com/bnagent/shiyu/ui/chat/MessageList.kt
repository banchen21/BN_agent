package com.bnagent.shiyu.ui.chat

import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.StartOffset
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Canvas
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.ImageShader
import androidx.compose.ui.graphics.Paint
import androidx.compose.ui.graphics.ShaderBrush
import androidx.compose.ui.graphics.TileMode
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import coil.request.ImageRequest
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.domain.model.Conversation
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageQuote
import com.bnagent.shiyu.domain.model.MessageSender
import com.bnagent.shiyu.domain.model.MessageStatus
import com.bnagent.shiyu.domain.model.durationLabel
import com.bnagent.shiyu.domain.model.summary
import com.bnagent.shiyu.ui.components.Avatar
import com.bnagent.shiyu.ui.components.ShiYuIcons
import com.bnagent.shiyu.ui.theme.ShiYuTheme
import com.bnagent.shiyu.ui.theme.ShiYuType
import java.io.File
import kotlin.math.PI
import kotlin.math.ceil
import kotlin.math.sin

/**
 * 聊天消息区（设计规格 4.2）：日期分隔、四种气泡、群聊发送者名、
 * 最后一条我方消息的已读/已送达/发送失败状态、正在输入三点动画。
 */

/** 图片消息资源：内置素材名走 StockMedia，本地文件走 File，服务端历史图走 URL。 */
internal fun imageModelFor(asset: String): Any? {
    // 服务端回填的图片（/api/chat/image/...）已经是绝对 http 地址，交给 Coil 直接加载。
    if (asset.startsWith("http://", ignoreCase = true) ||
        asset.startsWith("https://", ignoreCase = true)
    ) {
        return asset
    }
    val path = asset.removePrefix("file://")
    return if (path.startsWith("/")) {
        File(path).takeIf { it.isFile }
    } else {
        StockMedia.drawableFor(asset)
    }
}

/** 聊天背景 + 点阵（设计规格 2.6；chatDot 为 Transparent 时不画点）。 */
@Composable
internal fun Modifier.chatWallpaper(): Modifier {
    val colors = ShiYuTheme.colors
    val dot = colors.chatDot
    if (dot == Color.Transparent) return this.background(colors.chatBg)

    // 一个 16dp 的贴片只画一个点，再交给 ImageShader(TileMode.Repeated) 平铺。
    // 原来是在 drawBehind 里 while 循环画上万个圆点（1080×2400 屏约 1 万个），
    // 页面切换动画 / 滚动时每帧重画一次，这是「进聊天页卡顿」的主要开销。
    val density = LocalDensity.current
    val stepPx = with(density) { 16.dp.toPx() }
    val radiusPx = with(density) { 1.dp.toPx() }
    val brush = remember(dot, stepPx, radiusPx) {
        val tile = ceil(stepPx).toInt().coerceAtLeast(2)
        val bitmap = ImageBitmap(tile, tile)
        val canvas = Canvas(bitmap)
        canvas.drawCircle(
            Offset(tile / 2f, tile / 2f),
            radiusPx.coerceAtMost(tile / 2f - 0.5f).coerceAtLeast(0.5f),
            Paint().apply {
                color = dot
                isAntiAlias = true
            },
        )
        ShaderBrush(ImageShader(bitmap, TileMode.Repeated, TileMode.Repeated))
    }
    return this
        .background(colors.chatBg)
        .drawBehind { drawRect(brush) }
}

/**
 * 气泡手势：单击（可选）+ 长按。
 *
 * 长按先给系统级触感反馈，再打开消息操作菜单（复制 / 回复 / 删除）。
 * 用 `detectTapGestures` 而不是 `combinedClickable`：文件气泡里的下载按钮
 * 自己是 clickable，子控件消费事件后这里会让路，不会把它的点击抢走。
 */
@Composable
private fun Modifier.chatBubbleGestures(
    onClick: (() -> Unit)? = null,
    onLongPress: () -> Unit,
): Modifier {
    val haptics = LocalHapticFeedback.current
    val latestClick by rememberUpdatedState(onClick)
    val latestLongPress by rememberUpdatedState(onLongPress)
    return this.pointerInput(Unit) {
        detectTapGestures(
            onTap = { latestClick?.invoke() },
            onLongPress = {
                haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                latestLongPress()
            },
        )
    }
}

@Composable
internal fun MessageList(
    messages: List<Message>,
    conversation: Conversation,
    typing: Boolean,
    pendingReply: Boolean,
    playingVoiceId: String?,
    onImageClick: (Message.Image) -> Unit,
    onVoiceClick: (Message.Voice) -> Unit,
    onCallClick: (Message.Call) -> Unit,
    onDownloadClick: () -> Unit,
    /** 长按气泡：打开复制 / 回复 / 删除菜单。 */
    onMessageLongPress: (Message) -> Unit = {},
    onAtBottomChange: (Boolean) -> Unit = {},
    /** 正在重发的消息 id：左侧转圈图标保持旋转。 */
    retryingIds: Set<String> = emptySet(),
    /** 点重发图标：重新发送这条失败的消息。 */
    onRetry: (Message) -> Unit = {},
    /**
     * 「我」页资料里的头像值（内置资源名或自定义头像的 `file://` 路径）。
     * 不能写死 AVATAR_ME —— 否则「我」页改了头像，聊天里的我方头像永远不变。
     * 传字符串而不是 Coil model：聊天页重组频繁，模型只在头像真的变化时才重建。
     */
    myAvatar: String = StockMedia.AVATAR_ME,
    modifier: Modifier = Modifier,
) {
    val myAvatarModel = remember(myAvatar) { StockMedia.avatarModel(myAvatar) }
    val listState = rememberLazyListState()
    val scope = rememberCoroutineScope()
    var didInitialScroll by remember { mutableStateOf(false) }
    var atBottom by remember { mutableStateOf(true) }
    var lastHeight by remember { mutableIntStateOf(0) }

    fun lastItemIndex(): Int = messages.size - 1 + if (typing) 1 else 0

    LaunchedEffect(listState) {
        snapshotFlow {
            val info = listState.layoutInfo
            val lastVisible = info.visibleItemsInfo.lastOrNull()?.index ?: -1
            lastVisible >= info.totalItemsCount - 1
        }.distinctUntilChanged().collect { bottom ->
            atBottom = bottom
            onAtBottomChange(bottom)
        }
    }

    LaunchedEffect(messages.size, typing) {
        val target = lastItemIndex()
        if (target < 0) return@LaunchedEffect
        if (!didInitialScroll) {
            listState.scrollToItem(target)
            didInitialScroll = true
        } else {
            listState.animateScrollToItem(target)
        }
    }

    BoxWithConstraints(modifier = modifier.fillMaxSize()) {
        // 设计规格 4.2：气泡栈最大宽度 = 行宽 − 86dp；窄屏（≤380dp）图片 208dp。
        val bubbleMaxWidth = maxWidth - 24.dp - 86.dp
        val imageWidth = if (maxWidth <= 380.dp) 208.dp else 232.dp
        // 设计规格 6.3：仅当会话最后一条消息是我方且带状态时才显示「已读 / 已送达」。
        val lastMineId = messages.lastOrNull()
            ?.takeIf { it.sender == MessageSender.ME }
            ?.id

        LazyColumn(
            state = listState,
            modifier = Modifier
                .fillMaxSize()
                // 键盘弹出会把消息区挤矮，而 LazyColumn 是顶对齐的，最后几条会被顶出可视区。
                // 这里用 onSizeChanged（纯布局回调，不参与重组）在高度的每个变化上都跟一次，
                // 而不是在组合里读 WindowInsets.ime —— 后者会让整页跟着键盘动画逐帧重组。
                .onSizeChanged { size ->
                    val previous = lastHeight
                    lastHeight = size.height
                    val shrunk = previous > 0 && size.height < previous
                    if (shrunk && atBottom) {
                        val target = lastItemIndex()
                        if (target >= 0) scope.launch { listState.scrollToItem(target) }
                    }
                },
            contentPadding = PaddingValues(start = 12.dp, end = 12.dp, top = 14.dp, bottom = 20.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            items(messages, key = { it.id }) { message ->
                MessageRow(
                    message = message,
                    conversation = conversation,
                    myAvatarModel = myAvatarModel,
                    isLastMine = message.id == lastMineId,
                    pendingReply = pendingReply,
                    imageWidth = imageWidth,
                    bubbleMaxWidth = bubbleMaxWidth,
                    playing = message is Message.Voice && playingVoiceId == message.id,
                    retrying = message.id in retryingIds,
                    onImageClick = onImageClick,
                    onVoiceClick = onVoiceClick,
                    onCallClick = onCallClick,
                    onDownloadClick = onDownloadClick,
                    onRetry = { onRetry(message) },
                    onLongPress = { onMessageLongPress(message) },
                )
            }
            if (typing) {
                item(key = "typing-indicator") {
                    TypingRow(conversation)
                }
            }
        }
    }
}

@Composable
private fun MessageRow(
    message: Message,
    conversation: Conversation,
    myAvatarModel: Any?,
    isLastMine: Boolean,
    pendingReply: Boolean,
    imageWidth: Dp,
    bubbleMaxWidth: Dp,
    playing: Boolean,
    retrying: Boolean,
    onImageClick: (Message.Image) -> Unit,
    onVoiceClick: (Message.Voice) -> Unit,
    onCallClick: (Message.Call) -> Unit,
    onDownloadClick: () -> Unit,
    onRetry: () -> Unit,
    onLongPress: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    if (message is Message.System) {
        DateDivider(message.text)
        return
    }
    val isMine = message.sender == MessageSender.ME
    // 我方头像跟随「我」页资料（内置素材 / 自定义 file:// 图片），对方头像取会话资料。
    val avatarModel = if (isMine) {
        myAvatarModel
    } else {
        StockMedia.conversationAvatarModel(conversation.avatar)
    }

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = if (isMine) Arrangement.End else Arrangement.Start,
        verticalAlignment = Alignment.Bottom,
    ) {
        if (!isMine) {
            Avatar(
                name = conversation.name,
                size = 34.dp,
                model = avatarModel,
                modifier = Modifier.padding(bottom = 2.dp),
            )
            Spacer(Modifier.width(8.dp))
        }
        Column(
            modifier = Modifier.widthIn(max = bubbleMaxWidth),
            horizontalAlignment = if (isMine) Alignment.End else Alignment.Start,
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            // 群聊对方消息在气泡上方显示发送者名（我方不显示）。
            val senderName = message.who?.takeIf { it.isNotBlank() }
            if (!isMine && conversation.isGroup && senderName != null) {
                Text(
                    text = senderName,
                    modifier = Modifier.padding(start = 2.dp),
                    color = colors.chatMeta,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.SemiBold,
                    lineHeight = 16.sp,
                )
            }
            // 发送失败：气泡左侧给一个转圈的重发按钮；点下去重发期间它继续留在原位旋转，
            // 直到这条消息真的发出去（状态回到 SENT 也先不撤，免得用户以为没反应）。
            Row(verticalAlignment = Alignment.CenterVertically) {
                if (isMine && (message.status == MessageStatus.FAILED || retrying)) {
                    RetryButton(retrying = retrying, onClick = onRetry)
                    Spacer(Modifier.width(6.dp))
                }
                when (message) {
                    is Message.Text -> TextBubble(message, isMine, onLongPress)
                    is Message.Image -> ImageBubble(message, isMine, imageWidth, onImageClick, onLongPress)
                    is Message.File -> FileBubble(message, onDownloadClick, onLongPress)
                    is Message.Voice -> VoiceBubble(message, isMine, playing, onVoiceClick, onLongPress)
                    is Message.Call -> CallBubble(message, isMine, onCallClick, onLongPress)
                    is Message.System -> Unit
                }
            }
            val status = message.status
            if (isMine && status != null && (isLastMine || status == MessageStatus.FAILED)) {
                MessageStatusRow(
                    status = status,
                    pending = pendingReply && status == MessageStatus.SENT,
                    onRetry = if (status == MessageStatus.FAILED) onRetry else null,
                )
            }
        }
        if (isMine) {
            Spacer(Modifier.width(8.dp))
            Avatar(
                name = "我",
                size = 34.dp,
                model = avatarModel,
                modifier = Modifier.padding(bottom = 2.dp),
            )
        }
    }
}

// ─── 日期分隔 ─────────────────────────────────────────────────────────

@Composable
private fun DateDivider(text: String) {
    val colors = ShiYuTheme.colors
    Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
        Box(
            modifier = Modifier
                .clip(RoundedCornerShape(50))
                .background(colors.dateChipBg)
                .padding(horizontal = 10.dp, vertical = 4.dp),
        ) {
            Text(
                text = text,
                color = colors.chatMeta,
                fontSize = 11.5.sp,
                fontWeight = FontWeight.SemiBold,
                lineHeight = 16.sp,
            )
        }
    }
}

// ─── 文本气泡 ─────────────────────────────────────────────────────────

@Composable
private fun TextBubble(message: Message.Text, isMine: Boolean, onLongPress: () -> Unit) {
    val colors = ShiYuTheme.colors
    val dimens = ShiYuTheme.dimens
    val shape = ShiYuTheme.bubbleShape(isMine = isMine, tail = true)
    Box(
        modifier = Modifier
            .widthIn(min = 42.dp)
            .clip(shape)
            .background(if (isMine) colors.bubbleOut else colors.bubbleIn)
            .then(if (isMine) Modifier else Modifier.border(1.dp, colors.line, shape))
            .chatBubbleGestures(onLongPress = onLongPress)
            .padding(horizontal = 13.dp, vertical = 10.dp),
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
            message.quote?.let { quote -> QuoteBlock(quote, isMine) }
            Text(
                text = message.content,
                color = if (isMine) colors.bubbleOutInk else colors.bubbleInInk,
                fontSize = dimens.chatFontSize,
                lineHeight = dimens.chatLineHeight,
            )
        }
    }
}

/** 回复引用块：气泡内上方的一小块「谁：摘要」，长内容截断到两行。 */
@Composable
private fun QuoteBlock(quote: MessageQuote, isMine: Boolean) {
    val colors = ShiYuTheme.colors
    val ink = if (isMine) colors.bubbleOutInk else colors.bubbleInInk
    Column(
        modifier = Modifier
            .clip(RoundedCornerShape(8.dp))
            .background(ink.copy(alpha = 0.10f))
            .padding(horizontal = 8.dp, vertical = 6.dp),
        verticalArrangement = Arrangement.spacedBy(1.dp),
    ) {
        Text(
            text = "${quote.name}：",
            color = ink.copy(alpha = 0.72f),
            fontSize = 11.5.sp,
            fontWeight = FontWeight.SemiBold,
            lineHeight = 15.sp,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        Text(
            text = quote.text,
            color = ink.copy(alpha = 0.72f),
            fontSize = 12.5.sp,
            lineHeight = 17.sp,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

// ─── 通话记录气泡 ─────────────────────────────────────────────────────

/**
 * 通话记录：与文本气泡同形状，图标 + 「语音通话：mm:ss」/「视频通话：mm:ss」。
 * 点击气泡可直接再打一次同类通话（语音气泡重新发起语音，视频气泡重新发起视频）。
 */
@Composable
private fun CallBubble(
    message: Message.Call,
    isMine: Boolean,
    onCallClick: (Message.Call) -> Unit,
    onLongPress: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val dimens = ShiYuTheme.dimens
    val shape = ShiYuTheme.bubbleShape(isMine = isMine, tail = true)
    Row(
        modifier = Modifier
            .clip(shape)
            .background(if (isMine) colors.bubbleOut else colors.bubbleIn)
            .then(if (isMine) Modifier else Modifier.border(1.dp, colors.line, shape))
            .chatBubbleGestures(
                onClick = { onCallClick(message) },
                onLongPress = onLongPress,
            )
            .padding(horizontal = 13.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            imageVector = if (message.video) ShiYuIcons.Video else ShiYuIcons.Phone,
            contentDescription = null,
            tint = if (isMine) colors.bubbleOutInk else colors.bubbleInInk,
            modifier = Modifier.size(17.dp),
        )
        Text(
            text = message.summary,
            color = if (isMine) colors.bubbleOutInk else colors.bubbleInInk,
            fontSize = dimens.chatFontSize,
            lineHeight = dimens.chatLineHeight,
        )
    }
}

// ─── 图片气泡 ─────────────────────────────────────────────────────────

@Composable
private fun ImageBubble(
    message: Message.Image,
    isMine: Boolean,
    imageWidth: Dp,
    onClick: (Message.Image) -> Unit,
    onLongPress: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val shape = ShiYuTheme.bubbleShape(isMine = isMine, tail = false)
    // 按气泡的实际像素尺寸解码。原来不指定 size，Coil 会照着源图尺寸解码
    // （相册原图动辄 2160×3840，单张约 30MB 位图），进聊天页和解码时都会明显卡一下。
    val context = LocalContext.current
    val density = LocalDensity.current
    val decodeWidth = with(density) { imageWidth.roundToPx() }
    val decodeHeight = with(density) { 360.dp.roundToPx() }
    // 大图（示例照片 / 相册原图）一律走 Coil 异步解码 + 指定尺寸：
    // 同步解码一张 1280×848 的 JPEG 在主线程要 ~24ms，正好卡掉一帧半。
    val request = remember(message.asset, decodeWidth, decodeHeight) {
        ImageRequest.Builder(context)
            .data(imageModelFor(message.asset))
            .size(decodeWidth, decodeHeight)
            .build()
    }
    Box(
        modifier = Modifier
            .width(imageWidth)
            .clip(shape)
            .background(colors.surface)
            .border(1.dp, colors.line, shape)
            .chatBubbleGestures(
                onClick = { onClick(message) },
                onLongPress = onLongPress,
            ),
    ) {
        AsyncImage(
            model = request,
            contentDescription = message.alt ?: "图片消息",
            contentScale = ContentScale.Crop,
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 120.dp, max = 360.dp),
        )
    }
}

// ─── 文件气泡 ─────────────────────────────────────────────────────────

@Composable
private fun FileBubble(
    message: Message.File,
    onDownloadClick: () -> Unit,
    onLongPress: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val shape = ShiYuTheme.bubbleShape(isMine = false, tail = false)
    val interaction = remember { MutableInteractionSource() }
    Row(
        modifier = Modifier
            .width(254.dp)
            .clip(shape)
            .background(colors.surface)
            .border(1.dp, colors.line, shape)
            .chatBubbleGestures(onLongPress = onLongPress)
            .padding(horizontal = 11.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(38.dp)
                .clip(RoundedCornerShape(12.dp))
                .background(colors.accentSoft),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = ShiYuIcons.File,
                contentDescription = null,
                tint = colors.accentText,
                modifier = Modifier.size(20.dp),
            )
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                text = message.fileName,
                color = colors.ink,
                fontSize = 14.sp,
                fontWeight = FontWeight.SemiBold,
                lineHeight = 19.sp,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = message.sizeLabel,
                color = colors.ink3,
                fontSize = 11.5.sp,
                fontWeight = FontWeight.Normal,
                lineHeight = 16.sp,
            )
        }
        Box(
            modifier = Modifier
                .size(44.dp)
                .clip(RoundedCornerShape(13.dp))
                .background(colors.surface2)
                .clickable(
                    interactionSource = interaction,
                    indication = null,
                    onClick = onDownloadClick,
                ),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = ShiYuIcons.Download,
                contentDescription = "下载文件",
                tint = colors.ink2,
                modifier = Modifier.size(18.dp),
            )
        }
    }
}

// ─── 语音气泡 ─────────────────────────────────────────────────────────

@Composable
private fun VoiceBubble(
    message: Message.Voice,
    isMine: Boolean,
    playing: Boolean,
    onVoiceClick: (Message.Voice) -> Unit,
    onLongPress: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val shape = ShiYuTheme.bubbleShape(isMine = isMine, tail = true)
    val ink = if (isMine) colors.bubbleOutInk else colors.bubbleInInk
    Column(
        horizontalAlignment = if (isMine) Alignment.End else Alignment.Start,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Row(
            modifier = Modifier
                .widthIn(min = 156.dp)
                .clip(shape)
                .background(if (isMine) colors.bubbleOut else colors.bubbleIn)
                .then(if (isMine) Modifier else Modifier.border(1.dp, colors.line, shape))
                .chatBubbleGestures(
                    onClick = { onVoiceClick(message) },
                    onLongPress = onLongPress,
                )
                .padding(horizontal = 14.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            Icon(
                imageVector = ShiYuIcons.Play,
                contentDescription = if (playing) "停止播放" else "播放语音",
                tint = ink.copy(alpha = if (playing) 0.7f else 1f),
                modifier = Modifier.size(15.dp),
            )
            VoiceWaveform(playing = playing, color = ink)
            Text(
                text = message.durationLabel,
                color = ink,
                fontSize = 11.5.sp,
                fontWeight = FontWeight.SemiBold,
                lineHeight = 16.sp,
                maxLines = 1,
                softWrap = false,
                modifier = Modifier.padding(start = 2.dp),
            )
        }
        // 真实语音消息：气泡下方显示 ASR / TTS 转写（种子演示语音没有转写）。
        val transcript = message.transcript?.takeIf { it.isNotBlank() }
        if (transcript != null) {
            Text(
                text = transcript,
                color = colors.chatMeta,
                fontSize = 11.5.sp,
                lineHeight = 16.sp,
                modifier = Modifier.padding(horizontal = 6.dp),
            )
        }
    }
}

@Composable
private fun VoiceWaveform(playing: Boolean, color: Color) {
    val heights = remember { listOf(5, 16, 14, 12, 10, 8, 6, 17, 15, 13, 11, 9, 7, 5, 16, 14, 12, 10, 8, 6) }
    val progress = if (playing) {
        val transition = rememberInfiniteTransition(label = "voice-wave")
        val value by transition.animateFloat(
            initialValue = 0f,
            targetValue = 1f,
            animationSpec = infiniteRepeatable(
                animation = tween(durationMillis = 850, easing = LinearEasing),
                repeatMode = RepeatMode.Restart,
            ),
            label = "voice-wave-progress",
        )
        value
    } else {
        1f
    }
    Row(
        modifier = Modifier.height(20.dp),
        horizontalArrangement = Arrangement.spacedBy(2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        heights.forEachIndexed { index, height ->
            val phase = when (index % 3) {
                0 -> 0.12f
                1 -> 0.24f
                else -> 0f
            }
            val scale = if (playing) {
                1.075f + 0.525f * sin((progress + phase) * 2f * PI.toFloat())
            } else {
                1f
            }
            Box(
                modifier = Modifier
                    .width(2.5.dp)
                    .height(height.dp)
                    .graphicsLayer {
                        scaleY = scale
                    }
                    .background(color.copy(alpha = 0.9f), RoundedCornerShape(2.dp)),
            )
        }
    }
}

// ─── 状态 / 输入中 / 空态 ─────────────────────────────────────────────

@Composable
private fun MessageStatusRow(
    status: MessageStatus,
    pending: Boolean,
    onRetry: (() -> Unit)? = null,
) {
    val colors = ShiYuTheme.colors
    val label = if (pending && status == MessageStatus.SENT) "发送中…" else status.label
    val color = if (status == MessageStatus.FAILED) colors.danger else colors.chatMeta
    Row(
        modifier = Modifier
            .then(
                if (onRetry != null) {
                    Modifier
                        .clip(RoundedCornerShape(6.dp))
                        .clickable(onClick = onRetry)
                } else {
                    Modifier
                },
            ),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(3.dp),
    ) {
        if (status != MessageStatus.FAILED && !pending) {
            Icon(
                imageVector = ShiYuIcons.Check,
                contentDescription = null,
                tint = colors.chatMeta,
                modifier = Modifier.size(12.dp),
            )
        }
        Text(
            text = label,
            color = color,
            fontSize = 10.5.sp,
            fontWeight = FontWeight.Normal,
            lineHeight = 14.sp,
        )
    }
}

/**
 * 失败消息的重发按钮：气泡左侧一个顺时针箭头。
 *
 * 点一下重新请求后端；重发期间图标无缝旋转，让「正在重试」这件事看得见。
 * 没在重发时是静置的箭头 —— 和微信那个红色感叹号同一个位置、同一个作用。
 */
@Composable
private fun RetryButton(retrying: Boolean, onClick: () -> Unit) {
    val colors = ShiYuTheme.colors
    val angle = if (retrying) {
        val transition = rememberInfiniteTransition(label = "retry-spin")
        val value by transition.animateFloat(
            initialValue = 0f,
            targetValue = 360f,
            animationSpec = infiniteRepeatable(
                animation = tween(durationMillis = 900, easing = LinearEasing),
                repeatMode = RepeatMode.Restart,
            ),
            label = "retry-spin-angle",
        )
        value
    } else {
        0f
    }
    Box(
        modifier = Modifier
            .size(32.dp)
            .clip(CircleShape)
            .clickable(enabled = !retrying, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = ShiYuIcons.Refresh,
            contentDescription = if (retrying) "正在重新发送" else "重新发送",
            tint = colors.danger,
            modifier = Modifier
                .size(20.dp)
                .graphicsLayer { rotationZ = angle },
        )
    }
}

@Composable
private fun TypingRow(conversation: Conversation) {
    val colors = ShiYuTheme.colors
    val shape = ShiYuTheme.bubbleShape(isMine = false, tail = true)
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.Start,
        verticalAlignment = Alignment.Bottom,
    ) {
        Avatar(
            name = conversation.name,
            size = 34.dp,
            model = StockMedia.conversationAvatarModel(conversation.avatar),
            modifier = Modifier.padding(bottom = 2.dp),
        )
        Spacer(Modifier.width(8.dp))
        Box(
            modifier = Modifier
                .clip(shape)
                .background(colors.bubbleIn)
                .border(1.dp, colors.line, shape)
                .padding(14.dp),
        ) {
            TypingDots()
        }
    }
}

@Composable
private fun TypingDots() {
    val colors = ShiYuTheme.colors
    val transition = rememberInfiniteTransition(label = "typing-dots")
    val progress by transition.animateFloat(
        initialValue = 0f,
        targetValue = 1f,
        animationSpec = infiniteRepeatable(
            animation = tween(durationMillis = 1100, easing = LinearEasing),
            repeatMode = RepeatMode.Restart,
            initialStartOffset = StartOffset(0),
        ),
        label = "typing-progress",
    )
    Row(
        modifier = Modifier.height(6.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        repeat(3) { index ->
            val phase = (progress + index * 0.15f) % 1f
            val lift = if (phase < 0.5f) phase * 2f else (1f - phase) * 2f
            Box(
                modifier = Modifier
                    .size(6.dp)
                    .graphicsLayer {
                        translationY = (-3f * lift) * density
                    }
                    .background(colors.ink3.copy(alpha = 0.45f + 0.55f * lift), CircleShape),
            )
        }
    }
}

@Composable
internal fun EmptyChatState(name: String) {
    val colors = ShiYuTheme.colors
    Column(
        modifier = Modifier
            .fillMaxSize()
            .padding(horizontal = 20.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center,
    ) {
        Icon(
            imageVector = ShiYuIcons.Message,
            contentDescription = null,
            tint = colors.chatMeta,
            modifier = Modifier.size(34.dp),
        )
        Spacer(Modifier.height(8.dp))
        Text(
            text = "还没有消息",
            color = colors.ink2,
            fontSize = 15.5.sp,
            fontWeight = FontWeight.SemiBold,
            lineHeight = 21.sp,
        )
        Spacer(Modifier.height(6.dp))
        Text(
            text = "发一条消息，开始和${name.ifBlank { "对方" }}聊天",
            color = colors.ink3,
            style = ShiYuType.caption,
            textAlign = TextAlign.Center,
        )
    }
}
