package com.bnagent.shiyu.ui.chat

import android.content.Context
import android.content.Intent
import androidx.core.content.FileProvider
import java.io.File

/**
 * 用系统应用打开本地聊天文件（PDF / Office / 文本 / 图片…）。
 *
 * 之前文件气泡的「下载」只是 toast「演示环境，暂不下载」——因为文件是假的。
 * 现在文件是真的：本地有副本就 FileProvider + ACTION_VIEW 交给系统，
 * 只有服务端副本时由仓库先下载到私有目录再走同一条路。
 */
object FileOpener {

    /**
     * @return false = 文件不在本地，或设备上没有能打开该类型的应用。
     */
    fun open(context: Context, path: String, mime: String?): Boolean {
        val file = File(path)
        if (!file.isFile || file.length() <= 0L) return false
        return runCatching {
            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                file,
            )
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, mime?.takeIf { it.isNotBlank() } ?: guessMime(file.name))
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                // 从 Activity 或 Application context 启动都安全。
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(intent)
            true
        }.getOrDefault(false)
    }

    /** 未知扩展名给 `application/octet-stream`：让系统自己挑应用，而不是直接拒绝。 */
    private fun guessMime(name: String): String =
        when (name.substringAfterLast('.', "").lowercase()) {
            "pdf" -> "application/pdf"
            "txt", "md", "log", "csv", "json", "xml", "yml", "yaml", "ini", "conf" -> "text/plain"
            "png" -> "image/png"
            "jpg", "jpeg" -> "image/jpeg"
            "webp" -> "image/webp"
            "gif" -> "image/gif"
            "doc" -> "application/msword"
            "docx" -> "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            "xls" -> "application/vnd.ms-excel"
            "xlsx" -> "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            "ppt" -> "application/vnd.ms-powerpoint"
            "pptx" -> "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            "zip" -> "application/zip"
            "mp3" -> "audio/mpeg"
            "m4a" -> "audio/mp4"
            "mp4" -> "video/mp4"
            else -> "application/octet-stream"
        }
}
