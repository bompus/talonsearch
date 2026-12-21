<?php

declare(strict_types=1);

namespace TalonSearch;

/** @internal Input handling shared by the HTTP and native clients. */
final class JsonBatches
{
    private const MAX_DOCS = 20_000;
    private const MAX_BYTES = 16 * 1024 * 1024;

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
