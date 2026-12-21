<?php

declare(strict_types=1);

namespace TalonSearch;

use FFI;
use FFI\CData;
use InvalidArgumentException;
use RuntimeException;

/**
 * Zero-dependency in-process & zero-IPC shared-memory (`openReadOnlyLive`) native client
 * powered by PHP's built-in `ext-ffi` against `libtalonsearch_ffi`.
 */
final class TalonNativeIndex
{
    private const FAST_MAX_LIMIT = 256;
    private const FLAG_EXACT_TOTAL = 1;
    private const FLAG_PROXIMITY = 2;
    private const FLAG_HAS_TENANT = 4;
    private const FLAG_HAS_YEAR_MIN = 8;
    private const FLAG_HAS_YEAR_MAX = 16;
    private const ALLOWED_FILTER_KEYS = [
        'tenant_id',
        'tenant_ids',
        'status',
        'statuses',
        'exclude_statuses',
        'category',
        'categories',
        'exclude_categories',
        'year_min',
        'year_max',
    ];
    private const EXTENDED_FILTER_KEYS = [
        'tenant_ids',
        'statuses',
        'exclude_statuses',
        'categories',
        'exclude_categories',
    ];

    private const CDEF = <<<'C'
        typedef struct TalonEngine TalonEngine;
        TalonEngine* talon_create_empty(const char* index_dir, const char* schema_json);
        TalonEngine* talon_open_or_create(const char* index_dir, const char* schema_json);
        TalonEngine* talon_build_and_open(const char* jsonl_path, const char* index_dir, const char* schema_json, uint32_t threads);
        TalonEngine* talon_open(const char* index_dir);
        TalonEngine* talon_open_read_only_live(const char* index_dir);
        uint32_t talon_search_fast(
            TalonEngine* handle,
            const char* query,
            uint32_t limit,
            uint32_t flags,
            uint32_t tenant_id,
            uint32_t year_min,
            uint32_t year_max,
            const char* status,
            const char* category,
            uint64_t* out_ids,
            float* out_scores,
            uint64_t* out_total
        );
        void* talon_exec_json(TalonEngine* handle, const char* cmd_json);
        void talon_free_str(void* ptr);
        void talon_close(TalonEngine* handle);
        const char* talon_last_error(void);
        const char* talon_version(void);
        const char* talon_build_info(void);
    C;

    /** @var array<string, FFI> */
    private static array $libs = [];

    private FFI $ffi;
    private ?CData $handle;
    private CData $fastIds;
    private CData $fastScores;
    private CData $fastTotal;

    private function __construct(FFI $ffi, CData $handle)
    {
        $this->ffi = $ffi;
        $this->handle = $handle;
        $this->fastIds = $ffi->new('uint64_t[' . self::FAST_MAX_LIMIT . ']');
        $this->fastScores = $ffi->new('float[' . self::FAST_MAX_LIMIT . ']');
        $this->fastTotal = $ffi->new('uint64_t[1]');
    }

    public function __destruct()
    {
        $this->close();
    }

    public function __clone(): void
    {
        $this->handle = null;
        throw new \BadMethodCallException('TalonNativeIndex cannot be cloned');
    }

    private static function encodeOptionalSchema(?array $schema): ?string
    {
        if ($schema === null) {
            return null;
        }
        return $schema === [] ? '{}' : json_encode($schema, JSON_THROW_ON_ERROR);
    }

    /**
     * Return the embedded native library build version (`"<semver>+<git_sha>"`).
     */
    public static function version(?string $libPath = null): string
    {
        $ffi = self::loadLibrary($libPath);
        $raw = $ffi->talon_version();
        return is_string($raw) && $raw !== '' ? $raw : 'unknown';
    }

    /**
     * Return structured native library build metadata (`version`, `git_sha`, `build_version`).
     *
     * @return array{version: string, git_sha: string, build_version: string}
     */
    public static function buildInfo(?string $libPath = null): array
    {
        $ffi = self::loadLibrary($libPath);
        $raw = $ffi->talon_build_info();
        if (is_string($raw) && $raw !== '') {
            /** @var array{version: string, git_sha: string, build_version: string} */
            return json_decode($raw, true, 16, JSON_THROW_ON_ERROR);
        }
        $v = self::version($libPath);
        return ['version' => $v, 'git_sha' => 'unknown', 'build_version' => $v];
    }

