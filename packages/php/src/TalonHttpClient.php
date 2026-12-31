<?php

declare(strict_types=1);

namespace TalonSearch;

use CurlHandle;
use RuntimeException;

/**
 * Zero-dependency persistent HTTP/1.1 client for talonsearchd over TCP or Unix domain sockets.
 */
final class TalonHttpClient
{
    /** The most that the server takes in one `documents/get`. */
    private const MAX_GET_DOCS = 1000;

    private string $baseUrl;
    private ?string $unixSocket;
    private int $timeoutMs;
    /** @var array<string, string> */
    private array $headers;
    private ?CurlHandle $curl = null;

    /**
     * @param array<string, string> $headers
     */
    public function __construct(
        string $baseUrl = 'http://127.0.0.1:7700',
        ?string $unixSocket = null,
        int $timeoutMs = 10_000,
        array $headers = [],
    ) {
        if (!extension_loaded('curl')) {
            throw new RuntimeException('TalonHttpClient requires PHP ext-curl');
        }
        $this->baseUrl = rtrim($baseUrl, '/');
        $this->unixSocket = $unixSocket;
        $this->timeoutMs = max(1, $timeoutMs);
        $this->headers = $headers;
    }

    public function __destruct()
    {
        $this->close();
    }

    public function close(): void
    {
        if ($this->curl !== null) {
            if (PHP_VERSION_ID < 80500) {
                curl_close($this->curl);
            }
            $this->curl = null;
        }
    }

    /** @return array<string, mixed> */
    public function health(): array
    {
        return $this->requestJson('GET', '/health');
    }

    /** @return list<string> */
    public function listIndexes(): array
    {
        /** @var list<string> */
        return $this->requestJson('GET', '/indexes');
    }

    /**
     * @param array<string, mixed> $options Optional schema, jsonl_path, threads
     * @return array<string, mixed>
     */
    public function createIndex(string $name, array $options = []): array
    {
        if (array_key_exists('schema', $options) && $options['schema'] === []) {
            $options['schema'] = new \stdClass();
        }
        $body = $options === [] ? '{}' : json_encode($options, JSON_THROW_ON_ERROR);
        return $this->requestJson('POST', '/indexes/' . rawurlencode($name), $body);
    }

    /** @return array<string, mixed> */
    public function deleteIndex(string $name): array
    {
        return $this->requestJson('DELETE', '/indexes/' . rawurlencode($name));
    }

    /**
     * Note: PHP coerces integer-like JSON object keys (such as `"0"`) to `int` array keys.
     * Pass keys straight through to `setAlias()` or `deleteAlias()`, which accept `int|string`.
     *
     * @return array<int|string, string>
     */
    public function listAliases(): array
    {
        /** @var array<int|string, string> */
        return $this->requestJson('GET', '/aliases')['aliases'] ?? [];
    }

    /** @return array<string, mixed> */
    public function setAlias(int|string $alias, string $index): array
    {
        return $this->requestJson(
            'PUT',
            '/aliases/' . rawurlencode((string) $alias),
            json_encode(['index' => $index], JSON_THROW_ON_ERROR),
        );
    }

    /** @return array<string, mixed> */
    public function deleteAlias(int|string $alias): array
    {
        return $this->requestJson('DELETE', '/aliases/' . rawurlencode((string) $alias));
    }

    /** @return array<string, mixed> */
    public function stats(string $name): array
    {
        return $this->requestJson('GET', '/indexes/' . rawurlencode($name) . '/stats');
    }

