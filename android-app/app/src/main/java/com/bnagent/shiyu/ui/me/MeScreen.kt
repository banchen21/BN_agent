package com.bnagent.shiyu.ui.me

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import kotlinx.coroutines.launch

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.compose.ui.platform.LocalContext
import com.bnagent.shiyu.data.LocalAppContainer
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.domain.model.UserProfile
import com.bnagent.shiyu.domain.model.VibrateStrength
import com.bnagent.shiyu.ui.components.Avatar
import com.bnagent.shiyu.ui.components.LargeTitleBar
import com.bnagent.shiyu.ui.components.LocalToast
import com.bnagent.shiyu.ui.components.SheetCancelButton
import com.bnagent.shiyu.ui.components.SheetDescription
import com.bnagent.shiyu.ui.components.SheetHandle
import com.bnagent.shiyu.ui.components.SheetTitle
import com.bnagent.shiyu.ui.components.ShiYuIcons
import com.bnagent.shiyu.ui.components.ShiYuSheet
import com.bnagent.shiyu.ui.components.ShiYuSwitch
import com.bnagent.shiyu.ui.components.ShiYuConfirmDialog
import com.bnagent.shiyu.ui.settings.SettingsFieldLabel
import com.bnagent.shiyu.ui.settings.SettingsTextField
import com.bnagent.shiyu.ui.theme.ShiYuTheme
import com.bnagent.shiyu.ui.theme.ShiYuType

/**
 * 「我」（设计规格 4.6）：资料卡 + 菜单组（气泡与主题 / 深色模式 / 聊天通知 / 关于拾语）
 * + 服务器设置入口 + 版本脚注。
 *
 * 深色模式为应用内手动开关，默认浅色，切换立即全局生效并持久化。
 */
