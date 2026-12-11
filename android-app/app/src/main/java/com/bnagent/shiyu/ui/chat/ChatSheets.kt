package com.bnagent.shiyu.ui.chat

import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.animate
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateCentroid
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import coil.compose.AsyncImage
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.ui.components.SheetCancelButton
import com.bnagent.shiyu.ui.components.SheetHandle
import com.bnagent.shiyu.ui.components.SheetTitle
import com.bnagent.shiyu.ui.components.ShiYuIcons
import com.bnagent.shiyu.ui.components.ShiYuSheet
import com.bnagent.shiyu.ui.theme.ShiYuTheme
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlin.math.abs

/**
 * 聊天页浮层（设计规格 3.10 / 5.9 / 5.10）：
 * 发送 sheet、选择文件 sheet、聊天设置 sheet、图片查看器。
 */

/** 发送 sheet：图片 / 拍照 / 文件 / 语音。 */
@Composable
fun AttachSheet(
    onDismiss: () -> Unit,
    onPickImage: () -> Unit,
    onTakePhoto: () -> Unit,
    onPickFile: () -> Unit,
    onRecordVoice: () -> Unit,
) {
    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("发送")
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            AttachCell(
                icon = ShiYuIcons.Image,
                label = "图片",
                modifier = Modifier.weight(1f),
                onClick = onPickImage,
            )
            AttachCell(
                icon = ShiYuIcons.Camera,
                label = "拍照",
                modifier = Modifier.weight(1f),
                onClick = onTakePhoto,
            )
            AttachCell(
                icon = ShiYuIcons.File,
                label = "文件",
                modifier = Modifier.weight(1f),
                onClick = onPickFile,
            )
            AttachCell(
                icon = ShiYuIcons.Mic,
                label = "语音",
                modifier = Modifier.weight(1f),
                onClick = onRecordVoice,
            )
        }
        SheetCancelButton(onClick = onDismiss)
    }
}

@Composable
private fun AttachCell(
    icon: ImageVector,
    label: String,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val interaction = remember { MutableInteractionSource() }
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(16.dp))
            .background(colors.surface2)
            .clickable(
                interactionSource = interaction,
                indication = null,
                onClick = onClick,
            )
            .padding(vertical = 14.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(7.dp),
    ) {
        Box(
            modifier = Modifier
                .size(46.dp)
                .clip(RoundedCornerShape(15.dp))
                .background(colors.surface),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = colors.accentText,
                modifier = Modifier.size(23.dp),
            )
        }
        Text(
            text = label,
            color = colors.ink,
            fontSize = 12.5.sp,
            fontWeight = FontWeight.SemiBold,
            lineHeight = 17.sp,
        )
    }
}

/** 文件选择 sheet：3 个示例文件。 */
@Composable
fun FilePickerSheet(
    files: List<StockMedia.FileTemplate>,
    onDismiss: () -> Unit,
    onPick: (StockMedia.FileTemplate) -> Unit,
) {
    val colors = ShiYuTheme.colors
    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("选择文件")
        files.forEachIndexed { index, template ->
            val interaction = remember { MutableInteractionSource() }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable(
                        interactionSource = interaction,
                        indication = null,
                        onClick = { onPick(template) },
                    )
                    .padding(horizontal = 2.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(42.dp)
                        .clip(RoundedCornerShape(12.dp))
                        .background(colors.accentSoft),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = ShiYuIcons.File,
                        contentDescription = null,
                        tint = colors.accentText,
                        modifier = Modifier.size(21.dp),
                    )
                }
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = template.name,
                        color = colors.ink,
                        fontSize = 14.5.sp,
                        fontWeight = FontWeight.SemiBold,
                        lineHeight = 20.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = template.sizeLabel,
                        color = colors.ink3,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Normal,
                        lineHeight = 16.sp,
                    )
                }
                Icon(
                    imageVector = ShiYuIcons.Chevron,
                    contentDescription = null,
                    tint = colors.ink3,
                    modifier = Modifier.size(17.dp),
                )
            }
            if (index != files.lastIndex) {
                Box(Modifier.fillMaxWidth().height(1.dp).background(colors.line))
            }
        }
        SheetCancelButton(onClick = onDismiss)
    }
}

