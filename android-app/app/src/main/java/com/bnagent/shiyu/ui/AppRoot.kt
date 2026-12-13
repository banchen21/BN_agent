package com.bnagent.shiyu.ui

import android.content.Context
import android.provider.Settings
import android.view.WindowManager
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.repeatOnLifecycle
import androidx.navigation.NavGraph.Companion.findStartDestination
import androidx.navigation.NavHostController
import androidx.navigation.compose.currentBackStackEntryAsState
import androidx.navigation.compose.rememberNavController
import com.bnagent.shiyu.data.LocalAppContainer
import com.bnagent.shiyu.data.StockMedia
import com.bnagent.shiyu.data.call.CallManager
import com.bnagent.shiyu.data.call.formatCallDuration
import com.bnagent.shiyu.data.repository.ConversationRepository
import com.bnagent.shiyu.ui.call.CallFloatingOverlay
import com.bnagent.shiyu.ui.call.CallFloatingService
import com.bnagent.shiyu.ui.call.PendingCallOpen
import com.bnagent.shiyu.ui.call.callRouteFor
import com.bnagent.shiyu.data.remote.CallSession
import com.bnagent.shiyu.ui.components.Avatar
import com.bnagent.shiyu.ui.components.LocalToast
import com.bnagent.shiyu.ui.components.MainTab
import com.bnagent.shiyu.ui.components.ShiYuIcons
import com.bnagent.shiyu.ui.components.ShiYuTabBar
import com.bnagent.shiyu.ui.components.ToastHost
import com.bnagent.shiyu.ui.components.rememberToastHostState
import com.bnagent.shiyu.ui.navigation.ShiYuNavHost
import com.bnagent.shiyu.ui.navigation.ShiYuRoutes
import com.bnagent.shiyu.ui.theme.ApplySystemBarAppearance
import com.bnagent.shiyu.ui.theme.ShiYuCallColors
import com.bnagent.shiyu.ui.theme.ShiYuTheme
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive as coroutineActive
import kotlinx.coroutines.launch

/**
 * 应用根组件：
 * - 持有 NavHost 与 TabBar 的显示规则（只有 chats / contacts / me 显示 tabbar）；
 * - 在根部提供 Toast 宿主（`LocalToast`）；
 * - 统一控制系统栏图标明暗：深色主题或 call 路由（call/voice、call/video）时用浅色图标。
 *
 * 三块根内容各自处理自己的系统栏 padding（AppBar 自带 statusBarsPadding，
 * TabBar 自带 navigationBarsPadding）；这里不额外加 insets。
 */
