package com.bnagent.shiyu.data.remote

import com.bnagent.shiyu.data.ShiYuJson
import com.bnagent.shiyu.domain.model.ServerSettings
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import okhttp3.Call
import okhttp3.Callback
import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import java.io.IOException
import java.io.InterruptedIOException
import java.net.SocketTimeoutException
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/**
 * BN_agent 多会话后端客户端。
 *
 * 契约（backend-multisession 已验收）：
 * - `POST {base}/api/chat`，body `{message, peer_id, user_name, source}`，
 *   返回 `{content, model, prompt_tokens, completion_tokens, ...}`；
 * - `GET {base}/api/health` → `{status:"ok", version, uptime_secs, ...}`；
 * - `GET {base}/api/chat/pending?peer_id=...` → `{peer_id, count, messages:[{id, peer_id, text, created_at_ms}]}`，
 *   **取走即删**，用于接收 Agent 主动开口的消息（手机没有推送通道）；
 * - API Key 可选：非空时同时带 `Authorization: Bearer <key>` 与 `X-API-Key`。
 *
 * 每个会话固定 `peer_id = "android:<convId>"`（见 [peerIdFor]）。
 * 超时：连接 15s，读/写/call 60s。所有错误统一抛 [AgentException]。
 */
class AgentClient(
    private val httpClient: OkHttpClient = defaultHttpClient(),
    private val json: Json = ShiYuJson,
) {

    /** 发送一条文本，返回后端回复；失败抛 [AgentException]。 */
    suspend fun chat(
        settings: ServerSettings,
        peerId: String,
        message: String,
        userName: String,
        voice: Boolean = false,
        image: ByteArray? = null,
        imageMime: String = "image/jpeg",
        file: ByteArray? = null,
        fileName: String? = null,
    ): ChatReply {
        val payload = ChatRequestDto(
            message = message,
            peerId = peerId,
            userName = userName,
            source = SOURCE,
            voice = voice,
            // 没图/没文件就发 null（字段照旧存在，但值是 null）。**不能发 ""**：
            // 后端 Option<String> 会把空串解析成 Some("")，于是整轮被当成带附件请求，
            // 去打不支持图像的视觉模型，回落时还告诉模型「用户发送了一张图片」。
            imageBase64 = image?.let { java.util.Base64.getEncoder().encodeToString(it) },
            imageMime = image?.let { imageMime },
            fileBase64 = file?.let { java.util.Base64.getEncoder().encodeToString(it) },
            fileName = fileName?.takeIf { it.isNotBlank() },
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CHAT,
            body = json.encodeToString(ChatRequestDto.serializer(), payload)
                .toRequestBody(JSON_MEDIA_TYPE),
        )
        // 带文件时服务端要先抽正文再让模型读，链路明显更长；20MB 的文件 base64 也更大。
        val body = execute(request, timeoutSeconds = if (file != null) FILE_TIMEOUT_SECONDS else 60)
        val dto = try {
            json.decodeFromString(ChatResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/chat 响应解析失败：${e.message}", e)
        }
        val content = dto.content.trim()
        // 空正文 = 服务端这轮刻意不回应（模型只吐了工具调用、没说出话）。
        // 不当成错误：抛异常会把我方消息标成「发送失败」并弹 toast，比沉默更打扰。
        val audio = dto.audioBase64.takeIf { it.isNotBlank() }?.let {
            runCatching { java.util.Base64.getDecoder().decode(it) }.getOrNull()
        }
        return ChatReply(
            content = content,
            model = dto.model,
            promptTokens = dto.promptTokens,
            completionTokens = dto.completionTokens,
            audio = audio,
            durationSeconds = dto.durationSeconds,
        )
    }

    /** 健康检查（连接测试）。非 2xx 抛 [AgentException]；2xx 解析 status。 */
    suspend fun health(settings: ServerSettings): HealthInfo {
        val request = buildRequest(settings = settings, path = PATH_HEALTH)
        val body = execute(request)
        val dto = try {
            json.decodeFromString(HealthResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/health 响应解析失败：${e.message}", e)
        }
        return HealthInfo(
            ok = dto.status.equals("ok", ignoreCase = true),
            status = dto.status,
            version = dto.version,
        )
    }

    /** 通讯录真实 Agent 列表（`GET /api/agents`）。 */
    suspend fun agents(settings: ServerSettings): List<AgentInfo> {
        val request = buildRequest(settings = settings, path = PATH_AGENTS)
        val body = execute(request, timeoutSeconds = 20)
        val dto = try {
            json.decodeFromString(AgentListResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/agents 响应解析失败：${e.message}", e)
        }
        return dto.agents.map {
            AgentInfo(
                id = it.id,
                name = it.name,
                handle = it.handle,
                role = it.role,
                sign = it.sign,
                avatar = it.avatar,
                online = it.online,
            )
        }
    }

    /**
     * Agent 在线状态（`GET /api/agents/presence`，Android 前台每 10s 轮询）。
     *
     * 后端按真实链路推导：模型通道是否就绪、最近几轮对话是否连续失败、此刻是否正在生成回复。
     * 所以这个接口返回的 `online` 与「能不能真的收到回复」一致，不是写死的绿点。
     *
     * @return 每个 Agent 的状态；网络失败抛 [AgentException]。
     */
    suspend fun presence(settings: ServerSettings): List<AgentPresence> {
        val request = buildRequest(settings = settings, path = PATH_AGENTS_PRESENCE)
        val body = execute(request, timeoutSeconds = 10)
        val dto = try {
            json.decodeFromString(AgentPresenceResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/agents/presence 响应解析失败：${e.message}", e)
        }
        return dto.agents.map {
            AgentPresence(
                id = it.id,
                online = it.online,
                busy = it.busy,
                status = it.status,
                lastSeenSecs = it.lastSeenSecs,
                detail = it.detail,
            )
        }
    }

    /**
     * 语音消息：上传录音，后端走本地 ASR → LLM → 本地 TTS。
     * 返回转写文本、文字回复，以及可选的回语音频（WAV）。
     */
    suspend fun voiceChat(
        settings: ServerSettings,
        peerId: String,
        audio: ByteArray,
        mime: String,
        userName: String,
    ): VoiceChatReply {
        val payload = VoiceChatRequestDto(
            audioBase64 = java.util.Base64.getEncoder().encodeToString(audio),
            mime = mime,
            peerId = peerId,
            userName = userName,
            source = SOURCE,
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_VOICE,
            body = json.encodeToString(VoiceChatRequestDto.serializer(), payload)
                .toRequestBody(JSON_MEDIA_TYPE),
        )
        val body = execute(request, timeoutSeconds = 240)
        val dto = try {
            json.decodeFromString(VoiceChatResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/chat/voice 响应解析失败：${e.message}", e)
        }
        // 同上：空回复是刻意的静默，不是错误。
        val reply = dto.reply.trim()
        val audioBytes = dto.audioBase64.takeIf { it.isNotBlank() }?.let {
            runCatching { java.util.Base64.getDecoder().decode(it) }.getOrNull()
        }
        return VoiceChatReply(
            transcript = dto.transcript.trim(),
            reply = reply,
            audio = audioBytes,
            durationSeconds = dto.durationSeconds.coerceAtLeast(1),
            ttsError = dto.ttsError,
        )
    }

    /**
     * 取走服务端「主动开口」的消息（`GET /api/chat/pending`）。
     *
     * 手机没有推送通道，Agent 主动发来的消息只能靠轮询。
     * ⚠️ 服务端是**取走即删**（at-most-once）：这个函数返回后消息已从队列消失，
     * 调用方必须立刻落库，不能因为「用户没在看」就丢掉。
     *
     * @return 该 peer 积压的消息；没有则空列表。网络失败抛 [AgentException]。
     */
    suspend fun pendingMessages(
        settings: ServerSettings,
        peerId: String,
    ): List<ProactiveMessage> {
        val path = "$PATH_CHAT_PENDING?peer_id=${java.net.URLEncoder.encode(peerId, "UTF-8")}"
        val request = buildRequest(settings = settings, path = path)
        val body = execute(request, timeoutSeconds = 20)
        val dto = try {
            json.decodeFromString(PendingMessagesResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/chat/pending 响应解析失败：${e.message}", e)
        }
        return dto.messages.mapNotNull { item ->
            val text = item.text.trim()
            val image = item.imageBase64?.takeIf { it.isNotBlank() }
            val audio = item.audioBase64?.takeIf { it.isNotBlank() }
            // 纯图片/纯语音消息允许没有文字；三者都空才丢弃。
            if (text.isEmpty() && image == null && audio == null) {
                null
            } else {
                ProactiveMessage(
                    id = item.id,
                    peerId = item.peerId.ifBlank { peerId },
                    text = text,
                    imageBase64 = image,
                    mimeType = item.mimeType?.takeIf { it.isNotBlank() },
                    audioBase64 = audio,
                    audioMime = item.audioMime?.takeIf { it.isNotBlank() },
                    durationSecs = item.durationSecs,
                    createdAtMs = item.createdAtMs,
                )
            }
        }
    }

    /**
     * 拉取某 peer 在**服务端**保存的聊天历史（`GET /api/chat/history`）。
     *
     * 手机端以本地 `chat_messages` 缓存为权威；服务端历史只在本地没有记录时兜底
     * （服务端只有 role/content/图片/文件，语音与通话气泡都不在里面）。
     * 返回按时间正序（旧 → 新），没有时间戳，
     * 因此调用方需要自己补时间标签（见 ConversationRepository.syncHistoryFromServer）。
     *
     * @return 历史消息；服务端无记录返回空列表。网络失败抛 [AgentException]。
     */
    suspend fun chatHistory(
        settings: ServerSettings,
        peerId: String,
        limit: Int = 60,
    ): List<ServerHistoryMessage> {
        val path = "$PATH_CHAT_HISTORY?peer_id=${java.net.URLEncoder.encode(peerId, "UTF-8")}" +
            "&limit=${limit.coerceIn(1, 500)}"
        val request = buildRequest(settings = settings, path = path)
        val body = execute(request, timeoutSeconds = 20)
        val dto = try {
            json.decodeFromString(ListSerializer(HistoryMessageDto.serializer()), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/chat/history 响应解析失败：${e.message}", e)
        }
        return dto.mapNotNull { item ->
            val text = item.content.trim()
            val image = absoluteMediaUrl(settings, item.imageUrl)
                // 兼容旧后端：它曾把模型消息 JSON 误写进 image_name 列，
                // 拼出来的「图片地址」其实是垃圾字符串，不能拿它造图片气泡。
                ?.takeIf { raw -> isPlausibleImageUrl(raw) }
            val file = item.fileUrl?.trim()
                ?.takeIf { raw -> isPlausibleFileUrl(raw) }
                ?.let { raw -> absoluteMediaUrl(settings, raw) }
            // 纯图片 / 纯文件记录没有正文，不能像以前那样直接丢掉。
            if (text.isEmpty() && image == null && file == null) {
                null
            } else {
                ServerHistoryMessage(
                    role = item.role.ifBlank { "user" },
                    text = text,
                    imageUrl = image,
                    fileUrl = file,
                    fileName = item.fileName?.trim()?.takeIf { it.isNotEmpty() }
                        ?: file?.substringAfterLast('/')?.takeIf { it.isNotEmpty() },
                    fileSize = item.fileSize?.coerceAtLeast(0L) ?: 0L,
                    fileMime = item.fileMime?.trim()?.takeIf { it.isNotEmpty() },
                )
            }
        }
    }

    /** 服务端给的是相对路径（`/api/chat/xxx/yyy`），拼成可直接访问的绝对地址。 */
    private fun absoluteMediaUrl(settings: ServerSettings, raw: String?): String? {
        val value = raw?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return if (value.startsWith("http://", true) || value.startsWith("https://", true)) {
            value
        } else {
            "${settings.normalizedBaseUrl}${if (value.startsWith("/")) value else "/$value"}"
        }
    }

    /** 只认 `/api/chat/file/` 出来的地址或完整 http(s) 链接，防止历史里的脏数据被当文件。 */
    private fun isPlausibleFileUrl(raw: String): Boolean {
        val value = raw.trim()
        if (value.isEmpty()) return false
        if (value.startsWith("http://", true) || value.startsWith("https://", true)) return true
        return value.startsWith("/api/chat/file/")
    }

    /**
     * 下载服务端保存的聊天文件（`GET /api/chat/file/<name>`）。
     *
     * @param url 历史记录里的 `file_url`（绝对地址或 `/api/chat/file/xxx`）。
     * @return 文件原始字节；404 / 网络失败抛 [AgentException]。
     */
    suspend fun downloadFile(settings: ServerSettings, url: String): ByteArray {
        val request = buildDownloadRequest(settings, url)
        return executeRaw(request, timeoutSeconds = DOWNLOAD_TIMEOUT_SECONDS)
    }

    /**
     * 清空某 peer 在服务端的聊天历史（`POST /api/chat/clear`）。
     *
     * 历史以服务端为准，所以「清空聊天记录」必须同时清服务端，
     * 否则下次进会话会被 [chatHistory] 原样拉回来。
     *
     * @return 服务端删除的条数（失败返回 null，调用方按「部分成功」提示）。
     */
    suspend fun clearChatHistory(settings: ServerSettings, peerId: String): Int? {
        val payload = json.encodeToString(
            ClearChatRequestDto.serializer(),
            ClearChatRequestDto(peerId = peerId),
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CHAT_CLEAR,
            body = payload.toRequestBody(JSON_MEDIA_TYPE),
        )
        return runCatching {
            val body = execute(request, timeoutSeconds = 20)
            json.decodeFromString(ClearChatResponseDto.serializer(), body).deleted
        }.getOrNull()
    }

    /** 创建 LiveKit 房间并获取参与方 token（后端内置 yueyue agent 直接进房）。 */
    suspend fun startCall(
        settings: ServerSettings,
        userId: String,
        mediaType: String,
        peerId: String,
        userName: String = "",
        history: List<CallHistoryMessage> = emptyList(),
    ): CallSession {
        val payload = CallStartRequestDto(
            userID = userId,
            mediaType = mediaType,
            peerId = peerId,
            userName = userName,
            history = history.map { CallHistoryMessageDto(it.role, it.content) },
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CALL_START,
            body = json.encodeToString(CallStartRequestDto.serializer(), payload)
                .toRequestBody(JSON_MEDIA_TYPE),
        )
        val body = execute(request, timeoutSeconds = 30)
        val dto = try {
            json.decodeFromString(CallStartResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/call/start 响应解析失败：${e.message}", e)
        }
        if (dto.answered && (dto.token.isBlank() || dto.room.isBlank())) {
            throw AgentException.InvalidResponse("/api/call/start 缺少 token/room")
        }
        if (dto.answered && dto.peerId.isNotBlank() && dto.peerId != peerId) {
            throw AgentException.InvalidResponse(
                "/api/call/start 返回了不同的会话标识：请求 $peerId，服务端 ${dto.peerId}",
            )
        }
        return CallSession(
            url = dto.url,
            urlLocal = dto.urlLocal,
            token = dto.token,
            room = dto.room,
            identity = dto.identity,
            mediaType = dto.mediaType,
            expiresInSecs = dto.expiresInSecs,
            peerId = dto.peerId.ifBlank { peerId },
            answered = dto.answered,
            declineReply = dto.reply,
        )
    }

    /** 挂断后删除房间；失败不阻断本地挂断流程。 */
    suspend fun endCall(settings: ServerSettings, room: String) {
        val payload = json.encodeToString(
            CallEndRequestDto.serializer(),
            CallEndRequestDto(room = room),
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CALL_END,
            body = payload.toRequestBody(JSON_MEDIA_TYPE),
        )
        runCatching { execute(request, timeoutSeconds = 15) }
    }

    /**
     * 轮询 Agent 主动发起的来电；没有待接来电时返回 null。
     * 服务端返回即消费该邀请（接听后用返回的 token 直接入会）。
     */
    suspend fun incomingCall(settings: ServerSettings, room: String? = null): CallSession? {
        val path = if (room.isNullOrBlank()) {
            PATH_CALL_INCOMING
        } else {
            "$PATH_CALL_INCOMING?room=${java.net.URLEncoder.encode(room, "UTF-8")}"
        }
        val request = buildRequest(settings = settings, path = path)
        val body = execute(request, timeoutSeconds = 15)
        val dto = try {
            json.decodeFromString(IncomingCallResponseDto.serializer(), body)
        } catch (e: SerializationException) {
            throw AgentException.InvalidResponse("/api/call/incoming 响应解析失败：${e.message}", e)
        }
        val invite = dto.invite ?: return null
        if (invite.token.isBlank() || invite.room.isBlank()) return null
        return CallSession(
            url = invite.url,
            urlLocal = invite.urlLocal,
            token = invite.token,
            room = invite.room,
            identity = invite.identity,
            mediaType = invite.mediaType,
            expiresInSecs = invite.expiresInSecs,
            peerId = invite.peerId,
        )
    }

    /** 拒绝 Agent 来电：让后端删除房间；失败不阻断本地流程。 */
    suspend fun declineCall(settings: ServerSettings, room: String) {
        val payload = json.encodeToString(
            CallEndRequestDto.serializer(),
            CallEndRequestDto(room = room),
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CALL_DECLINE,
            body = payload.toRequestBody(JSON_MEDIA_TYPE),
        )
        runCatching { execute(request, timeoutSeconds = 15) }
    }

    /** 通话中心跳（POST /api/call/heartbeat）。 */
    suspend fun callHeartbeat(settings: ServerSettings, room: String) {
        val payload = json.encodeToString(
            CallEndRequestDto.serializer(),
            CallEndRequestDto(room = room),
        )
        val request = buildRequest(
            settings = settings,
            path = PATH_CALL_HEARTBEAT,
            body = payload.toRequestBody(JSON_MEDIA_TYPE),
        )
        runCatching { execute(request, timeoutSeconds = 10) }
    }

    // ─── 内部实现 ─────────────────────────────────────────────────────

    private fun buildRequest(
        settings: ServerSettings,
        path: String,
        body: okhttp3.RequestBody? = null,
    ): Request = Request.Builder()
        .url(resolveUrl(settings, path))
        .header("Accept", "application/json")
        .apply {
            applyAuth(settings)
            if (body != null) post(body)
        }
        .build()

    /** 下载二进制（聊天文件）用：同样的地址解析与鉴权，但不声明只收 JSON。 */
    private fun buildDownloadRequest(settings: ServerSettings, url: String): Request =
        Request.Builder()
            .url(resolveUrl(settings, url))
            .header("Accept", "*/*")
            .apply { applyAuth(settings) }
            .build()

    /** @param path 以 `/` 开头的相对路径，或完整 http(s) 地址。 */
    private fun resolveUrl(settings: ServerSettings, path: String): HttpUrl {
        val base = settings.normalizedBaseUrl
        if (base.isEmpty()) {
            throw AgentException.InvalidConfig("请先填写服务器地址")
        }
        if (!base.startsWith("http://", ignoreCase = true) &&
            !base.startsWith("https://", ignoreCase = true)
        ) {
            throw AgentException.InvalidConfig("服务器地址需要以 http:// 或 https:// 开头")
        }
        val full = if (path.startsWith("http://", ignoreCase = true) ||
            path.startsWith("https://", ignoreCase = true)
        ) {
            path
        } else {
            "$base$path"
        }
        return try {
            full.toHttpUrl()
        } catch (e: IllegalArgumentException) {
            throw AgentException.InvalidConfig("服务器地址格式不正确：$base")
        }
    }

    private fun Request.Builder.applyAuth(settings: ServerSettings) {
        val key = settings.apiKey.trim()
        if (key.isNotEmpty()) {
            header("Authorization", "Bearer $key")
            header("X-API-Key", key)
        }
    }

    private suspend fun execute(request: Request, timeoutSeconds: Long = 60): String =
        String(executeRaw(request, timeoutSeconds), Charsets.UTF_8)

    /** 服务端保存的聊天文件原始字节（`/api/chat/file/<name>`）。失败抛 [AgentException]。 */
    private suspend fun executeRaw(request: Request, timeoutSeconds: Long = 60): ByteArray =
        suspendCancellableCoroutine { cont ->
            // OkHttp 客户端默认 60s 整体超时 + 60s 读超时；语音链路（ASR+TTS）和带文件
            // 的一轮（服务端要抽正文再让模型读）都需要更长，必须连读超时一起放宽，
            // 否则 callTimeout 还没到，readTimeout 就先掐了。
            val client = if (timeoutSeconds > 60) {
                httpClient.newBuilder().readTimeout(timeoutSeconds, TimeUnit.SECONDS).build()
            } else {
                httpClient
            }
            val call = client.newCall(request)
            call.timeout().timeout(timeoutSeconds, TimeUnit.SECONDS)
            cont.invokeOnCancellation { call.cancel() }
            call.enqueue(object : Callback {
                override fun onFailure(call: Call, e: IOException) {
                    if (!cont.isActive) return
                    runCatching { cont.resumeWithException(e.toAgentException()) }
                }

                override fun onResponse(call: Call, response: Response) {
                    response.use { resp ->
                        val body = try {
                            resp.body?.bytes() ?: ByteArray(0)
                        } catch (e: IOException) {
                            if (cont.isActive) {
                                runCatching { cont.resumeWithException(AgentException.Network(e)) }
                            }
                            return
                        }
                        if (!cont.isActive) return
                        if (resp.isSuccessful) {
                            runCatching { cont.resume(body) }
                        } else {
                            runCatching {
                                // 非 2xx 的 body 一般是 JSON 错误信息，按文本读进异常里。
                                cont.resumeWithException(
                                    agentExceptionForHttp(
                                        resp.code,
                                        String(body, Charsets.UTF_8),
                                    ),
                                )
                            }
                        }
                    }
                }
            })
        }

    private fun IOException.toAgentException(): AgentException = when (this) {
        is SocketTimeoutException -> AgentException.Timeout(this)
        is InterruptedIOException -> AgentException.Timeout(this)
        else -> AgentException.Network(this)
    }

    companion object {
        /** 每个会话固定的后端 peer_id。 */
        fun peerIdFor(conversationId: String): String = "android:$conversationId"

        /** 60 秒口径：连接 15s，读写与整体调用 60s。 */
        fun defaultHttpClient(): OkHttpClient = OkHttpClient.Builder()
            .connectTimeout(15, TimeUnit.SECONDS)
            .readTimeout(60, TimeUnit.SECONDS)
            .writeTimeout(60, TimeUnit.SECONDS)
            .callTimeout(60, TimeUnit.SECONDS)
            .retryOnConnectionFailure(true)
            .build()

        private const val SOURCE = "android"
        /** 带文件的一轮要等服务端解析正文 + 模型读文件，60 秒不够。 */
        private const val FILE_TIMEOUT_SECONDS = 180L
        /** 下载已存文件的超时（20MB 上限，按网速放宽到 120s）。 */
        private const val DOWNLOAD_TIMEOUT_SECONDS = 120L
        private const val PATH_CHAT = "/api/chat"
        private const val PATH_CHAT_PENDING = "/api/chat/pending"
        private const val PATH_CHAT_HISTORY = "/api/chat/history"
        private const val PATH_CHAT_CLEAR = "/api/chat/clear"
        private const val PATH_VOICE = "/api/chat/voice"
        private const val PATH_HEALTH = "/api/health"
        private const val PATH_AGENTS = "/api/agents"
        private const val PATH_AGENTS_PRESENCE = "/api/agents/presence"
        private const val PATH_CALL_START = "/api/call/start"
        private const val PATH_CALL_END = "/api/call/end"
        private const val PATH_CALL_INCOMING = "/api/call/incoming"
        private const val PATH_CALL_HEARTBEAT = "/api/call/heartbeat"
        private const val PATH_CALL_DECLINE = "/api/call/decline"
        private val JSON_MEDIA_TYPE = "application/json; charset=utf-8".toMediaType()
    }
}

/** 可直接对话的 Agent（通讯录数据源）。 */
data class AgentInfo(
    val id: String,
    val name: String,
    val handle: String,
    val role: String,
    val sign: String,
    val avatar: String,
    val online: Boolean,
)

/**
 * Agent 在线状态（`/api/agents/presence`）。
 *
 * - [online]：模型链路可用且最近没有连续失败；
 * - [busy]：此刻正在生成回复；
 * - [lastSeenSecs]：距上一次成功回复的秒数（null = 本次进程还没成功过）；
 * - [detail]：离线原因（中文，可直接展示）。
 */
data class AgentPresence(
    val id: String,
    val online: Boolean,
    val busy: Boolean = false,
    val status: String = if (online) "online" else "offline",
    val lastSeenSecs: Long? = null,
    val detail: String = "",
)

/** 后端回复；语音回复时附带合成好的 WAV。 */
data class ChatReply(
    val content: String,
    val model: String,
    val promptTokens: Long,
    val completionTokens: Long,
    val audio: ByteArray? = null,
    val durationSeconds: Int = 0,
)

/** 语音消息后端结果：转写 + 文字回复 + 可选回语音频（WAV）。 */
data class VoiceChatReply(
    val transcript: String,
    val reply: String,
    val audio: ByteArray?,
    val durationSeconds: Int,
    val ttsError: String? = null,
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is VoiceChatReply) return false
        return transcript == other.transcript &&
            reply == other.reply &&
            durationSeconds == other.durationSeconds &&
            ttsError == other.ttsError &&
            (audio?.contentEquals(other.audio) ?: (other.audio == null))
    }

    override fun hashCode(): Int {
        var result = transcript.hashCode()
        result = 31 * result + reply.hashCode()
        result = 31 * result + (audio?.contentHashCode() ?: 0)
        result = 31 * result + durationSeconds
        result = 31 * result + (ttsError?.hashCode() ?: 0)
        return result
    }
}

/** Agent 主动发来的一条消息（`/api/chat/pending` 取走即删）。 */
data class ProactiveMessage(
    val id: Long,
    val peerId: String,
    /** 文本正文；纯图片消息时为空串。 */
    val text: String,
    /** 她发来的照片（base64，不含 data: 前缀）；没有图片时为 null。 */
    val imageBase64: String? = null,
    val mimeType: String? = null,
    /** 她发来的语音（WAV base64）；没有语音时为 null。 */
    val audioBase64: String? = null,
    val audioMime: String? = null,
    /** 语音时长（秒），画气泡用。 */
    val durationSecs: Int? = null,
    val createdAtMs: Long,
)

/** 通话前聊天记录（用于保持通话与文字聊天的主体一致性）。 */
data class CallHistoryMessage(
    val role: String,
    val content: String,
)

/** LiveKit 通话会话（/api/call/start 返回，或 Agent 来电邀请）。 */
data class CallSession(
    val url: String,
    val urlLocal: String,
    val token: String,
    val room: String,
    val identity: String,
    val mediaType: String,
    val expiresInSecs: Long,
    /** Agent 来电时带上的后端 peer_id（如 `android:yueyue`）。 */
    val peerId: String = "",
    /** false = 悦悦自己决定不接（此时 [token] 为空，不应连 LiveKit）。 */
    val answered: Boolean = true,
    /** 她拒接时给用户看的一句话。 */
    val declineReply: String = "",
) {
    /**
     * 本机 LAN 联调用的信令地址：服务端返回 wss://host:7443（Caddy 自签证书），
     * Android 端走明文 ws://host:7880，避免自签证书信任问题。
     */
    val localWsUrl: String
        get() {
            val raw = url.ifBlank { urlLocal }
            return raw
                .replaceFirst("wss://", "ws://")
                .replaceFirst(":7443", ":7880")
        }
}

/** 健康检查结果。 */
data class HealthInfo(
    val ok: Boolean,
    val status: String,
    val version: String?,
) {
    /** 服务器设置页可直接展示的摘要。 */
    val summary: String
        get() = when {
            ok && !version.isNullOrBlank() -> "连接成功 · v$version"
            ok -> "连接成功"
            status.isBlank() -> "连接失败"
            else -> "连接异常（status=$status）"
        }
}

// ─── 线上 DTO（字段与 backend-multisession 契约一致） ────────────────────

@Serializable
internal data class ChatRequestDto(
    val message: String,
    @SerialName("peer_id") val peerId: String,
    @SerialName("user_name") val userName: String,
    val source: String,
    /** 后端本轮用语音回复（返回 audio_base64）。 */
    val voice: Boolean = false,
    /** 随消息附带的图片（base64）。没有图就是 null——**绝不能发空串**，
     *  后端 `Option<String>` 会把 `""` 当成 `Some("")`，整轮被误判为带图请求。 */
    @SerialName("image_base64") val imageBase64: String? = null,
    @SerialName("image_mime") val imageMime: String? = null,
    /** 随消息附带的文件（base64）。同样不能发空串，见 [imageBase64]。 */
    @SerialName("file_base64") val fileBase64: String? = null,
    /** 文件原始名（含扩展名）——服务端靠它判断类型、给模型报名字。 */
    @SerialName("file_name") val fileName: String? = null,
)

@Serializable
internal data class ChatResponseDto(
    val content: String = "",
    val model: String = "",
    @SerialName("prompt_tokens") val promptTokens: Long = 0,
    @SerialName("completion_tokens") val completionTokens: Long = 0,
    @SerialName("audio_base64") val audioBase64: String = "",
    @SerialName("duration_secs") val durationSeconds: Int = 0,
)

@Serializable
internal data class PendingMessagesResponseDto(
    @SerialName("peer_id") val peerId: String = "",
    val count: Int = 0,
    val messages: List<PendingMessageDto> = emptyList(),
)

@Serializable
internal data class PendingMessageDto(
    val id: Long = 0,
    @SerialName("peer_id") val peerId: String = "",
    val text: String = "",
    /** 她发来的图片（base64）；服务端只在工具产出图片时才带这个字段。 */
    @SerialName("image_base64") val imageBase64: String? = null,
    @SerialName("mime_type") val mimeType: String? = null,
    /** 她发来的语音（WAV base64）；send_voice 产出时才有。 */
    @SerialName("audio_base64") val audioBase64: String? = null,
    @SerialName("audio_mime") val audioMime: String? = null,
    @SerialName("duration_secs") val durationSecs: Int? = null,
    @SerialName("created_at_ms") val createdAtMs: Long = 0,
)

/** `GET /api/chat/history` 的单条记录。 */
@Serializable
internal data class HistoryMessageDto(
    val role: String = "user",
    val content: String = "",
    @SerialName("peer_id") val peerId: String? = null,
    /** 这条记录附带的图片（服务端 `/api/chat/image/<file>`）；纯文字消息为空。 */
    @SerialName("image_url") val imageUrl: String? = null,
    /** 这条记录附带的文件（服务端 `/api/chat/file/<file>`）；非文件消息为空。 */
    @SerialName("file_url") val fileUrl: String? = null,
    @SerialName("file_name") val fileName: String? = null,
    @SerialName("file_size") val fileSize: Long? = null,
    @SerialName("file_mime") val fileMime: String? = null,
)

/** 服务端历史消息（去掉 DTO 后的领域形态）。 */
data class ServerHistoryMessage(
    val role: String,
    val text: String,
    /** 图片地址；非空时这条记录要渲染成图片气泡，[text] 只当说明用。 */
    val imageUrl: String? = null,
    /** 文件地址；非空时这条记录要渲染成文件气泡。 */
    val fileUrl: String? = null,
    val fileName: String? = null,
    val fileSize: Long = 0L,
    val fileMime: String? = null,
) {
    val isUser: Boolean get() = role.equals("user", ignoreCase = true)
}

@Serializable
internal data class ClearChatRequestDto(
    @SerialName("peer_id") val peerId: String,
)

@Serializable
internal data class ClearChatResponseDto(
    @SerialName("peer_id") val peerId: String = "",
    val deleted: Int = 0,
)

@Serializable
internal data class HealthResponseDto(
    val status: String = "",
    val version: String? = null,
    @SerialName("uptime_secs") val uptimeSecs: Long? = null,
)

@Serializable
internal data class AgentListResponseDto(
    val agents: List<AgentDto> = emptyList(),
)

@Serializable
internal data class AgentPresenceResponseDto(
    val agents: List<AgentPresenceDto> = emptyList(),
)

@Serializable
internal data class AgentPresenceDto(
    val id: String = "",
    val online: Boolean = false,
    val busy: Boolean = false,
    val status: String = "",
    @SerialName("last_seen_secs") val lastSeenSecs: Long? = null,
    val detail: String = "",
)

@Serializable
internal data class AgentDto(
    val id: String = "",
    val name: String = "",
    val handle: String = "",
    val role: String = "",
    val sign: String = "",
    val avatar: String = "",
    val online: Boolean = false,
    val kind: String = "agent",
)

@Serializable
internal data class VoiceChatRequestDto(
    @SerialName("audio_base64") val audioBase64: String,
    val mime: String,
    @SerialName("peer_id") val peerId: String,
    @SerialName("user_name") val userName: String,
    val source: String,
)

@Serializable
internal data class VoiceChatResponseDto(
    val transcript: String = "",
    val reply: String = "",
    @SerialName("audio_base64") val audioBase64: String = "",
    @SerialName("audio_mime") val audioMime: String = "audio/wav",
    @SerialName("duration_secs") val durationSeconds: Int = 1,
    @SerialName("tts_error") val ttsError: String? = null,
)

@Serializable
internal data class CallStartRequestDto(
    // 后端字段名就是 userID（大写 ID）
    @SerialName("userID") val userID: String,
    val mediaType: String,
    @SerialName("peer_id") val peerId: String = "",
    @SerialName("user_name") val userName: String = "",
    val history: List<CallHistoryMessageDto> = emptyList(),
)

@Serializable
internal data class CallHistoryMessageDto(
    val role: String,
    val content: String,
)

@Serializable
internal data class CallStartResponseDto(
    val url: String = "",
    @SerialName("urlLocal") val urlLocal: String = "",
    val token: String = "",
    val room: String = "",
    val identity: String = "",
    @SerialName("peerId") val peerId: String = "",
    val mediaType: String = "audio",
    @SerialName("expiresInSecs") val expiresInSecs: Long = 0,
    // 悦悦的接听决策：false = 她拒接，token 为空
    val answered: Boolean = true,
    val reply: String = "",
    @SerialName("ringMs") val ringMs: Long = 0,
)

@Serializable
internal data class IncomingCallResponseDto(
    val invite: CallStartResponseDto? = null,
)

@Serializable
internal data class CallEndRequestDto(
    val room: String,
)

/**
 * 服务端历史里的 `image_url` 只可能是 http(s) 绝对地址或 `/api/chat/image/<文件名>`。
 *
 * 旧版后端曾把模型消息 JSON 误写进 `image_name` 列，`image_url_from_name` 会拼出
 * 一长串垃圾字符串；拿它造 `Message.Image` 就是一堆加载失败的空图片气泡。
 * 这里做形状校验，兼容还没重启的旧后端。
 */
private fun isPlausibleImageUrl(raw: String): Boolean {
    val value = raw.trim()
    if (value.isEmpty() || value.length > 512) return false
    if (value.any { it == '{' || it == '}' || it == '"' || it.isWhitespace() }) return false
    return value.startsWith("http://", ignoreCase = true) ||
        value.startsWith("https://", ignoreCase = true) ||
        value.startsWith("/api/chat/image/", ignoreCase = true) ||
        value.startsWith("api/chat/image/", ignoreCase = true)
}
