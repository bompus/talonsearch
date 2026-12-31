package io.github.bompus.talonsearch

/** An error of the engine. [code] is `invalid_request`, `search_timeout`, `index_damaged` or `error`. */
public class TalonSearchException internal constructor(message: String, public val code: String) :
    RuntimeException(message)

/** An answer of the engine, whose properties are the names of its JSON. [toString] shows all of it. */
public sealed class Answer(internal val json: Map<String, Any?>) {
    override fun toString(): String = json.toString()

    internal fun long(name: String): Long = (json[name] as Number).toLong()

    @Suppress("UNCHECKED_CAST")
    internal fun <T> get(name: String): T = json[name] as T

    internal fun <T> list(name: String, read: (Map<String, Any?>) -> T): List<T> =
        get<List<Map<String, Any?>>?>(name).orEmpty().map(read)
}

public class SearchResult internal constructor(json: Map<String, Any?>) : Answer(json) {
    public val hits: List<SearchHit> = list("hits", ::SearchHit)
    public val totalHits: Long get() = long("total_hits")

    /** What [SearchOptions.facets] counted, by the names of the fields. */
    public val facets: Map<String, FieldCounts>
        get() = get<Map<String, Map<String, Any?>>?>("facets").orEmpty().mapValues { FieldCounts(it.value) }

    /** After a full page of a [SearchOptions.sort] that ends with `id`: [SearchOptions.after] of the next. */
    public val next: List<Any?>? get() = get("next")

    /** Words that [MatchOptions.allowTypos] matched with other spellings. */
    public val similarWords: List<SimilarWords> get() = list("similar_words", ::SimilarWords)

    /** The whole search spelled another way, with [SearchOptions.suggestSpelling]. */
    public val didYouMean: String? get() = get("did_you_mean")

    /** Why nothing was found, with [SearchOptions.explain]. */
    public val noHits: Map<String, Any?>? get() = get("no_hits")
    public val profile: Map<String, Any?>? get() = get("profile")
}

public class SearchHit internal constructor(json: Map<String, Any?>) : Answer(json) {
    /** The ID of the document. An index with `text_id` has it in [key]. */
    public val id: Long
        get() =
            checkNotNull(json["id"] as? Long) {
                "the ID ${json["id"]} is ${if (key == null) "larger than a Long" else "a text: read `key`"}"
            }

    /** The ID of the document in an index with `text_id`. */
    public val key: String? get() = json["id"] as? String
    public val score: Float get() = (json["score"] as Number).toFloat()

    /** The name of the index that it is from, in a search of several. */
    public val index: String? get() = get("index")

    /** The part of the text with the best matches, marked. */
    public val snippet: String? get() = get("snippet")

    /** The whole title, with its matches marked. */
    public val highlightedTitle: String? get() = get("highlighted_title")
    public val doc: Map<String, Any?>? get() = get("doc")
    public val explanation: Map<String, Any?>? get() = get("explanation")
}

/** What a search counted of one field. */
public class FieldCounts internal constructor(json: Map<String, Any?>) : Answer(json) {
    /** The most common first. Empty with `buckets` and `every`. */
    public val values: List<ValueCount> get() = list("values", ::ValueCount)
    public val ranges: List<RangeCount> get() = list("ranges", ::RangeCount)

    /** The lowest and highest of all documents found, for numbers and dates. */
    public val lowest: Any? get() = json["lowest"]
    public val highest: Any? get() = json["highest"]

    /** Values beyond the requested limit and documents with none of the listed values. */
    public val leftOut: LeftOut get() = LeftOut(get("left_out"))

    /** How many documents have no value in the field. */
    public val withoutValue: Long get() = long("without_value")
}

public class LeftOut internal constructor(json: Map<String, Any?>) : Answer(json) {
    public val values: Long get() = long("values")
    public val documents: Long get() = long("documents")
}

public class ValueCount internal constructor(json: Map<String, Any?>) : Answer(json) {
    public val value: Any? get() = json["value"]
    public val count: Long get() = long("count")
}

/** How many documents have a value from [from] up to but not including [to]. A null end is open. */
public class RangeCount internal constructor(json: Map<String, Any?>) : Answer(json) {
    public val from: Any? get() = json["from"]
    public val to: Any? get() = json["to"]
    public val count: Long get() = long("count")
}

/** A search word and the similar spellings also searched for, nearest first. */
public class SimilarWords internal constructor(json: Map<String, Any?>) : Answer(json) {
    public val word: String get() = get("word")
    public val similar: List<String> get() = get("similar")
}

/** The IDs of all documents that a search matches, unranked by default or ranked when [IdsOptions.includeScores] is true. */
public class MatchingIds internal constructor(json: Map<String, Any?>, numbers: LongArray) : Answer(json) {
    /** Rising when unranked, or descending by relevance when [scores] is non-null. Empty in an index with `text_id`. */
    public val ids: LongArray = numbers

    /** The IDs in an index with `text_id`. */
    public val keys: List<String> get() = get<List<String>?>("ids").orEmpty()

    /** Parallel BM25F relevance scores in descending order when [IdsOptions.includeScores] is true, or null otherwise. */
    public val scores: FloatArray?
        get() = get<List<Number>?>("scores")?.let { list -> FloatArray(list.size) { list[it].toFloat() } }

    public val totalHits: Long get() = long("total_hits")
    public val similarWords: List<SimilarWords> get() = list("similar_words", ::SimilarWords)
}

/** How many documents an update changed, and the IDs that are not stored, which it never creates. */
public class UpdateReport internal constructor(public val count: Int, public val missing: List<Any>)

public class SyncReport internal constructor(json: Map<String, Any?>) : Answer(json) {
    /** Documents added or changed. */
    public val written: Long get() = long("written")

    /** Documents already stored with the same content. */
    public val unchanged: Long get() = long("unchanged")

    /** Documents removed, because the sync did not have them. */
    public val deleted: Long get() = long("deleted")
}

public class IndexStats internal constructor(json: Map<String, Any?>) : Answer(json) {
    /** All that a search can find, on disk and in memory. */
    public val documents: Long get() = long("documents")

    /** Those in memory. They are in a file too, and survive the end of the app. */
    public val l0Docs: Long get() = long("l0_docs")
    public val segmentCount: Long get() = long("segment_count")
    public val schema: Map<String, Any?> get() = get("schema")
    public val meta: Map<String, Any?> get() = get("meta")
}
