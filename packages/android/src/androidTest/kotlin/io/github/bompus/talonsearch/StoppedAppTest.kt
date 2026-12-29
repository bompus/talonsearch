package io.github.bompus.talonsearch

import android.content.Intent
import android.os.Process
import android.os.SystemClock
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import kotlin.random.Random
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** Android ends an app without telling it, also while it writes. */
class StoppedAppTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val dir = File(context.noBackupFilesDir, "stopped")
    private val pid = File(dir, "pid")
    private val writer = Intent(context, WriterService::class.java).putExtra("dir", dir.path)

    @Test
    fun whatWasWrittenIsThereAndNoWriteIsThereInPart() {
        dir.deleteRecursively()
        dir.mkdirs()
        var before = 0L
        repeat(20) { round ->
            startWriter()
            Thread.sleep(Random.nextLong(300))
            stopWriter()
            val done = File(dir, "done").readLines().last().toLong() + 1
            open().use { index ->
                val documents = index.stats().documents
                assertEquals("round $round", 0, documents % WriterService.BATCH)
                val batches = documents / WriterService.BATCH
                assertTrue("round $round: $batches batches, $done returned", batches in done..done + 1)
                assertTrue("round $round: nothing new", batches > before)
                before = batches
                val counted = index.search("coffee") {
                    facets = listOf(mapOf("field" to "batch", "limit" to 1000))
                    needExactTotal = true
                }
                assertEquals(documents, counted.totalHits)
                assertTrue(counted.facets.getValue("batch").values.all { it.count == WriterService.BATCH.toLong() })
                assertEquals("Mug 3", index.getDoc((batches - 1) * WriterService.BATCH + 3)!!["name"])
            }
        }
    }

    private fun startWriter() {
        pid.delete()
        File(dir, "done").delete()
        context.startService(writer)
        val until = SystemClock.elapsedRealtime() + 20_000
        while (!File(dir, "done").run { exists() && length() > 0 }) {
            check(SystemClock.elapsedRealtime() < until) { "the writer does not start" }
            Thread.sleep(5)
        }
    }

    private fun stopWriter() {
        // Its thread goes on, but older versions of Android would start a service again whose process ended.
        context.stopService(writer)
        Process.killProcess(pid.readText().toInt())
    }

    /** The process is still ending for a moment, and has the lock on the folder until then. */
    private fun open(): TalonNativeIndex {
        val until = SystemClock.elapsedRealtime() + 2_000
        while (true) {
            try {
                return TalonNativeIndex.open(File(dir, "index"))
            } catch (e: TalonSearchException) {
                if ("another writer" !in e.message!! || SystemClock.elapsedRealtime() > until) throw e
                Thread.sleep(1)
            }
        }
    }
}