@Composable
fun MeScreen(
    onOpenTheme: () -> Unit,
    onOpenServerSettings: () -> Unit,
) {
    val container = LocalAppContainer.current
    val viewModel: MeViewModel = viewModel(
        factory = MeViewModel.factory(container.applicationContext, container.conversationRepository, container.settingsRepository),
    )
    val profile by viewModel.profile.collectAsStateWithLifecycle()
    val notificationsEnabled by viewModel.notificationsEnabled.collectAsStateWithLifecycle()
    val notificationPrefs by viewModel.notificationPrefs.collectAsStateWithLifecycle()
    val serverSettings by viewModel.serverSettings.collectAsStateWithLifecycle()
    val cacheBytes by viewModel.cacheBytes.collectAsStateWithLifecycle()
    val context = LocalContext.current
    val settings = ShiYuTheme.settings
    val themeController = ShiYuTheme.controller
    val toast = LocalToast.current
    val colors = ShiYuTheme.colors
    var showAbout by remember { mutableStateOf(false) }
    var showEditProfile by remember { mutableStateOf(false) }
    var showClearCache by remember { mutableStateOf(false) }

    // 系统铃声选择器：只取通知音；用户选「静音」时把提示音关掉。
    val ringtonePicker = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode != android.app.Activity.RESULT_OK) return@rememberLauncherForActivityResult
        @Suppress("DEPRECATION")
        val picked: android.net.Uri? =
            result.data?.getParcelableExtra(android.media.RingtoneManager.EXTRA_RINGTONE_PICKED_URI)
        if (picked == null) {
            viewModel.setSoundEnabled(false)
            toast?.show("提示音已关闭（静音）")
        } else {
            viewModel.setSoundUri(picked.toString())
            viewModel.setSoundEnabled(true)
            toast?.show("提示音已更新")
        }
    }
    val soundTitle = remember(notificationPrefs.soundUri, notificationPrefs.soundEnabled) {
        when {
            !notificationPrefs.soundEnabled -> "关闭"
            notificationPrefs.soundUri.isBlank() -> "系统默认"
            else -> runCatching {
                android.media.RingtoneManager
                    .getRingtone(context, android.net.Uri.parse(notificationPrefs.soundUri))
                    ?.getTitle(context)
            }.getOrNull()?.takeIf { it.isNotBlank() } ?: "自定义"
        }
    }

    LaunchedEffect(Unit) { viewModel.refreshCacheSize() }

    Column(Modifier.fillMaxSize().background(colors.bg)) {
        LargeTitleBar(title = "我")
        Column(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(start = 16.dp, end = 16.dp, top = 12.dp, bottom = 26.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            MeProfileCard(profile = profile)

            MenuGroup {
                MenuRow(
                    icon = ShiYuIcons.Palette,
                    title = "气泡与主题",
                    value = settings.summary,
                    onClick = onOpenTheme,
                    divider = true,
                )
                MenuSwitchRow(
                    icon = ShiYuIcons.Moon,
                    title = "深色模式",
                    checked = settings.darkTheme,
                    divider = true,
                ) { dark ->
                    themeController.setDarkTheme(dark)
                    toast?.show(if (dark) "已切换到深色模式" else "已切换到浅色模式")
                }
                MenuSwitchRow(
                    icon = ShiYuIcons.Bell,
                    title = "聊天通知",
                    checked = notificationsEnabled,
                    divider = true,
                ) { enabled ->
                    viewModel.setNotificationsEnabled(enabled)
                    toast?.show(if (enabled) "聊天通知已开启" else "聊天通知已关闭")
                }
                // 只在她主动开口（后台推来的消息）时提醒；总开关关掉就整组收起。
                if (notificationsEnabled) {
                    MenuSwitchRow(
                        icon = ShiYuIcons.Vibrate,
                        title = "震动",
                        checked = notificationPrefs.vibrateEnabled,
                        divider = notificationPrefs.vibrateEnabled,
                    ) { enabled ->
                        viewModel.setVibrateEnabled(enabled)
                        toast?.show(if (enabled) "已开启震动" else "已关闭震动")
                    }
                    if (notificationPrefs.vibrateEnabled) {
                        MenuRow(
                            icon = ShiYuIcons.Vibrate,
                            title = "震动强度",
                            value = notificationPrefs.vibrateStrength.label,
                            onClick = {
                                val next = VibrateStrength.entries[
                                    (notificationPrefs.vibrateStrength.ordinal + 1) % VibrateStrength.entries.size,
                                ]
                                viewModel.setVibrateStrength(next)
                                toast?.show("震动强度：${next.label}")
                            },
                            divider = true,
                        )
                    }
                    MenuSwitchRow(
                        icon = ShiYuIcons.Music,
                        title = "提示音",
                        checked = notificationPrefs.soundEnabled,
                        divider = notificationPrefs.soundEnabled,
                    ) { enabled ->
                        viewModel.setSoundEnabled(enabled)
                        toast?.show(if (enabled) "已开启提示音" else "已关闭提示音")
                    }
                    if (notificationPrefs.soundEnabled) {
                        MenuRow(
                            icon = ShiYuIcons.Music,
                            title = "提示音铃声",
                            value = soundTitle,
                            onClick = {
                                val intent = android.content.Intent(
                                    android.media.RingtoneManager.ACTION_RINGTONE_PICKER,
                                ).apply {
                                    putExtra(
                                        android.media.RingtoneManager.EXTRA_RINGTONE_TYPE,
                                        android.media.RingtoneManager.TYPE_NOTIFICATION,
                                    )
                                    putExtra(android.media.RingtoneManager.EXTRA_RINGTONE_SHOW_DEFAULT, true)
                                    putExtra(android.media.RingtoneManager.EXTRA_RINGTONE_SHOW_SILENT, true)
                                    putExtra(android.media.RingtoneManager.EXTRA_RINGTONE_TITLE, "选择提示音")
                                    putExtra(
                                        android.media.RingtoneManager.EXTRA_RINGTONE_EXISTING_URI,
                                        notificationPrefs.soundUri
                                            .takeIf { it.isNotBlank() }
                                            ?.let { android.net.Uri.parse(it) },
                                    )
                                }
                                runCatching { ringtonePicker.launch(intent) }
                                    .onFailure { toast?.show("这台设备没有铃声选择器") }
                            },
                            divider = true,
                        )
                    }
                    MenuRow(
                        icon = ShiYuIcons.Play,
                        title = "试听提醒",
                        value = null,
                        onClick = { viewModel.previewNotification() },
                        divider = true,
                    )
                }
                MenuRow(
                    icon = ShiYuIcons.Info,
                    title = "关于拾语",
                    value = "v2.4.0",
                    onClick = { showAbout = true },
                    divider = false,
                )
            }

            MenuGroup {
                MenuRow(
                    icon = ShiYuIcons.Me,
                    title = "编辑资料",
                    value = profile.name,
                    onClick = { showEditProfile = true },
                    divider = true,
                )
                MenuRow(
                    icon = ShiYuIcons.File,
                    title = "清理缓存",
                    value = formatBytes(cacheBytes),
                    onClick = { viewModel.refreshCacheSize(); showClearCache = true },
                    divider = false,
                )
            }

            MenuGroup {
                MenuRow(
                    icon = ShiYuIcons.Lock,
                    title = "服务器设置",
                    value = serverSettings.baseUrl,
                    onClick = onOpenServerSettings,
                    divider = false,
                )
            }

            Text(
                text = "拾语 · 即时通讯演示原型",
                modifier = Modifier.fillMaxWidth().padding(top = 6.dp),
                color = colors.ink3,
                fontSize = 11.5.sp,
                lineHeight = 16.sp,
                textAlign = TextAlign.Center,
            )
        }
    }

    if (showAbout) {
        AboutSheet(onDismiss = { showAbout = false })
    }
    if (showEditProfile) {
        EditProfileSheet(
            profile = profile,
            onDismiss = {
                // 没保存就退出：清掉这次选过的临时头像文件，保留已保存的那张。
                viewModel.discardAvatarPicks()
                showEditProfile = false
            },
            onPickCustomAvatar = { uri, previous -> viewModel.saveCustomAvatar(uri, previous) },
            onSave = { name, signature, avatar ->
                viewModel.updateProfile(name, signature, avatar)
                showEditProfile = false
                toast?.show("资料已更新")
            },
        )
    }
    if (showClearCache) {
        ShiYuConfirmDialog(
            title = "清理缓存？",
            message = "将删除本地语音与聊天图片（${formatBytes(cacheBytes)}），不影响聊天记录、头像与后端数据。",
            confirmLabel = "清理",
            onConfirm = {
                viewModel.clearCache()
                showClearCache = false
                toast?.show("缓存已清理")
            },
            onDismiss = { showClearCache = false },
        )
    }
}

