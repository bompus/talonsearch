package io.github.bompus.talonsearch

import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.locks.Lock
import java.util.concurrent.locks.ReentrantReadWriteLock

/**
 * An index in a folder of your app.
 *
 * Open it once and use it from any thread. Only one can write to a folder at a time. Every call blocks until
 * it is done, so open and write on a thread of your own, not on the main one.
 */
public class TalonNativeIndex private constructor(private var engine: Long) : AutoCloseable {
    /** Calls read, and [close] writes. */
    private val lock = ReentrantReadWriteLock()
    private val number = opened.incrementAndGet()

    /** Searches as text. Set the options in the block: `search("mug") { limit = 5 }`. */
    public fun search(query: String, options: SearchOptions.() -> Unit = {}): SearchResult =
        searchStructured(mapOf("q" to query) + SearchOptions().apply(options).toJson())

    /**
     * Runs a search given as a map, with the names of the JSON:
     * `mapOf("query" to mapOf("kind" to "prefix", "prefix" to "mu"), "limit" to 5)`.
     */
    public fun searchStructured(request: Map<String, Any?>): SearchResult =
        SearchResult(run("search", request).part("search"))

    /** Runs several searches, each as in [searchStructured], or with a text in `q`. */
    public fun msearch(requests: List<Map<String, Any?>>): List<SearchResult> = requests.map(::searchStructured)

    /**
     * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages them
     * itself. [query] is a text, or a map such as `mapOf("kind" to "prefix", "prefix" to "mu")`.
     */
    public fun searchIds(query: Any, options: IdsOptions.() -> Unit = {}): MatchingIds {
        val name = if (query is Map<*, *>) "query" else "q"
        val request = json(mapOf(name to query) + IdsOptions().apply(options).toJson())
        val packed = withEngine { Native.searchIds(it, request) } ?: throw Native.failure()
        // How many bytes of JSON follow, the JSON, and 8 bytes for each ID.
        val words = ByteBuffer.wrap(packed).order(ByteOrder.LITTLE_ENDIAN).asLongBuffer()
        val length = words.get().toInt()
        val found = Native.read(packed, 8, length)
        words.position(1 + length / 8)
        val ids = LongArray(words.remaining()).also(words::get)
        // Unranked IDs rise (so an oversized ID is last); scored IDs are ranked by relevance.
        val oversized = if (found.containsKey("scores")) ids.firstOrNull { it < 0 } else ids.lastOrNull()?.takeIf { it < 0 }
        check(oversized == null) { "the ID ${oversized!!.toULong()} is larger than a Long" }
        return MatchingIds(found, ids)
    }

    /** Completes the last word of a search while someone types it: 5 whole searches, or up to 20. */
    public fun complete(
        query: String,
        limit: Int = 5,
        filter: Map<String, Any?> = emptyMap(),
        searchTimeoutMs: Long? = null,
        includePrivate: Boolean = false,
    ): List<String> =
        run("complete", completion(query, limit, filter, searchTimeoutMs, includePrivate)).part("completions")

    /** Adds or replaces a document. */
    public fun upsert(doc: Map<String, Any?>): Int = upsert(listOf(doc))

    /**
     * Adds or replaces documents, and returns how many. Many are written in batches of up to 20,000 documents
     * or 4 MB: each is there whole or not at all, and an error leaves the ones before it.
     */
    public fun upsert(docs: Iterable<Map<String, Any?>>): Int =
        batches(docs).sumOf { (exec("""{"op":"upsert","docs":$it}""")["count"] as Long).toInt() }

    /** Changes only the fields in [changes]. */
    public fun update(id: Long, changes: Map<String, Any?>): UpdateReport = updateOne(id, changes)

    /** Changes only the fields in [changes], in an index with `text_id`. */
    public fun update(id: String, changes: Map<String, Any?>): UpdateReport = updateOne(id, changes)

    /** Changes only the fields that each document has beside its ID. Batches are those of [upsert]. */
    public fun update(docs: Iterable<Map<String, Any?>>): UpdateReport {
        val reports = batches(docs).map { updated(exec("""{"op":"update","docs":$it}""")) }.toList()
        return UpdateReport(reports.sumOf { it.count }, reports.flatMap { it.missing })
    }

    private fun updateOne(id: Any, changes: Map<String, Any?>): UpdateReport =
        updated(run("update", mapOf("id" to id, "changes" to changes)))

