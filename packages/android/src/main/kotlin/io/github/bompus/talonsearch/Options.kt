package io.github.bompus.talonsearch

/** What decides which documents a search finds. */
public sealed class MatchOptions {
    /** Conditions by the names of your fields: `mapOf("brand" to "Acme", "price" to mapOf("max" to 20))`. */
    public var filter: Map<String, Any?> = emptyMap()
    public var excludeTerms: List<String> = emptyList()

    /** How much a match counts, by the names of your fields. */
    public var weights: Map<String, Number> = emptyMap()

    /** Also finds similar spellings of rare or missing words. */
    public var allowTypos: Boolean = false

    /** Stop after this many milliseconds. The default is 2,000 and zero sets no limit. */
    public var searchTimeoutMs: Long? = null

    /** Refuses a query with a sign that has no effect, such as an open quote. */
    public var strictSyntax: Boolean = false

    /** How adjacent words in a text query combine when no AND/OR is written (`"or"` or `"and"`). */
    public var defaultOperator: String? = null

    /** Turns a trailing plain word (at least 2 letters, no trailing space) into a prefix search that ranks exact matches first. */
    public var prefixLastTerm: Boolean = false
    /** Opt in to searching `private` text fields and returning them in `includeDocs`. */
    public var includePrivate: Boolean = false

    internal open fun toJson(): Map<String, Any?> =
        mapOf(
            "filter" to filter,
            "exclude_terms" to excludeTerms,
            "weights" to weights,
            "allow_typos" to allowTypos,
            "strict_syntax" to strictSyntax,
            "prefix_last_term" to prefixLastTerm,
            "include_private" to includePrivate,
        ) + listOfNotNull(
            defaultOperator?.let { "default_operator" to it },
            searchTimeoutMs?.let { "search_timeout_ms" to it },
        )
}

/** Options of [TalonNativeIndex.searchIds]. */
public class IdsOptions internal constructor() : MatchOptions() {
    /** The most IDs to return: all when it is null, and 0 only counts. */
    public var limit: Long? = null

    /** Returns matching IDs ranked by descending BM25F relevance alongside [MatchingIds.scores]. */
    public var includeScores: Boolean = false

    /** Rank the typed form first when [includeScores] is true. Inherits the index setting when null. */
    public var typedWordsFirst: Boolean? = null

    override fun toJson(): Map<String, Any?> =
        super.toJson() +
            listOfNotNull(
                limit?.let { "limit" to it },
                if (includeScores) "include_scores" to true else null,
                typedWordsFirst?.let { "typed_words_first" to it },
            )
}

/** Options of [TalonNativeIndex.search]. */
public class SearchOptions internal constructor() : MatchOptions() {
    public var limit: Int = 20
    public var offset: Int = 0

    /** Counts all matches, also when that takes longer than finding the best. */
    public var needExactTotal: Boolean = false

    /** Counts the values of a `filter`, `number` or `date`: `listOf("brand")`. See [SearchResult.facets]. */
    public var facets: List<Any> = emptyList()

    /** Orders the hits: `listOf("-price", "id")`, with `-` for the largest first. */
    public var sort: List<String> = emptyList()

    /** [SearchResult.next] of a page, for the page after it. [sort] must end with `id`. */
    public var after: List<Any?>? = null
    public var enableProximityBoost: Boolean = true

    /** Adds [SearchHit.snippet] and [SearchHit.highlightedTitle]. */
    public var highlight: Boolean = false

    /** HTML-escapes document text in [SearchHit.snippet] and [SearchHit.highlightedTitle]. */
    public var highlightEscapeHtml: Boolean = false

    /** Adds [SearchHit.doc]. */
    public var includeDocs: Boolean = false
    public var highlightPre: String = "<mark>"
    public var highlightPost: String = "</mark>"

    /** The most characters of text in a snippet, from 24 to 4096. */
    public var snippetChars: Int = 180

    /** Says how the score of a hit came about, or why nothing was found. */
    public var explain: Boolean = false

    /** Adds [SearchResult.profile]: where the time went. */
    public var profile: Boolean = false

    /** Rank the typed form first. Inherits the index setting, which must be on to request true. */
    public var typedWordsFirst: Boolean? = null

    /** Adds [SearchResult.didYouMean]. */
    public var suggestSpelling: Boolean = false

    override fun toJson(): Map<String, Any?> =
        super.toJson() +
            mapOf(
                "limit" to limit,
                "offset" to offset,
                "need_exact_total" to needExactTotal,
                "facets" to facets,
                "sort" to sort,
                "enable_proximity_boost" to enableProximityBoost,
                "highlight" to highlight,
                "include_docs" to includeDocs,
                "highlight_pre" to highlightPre,
                "highlight_post" to highlightPost,
                "snippet_chars" to snippetChars,
                "explain" to explain,
                "profile" to profile,
                "suggest_spelling" to suggestSpelling,
            ) +
            listOfNotNull(
                after?.let { "after" to it },
                typedWordsFirst?.let { "typed_words_first" to it },
                if (highlightEscapeHtml) "highlight_escape_html" to true else null,
            )
}
