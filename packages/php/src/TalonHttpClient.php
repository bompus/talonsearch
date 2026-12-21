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

    /** @return array<string, mixed> */
    public function stats(string $name): array
    {
        return $this->requestJson('GET', '/indexes/' . rawurlencode($name) . '/stats');
    }

    /**
     * @param array<string, mixed> $options limit, offset, filter, need_exact_total, need_facets, enable_proximity_boost, highlight_body, include_docs
     * @return array<string, mixed>
     */
    public function search(string $index, string $query, array $options = []): array
    {
        $payload = ['q' => $query];
        foreach (
            [
                'limit',
                'offset',
                'filter',
                'exclude_terms',
                'field_weights',
                'sort_by',
                'need_exact_total',
                'need_facets',
                'enable_proximity_boost',
                'highlight_body',
                'include_docs',
                'highlight_pre',
                'highlight_post',
                'snippet_chars',
                'explain',
            ] as $key
        ) {
            if (array_key_exists($key, $options) && $options[$key] !== null) {
                $val = $options[$key];
                if ($key === 'filter' && $val === []) {
                    $val = new \stdClass();
                }
                $payload[$key] = $val;
            }
        }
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
            json_encode($request, JSON_THROW_ON_ERROR),
        );
    }

    /**
     * @param list<array<string, mixed>> $requests
     * @return array<string, mixed>
     */
    public function msearch(string $index, array $requests): array
    {
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/msearch',
            json_encode(['requests' => array_values($requests)], JSON_THROW_ON_ERROR),
        );
    }

    /**
     * Upsert a single document object or a list of document objects.
     *
     * @param array<int|string, mixed> $docOrDocs
     * @return array<string, mixed>
     */
    public function upsert(string $index, array $docOrDocs): array
    {
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/documents',
            json_encode($docOrDocs, JSON_THROW_ON_ERROR),
        );
    }

    /**
     * Build and commit a batch directly as a new immutable sorted segment (zero WAL/L0 overhead).
     *
     * @param list<array<string, mixed>> $docs
     * @return array<string, mixed>
     */
    public function ingestSegment(string $index, array $docs, ?int $threads = null): array
    {
        $qs = 'mode=segment' . ($threads !== null ? '&threads=' . max(1, $threads) : '');
        return $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/documents?' . $qs,
            json_encode(array_values($docs), JSON_THROW_ON_ERROR),
        );
    }

    /** @return array<string, mixed>|null */
    public function getDoc(string $index, int $id): ?array
    {
        if ($id < 0) {
            throw new \InvalidArgumentException('Document id must be a non-negative integer');
        }
        try {
            return $this->requestJson('GET', '/indexes/' . rawurlencode($index) . '/documents/' . $id);
        } catch (TalonHttpException $e) {
            if ($e->status === 404 && $e->errorCode === 'document_not_found') {
                return null;
            }
            throw $e;
        }
    }

    /**
     * @param list<int> $ids
     * @return list<array<string, mixed>|null>
     */
    public function getDocs(string $index, array $ids): array
    {
        foreach ($ids as $id) {
            if ($id < 0) {
                throw new \InvalidArgumentException('Document id must be a non-negative integer');
            }
        }
        $res = $this->requestJson(
            'POST',
            '/indexes/' . rawurlencode($index) . '/documents/get',
            json_encode(['ids' => array_values($ids)], JSON_THROW_ON_ERROR),
        );
        /** @var list<array<string, mixed>|null> */
        return $res['docs'] ?? [];
    }

    /** @return array<string, mixed> */
    public function delete(string $index, int $id): array
    {
        if ($id < 0) {
            throw new \InvalidArgumentException('Document id must be a non-negative integer');
        }
        return $this->requestJson('DELETE', '/indexes/' . rawurlencode($index) . '/documents/' . $id);
    }

    /**
     * @param list<int> $ids
     * @return array<string, mixed>
     */
    public function deleteBatch(string $index, array $ids): array
    {
        foreach ($ids as $id) {
            if ($id < 0) {
                throw new \InvalidArgumentException('Document id must be a non-negative integer');
            }
        }
        return $this->requestJson(
            'DELETE',
            '/indexes/' . rawurlencode($index) . '/documents',
            json_encode(['ids' => array_values($ids)], JSON_THROW_ON_ERROR),
        );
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
        if ($this->curl === null) {
            $ch = curl_init();
            if ($ch === false) {
                throw new RuntimeException('curl_init failed');
            }
            $this->curl = $ch;
        }
        $ch = $this->curl;
        curl_reset($ch);

        $headerLines = ['Accept: application/json'];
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
        $decoded = null;
        if ($raw === '') {
            $decoded = [];
        } else {
            try {
                $decoded = json_decode($raw, true, 512, JSON_THROW_ON_ERROR);
            } catch (\JsonException $e) {
                if ($status >= 200 && $status < 300) {
                    throw new RuntimeException('TalonSearch HTTP response was not valid JSON: ' . $e->getMessage(), 0, $e);
                }
            }
        }
        if ($status < 200 || $status >= 300) {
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
        if (!is_array($decoded)) {
            throw new RuntimeException('TalonSearch HTTP response was not a JSON object');
        }
        /** @var array<string, mixed> $decoded */
        return $decoded;
    }
}
