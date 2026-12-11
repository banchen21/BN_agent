package com.bnagent.shiyu.ui.navigation

import androidx.compose.animation.AnimatedContentTransitionScope
import androidx.compose.animation.EnterTransition
import androidx.compose.animation.ExitTransition
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.IntOffset
import androidx.navigation.NavBackStackEntry
import androidx.navigation.NavGraph.Companion.findStartDestination
import androidx.navigation.NavGraphBuilder
import androidx.navigation.NavHostController
import androidx.navigation.NavType
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.navArgument
import com.bnagent.shiyu.ui.call.VideoCallScreen
import com.bnagent.shiyu.ui.call.VoiceCallScreen
import com.bnagent.shiyu.ui.contacts.ContactsScreen
import com.bnagent.shiyu.ui.me.MeScreen
import com.bnagent.shiyu.ui.profile.ProfileScreen
import com.bnagent.shiyu.ui.settings.BubblesThemeScreen
import com.bnagent.shiyu.ui.settings.ServerSettingsScreen

/**
 * 全局导航图（起点 chats）。
 *
 * 过渡动画显式指定：Navigation-Compose 的默认过渡是 700ms 的淡入淡出，
 * 在这台机器上会明显感觉「切页面要先空一下再慢慢显出来」，而且 700ms 里两页都在合成。
 * 这里统一改成 200ms 的「轻微右滑 + 淡入」，退出页只做 120ms 淡出，
 * 既跟手又把同时渲染的帧数压下来。
 */
private const val NAV_ENTER_MS = 200
private const val NAV_EXIT_MS = 120

private val fadeInSpec = tween<Float>(NAV_ENTER_MS, easing = FastOutSlowInEasing)
private val fadeOutSpec = tween<Float>(NAV_EXIT_MS, easing = FastOutSlowInEasing)
private val slideInSpec = tween<IntOffset>(NAV_ENTER_MS, easing = FastOutSlowInEasing)
private val slideOutSpec = tween<IntOffset>(NAV_EXIT_MS, easing = FastOutSlowInEasing)

private val slideEnter: AnimatedContentTransitionScope<NavBackStackEntry>.() -> EnterTransition = {
    slideInHorizontally(slideInSpec) { width -> width / 10 } + fadeIn(fadeInSpec)
}
private val fadeEnter: AnimatedContentTransitionScope<NavBackStackEntry>.() -> EnterTransition = {
    fadeIn(fadeInSpec)
}
private val quickExit: AnimatedContentTransitionScope<NavBackStackEntry>.() -> ExitTransition = {
    fadeOut(fadeOutSpec)
}
private val slideExit: AnimatedContentTransitionScope<NavBackStackEntry>.() -> ExitTransition = {
    slideOutHorizontally(slideOutSpec) { width -> width / 10 } + fadeOut(fadeOutSpec)
}

@Composable
fun ShiYuNavHost(
    navController: NavHostController,
    modifier: Modifier = Modifier,
) {
    // builder 必须是**稳定实例**。NavHost 内部是
    // `remember(route, startDestination, builder) { navController.createGraph(...) }`，
    // 每次重组都新建一个 lambda 会让这个 remember 失效 → 整张导航图被重建 →
    // 当前页面被判成新内容整体重组。用 remember 固定住实例后图只建一次。
    val builder: NavGraphBuilder.() -> Unit = remember(navController) {
        { defineShiYuGraph(navController) }
    }
    NavHost(
        navController = navController,
        startDestination = ShiYuRoutes.CHATS,
        modifier = modifier,
        enterTransition = slideEnter,
        exitTransition = quickExit,
        popEnterTransition = fadeEnter,
        popExitTransition = slideExit,
        builder = builder,
    )
}