@Composable
fun ShiYuApp() {
    val navController = rememberNavController()
    val backStackEntry by navController.currentBackStackEntryAsState()
    val route = backStackEntry?.destination?.route
    val settings = ShiYuTheme.settings

    // tabbar 未读总数 = 所有非静音会话未读之和（设计规格 3.2 / 5.4）。
    // 注意不要在这里订阅：它一变整个 App（含 NavHost）都要重组，
    // 改成由 MainTabBar 自己去读，重组范围收在那一条 tabbar 里。
    val container = LocalAppContainer.current
    val repository = container.conversationRepository
    // 消息提醒（震动 / 提示音）：配置在「我 → 通知」里，见 MessageNotifier。
    val notifier = remember(container) {
        com.bnagent.shiyu.data.local.MessageNotifier(container.applicationContext)
    }

    // 最小化后的通话：离开通话页仍在进行，用顶部悬浮条提示并可一键返回。
    val callManager = container.callManager
    // 只订阅「是否在通话 / 是否已接通」这两个布尔量。
    // 直接订阅整个 CallUiState 时，它每秒都在跳 elapsedSeconds，
    // 于是整个 App 连同 NavHost 每秒重组一次 —— 通话中全局掉帧的根源。
    val callActive by remember(callManager) {
        callManager.uiState.map { it.isActive }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(initialValue = false)
    val callConnected by remember(callManager) {
        callManager.uiState.map { it.connected }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(initialValue = false)

    // Agent 主动来电：本地没有推送通道，前台每 4s 轮询一次（通话中/来电弹窗期间暂停）。
    val lifecycleOwner = LocalLifecycleOwner.current
    val scope = rememberCoroutineScope()
    var incomingInvite by remember { mutableStateOf<CallSession?>(null) }
    val inviteConversation by remember(incomingInvite?.peerId) {
        container.conversationRepository.conversation(
            incomingInvite?.peerId.orEmpty().removePrefix("android:"),
        )
    }.collectAsStateWithLifecycle(initialValue = null)

    LaunchedEffect(callManager, lifecycleOwner) {
        lifecycleOwner.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            while (coroutineActive) {
                if (incomingInvite == null && !callManager.uiState.value.isActive) {
                    val invite = runCatching {
                        val server = container.settingsRepository.serverSettings.first()
                        container.agentClient.incomingCall(server)
                    }.getOrNull()
                    if (invite != null) incomingInvite = invite
                }
                delay(INCOMING_POLL_MS)
            }
        }
    }

    // Agent 主动开口说的话：手机没有推送通道，只能前台轮询 `GET /api/chat/pending`
    // （服务端取走即删，所以拿到就落库）。用路由判断「用户是否正看着这个会话」：
    // 看着就不加未读，没看着才让 tabbar 徽标亮起来。
    var activeChatId by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(route, backStackEntry) {
        activeChatId = if (route == ShiYuRoutes.CHAT) {
            backStackEntry?.arguments?.getString("id")
        } else {
            null
        }
        android.util.Log.d("ShiYuProactive", "activeChatId=$activeChatId (route=$route)")
        // 进了某个会话就把还在响的提示音掐掉（用户已经在看了）。
        if (activeChatId != null) notifier.stop()
    }
    LaunchedEffect(lifecycleOwner, repository) {
        lifecycleOwner.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            while (coroutineActive) {
                val delivered = runCatching {
                    repository.drainProactiveMessages(activeChatId)
                }.getOrDefault(0)
                if (delivered > 0) {
                    android.util.Log.d(
                        "ShiYuProactive",
                        "drained $delivered message(s), activeChatId=$activeChatId",
                    )
                    // 正在看这个会话就不打扰；否则按用户配置震一下 + 响提示音。
                    val prefs = runCatching {
                        container.settingsRepository.currentNotificationPrefs()
                    }.getOrNull()
                    if (prefs != null) {
                        if (activeChatId == null) notifier.notifyIncoming(prefs) else notifier.stop()
                    }
                }
                delay(PROACTIVE_POLL_MS)
            }
        }
    }

    // Agent 在线状态：绿点不再是写死的，前台每 10s 用后端真实信号刷新一次
    // （模型通道是否就绪 + 最近有没有连续失败），会话列表 / 通讯录 / 聊天头部一起跟着变。
    LaunchedEffect(lifecycleOwner, repository) {
        lifecycleOwner.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            while (coroutineActive) {
                runCatching { repository.refreshPresence() }
                delay(PRESENCE_POLL_MS)
            }
        }
    }

    val isCallRoute = route?.startsWith(ShiYuRoutes.CALL_PREFIX) == true
    // 离开通话页但通话仍在（含呼出中的「正在接通…」）：用顶部悬浮条承接，
    // 点悬浮条回通话页、点红色按钮挂断 —— 微信的最小化手感。
    val showMiniCall = callActive && !isCallRoute

    // App 在前台时用内置悬浮条；离开 App（退到桌面/其他应用）时改由系统级浮窗承接通话。
    val overlayContext = LocalContext.current.applicationContext
    val appLifecycle = lifecycleOwner.lifecycle
    // 只有真正回到前台（RESUMED）才算：WINDOWING 模式下退到桌面时 Activity 仍会停在 STARTED。
    var appActive by remember { mutableStateOf(appLifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) }
    DisposableEffect(appLifecycle) {
        val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> appActive = true
                Lifecycle.Event.ON_PAUSE -> appActive = false
                else -> Unit
            }
        }
        appLifecycle.addObserver(observer)
        onDispose { appLifecycle.removeObserver(observer) }
    }
    // 前台服务只在「已接通」后启用：保住麦克风/摄像头不被系统掐断，并挂一条进行中通知。
    // 注意它不再顺带创建任何窗口 —— 之前每通电话都会在通话页上再叠一层系统浮窗，
    // 视频通话「一进去就看到两个小窗」和页面掉帧都是这么来的。
    DisposableEffect(callConnected) {
        if (callConnected) {
            runCatching { CallFloatingService.launch(overlayContext) }
            CallFloatingService.isRunning = true
        } else {
            runCatching { CallFloatingService.stop(overlayContext) }
            CallFloatingService.isRunning = false
        }
        onDispose { }
    }
    // 系统浮窗只在「App 不在前台 + 已接通」时出现；App 一回到前台立刻收起，
    // 免得它压在通话页的小窗上（这是「两个小窗」的另一个来源）。
    LaunchedEffect(callConnected, appActive) {
        if (appActive || !callConnected) {
            CallFloatingOverlay.hide()
            return@LaunchedEffect
        }
        if (Settings.canDrawOverlays(overlayContext)) {
            CallFloatingOverlay.show(
                context = overlayContext,
                windowManager = overlayContext.getSystemService(Context.WINDOW_SERVICE) as WindowManager,
                manager = callManager,
                conversation = repository,
            )
        }
    }
    // 只在「从后台回到前台」这一下把通话页落到最上层。
    // 应用内最小化走 popBackStack，走不到这里 —— 否则每次最小化都会被立刻弹回通话页，
    // 表现就是「点了最小化，浮窗没出来，页面只闪了一下」。
    LaunchedEffect(appActive) {
        if (!appActive) return@LaunchedEffect
        PendingCallOpen.consume()
        val current = navController.currentBackStackEntry?.destination?.route
        val call = callManager.uiState.value
        if (call.isActive && current?.startsWith(ShiYuRoutes.CALL_PREFIX) != true) {
            navController.navigate(callRouteFor(call.conversationId, call.video)) {
                launchSingleTop = true
            }
        }
    }
    val showTabBar = route == ShiYuRoutes.CHATS ||
        route == ShiYuRoutes.CONTACTS ||
        route == ShiYuRoutes.ME
    val selectedTab = when (route) {
        ShiYuRoutes.CONTACTS -> MainTab.Contacts
        ShiYuRoutes.ME -> MainTab.Me
        else -> MainTab.Chats
    }

    // 通话页强制深色 chrome；其余页面跟随应用内深色开关（不跟随系统）
    ApplySystemBarAppearance(darkChrome = settings.darkTheme || isCallRoute)

    val toastState = rememberToastHostState()

    // 对方（Agent）主动挂断：提示；若正停在通话页，退回该会话聊天页。
    LaunchedEffect(callManager) {
        callManager.endedByPeer.collect { ended ->
            toastState.show("对方已挂断")
            val current = navController.currentBackStackEntry?.destination?.route
            if (current?.startsWith(ShiYuRoutes.CALL_PREFIX) == true) {
                navController.navigate(ShiYuRoutes.chat(ended.conversationId)) {
                    popUpTo(navController.graph.findStartDestination().id) { inclusive = false }
                    launchSingleTop = true
                }
            }
        }
    }

    CompositionLocalProvider(LocalToast provides toastState) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(ShiYuTheme.colors.bg),
        ) {
            Column(modifier = Modifier.fillMaxSize()) {
                Box(modifier = Modifier.weight(1f)) {
                    ShiYuNavHost(navController = navController)
                }
                if (showTabBar) {
                    MainTabBar(
                        selected = selectedTab,
                        onSelect = { tab -> navController.navigateToTab(tab) },
                    )
                }
            }
            if (showMiniCall) {
                MiniCallBarHost(
                    callManager = callManager,
                    repository = repository,
                    onOpen = { conversationId, video ->
                        navController.navigate(callRouteFor(conversationId, video)) {
                            launchSingleTop = true
                        }
                    },
                    onHangup = { result ->
                        toastState.show(
                            if (result.connected) {
                                "通话结束 · ${formatCallDuration(result.elapsedSeconds)}"
                            } else {
                                "已取消通话"
                            },
                        )
                    },
                    modifier = Modifier.align(Alignment.TopCenter),
                )
            }
            incomingInvite?.let { invite ->
                IncomingCallScreen(
                    invite = invite,
                    name = inviteConversation?.name.orEmpty().ifBlank { "齐悦" },
                    avatar = inviteConversation?.avatar.orEmpty(),
                    onAccept = {
                        callManager.acceptInvite(invite)
                        incomingInvite = null
                        val convId = invite.peerId.removePrefix("android:").ifBlank { "yueyue" }
                        val route = if (invite.mediaType.equals("video", ignoreCase = true)) {
                            ShiYuRoutes.callVideo(convId)
                        } else {
                            ShiYuRoutes.callVoice(convId)
                        }
                        navController.navigate(route) { launchSingleTop = true }
                    },
                    onDecline = {
                        incomingInvite = null
                        scope.launch {
                            runCatching {
                                val server = container.settingsRepository.serverSettings.first()
                                container.agentClient.declineCall(server, invite.room)
                            }
                        }
                        toastState.show("已拒绝来电")
                    },
                )
            }
            ToastHost(state = toastState)
        }
    }
}

