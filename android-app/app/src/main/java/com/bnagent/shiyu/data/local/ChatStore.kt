package com.bnagent.shiyu.data.local

import android.content.Context
import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.emptyPreferences
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import com.bnagent.shiyu.data.ShiYuJson
import com.bnagent.shiyu.data.seed.SeedData
import com.bnagent.shiyu.domain.model.Message
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.catch
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.builtins.MapSerializer
import kotlinx.serialization.builtins.serializer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.decodeFromJsonElement
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import java.io.File
import java.io.IOException

// DataStore 单例约束：同一文件在进程内只能有一个 delegate 实例，故放顶层。
private val Context.chatDataStore: DataStore<Preferences> by preferencesDataStore(name = "shiyu_chat")

/**
 * 会话数据本地存储：DataStore Preferences + 单个 JSON 字符串（会话元数据）。
 *
 * 聊天记录**落盘缓存**（v0.4）：消息表单独存一份 `chat_messages` JSON，
 * 与元数据分键保存，进会话时直接渲染，不必等 `/api/chat/history` 回来。
 *
 * 为什么本地缓存必须是权威：服务端 `chat_history` 只有 `role/content` 两列文本，
 * 图片、语音通话、视频通话这些气泡在服务端根本没有对应记录，回填后只会退化成
 * 一句「（对方给你发来一张图片）」或干脆消失。本地缓存保留了完整的 `Message`
 * 全部字段（含 `type` 判别字段），重启后气泡类型不降级。
 *
 * - [state]：磁盘元数据 + 内存消息合成的唯一状态源，首帧即带恢复出的消息；
 * - [ensureSeeded]：只在首次启动（还没有 chat_state 键）时写入种子元数据；
 * - [update]：原子读改写，元数据与消息都落盘。
 */
