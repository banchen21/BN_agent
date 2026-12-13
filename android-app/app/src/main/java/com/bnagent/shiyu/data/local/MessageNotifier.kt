package com.bnagent.shiyu.data.local

import android.content.Context
import android.media.AudioAttributes
import android.media.Ringtone
import android.media.RingtoneManager
import android.os.Build
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.util.Log
import com.bnagent.shiyu.data.repository.NotificationPrefs

/**
 * 消息提醒：按用户在「我 → 通知」里的配置震动 + 响提示音。
 *
 * - 总开关关掉后两者都不响；
 * - 提示音用 [RingtoneManager] 播放（不需要通知渠道，也不受「勿扰」以外的影响）；
 * - 震动强度映射 [com.bnagent.shiyu.domain.model.VibrateStrength] 的单次时长。
 *
 * 这是应用内提醒（没有系统通知栏），与来电铃声（AppRoot 的来电响铃）互不复用。
 */
class MessageNotifier(private val context: Context) {

    private var ringtone: Ringtone? = null

    /** 收到一条（或一批）新消息时调用；同一次提醒只响一次。 */
    fun notifyIncoming(prefs: NotificationPrefs) {
        if (!prefs.enabled) return
        if (prefs.vibrateEnabled) vibrate(prefs)
        if (prefs.soundEnabled) playSound(prefs)
    }

    /** 停止还在响的提示音（用户点进会话时调用）。 */
    fun stop() {
        runCatching { ringtone?.stop() }
        ringtone = null
    }

    private fun playSound(prefs: NotificationPrefs) {
        runCatching {
            stop()
            val uri = prefs.soundUri.takeIf { it.isNotBlank() }?.let { android.net.Uri.parse(it) }
                ?: RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION)
                ?: return
            val tone = RingtoneManager.getRingtone(context, uri) ?: return
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
                tone.audioAttributes = AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_NOTIFICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                    .build()
            }
            ringtone = tone
            tone.play()
        }.onFailure { Log.w(TAG, "提示音播放失败：${it.message}") }
    }

    private fun vibrate(prefs: NotificationPrefs) {
        runCatching {
            val vibrator = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                (context.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as VibratorManager).defaultVibrator
            } else {
                @Suppress("DEPRECATION")
                context.getSystemService(Context.VIBRATOR_SERVICE) as Vibrator
            }
            if (!vibrator.hasVibrator()) return
            val ms = prefs.vibrateStrength.durationMs
            vibrator.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE))
        }.onFailure { Log.w(TAG, "震动失败：${it.message}") }
    }

    private companion object {
        const val TAG = "ShiYuNotifier"
    }
}