    /**
     * @param array<string, mixed>|null $schema
     */
    public static function createEmpty(string $indexDir, ?array $schema = null, ?string $libPath = null): self
    {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_create_empty($indexDir, self::encodeOptionalSchema($schema));
        return self::fromHandle($ffi, $handle, "createEmpty('{$indexDir}')");
    }

    /**
     * @param array<string, mixed>|null $schema
     */
    public static function openOrCreate(string $indexDir, ?array $schema = null, ?string $libPath = null): self
    {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_open_or_create($indexDir, self::encodeOptionalSchema($schema));
        return self::fromHandle($ffi, $handle, "openOrCreate('{$indexDir}')");
    }

    /**
     * @param array<string, mixed>|null $schema
     */
    public static function buildAndOpen(
        string $jsonlPath,
        string $indexDir,
        ?array $schema = null,
        int $threads = 0,
        ?string $libPath = null,
    ): self {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_build_and_open($jsonlPath, $indexDir, self::encodeOptionalSchema($schema), max(0, $threads));
        return self::fromHandle($ffi, $handle, "buildAndOpen('{$jsonlPath}')");
    }

    public static function open(string $indexDir, ?string $libPath = null): self
    {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_open($indexDir);
        return self::fromHandle($ffi, $handle, "open('{$indexDir}')");
    }

    /**
     * Open a zero-IPC read-only handle synced live via `state.shm` alongside a writer process.
     */
    public static function openReadOnlyLive(string $indexDir, ?string $libPath = null): self
    {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_open_read_only_live($indexDir);
        return self::fromHandle($ffi, $handle, "openReadOnlyLive('{$indexDir}')");
    }

    public function close(): void
    {
        if ($this->handle !== null) {
            $h = $this->handle;
            $this->handle = null;
            $this->ffi->talon_close($h);
        }
    }

