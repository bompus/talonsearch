package io.github.bompus.talonsearch

import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class TalonNativeIndexTest {
    private val dir =
        File(InstrumentationRegistry.getInstrumentation().targetContext.noBackupFilesDir, "calls")
            .apply { deleteRecursively() }

    private val shop =
        mapOf(
            "fields" to
                mapOf(
                    "name" to mapOf("is" to "title", "weight" to 5),
                    "about" to "text",
                    "brand" to "filter",
                    "price" to "number",
                    "added" to "date",
                    "shop" to "customer",
                    "image" to "keep",
                )
        )
    private val mug =
        mapOf("id" to 1, "name" to "Enamel mug", "about" to "For camping", "brand" to "Acme", "price" to 9.5, "shop" to 7)
    private val plate = mapOf("id" to 2, "name" to "Tin plate", "about" to "For camping", "brand" to "Bolt", "price" to 8, "shop" to 7)
    private val cup = mapOf("id" to 3, "name" to "Cup", "about" to "A small mug", "brand" to "Acme", "price" to 4, "shop" to 8)

    private fun shop(name: String = "shop") = TalonNativeIndex.openOrCreate(File(dir, name), shop)

    @After
    fun clean() {
        dir.deleteRecursively()
    }

    @Test
    fun searchesWithEveryOption() {
        shop().use { index ->
            assertEquals(3, index.upsert(listOf(mug, plate, cup)))
            val found =
                index.search("mugs") {
                    limit = 5
                    filter = mapOf("price" to mapOf("max" to 20))
                    highlight = true
                    highlightPre = "["
                    highlightPost = "]"
                    includeDocs = true
                    explain = true
                    profile = true
                    needExactTotal = true
                    facets = listOf("brand", mapOf("field" to "price", "buckets" to listOf(5)))
                }
            assertEquals(2, found.totalHits)
            val hit = found.hits.first()
            assertEquals(1, hit.id)
            assertNull(hit.key)
            assertEquals("Enamel [mug]", hit.highlightedTitle)
            assertEquals("A small [mug]", found.hits[1].snippet)
            assertTrue(hit.score > found.hits[1].score)
            assertEquals(mug.mapValues { (_, v) -> if (v is Int) v.toLong() else v }, hit.doc)
            assertTrue(hit.explanation!!.isNotEmpty() && found.profile!!.isNotEmpty())
            val brand = found.facets.getValue("brand")
            assertEquals(listOf("Acme" to 2L), brand.values.map { it.value to it.count })
            assertEquals(listOf(1L, 1L), found.facets.getValue("price").ranges.map { it.count })
            assertEquals(9.5, found.facets.getValue("price").highest)

            val near = index.search("enamle") { allowTypos = true }
            assertEquals(1, near.hits.single().id)
            assertEquals("enamle", near.similarWords.single().word)
            assertEquals(listOf("enamel"), near.similarWords.single().similar)
            val ids = index.searchIds("enamle") {
                allowTypos = true
                searchTimeoutMs = 0
            }
            assertArrayEquals(longArrayOf(1), ids.ids)
            assertEquals(listOf("enamel"), ids.similarWords.single().similar)
            assertEquals("camping", index.search("campnig") { suggestSpelling = true }.didYouMean)
            assertTrue(index.search("bicycle") { explain = true }.noHits!!.containsKey("reason"))
            assertEquals(listOf(2L), index.search("camping") { excludeTerms = listOf("mug") }.hits.map { it.id })
            val prefix = mapOf("query" to mapOf("kind" to "prefix", "prefix" to "pla"))
            assertEquals(2, index.searchStructured(prefix).hits.single().id)
            assertEquals(listOf(1L, 2L), index.msearch(listOf(prefix, mapOf("q" to "mug", "limit" to 1))).map { it.totalHits }.sorted())
            assertEquals(listOf("camping"), index.complete("cam", searchTimeoutMs = 0))
            val counts = index.search("*") {
                facets = listOf(mapOf("field" to "brand", "limit" to 1))
            }.facets.getValue("brand")
            assertEquals(1, counts.leftOut.values)
            assertEquals(1, counts.leftOut.documents)
        }
    }

    @Test
    fun inheritsTypedWordsFirstUnlessTheSearchOverridesIt() {
        TalonNativeIndex.createEmpty(dir, mapOf("typed_words_first" to true)).use { index ->
            index.upsert(listOf(mapOf("id" to 1, "title" to "jumps"), mapOf("id" to 2, "title" to "jumping")))
            assertEquals(2, index.search("jumping") { searchTimeoutMs = 0 }.hits.first().id)
            assertEquals(1, index.search("jumping") { typedWordsFirst = false }.hits.first().id)
        }
    }

    @Test
    fun pagesThroughASortedSearch() {
        shop().use { index ->
            index.upsert(listOf(mug, plate, cup))
            val seen = mutableListOf<Long>()
            var page: List<Any?>? = null
            do {
                val found =
                    index.search("*") {
                        limit = 1
                        sort = listOf("-price", "id")
                        after = page
                    }
                seen += found.hits.map { it.id }
                page = found.next
            } while (page != null)
            assertEquals(listOf(1L, 2L, 3L), seen)
        }
    }

    @Test
    fun updatesSyncsAndDeletes() {
        shop().use { index ->
            index.upsert(listOf(mug, plate, cup))
            assertEquals(1, index.update(1, mapOf("price" to 12)).count)
            assertEquals("Enamel mug", index.getDoc(1)!!["name"])
            val report = index.update(listOf(mapOf("id" to 2, "price" to 1), mapOf("id" to 99, "price" to 1)))
            assertEquals(1, report.count)
            assertEquals(listOf(99L), report.missing)

            val synced = index.sync(listOf(plate), mapOf("shop" to 7))
            assertEquals(listOf(1L, 0L, 1L), listOf(synced.written, synced.unchanged, synced.deleted))
            assertEquals(listOf(null, 2L, 3L), index.getDocs(listOf(1L, 2L, 3L)).map { it?.get("id") })
            assertThrows(TalonSearchException::class.java) { index.sync(emptyList()) }
            assertThrows(ArithmeticException::class.java) {
                index.sync(sequence { yield(plate); throw ArithmeticException() }.asIterable())
            }
            assertEquals(2, index.stats().documents)
            index.delete(listOf(2L, 77L))
            index.delete(3)
            assertEquals(0, index.stats().documents)
        }
    }

    @Test
    fun findsAllIds() {
        shop().use { index ->
            // More than one batch.
            index.upsert((1L..50_000L).asSequence().map { mapOf("id" to it, "name" to "mug", "price" to it % 10) }.asIterable())
            index.flush()
            index.persist()
            index.compact()
            val found = index.searchIds("mug") { filter = mapOf("price" to 3) }
            assertEquals(5_000, found.totalHits)
            assertArrayEquals(LongArray(5_000) { it * 10L + 3 }, found.ids)
            assertEquals(0, index.searchIds(mapOf("kind" to "match_all")) { limit = 0 }.ids.size)
            val stats = index.stats()
            assertEquals(listOf(50_000L, 0L, 1L), listOf(stats.documents, stats.l0Docs, stats.segmentCount))
        }
    }

    @Test
    fun hasTextIds() {
        val schema = mapOf("fields" to mapOf("slug" to "text_id", "name" to "title"))
        TalonNativeIndex.createEmpty(dir, schema).use { index ->
            index.upsert(mapOf("slug" to "a/1", "name" to "mug"))
            val hit = index.search("mug").hits.single()
            assertEquals("a/1", hit.key)
            assertTrue(assertThrows(IllegalStateException::class.java) { hit.id }.message!!.contains("key"))
            assertEquals(listOf("a/1"), index.searchIds("mug").keys)
            assertEquals(1, index.update("a/1", mapOf("name" to "cup")).count)
            index.flush()
        }
        TalonNativeIndex.open(dir).use { index ->
            assertEquals(schema["fields"], index.stats().schema["fields"])
            assertEquals("cup", index.getDoc("a/1")!!["name"])
            assertEquals(listOf("a/1"), index.searchIds("cup").keys)
            index.delete("a/1")
            assertNull(index.getDoc("a/1"))
        }
    }

    @Test
    fun searchesSeveralAsOne() {
        shop("old").use { old ->
            shop("new").use { new ->
                old.upsert(mug)
                new.upsert(cup)
                val both = mapOf("old" to old, "new" to new)
                val found = TalonNativeIndex.searchIndexes(both, "mug") { filter = mapOf("brand" to "Acme") }
                assertEquals(setOf("old" to 1L, "new" to 3L), found.hits.map { it.index to it.id }.toSet())
                assertEquals(listOf("mug"), TalonNativeIndex.completeIndexes(both, "mu", searchTimeoutMs = 0))
                new.close()
                assertThrows(IllegalStateException::class.java) { TalonNativeIndex.searchIndexes(both, "mug") }
            }
        }
    }

    @Test
    fun keepsTextsAndNumbersAsTheyWere() {
        val schema = mapOf("fields" to mapOf("name" to "title", "more" to "keep"))
        TalonNativeIndex.openOrCreate(File(dir, "Bücher 😀"), schema).use { index ->
            val texts = listOf("a\"b\\c\n\t\u0000\u0001\u007f\u2028", "Größe 😀 日本", "")
            val more = listOf(texts, Long.MAX_VALUE, 0.1, -1e300, true, null, mapOf("x" to emptyList<Any>()))
            index.upsert(mapOf("id" to 1, "name" to "Größe 😀", "more" to more))
            assertEquals(more, index.getDoc(1)!!["more"])
            assertEquals("<mark>Größe</mark> 😀", index.search("größe 😀") { highlight = true }.hits.single().highlightedTitle)
            index.upsert(mapOf("id" to 2, "name" to longArrayOf(4, 5), "more" to arrayOf<Any>("a", 'b')))
            assertEquals(listOf("a", "b"), index.getDoc(2)!!["more"])
            index.upsert(mapOf("id" to 5, "name" to "salt & <b>"))
            assertEquals("<mark>salt</mark> &amp; &lt;b&gt;", index.search("salt") { highlight = true }.hits.single().highlightedTitle)
            val asText = index.search("salt") { highlight = true; highlightEscapeHtml = false }
            assertEquals("<mark>salt</mark> & <b>", asText.hits.single().highlightedTitle)
            // Half of a sign, as when a text is cut in the wrong place.
            index.upsert(mapOf("id" to 3, "name" to "cut \ud83d"))
            assertEquals("cut ?", index.getDoc(3)!!["name"])
            assertThrows(IllegalArgumentException::class.java) { index.upsert(mapOf("id" to 4, "more" to Double.NaN)) }
            // Larger than a Long.
            index.upsert(mapOf("id" to ULong.MAX_VALUE, "name" to "mug", "more" to 42u))
            val doc = index.search("mug") { includeDocs = true }.hits.single().doc!!
            assertEquals(ULong.MAX_VALUE.toString().toBigInteger(), doc["id"])
            assertEquals(42L, doc["more"])
            assertThrows(IllegalStateException::class.java) { index.search("mug").hits.single().id }
            assertThrows(IllegalStateException::class.java) { index.searchIds("mug") }
        }
    }

    @Test
    fun saysWhatIsWrong() {
        shop().use { index ->
            index.upsert(mug)
            fun code(message: String, call: () -> Unit): String {
                val error = assertThrows(TalonSearchException::class.java) { call() }
                assertTrue(error.message, error.message!!.contains(message))
                return error.code
            }
            assertEquals("invalid_request", code("did you mean `name`?") { index.upsert(mapOf("id" to 5, "nmae" to "x")) })
            assertEquals("invalid_request", code("whole number") { index.getDoc(-1) })
            assertEquals("invalid_request", code("`typed_words_first` needs an index with that setting") { index.search("mug") { typedWordsFirst = true } })
            // A customer that got lost on the way must not become all of them.
            assertEquals("invalid_request", code("shop") { index.search("mug") { filter = mapOf("shop" to null) } })
            code("shop") { index.sync(listOf(mug), mapOf("shop" to null)) }
            code("no partner") { index.search("\"mug") { strictSyntax = true } }
            code("date") { index.upsert(mapOf("id" to 5, "added" to java.util.Date())) }
            assertEquals("error", code("") { shop() })
            code("") { TalonNativeIndex.open(File(dir, "none")) }
            code("") { TalonNativeIndex.createEmpty(File(dir, "bad"), mapOf("fields" to mapOf("a" to "titel"))) }
            // Threads of Java have small stacks.
            for (deep in listOf("(".repeat(200_000) + "mug", "-(".repeat(100_000), "\"".repeat(100_001))) {
                runCatching { index.search(deep) }.exceptionOrNull()?.let { if (it !is TalonSearchException) throw it }
            }
            val nested = generateSequence<Any>("x") { listOf(it) }.elementAt(1_000)
            code("") { index.upsert(mapOf("id" to 6, "image" to nested)) }
            assertThrows(TalonSearchException::class.java) { index.searchStructured(mapOf("op" to "delete", "ids" to listOf(1))) }
            assertEquals(1, index.search("mug").hits.single().id)
        }
    }

    @Test
    fun opensInEveryWay() {
        dir.mkdirs()
        val lines = File(dir, "docs.jsonl").apply { writeText("{\"id\":1,\"title\":\"mug\"}\n{\"id\":2,\"title\":\"cup\"}\n") }
        val home = File(dir, "built")
        TalonNativeIndex.buildAndOpen(lines, home).use { writer ->
            TalonNativeIndex.openReadOnlyLive(home).use { reader ->
                writer.upsert(mapOf("id" to 3, "title" to "mug"))
                assertEquals(2, reader.search("mug").totalHits)
                assertThrows(TalonSearchException::class.java) { reader.delete(1) }
            }
        }
        TalonNativeIndex.upgrade(home).use { assertEquals(3, it.stats().documents) }
        assertTrue(TalonNativeIndex.version().matches(Regex("\\d+\\.\\d+\\.\\d+.*")))
    }

    @Test
    fun closesWhileOthersSearch() {
        val index = shop()
        index.upsert((1..5_000).map { mapOf("id" to it, "name" to "mug $it") })
        val pool = Executors.newFixedThreadPool(8)
        val searches =
            (1..8).map {
                pool.submit(
                    Callable {
                        var count = 0
                        try {
                            while (true) {
                                assertEquals(5_000, index.search("mug") { needExactTotal = true }.totalHits)
                                count++
                            }
                        } catch (e: IllegalStateException) {
                            assertEquals("this index is closed", e.message)
                        }
                        count
                    }
                )
            }
        Thread.sleep(300)
        index.close()
        index.close()
        assertTrue(searches.sumOf { it.get() } > 8)
        pool.shutdown()
        shop().close()
    }

    @Test
    fun anIndexThatNobodyHoldsIsClosed() {
        shop().upsert(mug)
        val until = System.nanoTime() + 20_000_000_000
        while (true) {
            Runtime.getRuntime().gc()
            Runtime.getRuntime().runFinalization()
            val again = runCatching { shop() }.getOrNull()
            if (again != null) return again.close()
            check(System.nanoTime() < until) { "the folder is still in use" }
            Thread.sleep(50)
        }
    }
}
