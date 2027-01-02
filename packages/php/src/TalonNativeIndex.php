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
    private const FLAG_TYPED_WORDS_OFF = 8;
    /** Off when they are left out, so that `false` changes nothing. */
    private const OFF_WHEN_FALSE = ['highlight', 'include_docs', 'explain', 'profile', 'allow_typos', 'suggest_spelling', 'strict_syntax'];
    /** What a search without JSON can say. */
    private const FAST_OPTIONS = ['limit', 'filter', 'need_exact_total', 'enable_proximity_boost'];

    private const CDEF = <<<'C'
        typedef struct TalonEngine TalonEngine;
        TalonEngine* talon_create_empty(const char* index_dir, const char* schema_json);
        TalonEngine* talon_open_or_create(const char* index_dir, const char* schema_json);
        TalonEngine* talon_build_and_open(const char* jsonl_path, const char* index_dir, const char* schema_json, uint32_t threads);
        TalonEngine* talon_open(const char* index_dir);
        TalonEngine* talon_upgrade(const char* index_dir);
        TalonEngine* talon_open_read_only_live(const char* index_dir);
        uint32_t talon_search_filtered(
            TalonEngine* handle,
            const char* query,
            uint32_t limit,
            uint32_t flags,
            uint32_t customer,
            const char* filter,
            uint64_t* out_ids,
            float* out_scores,
            uint64_t* out_total
        );
        void* talon_exec_json(TalonEngine* handle, const char* cmd_json);
        void* talon_exec_json_several(TalonEngine** handles, uint32_t count, const char* cmd_json);
        uint64_t* talon_search_ids(TalonEngine* handle, const char* request_json, uint64_t* out_len);
        void talon_free_ids(uint64_t* ids, uint64_t len);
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
    private bool $hasTextIds;

    private function __construct(FFI $ffi, CData $handle)
    {
        $this->ffi = $ffi;
        $this->handle = $handle;
        $this->fastIds = $ffi->new('uint64_t[' . self::FAST_MAX_LIMIT . ']');
        $this->fastScores = $ffi->new('float[' . self::FAST_MAX_LIMIT . ']');
        $this->fastTotal = $ffi->new('uint64_t[1]');
        $fields = $this->stats()['schema']['fields'];
        $this->hasTextIds = self::nameWith($fields, 'text_id') !== null;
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
        return self::loadLibrary($libPath)->talon_version();
    }

    /**
     * Return structured native library build metadata (`version`, `git_sha`, `build_version`, `zstd`).
     *
     * @return array{version: string, git_sha: string, build_version: string, zstd: string}
     */
    public static function buildInfo(?string $libPath = null): array
    {
        return json_decode(self::loadLibrary($libPath)->talon_build_info(), true, 16, JSON_THROW_ON_ERROR);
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
     * Opens an index described in `talonsearch.json`, creating it if absent. Use `$readOnly` when a
     * server or another process writes to it.
     */
    public static function fromConfig(
        string $name,
        string $config = 'talonsearch.json',
        bool $readOnly = false,
        ?string $libPath = null,
    ): self {
        $raw = is_file($config) ? file_get_contents($config) : false;
        if ($raw === false) {
            throw new RuntimeException("Cannot read {$config}");
        }
        $data = json_decode($raw, true, 512, JSON_THROW_ON_ERROR);
        $schema = $data['indexes'][$name] ?? null;
        if (!is_array($schema)) {
            $known = implode(', ', array_keys($data['indexes'] ?? []));
            throw new InvalidArgumentException("No index '{$name}' in {$config}; it has " . ($known === '' ? 'none' : $known));
        }
        $dataDir = (string) ($data['data_dir'] ?? 'talonsearch-data');
        if (str_starts_with($dataDir, '$')) {
            $variable = trim($dataDir, '${}');
            $dataDir = (string) getenv($variable);
            if ($dataDir === '') {
                throw new RuntimeException("Environment variable {$variable} is not set");
            }
        }
        $absolute = preg_match('#^(/|\\\\|[A-Za-z]:)#', $dataDir) === 1;
        $dir = ($absolute ? $dataDir : dirname($config) . '/' . $dataDir) . '/' . $name;
        unset($schema['source']);
        if ($readOnly) {
            $requireCustomer = self::readRequireCustomerFilter($schema);
            $configuredCustomer = $requireCustomer ? self::customerFieldName($schema['fields'] ?? null) : null;
            if ($requireCustomer && $configuredCustomer === null) {
                throw new InvalidArgumentException(
                    '`require_customer_filter` requires a `customer` field in `fields`',
                );
            }
            $privates = self::fieldsThatAre('private', $schema['fields'] ?? null);
            $index = self::openReadOnlyLive($dir, $libPath);
            $storedSchema = [];
            if ($requireCustomer || $privates !== []) {
                try {
                    $storedSchema = $index->stats()['schema'] ?? [];
                } catch (\Throwable $e) {
                    $index->close();
                    throw $e;
                }
                $open = array_diff($privates, self::fieldsThatAre('private', $storedSchema['fields'] ?? null));
                if ($open !== []) {
                    $index->close();
                    $name = reset($open);
                    throw new RuntimeException(
                        "index '{$dir}' was created before `{$name}` was `private`; rebuild it to change it",
                    );
                }
            }
            if ($requireCustomer) {
                if (($storedSchema['require_customer_filter'] ?? false) !== true) {
                    $index->close();
                    throw new RuntimeException(
                        "index '{$dir}' was created without `require_customer_filter`; rebuild it to change it",
                    );
                }
                $storedCustomer = self::customerFieldName($storedSchema['fields'] ?? null);
                if ($storedCustomer !== $configuredCustomer) {
                    $index->close();
                    $storedLabel = $storedCustomer ?? 'none';
                    throw new RuntimeException(
                        "index '{$dir}' was created with customer field `{$storedLabel}`, not `{$configuredCustomer}`; rebuild it to change it",
                    );
                }
            }
            return $index;
        }
        return self::openOrCreate($dir, $schema, $libPath);
    }

    /**
     * @param array<string, mixed> $schema
     */
    private static function readRequireCustomerFilter(array $schema): bool
    {
        if (!array_key_exists('require_customer_filter', $schema)) {
            return false;
        }
        $value = $schema['require_customer_filter'];
        if (!is_bool($value)) {
            throw new InvalidArgumentException(
                '`require_customer_filter` must be a boolean, got ' . get_debug_type($value),
            );
        }
        return $value;
    }

    private static function customerFieldName(mixed $fields): ?string
    {
        $found = self::fieldsThatAre('customer', $fields);
        if (count($found) > 1) {
            throw new InvalidArgumentException(
                "`fields` has two of `customer`: `{$found[0]}` and `{$found[1]}`",
            );
        }
        return $found[0] ?? null;
    }

    /**
     * The names of the fields that are `$word`, beside whatever else they are.
     *
     * @return list<string>
     */
    private static function fieldsThatAre(string $word, mixed $fields): array
    {
        $found = [];
        foreach (is_array($fields) ? $fields : [] as $name => $spec) {
            $words = is_string($spec)
                ? $spec
                : (is_array($spec) && is_string($spec['is'] ?? null) ? $spec['is'] : null);
            if ($words !== null && in_array($word, preg_split('/[\s\x{85}\p{Z}]+/u', $words) ?: [], true)) {
                $found[] = (string) $name;
            }
        }
        return $found;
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
     * Opens an index that an earlier version of TalonSearch may have made. It is built again from its own
     * texts then, which takes about as long as adding its documents. Until it is whole, the old one stays
     * as it is.
     */
    public static function upgrade(string $indexDir, ?string $libPath = null): self
    {
        $ffi = self::loadLibrary($libPath);
        $handle = $ffi->talon_upgrade($indexDir);
        return self::fromHandle($ffi, $handle, "upgrade('{$indexDir}')");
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
     * `facets` counts the values of a `filter`, `number` or `date`, such as `['brand', ['field' => 'price',
     * 'buckets' => [10, 50]]]`, answered in `facets`. `sort` orders the hits by them: `['-price', 'id']`,
     * with `-` for the largest first. A full page has `next` when `sort` ends
     * with `id`: `after` takes it for the page after it, which can be empty.
     *
     * @param array<string, mixed> $options limit, offset, filter, weights, need_exact_total, facets, sort, after, enable_proximity_boost, highlight, include_docs, allow_typos, typed_words_first, suggest_spelling, strict_syntax, default_operator, prefix_last_term, include_private, search_timeout_ms (2000 when left out, 0 for no limit)
     * @return array{hits: list<array<string, mixed>>, total_hits: int, facets?: array<string, mixed>, similar_words?: list<array{word: string, similar: list<string>}>, did_you_mean?: string, no_hits?: array<string, mixed>}
     */
    public function search(string $query, array $options = []): array
    {
        $this->requireHandle();
        JsonBatches::checkSearchOptions($options);
        if (isset($options['filter']) && !is_array($options['filter'])) {
            throw new InvalidArgumentException('filter must be an associative array');
        }
        if (str_contains($query, "\0")) {
            throw new InvalidArgumentException('query must not contain NUL bytes');
        }
        $given = JsonBatches::dropEmptyFilter(array_filter($options, static fn(mixed $v): bool => $v !== null));
        $given['limit'] = max(1, (int) ($given['limit'] ?? 20));
        if ($this->isFast($given)) {
            $flags = (($given['need_exact_total'] ?? false) ? self::FLAG_EXACT_TOTAL : 0)
                | (($given['enable_proximity_boost'] ?? true) ? self::FLAG_PROXIMITY : 0)
                | (($given['typed_words_first'] ?? true) ? 0 : self::FLAG_TYPED_WORDS_OFF);
            // First, because a value can close the index while it becomes JSON.
            $filter = isset($given['filter']) ? json_encode($given['filter'], JSON_THROW_ON_ERROR) : null;
            $n = (int) $this->ffi->talon_search_filtered(
                $this->requireHandle(),
                $query,
                $given['limit'],
                $flags,
                0,
                $filter,
                $this->fastIds,
                $this->fastScores,
                $this->fastTotal,
            );
            $err = $n === 0 ? $this->ffi->talon_last_error() : null;
            if ($err !== null && $err !== '') {
                self::readAnswer($err);
            }
            $hits = [];
            for ($i = 0; $i < $n; $i++) {
                $hits[] = [
                    'id' => JsonBatches::unsigned((int) $this->fastIds[$i]),
                    'score' => (float) $this->fastScores[$i],
                ];
            }
            return [
                'hits' => $hits,
                'total_hits' => (int) $this->fastTotal[0],
            ];
        }

        /** @var array{hits: list<array<string, mixed>>, total_hits: int, facets?: array<string, mixed>, similar_words?: list<array{word: string, similar: list<string>}>, did_you_mean?: string, no_hits?: array<string, mixed>} */
        return $this->execJson(['op' => 'search', 'q' => $query] + $given)['search'];
    }

    /**
     * Whether a search needs no JSON for its answer.
     *
     * @param array<string, mixed> $given
     */
    private function isFast(array $given): bool
    {
        foreach ($given as $name => $value) {
            if ($name === 'typed_words_first' && $value === false) {
                continue;
            }
            $isOff = $value === false && in_array($name, self::OFF_WHEN_FALSE, true);
            if (!$isOff && !in_array($name, self::FAST_OPTIONS, true)) {
                return false;
            }
        }
        // The other way says what is wrong with a value that is no switch.
        if (!is_bool($given['need_exact_total'] ?? false) || !is_bool($given['enable_proximity_boost'] ?? true)) {
            return false;
        }
        // It returns numbers as IDs.
        return $given['limit'] <= self::FAST_MAX_LIMIT && !$this->hasTextIds;
    }

    /**
     * The field that has this word in the settings of the index.
     *
     * @param array<string, string|array{is: string}> $fields
     */
    private static function nameWith(array $fields, string $word): ?string
    {
        foreach ($fields as $name => $given) {
            if (in_array($word, explode(' ', is_array($given) ? $given['is'] : $given), true)) {
                return (string) $name;
            }
        }
        return null;
    }

    /**
     * `['kind' => 'combined', 'all' => [...], 'any' => [...], 'none' => [...], 'prefer' => [...]]` puts
     * queries of any kind together. docs/searching.md lists the kinds.
     *
     * @param array<string, mixed> $request Structured SearchRequest with `query: { kind: ... }`
     * @return array<string, mixed>
     */
    public function searchStructured(array $request): array
    {
        return $this->execJson(['op' => 'search'] + JsonBatches::dropEmptyFilter($request))['search'];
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

    /**
     * Finds the IDs of all documents that a search matches, for a database that filters, sorts and pages
     * them itself. They are all there unless you set `limit`. Numbers rise; text IDs have no order.
     * A number above PHP_INT_MAX comes as text.
     *
     * @param string|array<string, mixed> $query a search as text, or a structured one: `['kind' => ...]`
     * @param array<string, mixed> $options filter, exclude_terms, weights, allow_typos, strict_syntax, default_operator, prefix_last_term, include_private, limit, search_timeout_ms
     * @return array{ids: list<int|string>, total_hits: int, similar_words?: list<array{word: string, similar: list<string>}>}
     */
    public function searchIds(string|array $query, array $options = []): array
    {
        $length = $this->ffi->new('uint64_t');
        $request = JsonBatches::idsRequest($query, $options);
        $ptr = $this->ffi->talon_search_ids($this->requireHandle(), $request, FFI::addr($length));
        if ($ptr === null || FFI::isNull($ptr)) {
            throw new RuntimeException($this->ffi->talon_last_error() ?? 'talon_search_ids returned null');
        }
        try {
            $packed = FFI::string($this->ffi->cast('char*', $ptr), $length->cdata * 8);
        } finally {
            $this->ffi->talon_free_ids($ptr, $length->cdata);
        }
        $found = JsonBatches::readIds($packed);
        if (($found['ok'] ?? true) === false) {
            throw new RuntimeException($found['error']);
        }
        return $found;
    }

    /**
     * Completes the last word of a search while someone types it: `annual le` to `annual leave`.
     * Returns whole searches, the best first.
     *
     * @param array<string, mixed> $options limit (5 when left out, 20 at most), filter, search_timeout_ms
     * @return list<string>
     */
    public function complete(string $query, array $options = []): array
    {
        return $this->execJson(['op' => 'complete'] + JsonBatches::completeRequest($query, $options))['completions'];
    }

    /**
     * Searches several open indexes as if they were one, for example one for each year. Each hit says which
     * `index` it is from, by its key in `$indexes`. A filter holds in all of them.
     *
     * @param array<string, self> $indexes
     * @param string|array<string, mixed> $query a search as text, or a structured one: `['kind' => ...]`
     * @param array<string, mixed> $options those of `search`
     * @return array<string, mixed>
     */
    public static function searchIndexes(array $indexes, string|array $query, array $options = []): array
    {
        $request = JsonBatches::severalRequest($query, $options);
        return self::execSeveral($indexes, ['op' => 'search'] + $request)['search'];
    }

    /**
     * Completes the last word of a search from several open indexes. See `complete`.
     *
     * @param array<string, self> $indexes
     * @param array<string, mixed> $options limit (5 when left out, 20 at most), filter, search_timeout_ms
     * @return list<string>
     */
    public static function completeIndexes(array $indexes, string $query, array $options = []): array
    {
        $request = JsonBatches::completeRequest($query, $options);
        return self::execSeveral($indexes, ['op' => 'complete'] + $request)['completions'];
    }

    /**
     * @param array<self> $indexes
     * @param array<string, mixed> $cmd
     * @return array<string, mixed>
     */
    private static function execSeveral(array $indexes, array $cmd): array
    {
        if ($indexes === []) {
            throw new InvalidArgumentException('a search takes 1 to 64 indexes; this one names 0');
        }
        // PHP makes numbers of keys such as '2025'.
        $cmd['indexes'] = array_map(strval(...), array_keys($indexes));
        // Before the handles are read, because a `JsonSerializable` in the request can close an index.
        $json = json_encode($cmd, JSON_THROW_ON_ERROR);
        $ffi = $indexes[array_key_first($indexes)]->ffi;
        $handles = $ffi->new('TalonEngine*[' . count($indexes) . ']');
        $at = 0;
        foreach ($indexes as $name => $index) {
            if ($index->handle === null) {
                throw new RuntimeException("index '{$name}' has been closed");
            }
            if ($index->ffi !== $ffi) {
                throw new InvalidArgumentException("index '{$name}' was opened with another native library");
            }
            $handles[$at++] = $index->handle;
        }
        return self::takeAnswer($ffi, $ffi->talon_exec_json_several($handles, $at, $json));
    }

    /**
     * Adds or replaces documents: one array with string keys, a list, or any iterable such as a
     * generator. Large inputs are written in batches, so an error partway leaves earlier batches
     * written. Returns how many were written.
     *
     * @param iterable<mixed> $docs
     */
    public function upsert(iterable $docs): int
    {
        $count = 0;
        foreach (JsonBatches::of($docs) as $json) {
            $count += (int) $this->execRaw('{"op":"upsert","docs":' . $json . '}')['count'];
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
    public function update(int|string|iterable $idOrDocs, ?array $changes = null): array
    {
        if (!is_iterable($idOrDocs)) {
            if ($changes === null) {
                throw new InvalidArgumentException('update($id, $changes) needs the fields to change');
            }
            [$id] = JsonBatches::ids($idOrDocs);
            $res = $this->execJson(['op' => 'update', 'id' => $id, 'changes' => (object) $changes]);
            return ['count' => (int) $res['count'], 'missing' => $res['missing']];
        }
        $out = ['count' => 0, 'missing' => []];
        foreach (JsonBatches::of($idOrDocs) as $json) {
            $res = $this->execRaw('{"op":"update","docs":' . $json . '}');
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
    public function sync(iterable $docs, array $filter = [], bool $allowEmpty = false): array
    {
        $id = $this->execJson(['op' => 'sync_begin', 'filter' => (object) $filter])['sync_id'];
        try {
            foreach (JsonBatches::of($docs) as $json) {
                $this->execRaw('{"op":"sync_put","sync_id":"' . $id . '","docs":' . $json . '}');
            }
            return $this->execJson(['op' => 'sync_commit', 'sync_id' => $id, 'allow_empty' => $allowEmpty])['sync'];
        } catch (\Throwable $e) {
            try {
                $this->execJson(['op' => 'sync_abort', 'sync_id' => $id]);
            } catch (\Throwable) {
                // The original error matters more, and an abandoned sync deletes nothing.
            }
            throw $e;
        }
    }

    /** @return array<string, mixed>|null */
    public function getDoc(int|string $id): ?array
    {
        [$id] = JsonBatches::ids($id);
        $doc = $this->execJson(['op' => 'get_doc', 'id' => $id])['doc'] ?? null;
        /** @var array<string, mixed>|null */
        return is_array($doc) ? $doc : null;
    }

    /**
     * @param iterable<int|string> $ids
     * @return list<array<string, mixed>|null>
     */
    public function getDocs(iterable $ids): array
    {
        /** @var list<array<string, mixed>|null> */
        return $this->execJson(['op' => 'get_docs', 'ids' => JsonBatches::ids($ids)])['docs'];
    }

    /**
     * Deletes one document or many. IDs that are not stored are ignored.
     *
     * @param int|string|iterable<int|string> $ids
     */
    public function delete(int|string|iterable $ids): int
    {
        return (int) $this->execJson(['op' => 'delete', 'ids' => JsonBatches::ids($ids)])['count'];
    }

    /** Waits until every write that finished before the call survives a power loss. */
    public function persist(): void
    {
        $this->execJson(['op' => 'persist']);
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
        $out = [
            'schema' => $res['schema'] ?? null,
            'meta' => $res['meta'] ?? null,
            'documents' => (int) ($res['documents'] ?? 0),
            'l0_docs' => (int) ($res['l0_docs'] ?? 0),
            'segment_count' => (int) ($res['segment_count'] ?? 0),
        ];
        if (isset($res['writer_health'])) {
            $out['writer_health'] = $res['writer_health'];
        }
        return $out;
    }

    /**
     * @param array<string, mixed> $cmd
     * @return array<string, mixed>
     */
    private function execJson(array $cmd): array
    {
        return $this->execRaw(json_encode($cmd, JSON_THROW_ON_ERROR));
    }

    /** @return array<string, mixed> */
    private function execRaw(string $json): array
    {
        return self::takeAnswer($this->ffi, $this->ffi->talon_exec_json($this->requireHandle(), $json));
    }

    /** @return array<string, mixed> */
    private static function takeAnswer(FFI $ffi, ?CData $ptr): array
    {
        if ($ptr === null || FFI::isNull($ptr)) {
            throw new RuntimeException('the native library returned nothing');
        }
        try {
            $raw = FFI::string($ffi->cast('char*', $ptr));
        } finally {
            $ffi->talon_free_str($ptr);
        }
        return self::readAnswer($raw);
    }

    /**
     * An exception when the answer says what is wrong.
     *
     * @return array<string, mixed>
     */
    private static function readAnswer(string $raw): array
    {
        /** @var array<string, mixed> $decoded */
        $decoded = JsonBatches::decode($raw);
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

    private const HOW_TO_INSTALL = 'To install it, see https://github.com/bompus/talonsearch/blob/main/docs/install.md, '
        . 'or name it in TALONSEARCH_LIB_PATH or $libPath.';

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
                    . self::HOW_TO_INSTALL,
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
        if (is_string($env) && $env !== '') {
            if (!is_file($env)) {
                throw new RuntimeException("TALONSEARCH_LIB_PATH names a file that does not exist: {$env}");
            }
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
        $workspaceRoot = dirname(__DIR__, 3);
        if (is_file($workspaceRoot . '/Cargo.toml') && is_file($workspaceRoot . '/crates/talonsearch-ffi/Cargo.toml')) {
            $workspaceRelease = $workspaceRoot . '/target/release/' . $fileName;
            $workspaceDebug = $workspaceRoot . '/target/debug/' . $fileName;
            if (is_file($workspaceRelease)) {
                $candidates[] = $workspaceRelease;
            }
            if (is_file($workspaceDebug)) {
                $candidates[] = $workspaceDebug;
            }
        }
        if (is_string($home) && $home !== '') {
            $candidates[] = rtrim($home, '/') . '/.local/share/talonsearch/current/lib/' . $fileName;
            $candidates[] = rtrim($home, '/') . '/.local/lib/' . $fileName;
        }
        if (PHP_OS_FAMILY !== 'Windows') {
            $candidates[] = '/usr/local/lib/' . $fileName;
            $candidates[] = '/usr/lib/' . $fileName;
        }
        foreach ($candidates as $path) {
            if (is_file($path)) {
                return $path;
            }
        }
        // The loader of Linux looks for a name in the folders of the system, those of others in the current folder too.
        if (PHP_OS_FAMILY === 'Linux') {
            return $fileName;
        }
        throw new RuntimeException("There is no {$fileName}. " . self::HOW_TO_INSTALL);
    }
}
