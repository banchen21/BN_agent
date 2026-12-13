package com.bnagent.shiyu.data.repository

import android.content.Context
import com.bnagent.shiyu.data.local.ChatState
import com.bnagent.shiyu.data.local.ChatStore
import com.bnagent.shiyu.data.local.ChatFileStore
import com.bnagent.shiyu.data.local.PickedFile
import com.bnagent.shiyu.data.local.VoiceFileStore
import com.bnagent.shiyu.data.remote.AgentClient
import com.bnagent.shiyu.data.remote.AgentException
import com.bnagent.shiyu.data.remote.CallHistoryMessage
import com.bnagent.shiyu.data.remote.CallSession
import com.bnagent.shiyu.data.remote.ChatReply
import com.bnagent.shiyu.data.remote.VoiceChatReply
import com.bnagent.shiyu.domain.model.Contact
import com.bnagent.shiyu.domain.model.Conversation
import com.bnagent.shiyu.domain.model.Message
import com.bnagent.shiyu.domain.model.MessageQuote
import com.bnagent.shiyu.domain.model.MessageSender
import com.bnagent.shiyu.domain.model.MessageStatus
import com.bnagent.shiyu.domain.model.UserProfile
import com.bnagent.shiyu.domain.model.bubbleText
import com.bnagent.shiyu.domain.model.conversationPreview
import com.bnagent.shiyu.domain.model.splitReplySegments
import com.bnagent.shiyu.domain.model.toContact
import com.bnagent.shiyu.domain.model.withStatus
import com.bnagent.shiyu.domain.model.withTime
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.withContext
import java.time.LocalTime
import java.time.format.DateTimeFormatter
import java.util.UUID
import java.io.File

/**
 * 会话仓库：UI 只读这里的状态；所有写操作（打开 / 发送 / 清空）都在这里原子落库。
 *
 * 数据流：
 * - [conversations]：已按「置顶优先、order 降序」排序的会话列表（消息页）；
 * - [allConversations]：存储顺序（通讯录、新聊天 sheet、文件选择等）；
 * - [contacts]：非群聊会话派生的联系人；
 * - [unreadTotal]：非静音会话未读总和（tabbar 徽标）；
 * - [messages]：单个会话的消息序列（含日期分隔）。
 *
 * 发送：先本地追加我方消息（已送达），再 POST /api/chat；
 * 成功 → 追加回复并把该会话我方消息全部置为已读；失败 → 我方消息标记「发送失败」并抛 [AgentException]。
 */
