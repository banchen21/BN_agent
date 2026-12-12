package com.bnagent.shiyu.ui.components

import android.content.Context
import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap

/**
 * 内置 drawable（头像 / 示例照片）的内存小图缓存。
 *
 * 这些图都是随包资源，走 Coil 的异步管线是纯浪费：每行消息的 [Avatar] 都要新建一次
 * ImageRequest + rememberAsyncImagePainter（实测 1.4ms/个），异步回来还会再刷一帧；
 * 直接用 painterResource 又会在每处调用点各解码一份全尺寸位图。
 *
 * 这里按「资源 id + 目标像素」缓存，并用 inSampleSize 降到够用的尺寸：
 * 同步、只解码一次、之后是纯粹的一次 drawBitmap。
 */
object LocalBitmapCache {

    private val cache = object : LruCache<String, ImageBitmap>(8 * 1024) {
        override fun sizeOf(key: String, value: ImageBitmap): Int =
            value.width * value.height * 4 / 1024
    }

    fun get(context: Context, resId: Int, targetPx: Int): ImageBitmap? {
        val target = targetPx.coerceAtLeast(1)
        val key = "$resId@$target"
        cache.get(key)?.let { return it }
        val started = android.os.SystemClock.elapsedRealtimeNanos()
        val bitmap = runCatching {
            val options = BitmapFactory.Options().apply {
                inSampleSize = sampleSize(context, resId, target)
                inPreferredConfig = android.graphics.Bitmap.Config.ARGB_8888
            }
            BitmapFactory.decodeResource(context.resources, resId, options)
        }.getOrNull() ?: return null
        val costMs = (android.os.SystemClock.elapsedRealtimeNanos() - started) / 1_000_000
        if (costMs >= 4) {
            android.util.Log.w(
                "LocalBitmapCache",
                "decode ${context.resources.getResourceEntryName(resId)} target=${target}px took ${costMs}ms",
            )
        }
        return bitmap.asImageBitmap().also { cache.put(key, it) }
    }

    /** 只读图片头拿尺寸，算一个 2 的幂采样率，避免小头像解码成 480×480。 */
    private fun sampleSize(context: Context, resId: Int, targetPx: Int): Int {
        val bounds = runCatching {
            BitmapFactory.Options().apply { inJustDecodeBounds = true }
                .also { BitmapFactory.decodeResource(context.resources, resId, it) }
        }.getOrNull() ?: return 1
        val longest = maxOf(bounds.outWidth, bounds.outHeight)
        var sample = 1
        while (longest / (sample * 2) >= targetPx) sample *= 2
        return sample
    }
}
