package com.bnagent.shiyu.ui.chat

import android.Manifest
import android.content.pm.PackageManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.union
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.bnagent.shiyu.data.LocalAppContainer
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageQuote
import com.bnagent.shiyu.domain.model.MessageSender
import com.bnagent.shiyu.domain.model.UserProfile
import com.bnagent.shiyu.domain.model.copyableText
import com.bnagent.shiyu.domain.model.headerSubtitle
import com.bnagent.shiyu.domain.model.quotePreview
import com.bnagent.shiyu.ui.components.ChatHeader
import com.bnagent.shiyu.ui.components.LocalToast
import com.bnagent.shiyu.ui.components.ShiYuConfirmDialog
import com.bnagent.shiyu.ui.theme.ShiYuTheme
import java.io.File

/**
 * 聊天页（设计规格 4.2）。
 *
 * - 顶栏：返回 / 头像名称 / 在线或群聊人数 / 语音视频（群聊隐藏）/ 更多；
 * - 消息区：日期分隔、四种气泡、群聊 sender 名、已读状态、正在输入、滚动到底、空会话提示；
 * - 输入区：文字发送走后端 Agent，真实录音 / Photo Picker 选图；
 * - 浮层：发送 / 文件 / 聊天设置 / 清空确认 / 图片查看器。
 */