private fun NavHostController.navigateToTab(tab: MainTab) {
    navigate(tab.route) {
        popUpTo(graph.findStartDestination().id) { saveState = true }
        launchSingleTop = true
        restoreState = true
    }
}

/**
 * 底部 tabbar。未读徽标流只在这个小组件里订阅：
 * 放在 ShiYuApp 里订阅会让「任何会话未读数变化」都重组整个 App（含 NavHost）。
 */
@Composable
private fun MainTabBar(selected: MainTab, onSelect: (MainTab) -> Unit) {
    val repository = LocalAppContainer.current.conversationRepository
    val unreadCount by repository.unreadTotal
        .collectAsStateWithLifecycle(initialValue = 0)
    ShiYuTabBar(
        selected = selected,
        onSelect = onSelect,
        // 非静音会话未读总和；0 时徽标自动隐藏，>99 显示 99+（由 TabBadge 处理）。
        unreadCount = unreadCount,
    )
}

/**
 * 最小化通话悬浮条的宿主。
 *
 * 通话状态每秒都在变（计时），必须只让这条悬浮条重组，
 * 不能把 `uiState` 提到 AppRoot 顶层 —— 那会让整个导航树跟着每秒重组。
 */
@Composable
private fun MiniCallBarHost(
    callManager: CallManager,
    repository: ConversationRepository,
    onOpen: (String, Boolean) -> Unit,
    onHangup: (CallManager.CallResult) -> Unit,
    modifier: Modifier = Modifier,
) {
    val state by callManager.uiState.collectAsStateWithLifecycle()
    val conversation by remember(state.conversationId) {
        repository.conversation(state.conversationId)
    }.collectAsStateWithLifecycle(initialValue = null)
    MiniCallBar(
        state = state,
        name = conversation?.name.orEmpty(),
        avatar = conversation?.avatar.orEmpty(),
        onOpen = { onOpen(state.conversationId, state.video) },
        onHangup = { onHangup(callManager.endCall()) },
        modifier = modifier,
    )
}