class ChatStore(
    context: Context,
    private val json: Json = ShiYuJson,
) {
    private val appContext = context.applicationContext
    private val stateKey = stringPreferencesKey(KEY_CHAT_STATE)
    private val messagesKey = stringPreferencesKey(KEY_CHAT_MESSAGES)

    /**
     * 启动时一次性读回磁盘状态（元数据 + 消息缓存）。
     *
     * 放在构造里同步读：只读两个小 JSON，且之后 [state] 是热流，
     * 界面第一帧就能拿到历史气泡，不会先闪一下空列表再补内容。
     */
    private val restored: Pair<ChatState?, Map<String, List<Message>>> =
        runBlocking(Dispatchers.IO) {
            val prefs = runCatching {
                appContext.chatDataStore.data.catch { emit(emptyPreferences()) }.first()
            }.getOrNull() ?: emptyPreferences()
            val metadata = prefs[stateKey]?.let { raw ->
                runCatching { json.decodeFromString(ChatState.serializer(), raw) }.getOrNull()
            }
            val messages = prefs[messagesKey]?.let { decodeMessages(it) } ?: emptyMap()
            metadata to messages
        }

    /**
     * 最近一次「已提交」的元数据（会话 / 资料 / orderSeq）。
     *
     * [update] 的读-算-写必须以这里为基准，不能读 [state]：state 是 combine + stateIn
     * 的派生态，写入后要等调度才会更新。连续 update（比如一条主动消息拆成图片 + 多段文字、
     * 轮询与聊天并发）如果读 state 就会拿到旧快照，互相覆盖消息与未读数。
     */
    private val committedMetadata = MutableStateFlow(restored.first)

    /** 把 [update] 的读-算-写（内存消息 + DataStore 落盘）串行化，恢复原子性。 */
    private val updateMutex = Mutex()

    /**
     * 内存消息表（**消息的唯一权威**；启动时由磁盘缓存恢复）。
     *
     * 演示会话（lin/team/chen/zhao/wu）没有服务端记录，缺失时用种子内容兜底；
     * 缓存里已有的会话（真实对话）完全以缓存为准，连图片 / 通话气泡一起恢复。
     */
    private val inMemoryMessages = MutableStateFlow(
        SeedData.state.messages + restored.second,
    )

    /**
     * 全局唯一的状态源：元数据快照 + 内存消息。
     *
     * 之前是普通 cold Flow：消息页、聊天页、ChatViewModel、未读徽标各自订阅一次，
     * 每次落库都会在主线程把**整份 JSON 解析 N 遍**。现在只在 [Dispatchers.Default]
     * 上合成一次并缓存，UI 侧订阅的是现成的 StateFlow。
     *
     * initialValue 必须带上恢复出的消息：界面 / `ChatViewModel.init` 可能在 combine
     * 首次发射前就 `state.first()`；若首帧是空消息，服务端历史回填会把「本地没有
     * 消息」当成事实，把图片 / 通话气泡连磁盘缓存一起覆盖掉。
     */
    val state: StateFlow<ChatState> = combine(committedMetadata, inMemoryMessages) { meta, messages ->
        (meta ?: SeedData.state).copy(messages = messages)
    }
        .distinctUntilChanged()
        .stateIn(
            scope = CoroutineScope(SupervisorJob() + Dispatchers.Default),
            started = SharingStarted.Eagerly,
            initialValue = (restored.first ?: SeedData.state).copy(messages = inMemoryMessages.value),
        )

    suspend fun ensureSeeded() {
        appContext.chatDataStore.edit { prefs ->
            if (prefs[stateKey] == null) {
                prefs[stateKey] = json.encodeToString(ChatState.serializer(), SeedData.state)
            }
        }
    }

    /**
     * 原子读改写。`transform` 只做纯计算，不要在里面做挂起操作。
     * 元数据与消息都落盘（消息单独一个键，见类注释）。
     *
     * 整个读-算-写过程由 [updateMutex] 串行化，基准是
     * [committedMetadata] + [inMemoryMessages]（而不是异步合成的 [state]），
     * 连续调用能看到前一次写入的结果，不会用旧快照互相覆盖。
     */
    suspend fun update(transform: (ChatState) -> ChatState) {
        updateMutex.withLock {
            val current = currentState()
            val next = transform(current)
            if (next.messages != current.messages) {
                inMemoryMessages.value = next.messages
                val trimmed = next.messages.mapValues { (_, list) ->
                    if (list.size > MAX_CACHED_PER_CONVERSATION) {
                        list.takeLast(MAX_CACHED_PER_CONVERSATION)
                    } else {
                        list
                    }
                }
                val encoded = runCatching { encodeMessages(trimmed) }.getOrNull()
                if (encoded != null) {
                    appContext.chatDataStore.edit { prefs -> prefs[messagesKey] = encoded }
                }
            }
            if (next.conversations != current.conversations ||
                next.profile != current.profile ||
                next.orderSeq != current.orderSeq
            ) {
                // 先同步提交内存快照，下一次 update 与 UI 立刻能看到，再落盘。
                committedMetadata.value = next.copy(messages = emptyMap())
                appContext.chatDataStore.edit { prefs ->
                    prefs[stateKey] = json.encodeToString(ChatState.serializer(), next)
                }
            }
        }
    }

    /** [update] 的读基准：同步快照里的元数据 + 最新内存消息。 */
    private fun currentState(): ChatState =
        (committedMetadata.value ?: SeedData.state).copy(messages = inMemoryMessages.value)

    /** 清掉某会话的消息缓存（清空聊天记录时调用）。 */
    suspend fun dropCachedMessages(conversationId: String) {
        updateMutex.withLock {
            val next = inMemoryMessages.value - conversationId
            inMemoryMessages.value = next
            val encoded = runCatching { encodeMessages(next) }.getOrNull() ?: return
            appContext.chatDataStore.edit { prefs -> prefs[messagesKey] = encoded }
        }
    }

    /**
     * 当前被消息气泡引用的本地媒体文件（绝对路径集合）。
     *
     * 聊天里的图片 / 语音属于聊天记录，不是可再生缓存：清理缓存时删掉它们，
     * 气泡还在但内容变成空框，看起来就是「图片不见了」。
     */
    fun referencedMediaPaths(): Set<String> =
        inMemoryMessages.value.values.asSequence().flatten().mapNotNull { message ->
            when (message) {
                is Message.Image -> message.asset
                    .takeUnless {
                        it.startsWith("http://", ignoreCase = true) ||
                            it.startsWith("https://", ignoreCase = true)
                    }
                    ?.removePrefix("file://")
                is Message.Voice -> message.filePath
                is Message.File -> message.localPath
                else -> null
            }
        }
            .filter { it.isNotBlank() }
            .map { File(it).absolutePath }
            .toSet()

    private fun encodeMessages(messages: Map<String, List<Message>>): String =
        json.encodeToString(MESSAGES_SERIALIZER, messages)

    private fun decodeMessages(raw: String): Map<String, List<Message>> =
        decodeMessageCache(json, raw)

    private companion object {
        const val KEY_CHAT_STATE = "chat_state"
        const val KEY_CHAT_MESSAGES = "chat_messages"

        /** 每个会话最多缓存多少条，超出丢最早的，避免 JSON 无限膨胀。 */
        const val MAX_CACHED_PER_CONVERSATION = 400

        val MESSAGES_SERIALIZER = MapSerializer(
            String.serializer(),
            ListSerializer(Message.serializer()),
        )
    }
}

/**
 * 逐条解析消息缓存。
 *
 * 不能整份 `decodeFromString(...).getOrDefault(emptyMap())`：只要有一条老版本
 * 留下的未知 `type` 或字段变更，异常就会把**所有会话的全部消息**清空 ——
 * 表现出来正是「重进软件后图片和通话气泡全没了，只剩文字」。
 * 这里按会话、按条容错，坏数据只跳过它自己。
 */
internal fun decodeMessageCache(json: Json, raw: String): Map<String, List<Message>> =
    runCatching {
        json.parseToJsonElement(raw).jsonObject.mapValues { (_, element) ->
            val items = runCatching { element.jsonArray }.getOrNull().orEmpty()
            items.mapNotNull { item ->
                runCatching { json.decodeFromJsonElement(Message.serializer(), item) }.getOrNull()
            }
        }
    }.getOrDefault(emptyMap())