    /**
     * @param array<string, mixed> $options limit, offset, filter, need_exact_total, need_facets, enable_proximity_boost, highlight_body, include_docs
     * @return array{hits: list<array<string, mixed>>, total_hits: int, facets?: array<string, mixed>|null}
     */
    public function search(string $query, array $options = []): array
    {
        $h = $this->requireHandle();
        $limit = max(1, (int) ($options['limit'] ?? 20));
        $offset = max(0, (int) ($options['offset'] ?? 0));
        $rawFilter = $options['filter'] ?? null;
        if ($rawFilter !== null && !is_array($rawFilter)) {
            throw new InvalidArgumentException('filter must be an associative array');
        }
        /** @var array<string, mixed> $filter */
        $filter = $rawFilter ?? [];
        foreach (array_keys($filter) as $fk) {
            if (!in_array($fk, self::ALLOWED_FILTER_KEYS, true)) {
                throw new InvalidArgumentException("Unknown filter key '{$fk}'");
            }
        }
        $needExact = (bool) ($options['need_exact_total'] ?? false);
        $needFacets = (bool) ($options['need_facets'] ?? false);
        $proximity = (bool) ($options['enable_proximity_boost'] ?? true);
        $highlight = (bool) ($options['highlight_body'] ?? false);
        $includeDocs = (bool) ($options['include_docs'] ?? false);
        $explain = (bool) ($options['explain'] ?? false);
        $sortBy = isset($options['sort_by']) ? (string) $options['sort_by'] : null;
        $hasExtendedFilter = array_intersect(array_keys($filter), self::EXTENDED_FILTER_KEYS) !== [];
        $hasExtendedOpts = $explain
            || isset($options['field_weights'])
            || ($sortBy !== null && $sortBy !== 'relevance')
            || !empty($options['exclude_terms'])
            || isset($options['highlight_pre'])
            || isset($options['highlight_post'])
            || isset($options['snippet_chars'])
            || $hasExtendedFilter;

        if ($limit <= self::FAST_MAX_LIMIT && $offset === 0 && !$needFacets && !$highlight && !$includeDocs && !$hasExtendedOpts) {
            $hasTenant = array_key_exists('tenant_id', $filter) && $filter['tenant_id'] !== null;
            $hasYearMin = array_key_exists('year_min', $filter) && $filter['year_min'] !== null;
            $hasYearMax = array_key_exists('year_max', $filter) && $filter['year_max'] !== null;
            $flags = ($needExact ? self::FLAG_EXACT_TOTAL : 0)
                | ($proximity ? self::FLAG_PROXIMITY : 0)
                | ($hasTenant ? self::FLAG_HAS_TENANT : 0)
                | ($hasYearMin ? self::FLAG_HAS_YEAR_MIN : 0)
                | ($hasYearMax ? self::FLAG_HAS_YEAR_MAX : 0);
            $tenantId = $hasTenant ? self::assertU32('tenant_id', $filter['tenant_id']) : 0;
            $yearMin = $hasYearMin ? self::assertU32('year_min', $filter['year_min']) : 0;
            $yearMax = $hasYearMax ? self::assertU32('year_max', $filter['year_max']) : 0;
            $status = array_key_exists('status', $filter) && $filter['status'] !== null ? (string) $filter['status'] : null;
            $category = array_key_exists('category', $filter) && $filter['category'] !== null ? (string) $filter['category'] : null;
            if (str_contains($query, "\0")) {
                throw new InvalidArgumentException('query must not contain NUL bytes');
            }
            if ($status !== null && str_contains($status, "\0")) {
                throw new InvalidArgumentException('filter.status must not contain NUL bytes');
            }
            if ($category !== null && str_contains($category, "\0")) {
                throw new InvalidArgumentException('filter.category must not contain NUL bytes');
            }

            $n = (int) $this->ffi->talon_search_fast(
                $h,
                $query,
                $limit,
                $flags,
                $tenantId,
                $yearMin,
                $yearMax,
                $status,
                $category,
                $this->fastIds,
                $this->fastScores,
                $this->fastTotal,
            );
            if ($n === 0) {
                $err = $this->ffi->talon_last_error();
                if ($err !== null && $err !== '') {
                    throw new RuntimeException("talon_search_fast failed: {$err}");
                }
            }
            $hits = [];
            for ($i = 0; $i < $n; $i++) {
                $hits[] = [
                    'id' => (int) $this->fastIds[$i],
                    'score' => (float) $this->fastScores[$i],
                ];
            }
            return [
                'hits' => $hits,
                'total_hits' => (int) $this->fastTotal[0],
            ];
        }

        $cmd = [
            'op' => 'search_parsed',
            'q' => $query,
            'limit' => $limit,
            'offset' => $offset,
            'need_exact_total' => $needExact,
            'need_facets' => $needFacets,
            'enable_proximity_boost' => $proximity,
            'highlight_body' => $highlight,
            'include_docs' => $includeDocs,
            'explain' => $explain,
        ];
        if ($filter !== []) {
            $cmd['filter'] = $filter;
        }
        foreach (['exclude_terms', 'field_weights', 'sort_by', 'highlight_pre', 'highlight_post', 'snippet_chars'] as $optKey) {
            if (array_key_exists($optKey, $options) && $options[$optKey] !== null) {
                $cmd[$optKey] = $options[$optKey];
            }
        }
        /** @var array{hits: list<array<string, mixed>>, total_hits: int, facets?: array<string, mixed>|null} */
        return $this->execJson($cmd)['search'];
    }

    /**
     * @param array<string, mixed> $request
     * @return array<string, mixed>
     */
    public function searchStructured(array $request): array
    {
        return $this->execJson(['op' => 'search', 'request' => $request])['search'];
    }