@Composable
fun ChatScreen(
    id: String,
    onBack: () -> Unit,
    onOpenProfile: () -> Unit,
    onOpenTheme: () -> Unit,
    onVoiceCall: () -> Unit,
    onVideoCall: () -> Unit,
) {
    val container = LocalAppContainer.current
    val appContext = LocalContext.current.applicationContext
    val vm: ChatViewModel = viewModel(
        key = "chat:$id",
        factory = viewModelFactory {
            initializer {
                ChatViewModel(
                    repository = container.conversationRepository,
                    context = appContext,
                    conversationId = id,
                )
            }
        },
    )
    val conversation by vm.conversation.collectAsStateWithLifecycle()
    val messages by vm.messages.collectAsStateWithLifecycle()
    // 我方头像与「我」页共用同一份资料：订阅 Flow，改完头像回到聊天页立刻生效。
    // 传资料里的原始头像值，由 MessageList 统一解析（内置资源名 / file:// 自定义图片）。
    val profile by container.conversationRepository.profile
        .collectAsStateWithLifecycle(initialValue = UserProfile())
    val toast = LocalToast.current
    LaunchedEffect(vm) {
        vm.events.collect { message -> toast?.show(message) }
    }

    var attachSheet by rememberSaveable { mutableStateOf(false) }
    var settingsSheet by rememberSaveable { mutableStateOf(false) }
    var clearDialog by rememberSaveable { mutableStateOf(false) }
    var viewer by remember { mutableStateOf<Message.Image?>(null) }
    // 长按气泡：actionMessage = 操作菜单；deletingMessage = 待确认删除；replyingTo = 输入区的引用。
    var actionMessage by remember { mutableStateOf<Message?>(null) }
    var deletingMessage by remember { mutableStateOf<Message?>(null) }
    var replyingTo by remember { mutableStateOf<MessageQuote?>(null) }
    val clipboard = LocalClipboardManager.current

    // Photo Picker：系统相册选图，无需读写权限。
    val imagePicker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) vm.sendPickedImage(uri)
    }
    // 文件选择器：任意类型的真实文件，选中后立刻复制进私有目录再上传。
    val filePicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) vm.sendPickedFile(uri)
    }
    // 拍照：交给系统相机写入 cache/photos，返回后转存进聊天图片。
    var pendingPhotoFile by remember { mutableStateOf<File?>(null) }
    val takePicture = rememberLauncherForActivityResult(ActivityResultContracts.TakePicture()) { success ->
        val file = pendingPhotoFile
        pendingPhotoFile = null
        if (success && file != null && file.length() > 0) {
            vm.sendCapturedPhoto(file)
        } else {
            file?.delete()
        }
    }
    val launchCamera: () -> Unit = {
        runCatching {
            val dir = File(appContext.cacheDir, "photos").apply { mkdirs() }
            val file = File(dir, "cap_${System.currentTimeMillis()}.jpg")
            pendingPhotoFile = file
            val uri = FileProvider.getUriForFile(appContext, "${appContext.packageName}.fileprovider", file)
            takePicture.launch(uri)
        }.onFailure {
            toast?.show("当前设备没有可用的相机应用")
        }
    }
    val micPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) {
            vm.startRecording()
        } else {
            toast?.show("需要麦克风权限才能录音，请在系统设置中开启")
        }
    }
    val beginRecording: () -> Unit = {
        val granted = ContextCompat.checkSelfPermission(
            appContext,
            Manifest.permission.RECORD_AUDIO,
        ) == PackageManager.PERMISSION_GRANTED
        if (granted) {
            vm.startRecording()
        } else {
            micPermission.launch(Manifest.permission.RECORD_AUDIO)
        }
    }

    // 键盘交互：消息区永远不被键盘遮住。
    //
    // 关键前提是 AndroidManifest 里 MainActivity 必须是 adjustResize：
    // 用 adjustNothing 时系统根本不会把 ime inset 发给窗口，WindowInsets.ime 恒为 0，
    // 输入框和键盘就直接盖在聊天记录上（这是这个 bug 反复出现的真正原因）。
    // 现在整页底部预留「键盘 ∪ 导航栏」的高度：键盘弹出时只有消息区被压缩，
    // 顶栏和输入框都留在可见区域；导航栏高度与键盘高度不会重复叠加。
    //
    // 注意：这里**不读** WindowInsets.ime.getBottom()。键盘是逐帧弹上来的，
    // 一旦在组合里读这个值，整页（含消息列表、气泡、输入框）就会跟着键盘动画
    // 每帧重组一次。跟随滚动改由 MessageList 用 onSizeChanged（布局回调）完成。
    val safeBottom = WindowInsets.ime.union(WindowInsets.navigationBars)

    Column(
        Modifier
            .fillMaxSize()
            .background(ShiYuTheme.colors.chatBg)
            .windowInsetsPadding(safeBottom),
    ) {
        ChatHeader(
            name = conversation?.name ?: id,
            subtitle = if (vm.typing) "正在输入…" else conversation?.headerSubtitle.orEmpty(),
            onBack = onBack,
            avatarModel = conversation?.let { StockMedia.conversationAvatarModel(it.avatar) },
            online = conversation?.online == true,
            typing = vm.typing,
            isGroup = conversation?.isGroup == true,
            onOpenProfile = onOpenProfile,
            onVoiceCall = onVoiceCall,
            onVideoCall = onVideoCall,
            onMore = { settingsSheet = true },
        )
        Box(Modifier.weight(1f).fillMaxWidth().chatWallpaper()) {
            val conv = conversation
            when {
                conv == null -> Unit
                messages.isEmpty() -> EmptyChatState(conv.name)
                else -> MessageList(
                    messages = messages,
                    conversation = conv,
                    myAvatar = profile.avatar,
                    typing = vm.typing,
                    pendingReply = vm.typing,
                    playingVoiceId = vm.playingVoiceId,
                    onImageClick = { viewer = it },
                    onVoiceClick = { vm.toggleVoice(it) },
                    onCallClick = { call -> if (call.video) onVideoCall() else onVoiceCall() },
                    onDownloadClick = { toast?.show("演示环境，暂不下载") },
                    onMessageLongPress = { actionMessage = it },
                    retryingIds = vm.retryingIds,
                    onRetry = { vm.retry(it) },
                )
            }
        }
        Composer(
            onSendText = { draft ->
                vm.sendText(draft, replyingTo)
                replyingTo = null
            },
            replyTo = replyingTo,
            onCancelReply = { replyingTo = null },
            recording = vm.recording,
            recordSeconds = vm.recordSeconds,
            onOpenAttach = { attachSheet = true },
            onStartRecording = beginRecording,
            onCancelRecording = { vm.cancelRecording() },
            onSendRecording = { vm.stopRecordingAndSend() },
            // 键盘高度已由外层 WindowInsets.ime 统一预留，这里不再重复加。
            applyImePadding = false,
        )
    }

    if (attachSheet) {
        AttachSheet(
            onDismiss = { attachSheet = false },
            onPickImage = {
                attachSheet = false
                imagePicker.launch(
                    PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly),
                )
            },
            onTakePhoto = {
                attachSheet = false
                launchCamera()
            },
            onPickFile = {
                attachSheet = false
                // 微信一样：直接从系统文件管理器挑，不再给一份假的示例文件。
                filePicker.launch(arrayOf("*/*"))
            },
            onRecordVoice = {
                attachSheet = false
                beginRecording()
            },
        )
    }

    if (settingsSheet) {
        ChatSettingsSheet(
            onDismiss = { settingsSheet = false },
            onOpenTheme = {
                settingsSheet = false
                onOpenTheme()
            },
            onClearClick = {
                settingsSheet = false
                clearDialog = true
            },
        )
    }

    if (clearDialog) {
        ShiYuConfirmDialog(
            title = "清空聊天记录？",
            message = "当前会话里的所有消息会被删除，且无法恢复。这个操作不会影响其他会话。",
            confirmLabel = "清空",
            onConfirm = {
                clearDialog = false
                vm.clearHistory()
            },
            onDismiss = { clearDialog = false },
        )
    }

    actionMessage?.let { message ->
        MessageActionSheet(
            onDismiss = { actionMessage = null },
            onCopy = {
                actionMessage = null
                val text = message.copyableText()
                if (text.isNullOrBlank()) {
                    toast?.show("这条消息没有可复制的文字")
                } else {
                    clipboard.setText(AnnotatedString(text))
                    toast?.show("已复制")
                }
            },
            onReply = {
                actionMessage = null
                replyingTo = MessageQuote(
                    messageId = message.id,
                    name = if (message.sender == MessageSender.ME) {
                        "我"
                    } else {
                        conversation?.name?.takeIf { it.isNotBlank() } ?: "对方"
                    },
                    text = message.quotePreview(),
                )
            },
            onDelete = {
                actionMessage = null
                deletingMessage = message
            },
        )
    }

    deletingMessage?.let { message ->
        ShiYuConfirmDialog(
            title = "删除这条消息？",
            message = "这条消息会从当前聊天记录中删除，且无法恢复。",
            confirmLabel = "删除",
            onConfirm = {
                deletingMessage = null
                vm.deleteMessage(message)
            },
            onDismiss = { deletingMessage = null },
        )
    }

    viewer?.let { image ->
        val images = remember(messages) { messages.filterIsInstance<Message.Image>() }
        val gallery = if (images.any { it.id == image.id }) images else listOf(image)
        ImageViewer(
            images = gallery,
            initialIndex = gallery.indexOfFirst { it.id == image.id }.coerceAtLeast(0),
            onDismiss = { viewer = null },
        )
    }
}