    /**
     * `facets` counts the values of a `filter`, `number` or `date`, such as `['brand', ['field' => 'price',
     * 'buckets' => [10, 50]]]`, answered in `facets`. `sort` orders the hits by them: `['-price', 'id']`,
     * with `-` for the largest first. A full page has `next` when `sort` ends
     * with `id`: `after` takes it for the page after it, which can be empty.
     *
     * @param array<string, mixed> $options limit, offset, filter, weights, need_exact_total, facets, sort, after, enable_proximity_boost, highlight, include_docs, allow_typos, typed_words_first, suggest_spelling, strict_syntax, default_operator, prefix_last_term, include_private, search_timeout_ms (2000 when left out, 0 for no limit)
     * @return array<string, mixed>
     */
    public function search(string $index, string $query, array $options = []): array
    {
        JsonBatches::checkSearchOptions($options);
        $payload = JsonBatches::dropEmptyFilter(
            ['q' => $query] + array_filter($options, static fn(mixed $v): bool => $v !== null),
        );
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/search',
            json_encode($payload, JSON_THROW_ON_ERROR),
        );
    }

    /**
     * @param array<string, mixed> $request Structured SearchRequest with `query: { kind: ... }`
     * @return array<string, mixed>
     */
    public function searchStructured(string $index, array $request): array
    {
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/search',
            json_encode(JsonBatches::dropEmptyFilter($request), JSON_THROW_ON_ERROR),
        );
    }

    /**
     * @param list<array<string, mixed>> $requests
     * @return array<string, mixed>
     */
    public function msearch(string $index, array $requests): array
    {
        foreach ($requests as $request) {
            unset($request['q'], $request['query']);
            JsonBatches::checkSearchOptions($request);
        }
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/msearch',
            json_encode(['requests' => array_map(JsonBatches::dropEmptyFilter(...), array_values($requests))], JSON_THROW_ON_ERROR),
        );
    }

    /**
     * Runs up to 128 independent searches across different indexes in one HTTP round-trip.
     * Each item names its own `index` alongside normal search fields (`q` or `query`, `filter`,
     * `facets`, `sort`, `limit`, `include_private`, etc.).
     *
     * @param list<array<string, mixed>> $requests
     * @return array<string, mixed>
     */
    public function msearchIndexes(array $requests): array
    {
        foreach ($requests as $request) {
            if (!is_array($request) || !is_string($request['index'] ?? null) || $request['index'] === '') {
                throw new \InvalidArgumentException('msearchIndexes: each request requires a non-empty string `index`');
            }
            unset($request['index'], $request['q'], $request['query']);
            JsonBatches::checkSearchOptions($request);
        }
        return $this->requestJson(
            'POST',
            '/msearch',
            json_encode(['requests' => array_map(JsonBatches::dropEmptyFilter(...), array_values($requests))], JSON_THROW_ON_ERROR),
        );
    }

    /**
     * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages
     * them itself. They are all there unless you set `limit`. Numbers rise; text IDs have no order.
     * A number above PHP_INT_MAX comes as text.
     *
     * @param string|array<string, mixed> $query a search as text, or a structured one: `['kind' => ...]`
     * @param array<string, mixed> $options filter, exclude_terms, weights, allow_typos, strict_syntax, default_operator, prefix_last_term, include_private, limit, search_timeout_ms
     * @return array{ids: list<int|string>, total_hits: int, similar_words?: list<array{word: string, similar: list<string>}>}
     */
    public function searchIds(string $index, string|array $query, array $options = []): array
    {
        $request = JsonBatches::idsRequest($query, $options);
        $raw = $this->send('POST', self::route($index, 'ids'), $request, 'application/octet-stream');
        // Text IDs always come as JSON.
        return curl_getinfo($this->curl, CURLINFO_CONTENT_TYPE) === 'application/octet-stream'
            ? JsonBatches::readIds($raw)
            : JsonBatches::decode($raw);
    }

    /**
     * Completes the last word of a search while someone types it: `annual le` to `annual leave`.
     * Returns whole searches, the best first.
     *
     * @param array<string, mixed> $options limit (5 when left out, 20 at most), filter, search_timeout_ms
     * @return list<string>
     */
    public function complete(string $index, string $query, array $options = []): array
    {
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/complete',
            json_encode(JsonBatches::completeRequest($query, $options), JSON_THROW_ON_ERROR),
        )['completions'];
    }

    /**
     * Searches several indexes as if they were one, for example one for each year. Each hit says which
     * `index` it is from. A filter holds in all of them.
     *
     * @param list<string> $indexes
     * @param string|array<string, mixed> $query a search as text, or a structured one: `['kind' => ...]`
     * @param array<string, mixed> $options those of `search`
     * @return array<string, mixed>
     */
    public function searchIndexes(array $indexes, string|array $query, array $options = []): array
    {
        $body = ['indexes' => array_values($indexes)] + JsonBatches::severalRequest($query, $options);
        return $this->requestJson('POST', '/search', json_encode($body, JSON_THROW_ON_ERROR));
    }

    /**
     * Completes the last word of a search from several indexes. See `complete`.
     *
     * @param list<string> $indexes
     * @param array<string, mixed> $options limit (5 when left out, 20 at most), filter, search_timeout_ms
     * @return list<string>
     */
    public function completeIndexes(array $indexes, string $query, array $options = []): array
    {
        $body = ['indexes' => array_values($indexes)] + JsonBatches::completeRequest($query, $options);
        return $this->requestJson('POST', '/complete', json_encode($body, JSON_THROW_ON_ERROR))['completions'];
    }

    /**
     * Adds or replaces documents: one array with string keys, a list, or any iterable such as a
     * generator. Large inputs are written in batches, so an error partway leaves earlier batches
     * written. Returns how many were written.
     *
     * @param iterable<mixed> $docs
     */
    public function upsert(string $index, iterable $docs): int
    {
        $count = 0;
        foreach (JsonBatches::of($docs) as $json) {
            $count += (int) $this->requestJson('POST', self::route($index, 'documents'), $json)['count'];
        }
        return $count;
    }

    /**
     * Changes only the fields you pass: an ID and its changes, or documents carrying their ID.
     * IDs that are not stored come back in `missing`; they are never created.
     *
     * @param int|string|iterable<mixed> $idOrDocs
     * @param array<string, mixed>|null $changes
     * @return array{count: int, missing: list<int|string>}
     */
    public function update(string $index, int|string|iterable $idOrDocs, ?array $changes = null): array
    {
        $out = ['count' => 0, 'missing' => []];
        if (!is_iterable($idOrDocs)) {
            if ($changes === null) {
                throw new \InvalidArgumentException('update($index, $id, $changes) needs the fields to change');
            }
            [$id] = JsonBatches::ids($idOrDocs);
            try {
                $res = $this->requestJson(
                    'PATCH',
                    self::route($index, 'documents/' . rawurlencode((string) $id)),
                    json_encode((object) $changes, JSON_THROW_ON_ERROR),
                );
                $out['count'] = (int) $res['count'];
            } catch (TalonHttpException $e) {
                if ($e->errorCode !== 'document_not_found') {
                    throw $e;
                }
                $out['missing'] = [$id];
            }
            return $out;
        }
        foreach (JsonBatches::of($idOrDocs) as $json) {
            $res = $this->requestJson('PATCH', self::route($index, 'documents'), $json);
            $out['count'] += (int) $res['count'];
            array_push($out['missing'], ...$res['missing']);
        }
        return $out;
    }

    /**
     * Makes the index match `$docs` exactly: writes what changed and deletes what is missing.
     * Nothing is deleted unless every document arrives, and an empty input is refused unless
     * `$allowEmpty`. `$filter` limits which documents may be deleted.
     *
     * @param iterable<mixed> $docs
     * @param array<string, mixed> $filter
     * @return array{written: int, unchanged: int, deleted: int}
     */
    public function sync(string $index, iterable $docs, array $filter = [], bool $allowEmpty = false): array
    {
        $body = json_encode(['filter' => (object) $filter], JSON_THROW_ON_ERROR);
        $started = $this->requestJson('POST', self::route($index, 'sync'), $body);
        $route = self::route($index, 'sync/' . $started['sync_id']);
        try {
            foreach (JsonBatches::of($docs) as $json) {
                $this->requestJson('POST', $route, $json);
            }
            $res = $this->requestJson('POST', $route . '/commit', json_encode(['allow_empty' => $allowEmpty], JSON_THROW_ON_ERROR));
        } catch (\Throwable $e) {
            try {
                $this->requestJson('DELETE', $route);
            } catch (\Throwable) {
                // The original error matters more, and an abandoned sync deletes nothing.
            }
            throw $e;
        }
        return ['written' => (int) $res['written'], 'unchanged' => (int) $res['unchanged'], 'deleted' => (int) $res['deleted']];
    }

    /** @return array<string, mixed>|null */
    public function getDoc(string $index, int|string $id): ?array
    {
        [$id] = JsonBatches::ids($id);
        try {
            return $this->requestJson('GET', self::route($index, 'documents/' . rawurlencode((string) $id)));
        } catch (TalonHttpException $e) {
            if ($e->status === 404 && $e->errorCode === 'document_not_found') {
                return null;
            }
            throw $e;
        }
    }

    /**
     * One entry for each ID, in the same order, and null where there is no document. Asks for more
     * than 1,000 documents, or for very large ones, in several requests.
     *
     * @param iterable<int|string> $ids
     * @return list<array<string, mixed>|null>
     */
    public function getDocs(string $index, iterable $ids): array
    {
        $docs = [];
        foreach (array_chunk(JsonBatches::ids($ids), self::MAX_GET_DOCS) ?: [[]] as $some) {
            array_push($docs, ...$this->getSomeDocs($index, $some));
        }
        return $docs;
    }

    /**
     * @param list<int|string> $ids
     * @return list<array<string, mixed>|null>
     */
    private function getSomeDocs(string $index, array $ids): array
    {
        $body = json_encode(['ids' => $ids], JSON_THROW_ON_ERROR);
        try {
            /** @var list<array<string, mixed>|null> */
            return $this->requestJson('POST', self::route($index, 'documents/get'), $body)['docs'] ?? [];
        } catch (TalonHttpException $e) {
            if (count($ids) < 2 || $e->errorCode !== 'answer_too_large') {
                throw $e;
            }
        }
        $half = intdiv(count($ids), 2);
        return [...$this->getSomeDocs($index, array_slice($ids, 0, $half)), ...$this->getSomeDocs($index, array_slice($ids, $half))];
    }

    /**
     * Deletes one document or many. IDs that are not stored are ignored.
     *
     * @param int|string|iterable<int|string> $ids
     */
    public function delete(string $index, int|string|iterable $ids): int
    {
        $body = json_encode(['ids' => JsonBatches::ids($ids)], JSON_THROW_ON_ERROR);
        return (int) $this->requestJson('DELETE', self::route($index, 'documents'), $body)['count'];
    }

    private static function route(string $index, string $rest): string
    {
        return '/indexes/' . rawurlencode($index) . '/' . $rest;
    }

    /** Waits until every write that finished before the call survives a power loss. */
    public function persist(string $index): void
    {
        $this->requestJson('POST', '/indexes/' . rawurlencode($index) . '/persist', '{}');
    }

    /** @return array<string, mixed> */
    public function flush(string $index, ?int $threads = null): array
    {
        $body = $threads !== null ? json_encode(['threads' => max(1, $threads)], JSON_THROW_ON_ERROR) : '{}';
        return $this->requestJson('POST', '/indexes/' . rawurlencode($index) . '/flush', $body);
    }

    /** @return array<string, mixed> */
    public function compact(string $index, ?int $threads = null): array
    {
        $body = $threads !== null ? json_encode(['threads' => max(1, $threads)], JSON_THROW_ON_ERROR) : '{}';
        return $this->requestJson('POST', '/indexes/' . rawurlencode($index) . '/compact', $body);
    }

    /** @return array<string, mixed> */
    private function requestJson(string $method, string $path, ?string $body = null): array
    {
        $raw = $this->send($method, $path, $body, 'application/json');
        if ($raw === '') {
            return [];
        }
        try {
            $decoded = JsonBatches::decode($raw);
        } catch (\JsonException $e) {
            throw new RuntimeException('TalonSearch HTTP response was not valid JSON: ' . $e->getMessage(), 0, $e);
        }
        if (!is_array($decoded)) {
            throw new RuntimeException('TalonSearch HTTP response was not a JSON object');
        }
        /** @var array<string, mixed> $decoded */
        return $decoded;
    }

    /** Sends a request and returns the body of a good answer. */
    private function send(string $method, string $path, ?string $body, string $accept): string
    {
        if ($this->curl === null) {
            $ch = curl_init();
            if ($ch === false) {
                throw new RuntimeException('curl_init failed');
            }
            $this->curl = $ch;
        }
        $ch = $this->curl;
        curl_reset($ch);

        $headerLines = ['Accept: ' . $accept];
        foreach ($this->headers as $k => $v) {
            $headerLines[] = $k . ': ' . $v;
        }
        if ($body !== null) {
            $headerLines[] = 'Content-Type: application/json';
            $headerLines[] = 'Expect:'; // avoid 100-continue round-trip
        }

        $opts = [
            CURLOPT_URL => $this->baseUrl . $path,
            CURLOPT_CUSTOMREQUEST => $method,
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_TIMEOUT_MS => $this->timeoutMs,
            CURLOPT_HTTPHEADER => $headerLines,
            CURLOPT_HTTP_VERSION => CURL_HTTP_VERSION_1_1,
            CURLOPT_TCP_NODELAY => true,
        ];
        if ($this->unixSocket !== null) {
            $opts[CURLOPT_UNIX_SOCKET_PATH] = $this->unixSocket;
        }
        if ($body !== null) {
            $opts[CURLOPT_POSTFIELDS] = $body;
        }
        curl_setopt_array($ch, $opts);

        $raw = curl_exec($ch);
        if (!is_string($raw)) {
            $err = curl_error($ch);
            throw new RuntimeException('TalonSearch HTTP request failed: ' . $err);
        }
        $status = (int) curl_getinfo($ch, CURLINFO_RESPONSE_CODE);
        if ($status < 200 || $status >= 300) {
            $decoded = json_decode($raw, true);
            $code = is_array($decoded) && is_string($decoded['code'] ?? null)
                ? $decoded['code']
                : 'http_' . $status;
            $errMsg = is_array($decoded) && is_string($decoded['error'] ?? null)
                ? $decoded['error']
                : substr($raw, 0, 1000);
            throw new TalonHttpException(
                $status,
                $code,
                $raw,
                "TalonSearch HTTP {$status} ({$code}): {$errMsg}",
            );
        }
        return $raw;
    }
}
