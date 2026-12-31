<?php

declare(strict_types=1);

namespace TalonSearch;

/** @internal Input handling shared by the HTTP and native clients. */
final class JsonBatches
{
    private const MAX_DOCS = 20_000;
    private const MAX_BYTES = 16 * 1024 * 1024;
    private const SEARCH_OPTIONS = [
        'limit', 'offset', 'filter', 'exclude_terms', 'weights', 'need_exact_total', 'facets',
        'sort', 'after', 'group_by', 'enable_proximity_boost', 'highlight', 'include_docs',
        'highlight_pre', 'highlight_post', 'highlight_escape_html', 'snippet_chars', 'explain',
        'profile', 'allow_typos',
        'typed_words_first', 'suggest_spelling', 'strict_syntax', 'default_operator',
        'prefix_last_term', 'include_private', 'search_timeout_ms',
    ];
    private const IDS_OPTIONS = [
        'filter', 'exclude_terms', 'weights', 'allow_typos', 'strict_syntax', 'default_operator',
        'prefix_last_term', 'include_private', 'include_scores', 'typed_words_first', 'limit',
        'search_timeout_ms',
    ];
    private const COMPLETE_OPTIONS = ['limit', 'filter', 'include_private', 'search_timeout_ms'];

    /**
     * Yields JSON arrays small enough for one request. Accepts one document (an array with string
     * keys), a list of them, or any iterable such as a generator over a database cursor.
     *
     * @param iterable<mixed> $docs
     * @return \Generator<string>
     */
    public static function of(iterable $docs): \Generator
    {
        if (is_array($docs) && $docs !== [] && !array_is_list($docs)) {
            $docs = [$docs];
        }
        $parts = [];
        $size = 0;
        foreach ($docs as $doc) {
            $json = json_encode($doc, JSON_THROW_ON_ERROR);
            if ($parts !== [] && (count($parts) >= self::MAX_DOCS || $size + strlen($json) > self::MAX_BYTES)) {
                yield '[' . implode(',', $parts) . ']';
                $parts = [];
                $size = 0;
            }
            $parts[] = $json;
            $size += strlen($json) + 1;
        }
        if ($parts !== []) {
            yield '[' . implode(',', $parts) . ']';
        }
    }

    /**
     * Refuses a search option that does not exist, and names the right one.
     *
     * @param array<mixed> $options
     */
    public static function checkSearchOptions(array $options): void
    {
        self::check('search', $options, self::SEARCH_OPTIONS);
    }

    /**
     * What `complete` sends: the options that were given, after a check of their names.
     *
     * @param array<mixed> $options
     * @return array<mixed>
     */
    public static function completeRequest(string $query, array $options): array
    {
        self::check('complete', $options, self::COMPLETE_OPTIONS);
        return self::dropEmptyFilter(['q' => $query] + array_filter($options, static fn(mixed $v): bool => $v !== null));
    }

    /**
     * The JSON that asks for the IDs of all documents that a search matches.
     *
     * @param string|array<mixed> $query
     * @param array<mixed> $options
     */
    public static function idsRequest(string|array $query, array $options): string
    {
        self::check('searchIds', $options, self::IDS_OPTIONS);
        $search = [is_string($query) ? 'q' : 'query' => $query];
        $given = array_filter($options, static fn(mixed $v): bool => $v !== null);
        return json_encode(self::dropEmptyFilter($search + $given), JSON_THROW_ON_ERROR);
    }

    /**
     * What a search of several indexes asks for, without their names.
     *
     * @param string|array<mixed> $query
     * @param array<mixed> $options
     * @return array<mixed>
     */
    public static function severalRequest(string|array $query, array $options): array
    {
        self::check('searchIndexes', $options, self::SEARCH_OPTIONS);
        $search = [is_string($query) ? 'q' : 'query' => $query];
        return self::dropEmptyFilter($search + array_filter($options, static fn(mixed $v): bool => $v !== null));
    }

    /** An ID above PHP_INT_MAX, which PHP reads as a negative number, becomes its exact text. */
    public static function unsigned(int $id): int|string
    {
        return $id < 0 ? sprintf('%u', $id) : $id;
    }

    /** Reads JSON from the engine. A whole number above PHP_INT_MAX becomes text, not a rounded float. */
    public static function decode(string $json): mixed
    {
        return json_decode($json, true, 512, JSON_THROW_ON_ERROR | JSON_BIGINT_AS_STRING);
    }

    /**
     * Reads what the engine packs: how many bytes of JSON follow, the JSON, then 8 bytes for each ID, low
     * byte first. Text IDs are in the JSON.
     *
     * @return array<string, mixed>
     */
    public static function readIds(string $packed): array
    {
        $jsonBytes = unpack('P', $packed)[1];
        /** @var array<string, mixed> $found */
        $found = self::decode(substr($packed, 8, $jsonBytes));
        if (!isset($found['ids']) && ($found['ok'] ?? true)) {
            $hasIds = strlen($packed) > 8 + $jsonBytes;
            $ids = $hasIds ? array_values(unpack('P*', $packed, 8 + $jsonBytes)) : [];
            // Unranked IDs rise (so any negative unsigned-overflow ID is last); scored IDs are ranked.
            $hasNegative = $hasIds && (isset($found['scores']) ? min($ids) < 0 : end($ids) < 0);
            $found['ids'] = $hasNegative ? array_map(self::unsigned(...), $ids) : $ids;
        }
        return $found;
    }

    /**
     * An empty PHP array becomes a JSON list, which is no filter for the engine.
     *
     * @param array<mixed> $request
     * @return array<mixed>
     */
    public static function dropEmptyFilter(array $request): array
    {
        if (($request['filter'] ?? null) === []) {
            unset($request['filter']);
        }
        return $request;
    }

    /**
     * @param array<mixed> $options
     * @param list<string> $known
     */
    private static function check(string $call, array $options, array $known): void
    {
        foreach ($options as $name => $_) {
            if (!in_array($name, $known, true)) {
                $hint = self::closestOption((string) $name, $known);
                throw new \InvalidArgumentException("{$call}: unknown option `{$name}`; {$hint}");
            }
        }
    }

    /**
     * Names the option that contains `$name`, is contained in it, or is at most two letters away.
     *
     * @param list<string> $options
     */
    private static function closestOption(string $name, array $options): string
    {
        $plain = static fn(string $s): string => strtolower(str_replace(['_', '-'], '', $s));
        $given = $plain($name);
        $best = null;
        $bestDistance = 3;
        foreach ($options as $option) {
            $known = $plain($option);
            $part = min(strlen($given), strlen($known)) >= 4
                && (str_contains($known, $given) || str_contains($given, $known));
            $distance = $given === $known ? 0 : ($part ? 1 : levenshtein($given, $known));
            if ($distance < $bestDistance && $distance < strlen($given)) {
                $best = $option;
                $bestDistance = $distance;
            }
        }
        return $best !== null
            ? "did you mean `{$best}`?"
            : 'the options are ' . implode(', ', $options) . '; a field to filter by goes into `filter`';
    }

    /** @param int|string|iterable<int|string> $ids @return list<int|string> */
    public static function ids(int|string|iterable $ids): array
    {
        $out = [];
        foreach (is_iterable($ids) ? $ids : [$ids] as $id) {
            if (!is_string($id) && (!is_int($id) || $id < 0)) {
                throw new \InvalidArgumentException(
                    'Document id must be a non-negative integer or a string, got ' . var_export($id, true),
                );
            }
            $out[] = $id;
        }
        return $out;
    }
}