/**
 * 最小化通话悬浮条：通话进行中且不在通话页时显示在顶部；
 * 整条可点（返回通话页），右侧红色按钮直接挂断。
 */
@Composable
private fun MiniCallBar(
    state: CallManager.CallUiState,
    name: String,
    avatar: String,
    onOpen: () -> Unit,
    onHangup: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier
            .statusBarsPadding()
            .padding(horizontal = 12.dp, vertical = 6.dp)
            .shadow(10.dp, RoundedCornerShape(50), ambientColor = Color.Black, spotColor = Color.Black)
            .clip(RoundedCornerShape(50))
            .background(MiniCallBarBg)
            .clickable(onClick = onOpen)
            .padding(start = 8.dp, end = 7.dp, top = 7.dp, bottom = 7.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        Avatar(
            name = name,
            size = 28.dp,
            model = StockMedia.conversationAvatarModel(avatar),
            circle = true,
        )
        Column {
            Text(
                text = name.ifBlank { "通话中" },
                color = Color.White,
                fontSize = 12.5.sp,
                fontWeight = FontWeight.SemiBold,
                lineHeight = 16.sp,
            )
            Text(
                text = if (state.connected) {
                    "${if (state.video) "视频通话中" else "语音通话中"} · ${formatCallDuration(state.elapsedSeconds)}"
                } else {
                    "正在接通…"
                },
                color = MiniCallStatusColor,
                fontSize = 10.5.sp,
                lineHeight = 14.sp,
            )
        }
        Spacer(Modifier.width(2.dp))
        Box(
            modifier = Modifier
                .size(30.dp)
                .clip(CircleShape)
                .background(ShiYuCallColors.hangup)
                .clickable(onClick = onHangup),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = ShiYuIcons.Hangup,
                contentDescription = "挂断",
                tint = Color.White,
                modifier = Modifier.size(16.dp),
            )
        }
    }
}

