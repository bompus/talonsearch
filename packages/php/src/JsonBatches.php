<?php

declare(strict_types=1);

namespace TalonSearch;

/** @internal Input handling shared by the HTTP and native clients. */
final class JsonBatches
{
    private const MAX_DOCS = 20_000;
    private const MAX_BYTES = 16 * 1024 * 1024;
    private const SEARCH_OPTIONS = [
        'limit', 'offset', 'filter', 'exclude_terms', 'field_weights', 'sort_by', 'need_exact_total',
        'need_facets', 'enable_proximity_boost', 'highlight_body', 'include_docs', 'highlight_pre',
        'highlight_post', 'snippet_chars', 'explain', 'profile', 'correct_typos',
    ];
    private const FILTERS = [
        'tenant_id', 'tenant_ids', 'status', 'statuses', 'exclude_statuses', 'category', 'categories',
        'exclude_categories', 'year_min', 'year_max',
    ];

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
        foreach ($options as $name => $_) {
            if (!in_array($name, self::SEARCH_OPTIONS, true)) {
                $hint = in_array($name, self::FILTERS, true)
                    ? "write it as ['filter' => ['{$name}' => ...]]"
                    : self::closestOption((string) $name);
                throw new \InvalidArgumentException("search: unknown option `{$name}`; {$hint}");
            }
        }
    }

    /** Names the option that contains `$name`, is contained in it, or is at most two letters away. */
    private static function closestOption(string $name): string
    {
        $plain = static fn(string $s): string => strtolower(str_replace(['_', '-'], '', $s));
        $given = $plain($name);
        $best = null;
        $bestDistance = 3;
        foreach (self::SEARCH_OPTIONS as $option) {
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
            : 'the options are ' . implode(', ', self::SEARCH_OPTIONS);
    }

    /** @param int|string|iterable<int|string> $ids @return list<int|string> */
    public static function ids(int|string|iterable $ids): array
    {
        $out = [];
        foreach (is_iterable($ids) ? $ids : [$ids] as $id) {
            if (is_int($id) && $id < 0) {
                throw new \InvalidArgumentException('Document id must be a non-negative integer or a string');
            }
            $out[] = $id;
        }
        return $out;
    }
}