    /**
     * @param list<array<string, mixed>> $requests
     * @return array<string, mixed>
     */
    public function msearch(array $requests): array
    {
        $results = [];
        foreach ($requests as $item) {
            if (isset($item['query']) && is_array($item['query'])) {
                $results[] = $this->searchStructured($item);
            } else {
                $q = (string) ($item['q'] ?? ($item['query'] ?? ''));
                $opts = $item;
                unset($opts['q'], $opts['query']);
                $results[] = $this->search($q, $opts);
            }
        }
        return ['results' => $results];
    }

    /** @param array<string, mixed> $doc */
    public function upsert(array $doc): void
    {
        $this->execJson(['op' => 'upsert', 'doc' => $doc]);
    }

    /** @param list<array<string, mixed>> $docs */
    public function upsertBatch(array $docs): int
    {
        $res = $this->execJson(['op' => 'upsert_batch', 'docs' => array_values($docs)]);
        return (int) ($res['count'] ?? count($docs));
    }

    /**
     * @param list<array<string, mixed>> $docs
     * @return array<string, mixed>
     */
    public function ingestSegment(array $docs, int $threads = 0): array
    {
        $cmd = ['op' => 'ingest_segment', 'docs' => array_values($docs)];
        if ($threads > 0) {
            $cmd['threads'] = $threads;
        }
        return $this->execJson($cmd)['meta'];
    }

    /** @return array<string, mixed>|null */
    public function getDoc(int $id): ?array
    {
        if ($id < 0) {
            throw new InvalidArgumentException('Document id must be a non-negative integer');
        }
        $doc = $this->execJson(['op' => 'get_doc', 'id' => $id])['doc'] ?? null;
        /** @var array<string, mixed>|null */
        return is_array($doc) ? $doc : null;
    }

    /**
     * @param list<int> $ids
     * @return list<array<string, mixed>|null>
     */
    public function getDocs(array $ids): array
    {
        foreach ($ids as $id) {
            if ($id < 0) {
                throw new InvalidArgumentException('Document id must be a non-negative integer');
            }
        }
        /** @var list<array<string, mixed>|null> */
        return $this->execJson(['op' => 'get_docs', 'ids' => array_values($ids)])['docs'];
    }

    public function delete(int $id): void
    {
        if ($id < 0) {
            throw new InvalidArgumentException('Document id must be a non-negative integer');
        }
        $this->execJson(['op' => 'delete', 'id' => $id]);
    }

    /** @param list<int> $ids */
    public function deleteBatch(array $ids): int
    {
        foreach ($ids as $id) {
            if ($id < 0) {
                throw new InvalidArgumentException('Document id must be a non-negative integer');
            }
        }
        $res = $this->execJson(['op' => 'delete_batch', 'ids' => array_values($ids)]);
        return (int) ($res['count'] ?? count($ids));
    }

    /** @return array<string, mixed>|null */
    public function flush(int $threads = 0): ?array
    {
        $cmd = ['op' => 'flush_l0'];
        if ($threads > 0) {
            $cmd['threads'] = $threads;
        }
        $meta = $this->execJson($cmd)['meta'] ?? null;
        /** @var array<string, mixed>|null */
        return is_array($meta) ? $meta : null;
    }

    /** @return array<string, mixed> */
    public function compact(int $threads = 0): array
    {
        $cmd = ['op' => 'compact'];
        if ($threads > 0) {
            $cmd['threads'] = $threads;
        }
        return $this->execJson($cmd)['meta'];
    }

    /** @return array<string, mixed> */
    public function stats(): array
    {
        $res = $this->execJson(['op' => 'stats']);
        return [
            'schema' => $res['schema'] ?? null,
            'meta' => $res['meta'] ?? null,
            'l0_docs' => (int) ($res['l0_docs'] ?? 0),
            'segment_count' => (int) ($res['segment_count'] ?? 0),
        ];
    }