/** 聊天设置 sheet：气泡与主题 / 清空聊天记录。 */
@Composable
fun ChatSettingsSheet(
    onDismiss: () -> Unit,
    onOpenTheme: () -> Unit,
    onClearClick: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("聊天设置")
        MenuRow(
            icon = ShiYuIcons.Palette,
            title = "气泡与主题",
            subtitle = "配色、圆角、字号与背景",
            onClick = onOpenTheme,
        )
        Box(Modifier.fillMaxWidth().height(1.dp).background(colors.line))
        MenuRow(
            icon = ShiYuIcons.Close,
            title = "清空聊天记录",
            subtitle = "仅清空当前会话",
            onClick = onClearClick,
        )
        SheetCancelButton(onClick = onDismiss)
    }
}

@Composable
private fun MenuRow(
    icon: ImageVector,
    title: String,
    subtitle: String,
    onClick: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    val interaction = remember { MutableInteractionSource() }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(
                interactionSource = interaction,
                indication = null,
                onClick = onClick,
            )
            .padding(horizontal = 4.dp, vertical = 15.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = colors.ink2,
            modifier = Modifier.size(20.dp),
        )
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                color = colors.ink,
                fontSize = 15.sp,
                fontWeight = FontWeight.SemiBold,
                lineHeight = 21.sp,
            )
            Text(
                text = subtitle,
                color = colors.ink3,
                fontSize = 11.5.sp,
                fontWeight = FontWeight.Normal,
                lineHeight = 16.sp,
            )
        }
        Icon(
            imageVector = ShiYuIcons.Chevron,
            contentDescription = null,
            tint = colors.ink3,
            modifier = Modifier.size(17.dp),
        )
    }
}

/**
 * 消息长按菜单（复制 / 回复 / 删除）。
 *
 * 删除是危险操作：这里只负责发出意图，确认弹窗由聊天页统一弹
 * （与「清空聊天记录」同一个 [com.bnagent.shiyu.ui.components.ShiYuConfirmDialog]）。
 */
@Composable
fun MessageActionSheet(
    onDismiss: () -> Unit,
    onCopy: () -> Unit,
    onReply: () -> Unit,
    onDelete: () -> Unit,
) {
    val colors = ShiYuTheme.colors
    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("消息")
        MessageActionRow(
            icon = ShiYuIcons.Copy,
            label = "复制",
            onClick = onCopy,
        )
        MessageActionRow(
            icon = ShiYuIcons.Reply,
            label = "回复",
            onClick = onReply,
        )
        Box(Modifier.fillMaxWidth().height(1.dp).background(colors.line))
        MessageActionRow(
            icon = ShiYuIcons.Delete,
            label = "删除",
            tint = colors.danger,
            onClick = onDelete,
        )
        SheetCancelButton(onClick = onDismiss)
    }
}

@Composable
private fun MessageActionRow(
    icon: ImageVector,
    label: String,
    onClick: () -> Unit,
    tint: Color = ShiYuTheme.colors.ink,
) {
    val interaction = remember { MutableInteractionSource() }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(
                interactionSource = interaction,
                indication = null,
                onClick = onClick,
            )
            .padding(horizontal = 4.dp, vertical = 15.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = tint,
            modifier = Modifier.size(20.dp),
        )
        Text(
            text = label,
            color = tint,
            fontSize = 15.sp,
            fontWeight = FontWeight.SemiBold,
            lineHeight = 21.sp,
        )
    }
}

private const val ImageViewerMaxScale = 4f
private const val ImageViewerDoubleTapScale = 2.5f
private const val ImageViewerTransitionScale = 0.78f
private const val ImageViewerPinchExitFactor = 0.78f
private const val ImageViewerFlingVelocity = 1000f

private fun clampImageViewerOffset(
    offset: Offset,
    scale: Float,
    viewport: IntSize,
): Offset {
    if (scale <= 1.001f || viewport.width <= 0 || viewport.height <= 0) {
        return Offset.Zero
    }
    val maxX = viewport.width * (scale - 1f) / 2f
    val maxY = viewport.height * (scale - 1f) / 2f
    return Offset(
        x = offset.x.coerceIn(-maxX, maxX),
        y = offset.y.coerceIn(-maxY, maxY),
    )
}