/** 字节数 → `0 B` / `12.3 KB` / `4.5 MB`。 */
private fun formatBytes(bytes: Long): String = when {
    bytes <= 0 -> "0 B"
    bytes < 1024 -> "$bytes B"
    bytes < 1024 * 1024 -> String.format(java.util.Locale.ROOT, "%.1f KB", bytes / 1024.0)
    else -> String.format(java.util.Locale.ROOT, "%.1f MB", bytes / (1024.0 * 1024.0))
}

// ─── 资料卡 ─────────────────────────────────────────────────────────

@Composable
private fun MeProfileCard(profile: UserProfile) {
    val colors = ShiYuTheme.colors
    val shape = RoundedCornerShape(22.dp)
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(colors.surface)
            .border(1.dp, colors.line, shape)
            .padding(horizontal = 16.dp, vertical = 18.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Avatar(
            name = profile.name,
            size = 64.dp,
            model = StockMedia.avatarModel(profile.avatar),
        )
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f)) {
            Text(text = profile.name, color = colors.ink, style = ShiYuType.meName)
            Text(
                text = profile.handleLine,
                modifier = Modifier.padding(top = 2.dp),
                color = colors.ink3,
                fontSize = 12.sp,
                lineHeight = 17.sp,
            )
            Text(
                text = profile.signature,
                modifier = Modifier.padding(top = 2.dp),
                color = colors.ink2,
                fontSize = 12.5.sp,
                lineHeight = 18.125.sp,
            )
        }
    }
}