    /**
     * @param array<string, mixed> $cmd
     * @return array<string, mixed>
     */
    private function execJson(array $cmd): array
    {
        $h = $this->requireHandle();
        $ptr = $this->ffi->talon_exec_json($h, json_encode($cmd, JSON_THROW_ON_ERROR));
        if ($ptr === null || FFI::isNull($ptr)) {
            throw new RuntimeException('talon_exec_json returned null');
        }
        try {
            $raw = FFI::string($this->ffi->cast('char*', $ptr));
        } finally {
            $this->ffi->talon_free_str($ptr);
        }
        /** @var array<string, mixed> $decoded */
        $decoded = json_decode($raw, true, 512, JSON_THROW_ON_ERROR);
        if (!($decoded['ok'] ?? false)) {
            $err = is_string($decoded['error'] ?? null) ? $decoded['error'] : 'unknown TalonSearch error';
            throw new RuntimeException($err);
        }
        return $decoded;
    }

    private function requireHandle(): CData
    {
        if ($this->handle === null) {
            throw new RuntimeException('TalonNativeIndex has been closed');
        }
        return $this->handle;
    }

    private static function fromHandle(FFI $ffi, ?CData $handle, string $op): self
    {
        if ($handle === null || FFI::isNull($handle)) {
            $err = $ffi->talon_last_error();
            $msg = is_string($err) && $err !== '' ? $err : 'unknown native error';
            throw new RuntimeException("TalonNativeIndex::{$op} failed: {$msg}");
        }
        return new self($ffi, $handle);
    }

    private static function assertU32(string $field, mixed $val): int
    {
        if (!is_int($val) || $val < 0 || $val > 4294967295) {
            throw new InvalidArgumentException("filter.{$field} must be an integer in [0, 4294967295]");
        }
        return $val;
    }

    private static function loadLibrary(?string $explicitPath): FFI
    {
        if (!extension_loaded('ffi')) {
            throw new RuntimeException(
                'TalonNativeIndex requires PHP ext-ffi (enable ffi.enable=true or preload in php.ini, or use TalonHttpClient)',
            );
        }
        $resolved = self::resolveLibraryPath($explicitPath);
        if (!isset(self::$libs[$resolved])) {
            try {
                self::$libs[$resolved] = FFI::cdef(self::CDEF, $resolved);
            } catch (\Throwable $e) {
                throw new RuntimeException(
                    "Failed to load TalonSearch native library '{$resolved}': {$e->getMessage()}. "
                    . 'Set TALONSEARCH_LIB_PATH or pass $libPath to libtalonsearch_ffi.{so,dylib,dll}.',
                    0,
                    $e,
                );
            }
        }
        return self::$libs[$resolved];
    }

    private static function resolveLibraryPath(?string $explicitPath): string
    {
        if ($explicitPath !== null && $explicitPath !== '') {
            return $explicitPath;
        }
        $env = getenv('TALONSEARCH_LIB_PATH');
        if (is_string($env) && $env !== '' && is_file($env)) {
            return $env;
        }
        $fileName = match (PHP_OS_FAMILY) {
            'Darwin' => 'libtalonsearch_ffi.dylib',
            'Windows' => 'talonsearch_ffi.dll',
            default => 'libtalonsearch_ffi.so',
        };
        $candidates = [];
        $releaseSibling = dirname(__DIR__, 2) . '/lib/' . $fileName;
        if (is_file($releaseSibling) && is_file(dirname(__DIR__, 2) . '/build-info.json')) {
            $candidates[] = $releaseSibling;
        }
        $home = getenv('HOME');
        $workspaceRelease = dirname(__DIR__, 3) . '/target/release/' . $fileName;
        $workspaceDebug = dirname(__DIR__, 3) . '/target/debug/' . $fileName;
        if (is_file($workspaceRelease)) {
            $candidates[] = $workspaceRelease;
        }
        if (is_file($workspaceDebug)) {
            $candidates[] = $workspaceDebug;
        }
        if (is_string($home) && $home !== '') {
            $candidates[] = rtrim($home, '/') . '/.local/share/talonsearch/current/lib/' . $fileName;
            $candidates[] = rtrim($home, '/') . '/.local/lib/' . $fileName;
        }
        $candidates[] = '/usr/local/lib/' . $fileName;
        $candidates[] = '/usr/lib/' . $fileName;
        foreach ($candidates as $path) {
            if (is_file($path)) {
                return $path;
            }
        }
        return $fileName;
    }
}