    private fun updated(answer: Map<String, Any?>) =
        UpdateReport((answer["count"] as Long).toInt(), answer.part("missing"))

    /**
     * Makes the index match [docs]: writes what changed, and deletes what is missing. It deletes nothing before
     * every document has arrived, and refuses an empty input unless [allowEmpty]. [filter] limits which
     * documents it may delete.
     */
    public fun sync(
        docs: Iterable<Map<String, Any?>>,
        filter: Map<String, Any?> = emptyMap(),
        allowEmpty: Boolean = false,
    ): SyncReport {
        val sync = mapOf("sync_id" to run("sync_begin", mapOf("filter" to filter))["sync_id"])
        try {
            for (batch in batches(docs)) {
                exec("""{"op":"sync_put","sync_id":"${sync["sync_id"]}","docs":$batch}""")
            }
            return SyncReport(run("sync_commit", sync + ("allow_empty" to allowEmpty)).part("sync"))
        } catch (e: Throwable) {
            runCatching { run("sync_abort", sync) }
            throw e
        }
    }

    public fun getDoc(id: Long): Map<String, Any?>? = getDocs(listOf(id)).single()

    public fun getDoc(id: String): Map<String, Any?>? = getDocs(listOf(id)).single()

    /** The documents with these IDs, each a `Long` or a `String`, in their order. */
    public fun getDocs(ids: Iterable<Any>): List<Map<String, Any?>?> =
        run("get_docs", mapOf("ids" to ids)).part("docs")

    public fun delete(id: Long): Unit = delete(listOf(id))

    public fun delete(id: String): Unit = delete(listOf(id))

    /** Deletes the documents with these IDs. It ignores an ID that is not stored. */
    public fun delete(ids: Iterable<Any>) {
        run("delete", mapOf("ids" to ids))
    }

    /**
     * Waits until every write that finished before the call survives a loss of power. Writes survive the end of
     * the app without it.
     */
    public fun persist() {
        run("persist")
    }

    /** Writes the documents in memory to a segment. */
    public fun flush(): Map<String, Any?> = run("flush_l0").part("meta")

    /** Merges all segments into one. */
    public fun compact(): Map<String, Any?> = run("compact").part("meta")

    public fun stats(): IndexStats = IndexStats(run("stats"))

    /** Waits for calls that are running, and closes the index. */
    override fun close() {
        lock.writeLock().withLock {
            if (engine != 0L) Native.close(engine)
            engine = 0
        }
    }

    /** Another index can write to the folder only once this one is closed. */
    protected fun finalize() {
        // Android ends an app whose finalizer takes long, and closing waits for the work in the background.
        if (engine != 0L) Thread(::close).start()
    }

    private fun run(op: String, fields: Map<String, Any?> = emptyMap()): Map<String, Any?> =
        // First, where the engine looks for it, and last, so that a request from elsewhere cannot be another command.
        exec(json(mapOf("op" to op) + fields + ("op" to op)))

    private fun exec(command: String) = exec(command.encodeToByteArray())

    private fun exec(command: ByteArray) = Native.read(withEngine { Native.exec(it, command) })

    private fun <T> withEngine(work: (Long) -> T): T =
        lock.readLock().withLock {
            check(engine != 0L) { "this index is closed" }
            work(engine)
        }

