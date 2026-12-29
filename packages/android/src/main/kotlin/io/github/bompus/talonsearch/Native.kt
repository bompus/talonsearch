package io.github.bompus.talonsearch

import java.io.ByteArrayInputStream

/** The functions of `crates/talonsearch-ffi/src/jni.rs`. Texts are UTF-8. */
internal object Native {
    init {
        System.loadLibrary("talonsearch_ffi")
    }

    /** Returns 0 after an error. */
    @JvmStatic
    external fun open(how: Int, dir: ByteArray, schema: ByteArray?, jsonl: ByteArray?): Long

    /** Like the two below, returns null after an error that the engine did not answer itself. */
    @JvmStatic
    external fun exec(engine: Long, command: ByteArray): ByteArray?

    @JvmStatic
    external fun execSeveral(engines: LongArray, command: ByteArray): ByteArray?

    @JvmStatic
    external fun searchIds(engine: Long, request: ByteArray): ByteArray?

    @JvmStatic
    external fun close(engine: Long)

    /** Why the last call on this thread failed. */
    @JvmStatic
    external fun lastError(): ByteArray?

    @JvmStatic
    external fun version(): ByteArray?

    fun failure(): TalonSearchException =
        TalonSearchException(lastError()?.decodeToString().orEmpty(), "error")

    /** Reads an answer of the engine, or throws the error that it holds. */
    fun read(answer: ByteArray?, from: Int = 0, length: Int? = null): Map<String, Any?> {
        val bytes = answer ?: throw failure()
        val read = readJson(ByteArrayInputStream(bytes, from, length ?: bytes.size))
        if (read["ok"] == false) {
            throw TalonSearchException(read["error"].toString(), read["code"]?.toString() ?: "error")
        }
        return read
    }
}