@Composable
private fun ViewerPage(
    page: Message.Image,
    scale: () -> Float,
    offset: () -> Offset,
    horizontalOffset: () -> Float,
) {
    AsyncImage(
        model = imageModelFor(page.asset),
        contentDescription = page.alt ?: "图片消息",
        contentScale = ContentScale.Fit,
        modifier = Modifier
            .fillMaxSize()
            .graphicsLayer {
                scaleX = scale()
                scaleY = scale()
                translationX = offset().x + horizontalOffset()
                translationY = offset().y
                transformOrigin = TransformOrigin.Center
            },
    )
}

/**
 * 全屏图片查看器（设计规格 3.10）。
 *
 * - 双击：在 1x / 2.5x 之间切换；
 * - 双指：缩放，放大后单指拖动查看局部；
 * - 未放大时：左滑下一张，右滑上一张；
 * - 双指明显向中心收拢、或向下滑出手势：过渡退出；
 * - 点背景 / 系统返回关闭。
 */
@Composable
fun ImageViewer(
    images: List<Message.Image>,
    initialIndex: Int,
    onDismiss: () -> Unit,
) {
    if (images.isEmpty()) return
    var entered by remember { mutableStateOf(false) }
    var closing by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    LaunchedEffect(Unit) {
        entered = true
    }
    val enterProgress by animateFloatAsState(
        targetValue = if (entered) 1f else 0f,
        animationSpec = tween(durationMillis = 220, easing = FastOutSlowInEasing),
        label = "image-viewer-enter",
    )
    val exitProgress by animateFloatAsState(
        targetValue = if (closing) 1f else 0f,
        animationSpec = tween(durationMillis = 200, easing = FastOutSlowInEasing),
        label = "image-viewer-exit",
    )
    val requestDismiss: () -> Unit = {
        if (!closing) {
            closing = true
            scope.launch {
                delay(220)
                onDismiss()
            }
        }
    }
    Dialog(
        onDismissRequest = requestDismiss,
        properties = DialogProperties(
            usePlatformDefaultWidth = false,
            decorFitsSystemWindows = false,
        ),
    ) {
        ImageViewerContent(
            images = images,
            initialIndex = initialIndex,
            enterProgress = enterProgress,
            exitProgress = exitProgress,
            onDismissRequest = requestDismiss,
        )
    }
}