private val MiniCallBarBg = Color(0xF2101416)
private val MiniCallStatusColor = Color(0xFFC9D3D7)

private const val INCOMING_POLL_MS = 4_000L

/** 主动消息轮询间隔。比来电慢得多：她主动说话本来就稀疏，15s 足够接近即时。 */
private const val PROACTIVE_POLL_MS = 15_000L

/** 在线状态轮询间隔：绿点是「现在能不能收到回复」，比主动消息更值得快一点。 */
private const val PRESENCE_POLL_MS = 10_000L

/** Agent 来电全屏页：接听 / 拒绝。 */
@Composable
private fun IncomingCallScreen(
    invite: CallSession,
    name: String,
    avatar: String,
    onAccept: () -> Unit,
    onDecline: () -> Unit,
) {
    val isVideo = invite.mediaType.equals("video", ignoreCase = true)
    // 来电必须听得见：以前的来电界面是静音的，手机放在桌上根本注意不到。
    val context = LocalContext.current
    DisposableEffect(invite.room) {
        val ringtone = runCatching {
            android.media.RingtoneManager.getRingtone(
                context,
                android.media.RingtoneManager.getDefaultUri(
                    android.media.RingtoneManager.TYPE_RINGTONE,
                ),
            )
        }.getOrNull()
        runCatching {
            if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.P) {
                ringtone?.isLooping = true
            }
            ringtone?.play()
        }
        val vibrator = runCatching {
            if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.S) {
                (context.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as android.os.VibratorManager)
                    .defaultVibrator
            } else {
                @Suppress("DEPRECATION")
                context.getSystemService(Context.VIBRATOR_SERVICE) as android.os.Vibrator
            }
        }.getOrNull()
        runCatching {
            vibrator?.vibrate(
                android.os.VibrationEffect.createWaveform(
                    longArrayOf(0, 700, 500, 700, 1400),
                    0,
                ),
            )
        }
        onDispose {
            runCatching { ringtone?.stop() }
            runCatching { vibrator?.cancel() }
        }
    }
    BackHandler(onBack = onDecline)
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(ShiYuCallColors.background),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .statusBarsPadding()
                .navigationBarsPadding()
                .padding(horizontal = 24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Spacer(Modifier.height(64.dp))
            Avatar(
                name = name,
                size = 112.dp,
                model = StockMedia.conversationAvatarModel(avatar),
                circle = true,
            )
            Spacer(Modifier.height(20.dp))
            Text(
                text = name,
                color = ShiYuCallColors.name,
                fontSize = 22.sp,
                fontWeight = FontWeight.Bold,
                lineHeight = 30.sp,
            )
            Spacer(Modifier.height(8.dp))
            Text(
                text = "邀请你${if (isVideo) "视频通话" else "语音通话"}…",
                color = ShiYuCallColors.status,
                fontSize = 14.sp,
                lineHeight = 20.sp,
            )
            Spacer(Modifier.weight(1f))
            Row(horizontalArrangement = Arrangement.spacedBy(56.dp)) {
                IncomingCallButton(
                    icon = ShiYuIcons.Hangup,
                    label = "拒绝",
                    container = ShiYuCallColors.hangup,
                    onClick = onDecline,
                )
                IncomingCallButton(
                    icon = if (isVideo) ShiYuIcons.Video else ShiYuIcons.Phone,
                    label = "接听",
                    container = AnswerGreen,
                    onClick = onAccept,
                )
            }
            Spacer(Modifier.height(36.dp))
        }
    }
}

@Composable
private fun IncomingCallButton(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    label: String,
    container: Color,
    onClick: () -> Unit,
) {
    Column(
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Box(
            modifier = Modifier
                .size(64.dp)
                .clip(CircleShape)
                .background(container)
                .clickable(onClick = onClick),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = label,
                tint = Color.White,
                modifier = Modifier.size(27.dp),
            )
        }
        Text(
            text = label,
            color = ShiYuCallColors.controlLabel,
            fontSize = 12.sp,
            lineHeight = 16.sp,
        )
    }
}

private val AnswerGreen = Color(0xFF2FBE6E)