// ─── 菜单组 ─────────────────────────────────────────────────────────

@Composable
private fun MenuGroup(content: @Composable ColumnScope.() -> Unit) {
    val colors = ShiYuTheme.colors
    val shape = RoundedCornerShape(18.dp)
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(colors.surface)
            .border(1.dp, colors.line, shape),
        content = content,
    )
}

@Composable
private fun MenuRow(
    icon: ImageVector,
    title: String,
    value: String?,
    onClick: () -> Unit,
    divider: Boolean,
) {
    val colors = ShiYuTheme.colors
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 15.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = colors.ink2,
            modifier = Modifier.size(20.dp),
        )
        Spacer(Modifier.width(12.dp))
        Text(
            text = title,
            modifier = Modifier.weight(1f),
            color = colors.ink,
            style = MenuTitleStyle,
        )
        if (!value.isNullOrEmpty()) {
            Text(
                text = value,
                modifier = Modifier.widthIn(max = 160.dp),
                color = colors.ink3,
                style = MenuValueStyle,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                textAlign = TextAlign.End,
            )
            Spacer(Modifier.width(4.dp))
        }
        Icon(
            imageVector = ShiYuIcons.Chevron,
            contentDescription = null,
            tint = colors.ink3,
            modifier = Modifier.size(17.dp),
        )
    }
    if (divider) {
        MenuDivider()
    }
}

@Composable
private fun MenuSwitchRow(
    icon: ImageVector,
    title: String,
    checked: Boolean,
    divider: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    val colors = ShiYuTheme.colors
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 15.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = colors.ink2,
            modifier = Modifier.size(20.dp),
        )
        Spacer(Modifier.width(12.dp))
        Text(
            text = title,
            modifier = Modifier.weight(1f),
            color = colors.ink,
            style = MenuTitleStyle,
        )
        ShiYuSwitch(checked = checked, onCheckedChange = onCheckedChange)
    }
    if (divider) {
        MenuDivider()
    }
}

@Composable
private fun MenuDivider() {
    Box(Modifier.fillMaxWidth().height(1.dp).background(ShiYuTheme.colors.line))
}

private val MenuTitleStyle = TextStyle(
    fontSize = 15.sp,
    fontWeight = FontWeight.SemiBold,
    lineHeight = 21.sp,
)

private val MenuValueStyle = TextStyle(
    fontSize = 12.sp,
    fontWeight = FontWeight.Medium,
    lineHeight = 17.sp,
)

// ─── 编辑资料 sheet ──────────────────────────────────────────────────

