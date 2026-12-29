# TalonSearch in an Android app

Search your app's data on the phone, without a server or a network. [Install the package](install.md#kotlin-on-android) first.

## A first search

Open the index once and keep it for as long as the app runs:

```kotlin
import android.content.Context
import io.github.bompus.talonsearch.SearchResult
import io.github.bompus.talonsearch.TalonNativeIndex
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

object Notes {
    private var index: TalonNativeIndex? = null

    @Synchronized
    private fun open(context: Context): TalonNativeIndex =
        index ?: TalonNativeIndex.openOrCreate(
            File(context.noBackupFilesDir, "notes"),
            mapOf("fields" to mapOf("name" to "title", "text" to "text", "folder" to "filter")),
        ).also { index = it }

    suspend fun save(context: Context, note: Map<String, Any?>) =
        withContext(Dispatchers.IO) { open(context).upsert(note) }

    suspend fun find(context: Context, words: String): SearchResult =
        withContext(Dispatchers.IO) {
            open(context).search(words) {
                limit = 20
                highlight = true
            }
        }
}
```

```kotlin
lifecycleScope.launch {
    Notes.save(context, mapOf("id" to 1, "name" to "Packing list", "text" to "Tent and mug", "folder" to "Trips"))
    for (hit in Notes.find(context, "mugs").hits) {
        println("${hit.id}: ${hit.highlightedTitle}") // 1: Packing list
    }
}
```

- **The list** says what each field of your documents is: [Your fields](fields.md).
- **A document** is a `Map`. A date becomes the text that `toString` gives: use `Instant` or `LocalDate`, whose texts the index reads, and not `java.util.Date`.
- **The calls** are those of TypeScript, such as `upsert`, `update`, `sync`, `delete`, `searchIds` and `complete`: [Adding and changing documents](documents.md), [Searching](searching.md). `fromConfig` and the HTTP client are not in this package.
- **The options of a search** go in its block, by the names of the other languages in camel case: `includeDocs` for `include_docs`. Inside a map, names stay as they are: `facets = listOf(mapOf("field" to "price", "buckets" to listOf(10, 50)))`.
- **Results** are classes. Read `hit.id` for a number or `hit.key` for a `text_id`. With `includeDocs = true`, `hit.doc` holds the document. Whole numbers in it are `Long` or, for larger values, `BigInteger`.

## Search options

Use `search("enamle") { allowTypos = true }` to find "enamel" too. Each entry in `similarWords` gives the original `word` and a list of `similar` spellings. This works with `searchIds` too.

To rank the exact form of a word first, add `"typed_words_first" to true` to the schema when you create the index. A search uses that setting unless you set `typedWordsFirst = false` in its block.

Searches and completions have a time limit of 2,000 ms. Set `searchTimeoutMs` to change it, or use zero for no limit.

## Threads

Every call waits until it is done. Open and write on `Dispatchers.IO` or a thread of your own, or the screen stands still meanwhile.

One index can be used from all threads, and searches run at the same time.

## Where to keep it

Use `noBackupFilesDir`. Your app can make the index again from its own data, while Android's backup would copy its files as they change. Don't use `cacheDir`, because Android empties it when the phone is full.

Only one open index can write to a folder. Another process of your app reads it at the same time with `openReadOnlyLive`.

You don't have to close an index before the app ends. Close it with `close()` before you delete its folder. One that nothing uses any more is closed when Android cleans up memory.

## When Android ends the app

Android ends apps without telling them, also in the middle of a write:

- **A write that returned** is there at the next start. `persist()` also protects it when the battery fails.
- **A write that was running** is there whole or not at all. One `upsert` or `update` writes up to 20,000 documents or 4 MB at once; a larger one is several writes, one after the other.
- **A `sync`** that was running has deleted nothing. Run it again.

Open the index as usual when the app starts again.

## Errors

A call that the engine refuses throws a `TalonSearchException`. Its message says what to change, and `code` is one of these:

| `code`            | What happened                                                          | What to do                                    |
| ----------------- | ---------------------------------------------------------------------- | --------------------------------------------- |
| `invalid_request` | A search or document is wrong, such as a field that is not in the list | Correct the call                              |
| `search_timeout`  | A search or completion took too long                                   | Narrow the search or raise `searchTimeoutMs`  |
| `index_damaged`   | The engine could not answer a search or read an index file             | Check the message before rebuilding the index |
| `error`           | The index cannot be opened or written, for example on a full phone     | Read the message                              |

If the message says that `typed_words_first` needs an index with that setting, leave the option out. The engine returns `index_damaged` in this case even when the files are intact.

A call after `close()` throws an `IllegalStateException`.

After an update of your app with a newer TalonSearch, `openOrCreate` can say that an earlier version made the index. `TalonNativeIndex.upgrade(dir)` opens it then, and builds it again from its own texts.

## Size

The native library adds about 3 to 4 MB to your app's download and takes 6 to 8 MB on the phone. Android App Bundles send each phone only the library for its processor.