@Composable
private fun ImageViewerContent(
    images: List<Message.Image>,
    initialIndex: Int,
    enterProgress: Float,
    exitProgress: Float,
    onDismissRequest: () -> Unit,
) {
        val scope = rememberCoroutineScope()
        var index by remember(images, initialIndex) {
            mutableIntStateOf(initialIndex.coerceIn(images.indices))
        }
        val safeIndex = index.coerceIn(images.indices)
        val message = images[safeIndex]
        var scale by remember(message.id) { mutableFloatStateOf(1f) }
        var offset by remember(message.id) { mutableStateOf(Offset.Zero) }
        var viewport by remember { mutableStateOf(IntSize.Zero) }
        var dragOffsetX by remember { mutableFloatStateOf(0f) }
        var dismissDragY by remember(message.id) { mutableFloatStateOf(0f) }
        var pinchExitPreview by remember(message.id) { mutableFloatStateOf(0f) }
        var settleJob by remember { mutableStateOf<Job?>(null) }
        val dragDirection by remember {
            derivedStateOf {
                when {
                    dragOffsetX < -0.5f -> -1
                    dragOffsetX > 0.5f -> 1
                    else -> 0
                }
            }
        }
        val neighborPage = when (dragDirection) {
            -1 -> images.getOrNull(safeIndex + 1)
            1 -> images.getOrNull(safeIndex - 1)
            else -> null
        }
        val backgroundInteraction = remember { MutableInteractionSource() }
        Box(
            modifier = Modifier
                .fillMaxSize()
                .graphicsLayer {
                    val verticalPreview = if (viewport.height > 0) {
                        (dismissDragY / (viewport.height * 0.55f)).coerceIn(0f, 1f)
                    } else {
                        0f
                    }
                    val previewFade = maxOf(
                        verticalPreview * 0.55f,
                        pinchExitPreview * 0.5f,
                    )
                    alpha = enterProgress * (1f - exitProgress) * (1f - previewFade)
                }
                .background(Color(0xFF07090B))
                .clickable(
                    interactionSource = backgroundInteraction,
                    indication = null,
                    onClick = onDismissRequest,
                )
                .statusBarsPadding()
                .navigationBarsPadding()
                .padding(start = 16.dp, end = 16.dp, top = 10.dp, bottom = 18.dp),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .graphicsLayer {
                        val entryScale = ImageViewerTransitionScale +
                            (1f - ImageViewerTransitionScale) * enterProgress
                        val exitScale = ImageViewerTransitionScale +
                            (1f - ImageViewerTransitionScale) * (1f - exitProgress)
                        val verticalPreview = if (viewport.height > 0) {
                            (dismissDragY / (viewport.height * 0.55f)).coerceIn(0f, 1f)
                        } else {
                            0f
                        }
                        val gestureScale = (1f - 0.06f * verticalPreview) *
                            (1f - 0.18f * pinchExitPreview)
                        scaleX = entryScale * exitScale * gestureScale
                        scaleY = entryScale * exitScale * gestureScale
                        translationY = dismissDragY
                    },
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(12.dp))
                        .onSizeChanged { viewport = it }
                        .pointerInput(message.id) {
                            var lastTapTime = 0L
                            var lastTapPosition = Offset.Unspecified
                            awaitEachGesture {
                                val down = awaitFirstDown(requireUnconsumed = false)
                                settleJob?.cancel()
                                settleJob = null
                                val startDragX = dragOffsetX
                                dismissDragY = 0f
                                pinchExitPreview = 0f
                                val startedAtFit = scale <= 1.001f
                                val velocityTracker = VelocityTracker()
                                velocityTracker.addPosition(down.uptimeMillis, down.position)
                                down.consume()
                                val startedAt = down.uptimeMillis
                                var endedAt = startedAt
                                var endPosition = down.position
                                var totalPan = Offset.Zero
                                var hadMultiTouch = false
                                var pinchFactor = 1f
                                while (true) {
                                    val event = awaitPointerEvent()
                                    event.changes.forEach {
                                        velocityTracker.addPosition(it.uptimeMillis, it.position)
                                    }
                                    val pressed = event.changes.filter { it.pressed }
                                    if (pressed.size > 1) {
                                        hadMultiTouch = true
                                        lastTapTime = 0L
                                        val oldScale = scale
                                        val zoomChange = event.calculateZoom()
                                        val panChange = event.calculatePan()
                                        if (startedAtFit && zoomChange > 0f) {
                                            pinchFactor *= zoomChange
                                            pinchExitPreview = (
                                                (1f - pinchFactor) /
                                                    (1f - ImageViewerPinchExitFactor)
                                                ).coerceIn(0f, 1f)
                                        }
                                        dismissDragY = 0f
                                        val newScale = (oldScale * zoomChange)
                                            .coerceIn(1f, ImageViewerMaxScale)
                                        val center = Offset(
                                            viewport.width / 2f,
                                            viewport.height / 2f,
                                        )
                                        val rawCentroid = event.calculateCentroid(useCurrent = false)
                                        val anchor = if (rawCentroid == Offset.Unspecified) {
                                            center
                                        } else {
                                            rawCentroid
                                        }
                                        if (newScale != oldScale) {
                                            val ratio = newScale / oldScale
                                            offset = clampImageViewerOffset(
                                                offset * ratio +
                                                    panChange +
                                                    (anchor - center) * (1f - ratio),
                                                newScale,
                                                viewport,
                                            )
                                            scale = newScale
                                        } else {
                                            offset = clampImageViewerOffset(
                                                offset + panChange,
                                                oldScale,
                                                viewport,
                                            )
                                        }
                                        event.changes.forEach { it.consume() }
                                    } else if (pressed.size == 1) {
                                        val change = pressed.first()
                                        val delta = change.positionChange()
                                        totalPan += delta
                                        if (scale > 1.001f) {
                                            offset = clampImageViewerOffset(
                                                offset + delta,
                                                scale,
                                                viewport,
                                            )
                                        } else if (
                                            abs(totalPan.x) >= abs(totalPan.y) * 1.2f
                                        ) {
                                            dismissDragY = 0f
                                            val minDrag = if (index < images.lastIndex) {
                                                -viewport.width.toFloat()
                                            } else {
                                                0f
                                            }
                                            val maxDrag = if (index > 0) {
                                                viewport.width.toFloat()
                                            } else {
                                                0f
                                            }
                                            val rawDrag = startDragX + totalPan.x
                                            dragOffsetX = when {
                                                rawDrag < minDrag ->
                                                    minDrag + (rawDrag - minDrag) * 0.25f

                                                rawDrag > maxDrag ->
                                                    maxDrag + (rawDrag - maxDrag) * 0.25f

                                                else -> rawDrag
                                            }
                                        } else {
                                            dragOffsetX = 0f
                                            val rawY = totalPan.y
                                            dismissDragY = if (rawY <= 0f) {
                                                0f
                                            } else {
                                                val limit = viewport.height * 0.6f
                                                if (rawY <= limit) {
                                                    rawY
                                                } else {
                                                    limit + (rawY - limit) * 0.25f
                                                }
                                            }
                                        }
                                        endPosition = change.position
                                        change.consume()
                                    }
                                    endedAt = event.changes.maxOfOrNull { it.uptimeMillis } ?: endedAt
                                    if (event.changes.none { it.pressed }) {
                                        endPosition = event.changes
                                            .firstOrNull { it.id == down.id }
                                            ?.position ?: endPosition
                                        break
                                    }
                                }

                                val touchSlop = viewConfiguration.touchSlop
                                val moved = totalPan.getDistance()
                                val velocity = velocityTracker.calculateVelocity()
                                val velocityX = if (hadMultiTouch) 0f else velocity.x
                                val velocityY = if (hadMultiTouch) 0f else velocity.y
                                val isTap = !hadMultiTouch &&
                                    endedAt - startedAt <= viewConfiguration.longPressTimeoutMillis &&
                                    moved <= touchSlop
                                if (isTap) {
                                    dragOffsetX = 0f
                                    dismissDragY = 0f
                                    pinchExitPreview = 0f
                                    val isDoubleTap = lastTapTime > 0L &&
                                        endedAt - lastTapTime <=
                                        viewConfiguration.doubleTapTimeoutMillis &&
                                        (endPosition - lastTapPosition).getDistance() <=
                                        touchSlop * 2f
                                    if (isDoubleTap) {
                                        val targetScale = if (scale > 1.001f) {
                                            1f
                                        } else {
                                            ImageViewerDoubleTapScale
                                        }
                                        val targetOffset = if (targetScale <= 1.001f) {
                                            Offset.Zero
                                        } else {
                                            val center = Offset(
                                                viewport.width / 2f,
                                                viewport.height / 2f,
                                            )
                                            clampImageViewerOffset(
                                                (endPosition - center) *
                                                    (1f - ImageViewerDoubleTapScale),
                                                ImageViewerDoubleTapScale,
                                                viewport,
                                            )
                                        }
                                        val fromScale = scale
                                        val fromOffset = offset
                                        settleJob?.cancel()
                                        settleJob = scope.launch {
                                            animate(
                                                initialValue = 0f,
                                                targetValue = 1f,
                                                animationSpec = spring(
                                                    dampingRatio = 1f,
                                                    stiffness = 600f,
                                                ),
                                            ) { progress, _ ->
                                                scale = fromScale +
                                                    (targetScale - fromScale) * progress
                                                offset = fromOffset +
                                                    (targetOffset - fromOffset) * progress
                                            }
                                            scale = targetScale
                                            offset = targetOffset
                                            settleJob = null
                                        }
                                        lastTapTime = 0L
                                        lastTapPosition = Offset.Unspecified
                                    } else {
                                        lastTapTime = endedAt
                                        lastTapPosition = endPosition
                                    }
                                } else if (
                                    startedAtFit &&
                                    hadMultiTouch &&
                                    pinchFactor <= ImageViewerPinchExitFactor &&
                                    scale <= 1.001f
                                ) {
                                    dragOffsetX = 0f
                                    onDismissRequest()
                                } else {
                                    val verticalThreshold = maxOf(
                                        touchSlop * 6f,
                                        viewport.height * 0.14f,
                                    )
                                    val verticalDominant =
                                        abs(totalPan.y) > abs(totalPan.x) * 1.2f
                                    val verticalExit = !hadMultiTouch &&
                                        scale <= 1.001f &&
                                        verticalDominant &&
                                        (
                                            dismissDragY > verticalThreshold ||
                                                velocityY > ImageViewerFlingVelocity
                                            )
                                    if (verticalExit) {
                                        dragOffsetX = 0f
                                        onDismissRequest()
                                    } else if (dismissDragY > 0f || pinchExitPreview > 0f) {
                                        val fromDismiss = dismissDragY
                                        val fromPinch = pinchExitPreview
                                        settleJob = scope.launch {
                                            animate(
                                                initialValue = 0f,
                                                targetValue = 1f,
                                                animationSpec = spring(
                                                    dampingRatio = 1f,
                                                    stiffness = 600f,
                                                ),
                                            ) { progress, _ ->
                                                val remaining = 1f - progress
                                                dismissDragY = fromDismiss * remaining
                                                pinchExitPreview = fromPinch * remaining
                                            }
                                            dismissDragY = 0f
                                            pinchExitPreview = 0f
                                            settleJob = null
                                        }
                                    } else {
                                        val horizontal = abs(totalPan.x) > abs(totalPan.y) * 1.2f
                                        val threshold = maxOf(
                                            touchSlop * 6f,
                                            viewport.width * 0.16f,
                                        )
                                        val flingNext = velocityX < -ImageViewerFlingVelocity &&
                                            totalPan.x < -touchSlop * 2f
                                        val flingPrevious =
                                            velocityX > ImageViewerFlingVelocity &&
                                                totalPan.x > touchSlop * 2f
                                        val targetDrag = when {
                                            !hadMultiTouch &&
                                                scale <= 1.001f &&
                                                horizontal &&
                                                (
                                                    totalPan.x < -threshold ||
                                                        flingNext
                                                    ) &&
                                                index < images.lastIndex ->
                                                -viewport.width.toFloat()

                                            !hadMultiTouch &&
                                                scale <= 1.001f &&
                                                horizontal &&
                                                (
                                                    totalPan.x > threshold ||
                                                        flingPrevious
                                                    ) &&
                                                index > 0 -> viewport.width.toFloat()

                                            else -> 0f
                                        }
                                        if (targetDrag != 0f) {
                                            val targetIndex = if (targetDrag < 0f) {
                                                index + 1
                                            } else {
                                                index - 1
                                            }
                                            settleJob = scope.launch {
                                                animate(
                                                    initialValue = dragOffsetX,
                                                    targetValue = targetDrag,
                                                    animationSpec = spring(
                                                        dampingRatio = 1f,
                                                        stiffness = 550f,
                                                    ),
                                                ) { value, _ ->
                                                    dragOffsetX = value
                                                }
                                                index = targetIndex.coerceIn(images.indices)
                                                dragOffsetX = 0f
                                                settleJob = null
                                            }
                                        } else if (dragOffsetX != 0f) {
                                            settleJob = scope.launch {
                                                animate(
                                                    initialValue = dragOffsetX,
                                                    targetValue = 0f,
                                                    animationSpec = spring(
                                                        dampingRatio = 1f,
                                                        stiffness = 650f,
                                                    ),
                                                ) { value, _ ->
                                                    dragOffsetX = value
                                                }
                                                dragOffsetX = 0f
                                                settleJob = null
                                            }
                                        }
                                    }
                                }
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Box(
                        modifier = Modifier.fillMaxSize(),
                        contentAlignment = Alignment.Center,
                    ) {
                        neighborPage?.let { page ->
                            ViewerPage(
                                page = page,
                                scale = { 1f },
                                offset = { Offset.Zero },
                                horizontalOffset = {
                                    if (dragDirection < 0) {
                                        dragOffsetX + viewport.width
                                    } else {
                                        dragOffsetX - viewport.width
                                    }
                                },
                            )
                        }
                        ViewerPage(
                            page = message,
                            scale = { scale },
                            offset = { offset },
                            horizontalOffset = { dragOffsetX },
                        )
                    }
                }
            }
    }
}