@Composable
private fun EditProfileSheet(
    profile: UserProfile,
    onDismiss: () -> Unit,
    onPickCustomAvatar: suspend (android.net.Uri, String) -> String?,
    onSave: (name: String, signature: String, avatar: String) -> Unit,
) {
    var name by remember(profile.name) { mutableStateOf(profile.name) }
    var signature by remember(profile.signature) { mutableStateOf(profile.signature) }
    var avatar by remember(profile.avatar) { mutableStateOf(profile.avatar) }
    val colors = ShiYuTheme.colors
    val scope = rememberCoroutineScope()
    val fixedChoices = listOf("avatar_me", "avatar_lin", "avatar_chen", "avatar_zhao")
    val customChosen = avatar.startsWith("file://")

    // 自定义头像：相册选图后拷进应用私有目录（保存时才替换，取消则丢弃临时图）。
    val pickAvatar = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) {
            scope.launch { onPickCustomAvatar(uri, avatar)?.let { avatar = it } }
        }
    }

    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("编辑资料")
        SheetDescription("昵称、签名与头像保存在本地，聊天和通话都会使用。")
        SettingsFieldLabel("昵称")
        Spacer(Modifier.height(6.dp))
        SettingsTextField(value = name, onValueChange = { name = it }, placeholder = "昵称")
        Spacer(Modifier.height(12.dp))
        SettingsFieldLabel("签名")
        Spacer(Modifier.height(6.dp))
        SettingsTextField(value = signature, onValueChange = { signature = it }, placeholder = "写一句签名")
        Spacer(Modifier.height(14.dp))
        SettingsFieldLabel("头像")
        Spacer(Modifier.height(8.dp))
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            fixedChoices.forEach { asset ->
                AvatarChoice(selected = avatar == asset, onClick = { avatar = asset }) {
                    Avatar(name = name, size = CHOICE_INNER, model = StockMedia.avatarModel(asset), circle = true)
                }
            }
            if (customChosen) {
                AvatarChoice(selected = true, onClick = {}) {
                    Avatar(name = name, size = CHOICE_INNER, model = StockMedia.avatarModel(avatar), circle = true)
                }
            }
            // 从相册选自定义头像
            AvatarChoice(
                selected = false,
                onClick = {
                    pickAvatar.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                },
            ) {
                Box(
                    modifier = Modifier
                        .size(CHOICE_INNER)
                        .clip(CircleShape)
                        .background(colors.surface2),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = ShiYuIcons.Plus,
                        contentDescription = "从相册选择头像",
                        tint = colors.ink2,
                        modifier = Modifier.size(22.dp),
                    )
                }
            }
        }
        Spacer(Modifier.height(16.dp))
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            SheetCancelButton(
                onClick = onDismiss,
                text = "取消",
                modifier = Modifier.weight(1f),
            )
            // 不用 M3 Button：默认 disabled 容器色会让「保存」文字几乎看不见。
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(48.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(colors.accent)
                    .clickable { onSave(name, signature, avatar) },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "保存",
                    color = Color.White,
                    fontSize = 15.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }
        }
    }
}

private val CHOICE_SIZE = 52.dp
private val CHOICE_INNER = 44.dp

@Composable
private fun AvatarChoice(
    selected: Boolean,
    onClick: () -> Unit,
    content: @Composable () -> Unit,
) {
    val colors = ShiYuTheme.colors
    Box(
        modifier = Modifier
            .size(CHOICE_SIZE)
            .clip(CircleShape)
            .clickable(onClick = onClick)
            .border(if (selected) 2.dp else 1.dp, if (selected) colors.accent else colors.line, CircleShape),
        contentAlignment = Alignment.Center,
    ) {
        content()
    }
}

// ─── 关于拾语 sheet（设计规格 7） ──────────────────────────────────────

@Composable
private fun AboutSheet(onDismiss: () -> Unit) {
    ShiYuSheet(onDismissRequest = onDismiss) {
        SheetHandle()
        SheetTitle("关于拾语")
        SheetDescription(
            "拾语 v2.4.0 · 即时通讯客户端。消息、语音与通话连接本机 BN_agent 后端，" +
                "语音识别与合成使用本地 SenseVoice / GSV-TTS。",
        )
        AboutInfoRow(label = "版本", value = "2.4.0（2026.11）")
        AboutInfoRow(label = "支持", value = "文字 · 图片 · 文件 · 语音 · 通话")
        AboutInfoRow(label = "数据", value = "本地缓存 + 本机后端")
        SheetCancelButton(onClick = onDismiss, text = "好的")
    }
}

@Composable
private fun AboutInfoRow(label: String, value: String) {
    val colors = ShiYuTheme.colors
    Row(
        modifier = Modifier.fillMaxWidth().padding(vertical = 7.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(text = label, color = colors.ink3, fontSize = 12.5.sp, lineHeight = 18.sp)
        Spacer(Modifier.weight(1f))
        Text(
            text = value,
            color = colors.ink2,
            fontSize = 12.5.sp,
            fontWeight = FontWeight.Medium,
            lineHeight = 18.sp,
            textAlign = TextAlign.End,
        )
    }
}
