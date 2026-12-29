package io.github.bompus.talonsearch

import android.app.Service
import android.content.Intent
import android.os.IBinder
import android.os.Process
import java.io.File
import kotlin.concurrent.thread

/** Writes without a pause until its process is ended, and notes in a file what has returned. */
class WriterService : Service() {
    override fun onBind(intent: Intent): IBinder? = null

    override fun onStartCommand(intent: Intent, flags: Int, startId: Int): Int {
        val dir = File(intent.getStringExtra("dir")!!)
        thread {
            val index = TalonNativeIndex.openOrCreate(File(dir, "index"), SCHEMA)
            val done = File(dir, "done").outputStream()
            var batch = index.stats().documents / BATCH
            File(dir, "pid").writeText("${Process.myPid()}")
            while (true) {
                index.upsert(documents(batch))
                if (batch % 8 == 0L) index.flush()
                done.write("$batch\n".toByteArray())
                batch++
            }
        }
        return START_NOT_STICKY
    }

    companion object {
        const val BATCH = 500
        val SCHEMA = mapOf("fields" to mapOf("name" to "title", "text" to "text", "batch" to "number"))

        fun documents(batch: Long) =
            (0 until BATCH).map {
                mapOf("id" to batch * BATCH + it, "name" to "Mug $it", "text" to "for coffee ".repeat(20), "batch" to batch)
            }
    }
}