/** 全局导航图定义（纯函数，不参与重组）。 */
private fun NavGraphBuilder.defineShiYuGraph(navController: NavHostController) {
    // 消息列表 —— android-ui-chat
    // 三个 tab 之间用淡入淡出（横向滑动在平级页面之间会显得像"返回"）。
    composable(
        route = ShiYuRoutes.CHATS,
        enterTransition = fadeEnter,
        exitTransition = quickExit,
        popEnterTransition = fadeEnter,
        popExitTransition = quickExit,
    ) {
        com.bnagent.shiyu.ui.chats.ChatsScreen(
            onOpenChat = { id -> navController.navigate(ShiYuRoutes.chat(id)) },
        )
    }

    // 聊天 —— android-ui-chat
    composable(
        route = ShiYuRoutes.CHAT,
        arguments = listOf(navArgument("id") { type = NavType.StringType }),
    ) { entry ->
        val id = entry.arguments?.getString("id").orEmpty()
        com.bnagent.shiyu.ui.chat.ChatScreen(
            id = id,
            onBack = { navController.popBackStack() },
            onOpenProfile = { navController.navigate(ShiYuRoutes.profile(id)) },
            onOpenTheme = { navController.navigate(ShiYuRoutes.THEME_SETTINGS) },
            onVoiceCall = { navController.navigate(ShiYuRoutes.callVoice(id)) },
            onVideoCall = { navController.navigate(ShiYuRoutes.callVideo(id)) },
        )
    }

    // 通讯录 —— android-ui-shell
    composable(
        route = ShiYuRoutes.CONTACTS,
        enterTransition = fadeEnter,
        exitTransition = quickExit,
        popEnterTransition = fadeEnter,
        popExitTransition = quickExit,
    ) {
        ContactsScreen(
            onOpenProfile = { id -> navController.navigate(ShiYuRoutes.profile(id)) },
        )
    }

    // 个人资料 —— android-ui-shell
    composable(
        route = ShiYuRoutes.PROFILE,
        arguments = listOf(navArgument("id") { type = NavType.StringType }),
    ) { entry ->
        val id = entry.arguments?.getString("id").orEmpty()
        ProfileScreen(
            conversationId = id,
            onBack = { navController.popBackStack() },
            onOpenMessage = { navController.navigate(ShiYuRoutes.chat(id)) },
            onVoiceCall = { navController.navigate(ShiYuRoutes.callVoice(id)) },
            onVideoCall = { navController.navigate(ShiYuRoutes.callVideo(id)) },
        )
    }

    // 我 —— android-ui-shell
    composable(
        route = ShiYuRoutes.ME,
        enterTransition = fadeEnter,
        exitTransition = quickExit,
        popEnterTransition = fadeEnter,
        popExitTransition = quickExit,
    ) {
        MeScreen(
            onOpenTheme = { navController.navigate(ShiYuRoutes.THEME_SETTINGS) },
            onOpenServerSettings = { navController.navigate(ShiYuRoutes.SERVER_SETTINGS) },
        )
    }

    // 气泡与主题 —— android-ui-shell（设计稿屏幕名 bubbles）
    composable(ShiYuRoutes.THEME_SETTINGS) {
        BubblesThemeScreen(onBack = { navController.popBackStack() })
    }

    // 服务器设置 —— android-ui-shell（页面本体归 T6）
    composable(ShiYuRoutes.SERVER_SETTINGS) {
        ServerSettingsScreen(onBack = { navController.popBackStack() })
    }

    // 语音通话 —— android-ui-shell（T6）
    composable(
        route = ShiYuRoutes.CALL_VOICE,
        arguments = listOf(navArgument("id") { type = NavType.StringType }),
    ) { entry ->
        val id = entry.arguments?.getString("id").orEmpty()
        VoiceCallScreen(
            conversationId = id,
            onMinimize = { navController.minimizeCall(id) },
            onEndToChat = { navController.returnToChatAfterCall(id) },
        )
    }

    // 视频通话 —— android-ui-shell（T6）
    composable(
        route = ShiYuRoutes.CALL_VIDEO,
        arguments = listOf(navArgument("id") { type = NavType.StringType }),
    ) { entry ->
        val id = entry.arguments?.getString("id").orEmpty()
        VideoCallScreen(
            conversationId = id,
            onMinimize = { navController.minimizeCall(id) },
            onEndToChat = { navController.returnToChatAfterCall(id) },
        )
    }
}

/**
 * 最小化通话：退出通话页、回到进入通话前的那个页面，通话本身由进程级 CallManager 继续，
 * 由 AppRoot 顶部的悬浮条承接（点一下回通话页、点红色按钮挂断）—— 就是微信的那套手感。
 *
 * 关键点：这里只 popBackStack，**不再把 App 踢到桌面**。
 * 之前版本为了「变成浮窗」去启动 HOME intent，结果 App 被压到后台、又因为通话还在被拉回来，
 * 表现就是「按一次页面闪一次、浮窗却没出来」。
 * 若栈里已经没有可回退的页面（异常栈），退回到该会话聊天页。
 */
private fun NavHostController.minimizeCall(conversationId: String) {
    if (!popBackStack()) {
        navigate(ShiYuRoutes.chat(conversationId)) { launchSingleTop = true }
    }
}

/**
 * 通话结束固定回到该会话聊天页（设计规格 5.6 / team-lead 决策）：
 * 清掉通话页与来源页，只保留聊天页。
 */
private fun NavHostController.returnToChatAfterCall(conversationId: String) {
    navigate(ShiYuRoutes.chat(conversationId)) {
        popUpTo(graph.findStartDestination().id) { inclusive = false }
        launchSingleTop = true
    }
}