class ConversationRepository(
    private val store: ChatStore,
    private val settingsRepository: SettingsRepository,
    private val agentClient: AgentClient,
    private val appContext: Context,
    private val now: () -> LocalTime = { LocalTime.now() },
    private val newId: () -> String = { UUID.randomUUID().toString() },
) {

    val conversations: Flow<List<Conversation>> =
        store.state.map { it.sortedConversations() }.distinctUntilChanged()

    val allConversations: Flow<List<Conversation>> =
        store.state.map { it.conversations }.distinctUntilChanged()

    val contacts: Flow<List<Contact>> =
        store.state.map { state ->
            state.conversations.filterNot { it.isGroup }.map { it.toContact() }
        }.distinctUntilChanged()

    val profile: Flow<UserProfile> =
        store.state.map { it.profile }.distinctUntilChanged()

    val unreadTotal: Flow<Int> =
        store.state.map { it.unreadTotal() }.distinctUntilChanged()

    fun conversation(id: String): Flow<Conversation?> =
        store.state.map { it.conversation(id) }.distinctUntilChanged()

    fun messages(conversationId: String): Flow<List<Message>> =
        store.state.map { it.messages[conversationId].orEmpty() }.distinctUntilChanged()

    /** 进入聊天：未读清零 + order 递增（设计规格 5.1）。 */
    suspend fun openConversation(id: String) {
        store.update { state ->
            if (state.conversation(id) == null) return@update state
            val nextSeq = state.orderSeq + 1
            state.copy(
                orderSeq = nextSeq,
                conversations = state.conversations.map { conv ->
                    if (conv.id == id) conv.copy(unread = 0, order = nextSeq) else conv
                },
            )
        }
    }

    /**
     * 用服务端聊天历史**兜底**某会话（首次进会话调用）。
     *
     * 气泡类型的唯一权威是本地 `chat_messages` 缓存：服务端 `chat_history` 只有
     * role/content 文本，图片、语音消息、语音通话、视频通话都没有对应记录，
     * 拿服务端历史整份覆盖本地，就是「重进软件后图片和通话气泡全没了」的根因。
     * 因此只有本地完全没有记录（新装 / 清空后 / 换机）时才用服务端文本回填。
     *
     * - 同一进程内每个会话只拉一次（[force] = true 可强制重拉）；
     * - 服务端没记录时保留本地现状：种子演示会话本来就没有服务端历史，不能被清空；
     * - 服务端历史只有 role/content，没有时间戳，时间标签按「本条历史拉取时刻」补。
     *
     * @return 回填的消息条数（0 = 未改动）。
     */
    suspend fun syncHistoryFromServer(conversationId: String, force: Boolean = false): Int {
        if (!force && conversationId in syncedPeers) return 0
        if (store.state.first().conversation(conversationId) == null) return 0
        val server = settingsRepository.serverSettings.first()
        val history = runCatching {
            agentClient.chatHistory(server, AgentClient.peerIdFor(conversationId))
        }.getOrElse { return 0 }
        syncedPeers += conversationId
        if (history.isEmpty()) return 0
        val timeLabel = TIME_FORMAT.format(now())
        // 服务端存的是「一轮一条」的完整文本，这里按与实时回复相同的规则拆段，
        // 重进会话看到的气泡条数才和当时一致（我方消息不拆，用户怎么写就怎么显示）。
        val mapped = history.flatMap { item ->
            val sender = if (item.isUser) MessageSender.ME else MessageSender.THEM
            val status = if (sender == MessageSender.ME) MessageStatus.READ else null
            val out = mutableListOf<Message>()
            // 带图记录：图片气泡优先。服务端只把它当一句「（对方给你发来一张图片）」，
            // 那行字是给模型看的提示，不是聊天内容，不能再当气泡显示。
            item.imageUrl?.let { url ->
                out += Message.Image(
                    id = newId(),
                    sender = sender,
                    asset = url,
                    alt = item.text.takeIf { it.isNotBlank() && !isPlaceholderText(it) },
                    time = null,
                    status = status,
                )
            }
            // 带文件记录：只有服务端副本（localPath = null），点开时由 ensureFileLocal 下载。
            item.fileUrl?.let { url ->
                out += Message.File(
                    id = newId(),
                    sender = sender,
                    fileName = item.fileName.orEmpty(),
                    sizeLabel = ChatFileStore.humanSize(item.fileSize),
                    localPath = null,
                    mimeType = item.fileMime,
                    sizeBytes = item.fileSize,
                    downloadUrl = url,
                    time = null,
                    status = status,
                )
            }
            // 回复消息在服务端历史里带着「（引用谁：原文）」前缀：那是给模型看的上下文，
            // 回填上屏前要剥掉，否则重启后会看到自己从没打过的引用行。
            val text = item.text.trim().let { raw ->
                if (item.isUser) stripQuoteContext(raw) else raw
            }
            if (text.isNotEmpty() && !isPlaceholderText(text)) {
                val pieces = if (sender == MessageSender.ME) {
                    listOf(bubbleText(text))
                } else {
                    splitReplySegments(text).ifEmpty { listOf(bubbleText(text)) }
                }
                out += pieces.filter { it.isNotBlank() }.map { piece ->
                    Message.Text(
                        id = newId(),
                        sender = sender,
                        content = piece,
                        time = null,
                        status = status,
                    )
                }
            }
            out
        }
        if (mapped.isEmpty()) return 0

        // 交给 mergeHistoryWithLocal 决定：本地缓存非空就原样保留（图片 / 语音 /
        // 通话气泡一个都不能丢），本地为空才用服务端文本兜底。
        // 不能按「条数」判断：图片、通话、通知会让两边计数错位，导致重复或顺序颠倒。
        var mergedSize = 0
        store.update { state ->
            val conv = state.conversation(conversationId) ?: return@update state
            val merged = mergeHistoryWithLocal(mapped, state.messages[conversationId].orEmpty())
            mergedSize = merged.size
            state.copy(
                messages = state.messages + (conversationId to merged),
                conversations = state.conversations.map {
                    if (it.id == conversationId) {
                        it.copy(
                            preview = merged.lastOrNull()?.conversationPreview(conv.isGroup)
                                ?: it.preview,
                            timeLabel = timeLabel,
                            unread = 0,
                        )
                    } else {
                        it
                    }
                },
            )
        }
        return mergedSize
    }

    /**
     * 从后端 `GET /api/agents` 同步真实可对话 Agent：
     * - 已有会话保留消息与排序，只更新资料；
     * - 新 Agent 追加会话；
     * - 不在列表里的旧占位会话（含消息）删除。
     *
     * @return true 表示同步成功；网络失败时保留本地现状。
     */
    suspend fun syncAgents(): Boolean {
        val server = settingsRepository.serverSettings.first()
        val agents = runCatching { agentClient.agents(server) }.getOrNull().orEmpty()
        if (agents.isEmpty()) return false
        store.update { state ->
            val existing = state.conversations.associateBy { it.id }
            var seq = state.orderSeq
            val conversations = agents.map { agent ->
                val old = existing[agent.id]
                if (old != null) {
                    old.copy(
                        name = agent.name,
                        handle = agent.handle,
                        role = agent.role,
                        sign = agent.sign,
                        // 用户在 App 里换过的 Agent 头像只属于本机，服务端同步不能覆盖。
                        avatar = old.avatar.takeIf { it.startsWith("file://") }
                            ?: agent.avatar,
                        online = agent.online,
                    )
                } else {
                    seq += 1
                    Conversation(
                        id = agent.id,
                        name = agent.name,
                        handle = agent.handle,
                        role = agent.role,
                        sign = agent.sign,
                        avatar = agent.avatar,
                        online = agent.online,
                        timeLabel = "",
                        order = seq,
                        preview = Conversation.EMPTY_PREVIEW,
                    )
                }
            }
            val ids = agents.map { it.id }.toSet()
            state.copy(
                orderSeq = seq,
                conversations = conversations,
                messages = state.messages.filterKeys { it in ids },
            )
        }
        return true
    }

    /**
     * 刷新 Agent 在线状态（真正驱动界面上的绿点）。
     *
     * 数据源是后端 `/api/agents/presence` —— 后端按真实链路推导
     * （模型通道就绪 + 最近没有连续失败 + 是否正在回复），不是写死的 true。
     *
     * 失败处理：轮询失败本身就是「连不上」的证据，但不能因为一次抖动就让绿点闪。
     * - 本次进程还没确认过在线时（冷启动 / 刚改完服务器地址），失败立刻置为离线；
     * - 之前确认过在线，则连续失败 [PRESENCE_FAILURE_TOLERANCE] 次才置为离线。
     *
     * @return true 表示拿到并写入了真实状态。
     */
    suspend fun refreshPresence(): Boolean {
        val server = settingsRepository.serverSettings.first()
        val presences = runCatching { agentClient.presence(server) }.getOrNull()
        if (presences.isNullOrEmpty()) {
            presenceMisses += 1
            val giveUp = !presenceConfirmed || presenceMisses >= PRESENCE_FAILURE_TOLERANCE
            if (giveUp) markAllOffline()
            return false
        }
        presenceConfirmed = true
        presenceMisses = 0
        val byId = presences.associateBy { it.id }
        store.update { state ->
            var changed = false
            val next = state.conversations.map { conv ->
                // 后端列表里没有的会话（群聊 / 已下线 Agent）不应保持绿灯。
                val online = byId[conv.id]?.online == true
                if (conv.online == online) {
                    conv
                } else {
                    changed = true
                    conv.copy(online = online)
                }
            }
            if (changed) state.copy(conversations = next) else state
        }
        return true
    }

    /** 所有会话置为离线（轮询确认连不上后调用）。 */
    private suspend fun markAllOffline() {
        store.update { state ->
            if (state.conversations.none { it.online }) return@update state
            state.copy(conversations = state.conversations.map { it.copy(online = false) })
        }
    }

    /** 编辑本人资料（昵称 / 签名 / 头像资源名）。 */
    suspend fun updateProfile(name: String, signature: String, avatar: String) {
        store.update { state ->
            state.copy(
                profile = state.profile.copy(
                    name = name.trim().ifBlank { state.profile.name },
                    signature = signature.trim(),
                    avatar = avatar,
                ),
            )
        }
    }

    /** 只改 App 本机显示的 Agent 头像；服务端资料同步时保留 file:// 覆盖值。 */
    suspend fun updateConversationAvatar(conversationId: String, avatar: String) {
        store.update { state ->
            state.copy(
                conversations = state.conversations.map { conversation ->
                    if (conversation.id == conversationId) {
                        conversation.copy(avatar = avatar)
                    } else {
                        conversation
                    }
                },
            )
        }
    }

    /**
     * 本地缓存占用（字节）。
     *
     * 统计语音（files/voice）、聊天图片（files/chat_images）、聊天文件（files/chat_files）
     * 与系统 cacheDir（拍照临时文件、Coil 磁盘缓存等）。头像（files/profile）与聊天记录
     * （DataStore）属于不可再生数据，不计入、也不清理。
     */
    fun cacheSizeBytes(): Long = cacheFiles().sumOf { it.length() }

    /**
     * 清理本地缓存；返回释放的字节数。
     *
     * 聊天里**正在被气泡引用**的图片 / 语音文件不删：删了气泡还在、内容却是空框，
     * 看起来就是「图片不见了」。这些文件属于聊天记录，要删请走「清空聊天记录」。
     */
    fun clearCache(): Long {
        val referenced = store.referencedMediaPaths()
        var freed = 0L
        cacheFiles().forEach { file ->
            if (file.absolutePath !in referenced) {
                freed += file.length()
                file.delete()
            }
        }
        return freed
    }

    private fun cacheFiles(): Sequence<java.io.File> = cacheDirs().asSequence()
        .flatMap { it.walkTopDown() }
        .filter { it.isFile }

    private fun cacheDirs(): List<java.io.File> = listOf(
        java.io.File(appContext.filesDir, "voice"),
        java.io.File(appContext.filesDir, "chat_images"),
        java.io.File(appContext.filesDir, "chat_files"),
        appContext.cacheDir,
    )

    /**
     * 把服务端推来的 base64 图片写成应用私有目录里的文件，返回 `file://` 路径。
     * 失败返回 null（调用方会退化成纯文字气泡，不至于丢整条消息）。
     */
    private fun saveIncomingImage(base64: String, mimeType: String?): String? = runCatching {
        val ext = when (mimeType?.lowercase()) {
            "image/jpeg", "image/jpg" -> "jpg"
            "image/webp" -> "webp"
            "image/gif" -> "gif"
            else -> "png"
        }
        val dir = java.io.File(appContext.filesDir, "chat_images").apply { mkdirs() }
        val file = java.io.File(dir, "her_${System.currentTimeMillis()}.$ext")
        file.writeBytes(android.util.Base64.decode(base64, android.util.Base64.DEFAULT))
        check(file.length() > 0) { "empty image" }
        "file://${file.absolutePath}"
    }.getOrNull()

    /**
     * 发送文本到后端并落库回复。
     *
     * @return 后端回复消息；服务端刻意不回应时为 null（不插气泡、不标失败）。
     * @throws AgentException 网络 / 鉴权 / 服务端错误（此时我方消息保留并标记为「发送失败」）。
     */
    suspend fun sendText(
        conversationId: String,
        text: String,
        voiceReply: Boolean = false,
        quote: MessageQuote? = null,
    ): Message? {
        val content = text.trim()
        require(content.isNotEmpty()) { "消息不能为空" }
        return sendTurn(conversationId, content, voiceReply, imagePath = null, quote = quote)
    }

    /**
     * 把一张图片当作一条消息发给 Agent（调用方已落了本地图片气泡）。
     * 后端把图片作为用户输入处理，界面上只会多出她的回复。
     */
    suspend fun sendImageToAgent(conversationId: String, imagePath: String): Message? {
        if (store.state.first().conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        return sendTurn(conversationId, "", voiceReply = false, imagePath = imagePath)
    }

    /**
     * 把用户选中的真实文件发给 Agent。
     *
     * 与图片不同，文件必须真的送到服务端——她读不到内容就聊不起来。
     * 所以这里先落我方文件气泡（带本地路径，可点开），再上传字节让服务端抽正文；
     * 上传失败就把气泡标成「发送失败」，用户可以点重发，不会出现「看着发出去了其实没发」。
     *
     * @return 她的回复；服务端刻意不回应时为 null。
     */
    suspend fun sendFile(conversationId: String, picked: PickedFile): Message? {
        if (store.state.first().conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        val time = now().format(TIME_FORMAT)
        val bubble = Message.File(
            id = newId(),
            sender = MessageSender.ME,
            fileName = picked.name,
            sizeLabel = ChatFileStore.humanSize(picked.size),
            localPath = picked.path,
            mimeType = picked.mime,
            sizeBytes = picked.size,
            time = time,
            status = MessageStatus.SENT,
        )
        store.update { it.appendOutgoing(conversationId, bubble, time) }
        return sendTurn(
            conversationId = conversationId,
            content = "",
            voiceReply = false,
            imagePath = null,
            filePath = picked.path,
            fileName = picked.name,
            mineId = bubble.id,
        )
    }

    /**
     * 保证文件在本地有副本：本地已有就直接用，只有服务端副本时才下载到 `files/chat_files`。
     *
     * @return 本地绝对路径；本地没有且下载失败时 null。
     */
    suspend fun ensureFileLocal(message: Message.File): String? {
        val local = message.localPath?.takeIf { it.isNotBlank() }?.let { File(it) }
        if (local != null && local.isFile && local.length() > 0) return local.absolutePath
        val url = message.downloadUrl?.takeIf { it.isNotBlank() } ?: return null
        val bytes = runCatching {
            agentClient.downloadFile(settingsRepository.serverSettings.first(), url)
        }.getOrNull()?.takeIf { it.isNotEmpty() } ?: return null
        val saved = withContext(Dispatchers.IO) {
            runCatching { ChatFileStore.save(appContext, bytes, message.fileName) }.getOrNull()
        } ?: return null
        // 记下本地副本：同一条消息再点开就不用重新下载。
        store.update { it.setFileLocalPath(message.id, saved.absolutePath) }
        return saved.absolutePath
    }

    private suspend fun sendTurn(
        conversationId: String,
        content: String,
        voiceReply: Boolean,
        imagePath: String?,
        filePath: String? = null,
        fileName: String? = null,
        mineId: String? = null,
        quote: MessageQuote? = null,
    ): Message? {
        val snapshot = store.state.first()
        if (snapshot.conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        val server = settingsRepository.serverSettings.first()
        val sentTime = now().format(TIME_FORMAT)
        // 纯图片 / 纯文件消息：本地气泡已由调用方插入，这里只在有文字时补一条我方文字。
        val mine = if (content.isNotBlank()) {
            val outgoing = Message.Text(
                id = newId(),
                sender = MessageSender.ME,
                content = content,
                time = sentTime,
                status = MessageStatus.SENT,
                quote = quote,
            )
            store.update { it.appendOutgoing(conversationId, outgoing, sentTime) }
            outgoing
        } else {
            null
        }
        // 失败时要标红的气泡：文字消息是刚插的那条，文件消息是调用方插的文件气泡。
        val failureId = mine?.id ?: mineId

        // 文件读不出来就不能静默当成「发了条空消息」——那会让用户以为文件已经到她那儿了。
        val fileBytes = if (filePath != null) {
            val bytes = runCatching { File(filePath).readBytes() }.getOrNull()
                ?.takeIf { it.isNotEmpty() }
            if (bytes == null) {
                failureId?.let { id -> store.update { it.markMessageFailed(conversationId, id) } }
                throw IllegalStateException("文件已不在本地，请重新选择")
            }
            bytes
        } else {
            null
        }

        val reply = try {
            agentClient.chat(
                settings = server,
                peerId = AgentClient.peerIdFor(conversationId),
                // 回复引用必须进模型上下文：只画在气泡上，模型看到「这是什么」会完全不知道指什么。
                message = withQuoteContext(content, quote),
                userName = snapshot.profile.name,
                voice = voiceReply,
                image = imagePath?.let { p ->
                    runCatching { java.io.File(p).readBytes() }.getOrNull()
                },
                file = fileBytes,
                fileName = fileName,
            )
        } catch (error: AgentException) {
            failureId?.let { id -> store.update { it.markMessageFailed(conversationId, id) } }
            throw error
        }

        // 回复的落库规则（语音优先 / 按句拆段）与「重发」共用，避免两处逻辑走偏。
        return appendChatReply(conversationId, reply)
    }

    /**
     * 重发一条「发送失败」的消息（文本 / 语音）。
     *
     * 与首次发送走同一套后端接口，区别只有两点：
     * - 不新插入我方气泡，而是把原气泡从 FAILED 改回「发送中」，失败再改回 FAILED；
     * - 成功后照常追加她的回复（文本会拆段，语音会带播放文件）。
     *
     * @return 她的回复消息；服务端刻意不回应时为 null。
     * @throws AgentException 仍然失败（气泡会保持 FAILED）。
     */
    suspend fun retryMessage(conversationId: String, messageId: String): Message? {
        val snapshot = store.state.first()
        if (snapshot.conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        val message = snapshot.messages[conversationId].orEmpty().firstOrNull { it.id == messageId }
            ?: throw IllegalArgumentException("消息不存在：$messageId")
        require(message.sender == MessageSender.ME) { "只能重发我方消息" }
        val server = settingsRepository.serverSettings.first()
        val peerId = AgentClient.peerIdFor(conversationId)
        // 先在界面上把「发送失败」收起来：用户点了重发，气泡就该回到发送中。
        store.update { it.setMessageStatus(conversationId, messageId, MessageStatus.SENT) }
        return try {
            when (message) {
                is Message.Text -> {
                    val reply = agentClient.chat(
                        settings = server,
                        peerId = peerId,
                        // 重发同样要带上引用上下文，否则「这是什么」会失去指代对象。
                        message = withQuoteContext(message.content, message.quote),
                        userName = snapshot.profile.name,
                    )
                    appendChatReply(conversationId, reply)
                }

                is Message.Voice -> {
                    val path = message.filePath
                    val file = path?.takeIf { it.isNotBlank() }?.let { File(it) }
                    if (file == null || !file.isFile) {
                        throw IllegalStateException("语音文件已不在本地，无法重发")
                    }
                    val reply = agentClient.voiceChat(
                        settings = server,
                        peerId = peerId,
                        audio = file.readBytes(),
                        mime = "audio/mp4",
                        userName = snapshot.profile.name,
                    )
                    store.update { it.setVoiceTranscript(conversationId, messageId, reply.transcript) }
                    appendVoiceReply(conversationId, reply)
                }

                is Message.File -> {
                    val path = message.localPath
                    val file = path?.takeIf { it.isNotBlank() }?.let { File(it) }
                    if (file == null || !file.isFile || file.length() == 0L) {
                        throw IllegalStateException("文件已不在本地，无法重发")
                    }
                    val reply = agentClient.chat(
                        settings = server,
                        peerId = peerId,
                        message = "",
                        userName = snapshot.profile.name,
                        file = file.readBytes(),
                        fileName = message.fileName,
                    )
                    appendChatReply(conversationId, reply)
                }

                else -> throw IllegalArgumentException("这条消息暂不支持重发")
            }
        } catch (error: Exception) {
            store.update { it.setMessageStatus(conversationId, messageId, MessageStatus.FAILED) }
            throw error
        }
    }

    /**
     * 把一条 [ChatReply] 落成她的气泡（语音回复优先，其次按句拆段）。
     * 空正文且没有语音 = 服务端刻意沉默，返回 null，一个气泡都不插。
     */
    private suspend fun appendChatReply(conversationId: String, reply: ChatReply): Message? {
        val replyTime = now().format(TIME_FORMAT)
        val replyText = bubbleText(reply.content)
        val replyAudio = reply.audio?.let {
            runCatching { VoiceFileStore.saveAgentReply(appContext, conversationId, it) }.getOrNull()
        }
        if (replyText.isBlank() && replyAudio == null) return null
        if (replyAudio != null) {
            val voice = Message.Voice(
                id = newId(),
                sender = MessageSender.THEM,
                durationSeconds = reply.durationSeconds.coerceAtLeast(1),
                filePath = replyAudio.absolutePath,
                transcript = replyText,
                time = replyTime,
            )
            store.update { it.appendAgentReply(conversationId, voice, replyTime) }
            return voice
        }
        return appendTextSegments(conversationId, replyText, replyTime)
    }

    /** 把一条 [VoiceChatReply] 落成她的气泡（TTS 不可用时退化为文字）。 */
    private suspend fun appendVoiceReply(
        conversationId: String,
        reply: VoiceChatReply,
    ): Message? {
        val replyTime = now().format(TIME_FORMAT)
        val replyText = bubbleText(reply.reply)
        val replyAudio = reply.audio?.let {
            runCatching { VoiceFileStore.saveAgentReply(appContext, conversationId, it) }.getOrNull()
        }
        // 同 appendChatReply：空回复是静默，不插空气泡。
        if (replyText.isBlank() && replyAudio == null) return null
        val replyMessage: Message = if (replyAudio != null) {
            Message.Voice(
                id = newId(),
                sender = MessageSender.THEM,
                durationSeconds = reply.durationSeconds,
                filePath = replyAudio.absolutePath,
                transcript = replyText,
                time = replyTime,
            )
        } else {
            // TTS 不可用时至少保留文字回复，不让消息丢失。
            Message.Text(
                id = newId(),
                sender = MessageSender.THEM,
                content = replyText,
                time = replyTime,
            )
        }
        store.update { it.appendAgentReply(conversationId, replyMessage, replyTime) }
        return replyMessage
    }

    /**
     * 把一条 Agent 文字回复拆成多条气泡依次插入（真人连发的节奏）。
     *
     * 为什么要拆：模型常常一口气写三四句，塞进一个气泡完全不像微信；拆开、每条之间停一下，
     * 观感就是「她一句一句打出来」。**历史回填用的是同一套 [splitReplySegments] 规则**，
     * 所以重进会话看到的条数与当时一致，不会变成一大坨。
     *
     * @return 最后一条气泡。
     */
    private suspend fun appendTextSegments(
        conversationId: String,
        raw: String,
        time: String,
    ): Message {
        val segments = splitReplySegments(raw).ifEmpty { listOf(raw) }
        var last: Message? = null
        segments.forEachIndexed { index, segment ->
            val message = Message.Text(
                id = newId(),
                sender = MessageSender.THEM,
                content = segment,
                time = time,
            )
            store.update { it.appendAgentReply(conversationId, message, time) }
            last = message
            if (index != segments.lastIndex) {
                // 短句停得短、长句停得长，别像机器一样固定间隔。
                // 420~810ms：0.3s 太快、像一次性刷出来；1s 以上又像在等她反应。
                delay(420L + (segment.length % 4) * 130L)
            }
        }
        return last ?: Message.Text(
            id = newId(),
            sender = MessageSender.THEM,
            content = raw,
            time = time,
        )
    }

    /**
     * 发送语音消息：本地上传录音 → 后端 ASR → LLM → TTS。
     * 成功追加一条可播放的 Agent 语音回复（含转写），失败保留我方消息并置「发送失败」。
     */
    suspend fun sendVoice(
        conversationId: String,
        audioFile: java.io.File,
        durationSeconds: Int,
    ): Message? {
        val snapshot = store.state.first()
        if (snapshot.conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        val server = settingsRepository.serverSettings.first()
        val sentTime = now().format(TIME_FORMAT)
        val mine = Message.Voice(
            id = newId(),
            sender = MessageSender.ME,
            durationSeconds = durationSeconds,
            filePath = audioFile.absolutePath,
            time = sentTime,
            status = MessageStatus.SENT,
        )
        store.update { it.appendOutgoing(conversationId, mine, sentTime) }

        val reply = try {
            agentClient.voiceChat(
                settings = server,
                peerId = AgentClient.peerIdFor(conversationId),
                audio = audioFile.readBytes(),
                mime = "audio/mp4",
                userName = snapshot.profile.name,
            )
        } catch (error: AgentException) {
            store.update { it.markMessageFailed(conversationId, mine.id) }
            throw error
        } catch (error: Exception) {
            store.update { it.markMessageFailed(conversationId, mine.id) }
            throw error
        }

        // 把我方语音气泡补上 ASR 转写。
        store.update { it.setVoiceTranscript(conversationId, mine.id, reply.transcript) }

        return appendVoiceReply(conversationId, reply)
    }

    /**
     * 只落一条我方附件气泡，不触发后端请求（图片由调用方接着走 [sendImageToAgent]）。
     * 调用方负责构造 [Message.Image]（sender = ME）。
     */
    suspend fun sendAttachment(conversationId: String, message: Message) {
        require(message.sender == MessageSender.ME) { "只能发送我方附件" }
        if (store.state.first().conversation(conversationId) == null) {
            throw IllegalArgumentException("会话不存在：$conversationId")
        }
        val time = now().format(TIME_FORMAT)
        val timed = message.withTime(time)
        store.update { it.appendOutgoing(conversationId, timed, time) }
    }

    /**
     * 取走服务端主动开口的消息并落库。
     *
     * 手机没有推送通道：Agent 的主动消息只能靠客户端轮询 `GET /api/chat/pending`。
     * 服务端是**取走即删**，所以拿到就必须全部落库；网络失败直接返回，
     * 消息仍留在服务端队列里等下一个周期（队列每 peer 上限 20 条，超了丢最旧）。
     *
     * @param activeConversationId 用户此刻正在看的会话：它的未读不加，
     *   其余会话未读 +1（tabbar 徽标）。null = 都不在任何聊天页。
     * @return 本次落库的消息条数。
     */
    suspend fun drainProactiveMessages(activeConversationId: String? = null): Int {
        val snapshot = store.state.first()
        val conversationIds = snapshot.conversations.map { it.id }
        if (conversationIds.isEmpty()) return 0
        val server = settingsRepository.serverSettings.first()
        var delivered = 0
        for (conversationId in conversationIds) {
            val messages = runCatching {
                agentClient.pendingMessages(server, AgentClient.peerIdFor(conversationId))
            }.getOrElse {
                // 服务器没填 / 网断了 / 服务端 5xx：本轮到此为止，下一个周期再试。
                return delivered
            }
            for (item in messages) {
                val time = now().format(TIME_FORMAT)
                val bumpUnread = conversationId != activeConversationId
                // 语音优先：她主动发来的 WAV 落成本地文件，插一条语音气泡；
                // 气泡转写就是她说的话，不再重复插文字气泡。
                // 落盘失败就退化走下面的文字分支，至少不丢这句话。
                val voiceFile = item.audioBase64?.let { b64 ->
                    withContext(Dispatchers.IO) {
                        runCatching {
                            VoiceFileStore.saveAgentReply(
                                appContext,
                                conversationId,
                                android.util.Base64.decode(b64, android.util.Base64.DEFAULT),
                            )
                        }.getOrNull()
                    }
                }
                if (voiceFile != null) {
                    val voice = Message.Voice(
                        id = newId(),
                        sender = MessageSender.THEM,
                        durationSeconds = item.durationSecs?.coerceAtLeast(1) ?: 1,
                        filePath = voiceFile.absolutePath,
                        transcript = item.text.takeIf { it.isNotBlank() },
                        time = time,
                    )
                    store.update { it.appendAgentReply(conversationId, voice, time, bumpUnread) }
                    delivered++
                    continue
                }
                // 本地消息缓存是权威：pending 照常插进 messages（图片先落盘再插气泡）。
                // 后续进会话做服务端历史回填时，mergeHistoryWithLocal 会因本地非空而跳过，
                // 不会把这条再拉一遍造成重复。
                // 图片先落成本地文件（相册权限之外，应用私有目录），再插成图片气泡。
                val asset = item.imageBase64?.let { b64 ->
                    withContext(Dispatchers.IO) { saveIncomingImage(b64, item.mimeType) }
                }
                if (asset != null) {
                    val image = Message.Image(
                        id = newId(),
                        sender = MessageSender.THEM,
                        asset = asset,
                        alt = item.text.takeIf { it.isNotBlank() } ?: "她发来的照片",
                        time = time,
                    )
                    store.update { it.appendAgentReply(conversationId, image, time, bumpUnread) }
                }
                if (item.text.isNotBlank()) {
                    // 主动消息也按同一套规则拆段：她主动开口时同样是「一句一条」。
                    // 这边不加延时——消息是轮询取回的，一起出现才自然。
                    val segments = splitReplySegments(item.text).ifEmpty { listOf(item.text) }
                    segments.forEachIndexed { index, segment ->
                        val message = Message.Text(
                            id = newId(),
                            sender = MessageSender.THEM,
                            content = segment,
                            time = time,
                        )
                        store.update {
                            it.appendAgentReply(
                                conversationId,
                                message,
                                time,
                                // 同一批里图片已经 +1 过未读就不重复加；多条文字也只 +1。
                                bumpUnread && asset == null && index == 0,
                            )
                        }
                    }
                }
                delivered++
            }
        }
        return delivered
    }

    /**
     * 写入一条「悦悦自己说的」文字（渠道外的主动消息，例如拒接电话时的说明）。
     * 与 [appendCallRecord] 一样直接落到对方一侧，不触发后端请求。
     */
    suspend fun appendAgentNotice(conversationId: String, text: String) {
        if (text.isBlank()) return
        if (store.state.first().conversation(conversationId) == null) return
        val time = now().format(TIME_FORMAT)
        val message = Message.Text(
            id = newId(),
            sender = MessageSender.THEM,
            content = text,
            time = time,
        )
        store.update { it.appendAgentReply(conversationId, message, time) }
    }

    /**
     * 写入一条通话记录（通话结束后由 CallManager 调用）。
     *
     * @param mine true = 我发起的通话（右侧气泡），false = Agent 来电（左侧气泡）。
     * @param durationSeconds 接通时长；0 表示未接通。
     */
    suspend fun appendCallRecord(
        conversationId: String,
        video: Boolean,
        durationSeconds: Int,
        mine: Boolean,
    ) {
        if (store.state.first().conversation(conversationId) == null) return
        val time = now().format(TIME_FORMAT)
        val record = Message.Call(
            id = newId(),
            sender = if (mine) MessageSender.ME else MessageSender.THEM,
            video = video,
            durationSeconds = durationSeconds,
            time = time,
        )
        store.update { it.appendAgentReply(conversationId, record, time) }
    }

    /** 创建 LiveKit 通话房间并取 token；把当前会话的近期聊天记录一起带给 Agent。 */
    suspend fun startCall(conversationId: String, mediaType: String): CallSession {
        val server = settingsRepository.serverSettings.first()
        val snapshot = store.state.first()
        val history = snapshot.messages[conversationId].orEmpty()
            .mapNotNull { message ->
                when (message) {
                    is Message.Text -> CallHistoryMessage(
                        role = if (message.sender == MessageSender.ME) "user" else "assistant",
                        content = message.content,
                    )
                    is Message.Voice -> message.transcript
                        ?.takeIf { it.isNotBlank() }
                        ?.let {
                            CallHistoryMessage(
                                role = if (message.sender == MessageSender.ME) "user" else "assistant",
                                content = it,
                            )
                        }
                    else -> null
                }
            }
            .takeLast(16)
        return agentClient.startCall(
            settings = server,
            userId = "android",
            mediaType = mediaType,
            peerId = AgentClient.peerIdFor(conversationId),
            userName = snapshot.profile.name,
            history = history,
        )
    }

    /** 挂断后通知后端删除房间；失败不阻断本地流程。 */
    suspend fun endCall(room: String) {
        if (room.isBlank()) return
        runCatching {
            agentClient.endCall(settingsRepository.serverSettings.first(), room)
        }
    }

    /** 通话中心跳：后端据此判断 App 是否还在线，停止心跳的房间会被自动删除。 */
    suspend fun callHeartbeat(room: String) {
        if (room.isBlank()) return
        runCatching {
            val server = settingsRepository.serverSettings.first()
            agentClient.callHeartbeat(server, room)
            agentClient.incomingCall(server, room = room)
        }
    }

    /**
     * 删除单条消息（长按气泡 → 删除 → 确认后调用）。
     *
     * 本地消息缓存是气泡的权威：删掉后会话预览跟着回退到上一条，
     * 被删消息独占的本地图片 / 语音 / 文件也一并清掉（仍被其它气泡引用的不删）。
     * 服务端 `/api/chat/history` 没有单条删除接口，且只在本地为空时才兜底回填，
     * 所以本地删除后不会被下一次进会话立刻拉回来。
     *
     * @return true = 确实删掉了一条；false = 消息已不存在。
     */
    suspend fun deleteMessage(conversationId: String, messageId: String): Boolean {
        var removed: Message? = null
        store.update { state ->
            val target = state.messages[conversationId]
                .orEmpty()
                .firstOrNull { it.id == messageId }
                ?: return@update state
            removed = target
            state.removeMessage(conversationId, messageId)
        }
        val message = removed ?: return false
        deleteMessageMedia(message)
        return true
    }

    /** 删除消息独占的本地媒体文件；路径不在应用私有目录或仍被引用时不动。 */
    private suspend fun deleteMessageMedia(message: Message) {
        val path = when (message) {
            is Message.Image -> message.asset
                .takeUnless {
                    it.startsWith("http://", ignoreCase = true) ||
                        it.startsWith("https://", ignoreCase = true)
                }
                ?.removePrefix("file://")

            is Message.Voice -> message.filePath
            is Message.File -> message.localPath
            else -> null
        }?.takeIf { it.isNotBlank() } ?: return
        val file = File(path)
        if (!file.isFile) return
        // 只删应用自己的文件：内置素材名（如 photo_cat）与外部路径一律不碰。
        val roots = listOf(appContext.filesDir, appContext.cacheDir)
            .map { it.absolutePath }
        if (roots.none { file.absolutePath.startsWith(it) }) return
        if (file.absolutePath in store.referencedMediaPaths()) return
        withContext(Dispatchers.IO) { runCatching { file.delete() } }
    }

    /** 清空单个会话记录（设计规格 5.8）：先清服务端历史，再清本地，预览回到「还没有消息」。 */
    suspend fun clearMessages(conversationId: String) {
        // 历史以服务端为准：不清服务端，下次进会话会被 /api/chat/history 原样拉回来。
        runCatching {
            val server = settingsRepository.serverSettings.first()
            agentClient.clearChatHistory(server, AgentClient.peerIdFor(conversationId))
        }
        syncedPeers -= conversationId
        store.update { state ->
            if (state.conversation(conversationId) == null) return@update state
            state.copy(
                messages = state.messages + (conversationId to emptyList()),
                conversations = state.conversations.map { conv ->
                    if (conv.id == conversationId) {
                        conv.copy(preview = Conversation.EMPTY_PREVIEW, timeLabel = "", unread = 0)
                    } else {
                        conv
                    }
                },
            )
        }
        // 上面的 update 落盘的是「该会话 = 空列表」，键还在；这里把键整个抹掉，
        // 免得缓存文件里堆一串空数组，也避免下次启动恢复出一个空会话快照。
        store.dropCachedMessages(conversationId)
    }

    /** 本次进程内已从服务端回填过的会话（避免重复拉取覆盖新消息）。 */
    private val syncedPeers: MutableSet<String> = java.util.concurrent.ConcurrentHashMap.newKeySet()

    /** 在线状态轮询：连续失败次数。 */
    @Volatile
    private var presenceMisses = 0

    /** 本次进程是否成功确认过在线（决定失败时是「立刻离线」还是「容忍抖动」）。 */
    @Volatile
    private var presenceConfirmed = false

    private companion object {
        val TIME_FORMAT: DateTimeFormatter = DateTimeFormatter.ofPattern("HH:mm")

        /** 已确认在线后，连续失败几次才判定离线。 */
        const val PRESENCE_FAILURE_TOLERANCE = 2
    }
}

// ─── ChatState 原子写操作 ─────────────────────────────────────────────

private fun ChatState.appendOutgoing(
    conversationId: String,
    message: Message,
    timeLabel: String,
): ChatState {
    val conv = conversation(conversationId) ?: return this
    val nextSeq = orderSeq + 1
    return copy(
        orderSeq = nextSeq,
        conversations = conversations.map {
            if (it.id == conversationId) {
                it.copy(
                    preview = message.conversationPreview(conv.isGroup),
                    timeLabel = timeLabel,
                    order = nextSeq,
                    unread = 0,
                )
            } else {
                it
            }
        },
        messages = messages + (conversationId to (messages[conversationId].orEmpty() + message)),
    )
}

/**
 * 追加一条对方消息。
 *
 * @param bumpUnread true = 未读 +1（用于用户不在这个会话里的主动消息），
 *   false = 未读清零（正常一问一答，用户就在这个会话里）。
 */
private fun ChatState.appendAgentReply(
    conversationId: String,
    reply: Message,
    timeLabel: String,
    bumpUnread: Boolean = false,
): ChatState {
    val conv = conversation(conversationId) ?: return this
    val nextSeq = orderSeq + 1
    val updatedMessages = (messages[conversationId].orEmpty() + reply).map { message ->
        if (message.sender == MessageSender.ME && message.status == MessageStatus.SENT) {
            message.withStatus(MessageStatus.READ)
        } else {
            message
        }
    }
    return copy(
        orderSeq = nextSeq,
        conversations = conversations.map {
            if (it.id == conversationId) {
                it.copy(
                    preview = reply.conversationPreview(conv.isGroup),
                    timeLabel = timeLabel,
                    order = nextSeq,
                    unread = if (bumpUnread) it.unread + 1 else 0,
                )
            } else {
                it
            }
        },
        messages = messages + (conversationId to updatedMessages),
    )
}

/**
 * 删除单条消息，并把会话预览回退到剩余的最后一条真实消息。
 *
 * 日期分隔（[Message.System]）不算预览内容；删空后回到「还没有消息」。
 * 排序（order）与未读保持不动：删一条消息不该把会话顶到最前或清掉未读。
 */
internal fun ChatState.removeMessage(conversationId: String, messageId: String): ChatState {
    val conv = conversation(conversationId) ?: return this
    val list = messages[conversationId].orEmpty()
    if (list.none { it.id == messageId }) return this
    val updated = list.filterNot { it.id == messageId }
    val last = updated.lastOrNull { it !is Message.System }
    return copy(
        messages = messages + (conversationId to updated),
        conversations = conversations.map {
            if (it.id == conversationId) {
                it.copy(
                    preview = last?.conversationPreview(conv.isGroup) ?: Conversation.EMPTY_PREVIEW,
                    timeLabel = if (last == null) "" else it.timeLabel,
                )
            } else {
                it
            }
        },
    )
}

private fun ChatState.markMessageFailed(conversationId: String, messageId: String): ChatState =
    setMessageStatus(conversationId, messageId, MessageStatus.FAILED)

/** 改单条我方消息的状态（「发送失败」与「重新发送中」都走它）。 */
private fun ChatState.setMessageStatus(
    conversationId: String,
    messageId: String,
    status: MessageStatus,
): ChatState {
    val list = messages[conversationId] ?: return this
    var changed = false
    val updated = list.map { message ->
        if (message.id == messageId && message.status != status) {
            changed = true
            message.withStatus(status)
        } else {
            message
        }
    }
    return if (changed) copy(messages = messages + (conversationId to updated)) else this
}

/** 语音消息成功后补写 ASR 转写（只改指定消息，不动预览）。 */
private fun ChatState.setVoiceTranscript(
    conversationId: String,
    messageId: String,
    transcript: String,
): ChatState {
    if (transcript.isBlank()) return this
    val list = messages[conversationId] ?: return this
    val updated = list.map { message ->
        if (message is Message.Voice && message.id == messageId) {
            message.copy(transcript = transcript)
        } else {
            message
        }
    }
    return copy(messages = messages + (conversationId to updated))
}

/**
 * 记下某条文件消息的本地副本路径（下次点开不再重复下载）。
 * 只改指定消息，不动预览与排序。
 */
private fun ChatState.setFileLocalPath(messageId: String, path: String): ChatState {
    var changed = false
    val updated = messages.mapValues { (_, list) ->
        list.map { message ->
            if (message is Message.File && message.id == messageId && message.localPath != path) {
                changed = true
                message.copy(localPath = path)
            } else {
                message
            }
        }
    }
    return if (changed) copy(messages = updated) else this
}

/**
 * 把「回复谁 + 被引用原文」拼进发给模型的内容。
 *
 * 气泡仍只显示用户自己写的那句话；模型必须看到引用原文，否则「这是什么」
 * 这类回复完全没有指代对象。服务端历史会存下带前缀的整句，
 * 回填时用 [stripQuoteContext] 剥掉前缀再上屏。
 */
internal fun withQuoteContext(content: String, quote: MessageQuote?): String {
    if (quote == null || content.isBlank()) return content
    // 引用原文压成一行：多行原文会把前缀撑成多行，回填时就不好剥。
    val quoted = quote.text.replace('\n', ' ').replace('\r', ' ').trim()
    if (quoted.isBlank()) return content
    return "（引用${quote.name}：$quoted）\n$content"
}

/** 服务端历史里的回复前缀：`（引用齐悦：原文）` + 换行。 */
private val QUOTE_CONTEXT_PREFIX = Regex("^（引用[^：\\n]*：.*）\\r?\\n")

/** 去掉回复消息的引用前缀（只用于回填上屏，模型上下文里保留）。 */
internal fun stripQuoteContext(text: String): String =
    text.replaceFirst(QUOTE_CONTEXT_PREFIX, "")

/**
 * 服务端为了告诉模型「用户只发了一张图 / 一个文件」而写入的占位文案。
 *
 * 它只该出现在 prompt 里，不能当聊天内容渲染：历史回填时命中这里一律跳过
 * （同一轮的图片由 `image_url`、文件由 `file_url` 还原成对应气泡）。
 */
private fun isPlaceholderText(text: String): Boolean {
    val trimmed = text.trim()
    if (trimmed == "（对方给你发来一张图片）" || trimmed == "(对方给你发来一张图片)") return true
    // 文件占位文案带文件名（「（对方给你发来一个文件：xxx.pdf）」），只能按前缀判。
    return trimmed.startsWith("（对方给你发来一个文件") || trimmed.startsWith("(对方给你发来一个文件")
}

/**
 * 合并「服务端历史映射出来的气泡」与「本地缓存气泡」。
 *
 * **本地缓存是权威**：服务端只存 role/content 文本，整份替换会把本地的
 * [Message.Image] / [Message.Voice] / [Message.Call] 和发送失败的消息一起抹掉 ——
 * 这正是「重进软件后图片和通话气泡不见了」的直接原因。
 *
 * - 本地有真实消息（非日期分隔）→ 原样返回，服务端历史只用来兜底；
 * - 本地完全没有记录（新装 / 清空后 / 换机）→ 用服务端文字与 image_url 回填，
 *   日期分隔保留在末尾；
 * - 服务端历史也为空 → 保持本地现状（种子演示会话不能被清空）。
 *
 * 注意不能按「条数」比较决定补哪一段：图片、通话记录、本地通知都会让
 * 两边的条数错位，结果是图片重复、顺序颠倒或永远不回填。
 */
internal fun mergeHistoryWithLocal(
    mapped: List<Message>,
    local: List<Message>,
): List<Message> {
    if (local.any { it !is Message.System }) return local
    if (mapped.isEmpty()) return local
    return mapped + local.filterIsInstance<Message.System>()
}