    public companion object {
        private const val MAX_BATCH_DOCS = 20_000
        private const val MAX_BATCH_CHARS = 4 * 1024 * 1024
        private val opened = AtomicLong()

        /** The version of the engine, and the commit it was built from. */
        @JvmStatic
        public fun version(): String = Native.version()?.decodeToString().orEmpty()

        /** Makes a new index. It is an error if the folder has one. */
        @JvmStatic
        public fun createEmpty(dir: File, schema: Map<String, Any?> = emptyMap()): TalonNativeIndex =
            open(0, dir, schema)

        /**
         * Opens the index in [dir], or makes it. [schema] says what each field of your documents is:
         * `mapOf("fields" to mapOf("name" to "title", "price" to "number"))`.
         */
        @JvmStatic
        public fun openOrCreate(dir: File, schema: Map<String, Any?> = emptyMap()): TalonNativeIndex =
            open(1, dir, schema)

        /** Opens the index in [dir]. */
        @JvmStatic
        public fun open(dir: File): TalonNativeIndex = open(2, dir)

        /**
         * Opens an index that an earlier version may have made. It is built again from its own texts then, which
         * takes about as long as adding its documents. Until it is whole, the old one stays.
         */
        @JvmStatic
        public fun upgrade(dir: File): TalonNativeIndex = open(3, dir)

        /** Opens an index for reading while another process of your app writes to it. */
        @JvmStatic
        public fun openReadOnlyLive(dir: File): TalonNativeIndex = open(4, dir)

        /** Makes a new index from a file with one JSON document on each line. */
        @JvmStatic
        public fun buildAndOpen(jsonl: File, dir: File, schema: Map<String, Any?> = emptyMap()): TalonNativeIndex =
            open(5, dir, schema, jsonl)

        /**
         * Searches several open indexes as if they were one, for example one for each year. The names are yours,
         * and each hit has the one of its index. [query] is a text, or a map such as
         * `mapOf("kind" to "prefix", "prefix" to "mu")`.
         */
        @JvmStatic
        public fun searchIndexes(
            indexes: Map<String, TalonNativeIndex>,
            query: Any,
            options: SearchOptions.() -> Unit = {},
        ): SearchResult {
            val name = if (query is Map<*, *>) "query" else "q"
            val request = mapOf("op" to "search", name to query) + SearchOptions().apply(options).toJson()
            return SearchResult(execSeveral(indexes, request).part("search"))
        }

        /** Completes the last word of a search from several open indexes. See [complete]. */
        @JvmStatic
        public fun completeIndexes(
            indexes: Map<String, TalonNativeIndex>,
            query: String,
            limit: Int = 5,
            filter: Map<String, Any?> = emptyMap(),
            searchTimeoutMs: Long? = null,
            includePrivate: Boolean = false,
        ): List<String> {
            val request = completion(query, limit, filter, searchTimeoutMs, includePrivate) + ("op" to "complete")
            return execSeveral(indexes, request).part("completions")
        }

        private fun completion(
            query: String,
            limit: Int,
            filter: Map<String, Any?>,
            searchTimeoutMs: Long?,
            includePrivate: Boolean = false,
        ) =
            mapOf("q" to query, "limit" to limit, "filter" to filter) +
                listOfNotNull(
                    searchTimeoutMs?.let { "search_timeout_ms" to it },
                    if (includePrivate) "include_private" to true else null,
                )

        private fun execSeveral(indexes: Map<String, TalonNativeIndex>, request: Map<String, Any?>): Map<String, Any?> {
            val entries = indexes.entries.map { it.key to it.value }
            val command = json(request + ("indexes" to entries.map { it.first }))
            // Always in the same order, so that two searches and a close never wait for each other.
            val locks = entries.map { it.second }.sortedBy { it.number }.distinctBy { it.number }.map { it.lock.readLock() }
            locks.forEach(Lock::lock)
            try {
                val engines = entries.map { (name, index) -> index.engine.also { check(it != 0L) { "$name is closed" } } }
                return Native.read(Native.execSeveral(engines.toLongArray(), command))
            } finally {
                locks.forEach(Lock::unlock)
            }
        }

        private fun open(how: Int, dir: File, schema: Map<String, Any?>? = null, jsonl: File? = null): TalonNativeIndex {
            val engine =
                Native.open(how, dir.path.encodeToByteArray(), schema?.let(::json), jsonl?.path?.encodeToByteArray())
            if (engine == 0L) throw Native.failure()
            return TalonNativeIndex(engine)
        }

        private fun json(value: Any?): ByteArray = StringBuilder().appendJson(value).toString().encodeToByteArray()

        /** JSON arrays that are small enough for one write. */
        private fun batches(docs: Iterable<Map<String, Any?>>): Sequence<String> = sequence {
            val batch = StringBuilder("[")
            var count = 0
            for (doc in docs) {
                if (count == MAX_BATCH_DOCS || batch.length > MAX_BATCH_CHARS) {
                    yield(batch.append(']').toString())
                    batch.setLength(1)
                    count = 0
                }
                if (count++ > 0) batch.append(',')
                batch.appendJson(doc)
            }
            if (count > 0) yield(batch.append(']').toString())
        }

        @Suppress("UNCHECKED_CAST")
        private fun <T> Map<String, Any?>.part(name: String): T = get(name) as T

        private inline fun <T> Lock.withLock(work: () -> T): T {
            lock()
            try {
                return work()
            } finally {
                unlock()
            }
        }
    }
}
