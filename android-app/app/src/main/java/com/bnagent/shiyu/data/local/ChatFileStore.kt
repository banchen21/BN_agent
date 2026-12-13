package com.bnagent.shiyu.data.local

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import java.io.File
import java.util.Locale

/** 通过系统文件选择器选中的文件（已复制进应用私有目录）。 */
data class PickedFile(
    val path: String,
    val name: String,
    val size: Long,
    val mime: String?,
)

/**
 * 聊天文件本地存储。
 *
 * 为什么先复制：系统选择器给的 `content://` Uri 只在本次授权内有效，
 * 进程重启或授权过期后就读不到了；复制进 `files/chat_files` 之后，
 * 重发、打开、跨会话回看都不再依赖那份临时授权。
 */
object ChatFileStore {

    fun dir(context: Context): File =
        File(context.filesDir, "chat_files").apply { mkdirs() }

    /**
     * 把系统选择器返回的 Uri 复制进私有目录。
     *
     * @return 复制结果；读不到、空文件或超过 [maxBytes] 时返回 null。
     */
    fun import(context: Context, uri: Uri, maxBytes: Long): PickedFile? = runCatching {
        val resolver = context.contentResolver
        var name = "attachment"
        var declaredSize = 0L
        resolver.query(uri, null, null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) {
                val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (nameIdx >= 0) cursor.getString(nameIdx)?.let { name = it }
                val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) declaredSize = cursor.getLong(sizeIdx)
            }
        }
        // 有些 provider 不报 SIZE，先按 0 放行，复制时再按实际字节数兜底。
        if (declaredSize > maxBytes) return null
        val safeName = sanitize(name)
        val target = File(dir(context), "pick_${System.currentTimeMillis()}_$safeName")
        resolver.openInputStream(uri)?.use { input ->
            target.outputStream().use { output ->
                val copied = input.copyTo(output)
                if (copied <= 0 || copied > maxBytes) {
                    target.delete()
                    return null
                }
            }
        } ?: return null
        PickedFile(
            path = target.absolutePath,
            name = safeName,
            size = target.length(),
            mime = resolver.getType(uri),
        )
    }.getOrNull()

    /** 把下载回来的字节写成文件；同名自动加序号，不覆盖已有文件。 */
    fun save(context: Context, bytes: ByteArray, fileName: String): File {
        val safeName = sanitize(fileName)
        var target = File(dir(context), safeName)
        var index = 1
        while (target.exists()) {
            target = File(dir(context), "${index++}_$safeName")
        }
        target.writeBytes(bytes)
        return target
    }

    /** 去掉路径分隔符与控制字符，避免 `../` 把文件写到私有目录之外。 */
    fun sanitize(raw: String): String {
        val base = raw.substringAfterLast('/').substringAfterLast('\\').trim()
        val cleaned = base.filter { !it.isISOControl() && it != '\u0000' }.take(120)
        return cleaned.ifBlank { "attachment" }
    }

    /** 人读的大小文案（与后端 keep 一致：B / KB / MB）。 */
    fun humanSize(bytes: Long): String = when {
        bytes <= 0L -> "未知大小"
        bytes < 1024L -> "$bytes B"
        bytes < 1024L * 1024L -> String.format(Locale.ROOT, "%.1f KB", bytes / 1024.0)
        else -> String.format(Locale.ROOT, "%.1f MB", bytes / (1024.0 * 1024.0))
    }
}
