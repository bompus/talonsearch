<?php

declare(strict_types=1);

require_once __DIR__ . '/../src/JsonBatches.php';
require_once __DIR__ . '/../src/TalonHttpException.php';
require_once __DIR__ . '/../src/TalonHttpClient.php';
require_once __DIR__ . '/../src/TalonNativeIndex.php';

use TalonSearch\TalonHttpClient;
use TalonSearch\TalonHttpException;
use TalonSearch\TalonNativeIndex;

function assertTrue(bool $cond, string $msg): void
{
    if (!$cond) {
        fwrite(STDERR, "FAIL: {$msg}\n");
        exit(1);
    }
}

/** Runs the same assertions against either client; `$call` invokes one index method. */
function exerciseMapped(callable $call, string $label): void
{
    $mug = [
        'uuid' => '0198c7a2/7e5b+7c31', 'name' => 'Enamel Mug', 'summary' => 'Camping mug',
        'details' => 'Holds 350 ml', 'account_id' => 7, 'state' => 'active', 'price' => 12.5,
    ];
    $rows = static function (): Generator {
        for ($i = 0; $i < 5; $i++) {
            yield ['uuid' => "p-{$i}", 'name' => "Item {$i}"];
        }
    };
    $message = static function (callable $f): string {
        try {
            $f();
        } catch (Throwable $e) {
            return $e->getMessage();
        }
        return '';
    };
    assertTrue($call('upsert', $mug) === 1 && $call('upsert', $rows()) === 5, "{$label}: upsert one and a generator");
    assertTrue($call('getDoc', $mug['uuid']) == $mug, "{$label}: mapped document round trip");
    $hit = $call('search', '@name mug', ['filter' => ['account_id' => 7], 'include_docs' => true])['hits'][0];
    assertTrue($hit['id'] === $mug['uuid'] && $hit['doc']['price'] === 12.5, "{$label}: mapped search");
    $asked = ['sort' => ['-price', 'id'], 'facets' => [['field' => 'price', 'buckets' => [10]]], 'limit' => 1];
    $found = $call('search', 'mug | item', $asked);
    assertTrue($found['next'] === [12.5, $mug['uuid']], "{$label}: sort");
    assertTrue(array_column($found['facets']['price']['ranges'], 'count') === [0, 1] && $found['facets']['price']['without_value'] === 5, "{$label}: facets");
    $next = $call('search', 'mug | item', ['after' => $found['next']] + $asked);
    assertTrue($next['next'][0] === null, "{$label}: after");
    assertTrue($call('search', 'mug', ['filter' => ['price' => ['min' => 13]]])['hits'] === [], "{$label}: range");
    $typo = $call('search', 'enamle mug', ['allow_typos' => true]);
    assertTrue($typo['similar_words'] === [['word' => 'enamle', 'similar' => ['enamel']]] && $typo['hits'][0]['id'] === $mug['uuid'], "{$label}: a search with a typo");
    assertTrue(!isset($call('search', 'enamle mug')['similar_words']), "{$label}: similar words only when asked");
    assertTrue($call('search', 'mug', ['typed_words_first' => false])['hits'] == $call('search', 'mug')['hits'], "{$label}: typed_words_first off");
    try {
        $call('search', 'mug', ['typed_words_first' => true]);
        $refused = '';
    } catch (RuntimeException $e) {
        $refused = $e->getMessage();
    }
    assertTrue(str_contains($refused, 'make the index again'), "{$label}: typed_words_first on an index without it");
    assertTrue($call('search', '@name enamle mug', ['suggest_spelling' => true])['did_you_mean'] === '@name enamel mug', "{$label}: suggested spelling");
    assertTrue(!isset($call('search', 'enamle mug')['did_you_mean']), "{$label}: suggestion only when asked");
    try {
        $call('search', '@nme mug', ['strict_syntax' => true]);
        $refused = '';
    } catch (RuntimeException $e) {
        $refused = $e->getMessage();
    }
    assertTrue(str_contains($refused, 'did you mean `@name`?'), "{$label}: strict syntax");
    assertTrue($call('search', 'mug missingword', ['default_operator' => 'and'])['hits'] === [], "{$label}: default_operator and misses partial");
    assertTrue($call('search', 'enamel-mug', ['default_operator' => 'and'])['hits'][0]['id'] === $mug['uuid'], "{$label}: default_operator and matches split");
    assertTrue($call('searchIds', 'mug missingword', ['default_operator' => 'and'])['total_hits'] === 0, "{$label}: searchIds default_operator and");
    assertTrue($call('search', 'enamel mu', ['default_operator' => 'and', 'prefix_last_term' => true])['hits'][0]['id'] === $mug['uuid'], "{$label}: prefix_last_term matches trailing prefix");
    assertTrue($call('search', 'enamel mu ', ['default_operator' => 'and', 'prefix_last_term' => true])['hits'] === [], "{$label}: prefix_last_term respects trailing space");
    assertTrue($call('searchIds', 'enamel mu', ['default_operator' => 'and', 'prefix_last_term' => true])['total_hits'] === 1, "{$label}: searchIds prefix_last_term");
    assertTrue($call('search', 'mug', ['search_timeout_ms' => 500]) === $call('search', 'mug'), "{$label}: a limit of time");
    assertTrue($call('searchIds', 'mug', ['search_timeout_ms' => 0])['total_hits'] === 1 && $call('complete', 'mu', ['search_timeout_ms' => 0]) === ['mug'], "{$label}: no limit of time");
    assertTrue($call('complete', 'Enamel mu', ['limit' => 3, 'filter' => ['account_id' => 7]]) === ['Enamel mug'], "{$label}: complete");
    assertTrue($call('complete', 'Enamel mu', ['filter' => ['account_id' => 8]]) === [] && $call('complete', 'mu', ['filter' => []]) === ['mug'], "{$label}: complete with a filter");
    assertTrue(str_contains($message(fn() => $call('complete', 'mu', ['limt' => 3])), 'complete: unknown option `limt`; did you mean `limit`?'), "{$label}: unknown option in complete");
    assertTrue(str_contains($message(fn() => $call('complete', 'mu', ['filter' => ['account_id' => null]])), 'filter `account_id` has no value'), "{$label}: null filter in complete fails closed");
    $some = $call('searchIds', 'item', ['limit' => 3]);
    assertTrue(count($some['ids']) === 3 && $some['total_hits'] === 5, "{$label}: some of the matching IDs");
    $all = $call('searchIds', ['kind' => 'prefix', 'prefix' => 'it'], ['filter' => []])['ids'];
    sort($all);
    assertTrue($all === ['p-0', 'p-1', 'p-2', 'p-3', 'p-4'], "{$label}: all matching IDs");
    assertTrue($call('searchIds', 'enamle', ['allow_typos' => true])['similar_words'][0]['similar'][0] === 'enamel', "{$label}: matching IDs of a search with a typo");
    assertTrue(str_contains($message(fn() => $call('searchIds', 'mug', ['filter' => ['account_id' => null]])), 'filter `account_id` has no value'), "{$label}: null filter in searchIds fails closed");
    assertTrue(str_contains($message(fn() => $call('searchIds', 'mug', ['limt' => 1])), 'searchIds: unknown option `limt`; did you mean `limit`?'), "{$label}: unknown option in searchIds");
    assertTrue($call('search', 'mug')['hits'][0]['id'] === $mug['uuid'], "{$label}: default search returns string ID");
    assertTrue($call('search', 'mug', ['filter' => ['account_id' => 8]])['hits'] === [], "{$label}: mapped filter");
    assertTrue(str_contains($message(fn() => $call('search', 'mug', ['filter' => ['account_id' => null]])), 'filter `account_id` has no value'), "{$label}: null filter fails closed");
    foreach (['need_facets' => 'did you mean `facets`?', 'sort_by' => 'did you mean `sort`?', 'field_weights' => 'did you mean `weights`?', 'filters' => 'did you mean `filter`?', 'limt' => 'did you mean `limit`?', 'tenant_id' => 'a field to filter by goes into `filter`', 'x' => 'the options are limit, offset'] as $wrong => $hint) {
        assertTrue(str_contains($message(fn() => $call('search', 'mug', [$wrong => 8])), "unknown option `{$wrong}`; ") && str_contains($message(fn() => $call('search', 'mug', [$wrong => 8])), $hint), "{$label}: unknown option {$wrong}");
    }
    assertTrue(str_contains($message(fn() => $call('msearch', [['q' => 'mug', 'need_facets' => true]])), 'did you mean `facets`?'), "{$label}: unknown option in msearch");
    $start = ['kind' => 'prefix', 'prefix' => 'enam'];
    $phrase = ['kind' => 'phrase', 'terms' => ['mug', 'enamel']];
    $cut = ['kind' => 'phrase', 'terms' => ['namel', 'mu'], 'open_start' => true, 'open_end' => true];
    assertTrue($call('searchStructured', ['query' => $cut])['hits'][0]['id'] === $mug['uuid'], "{$label}: phrase that is cut");
    foreach ([[$phrase, $mug['uuid']], [$start, null]] as [$none, $id]) {
        $combined = ['kind' => 'combined', 'all' => [$start], 'none' => [$none], 'prefer' => [$phrase]];
        assertTrue(($call('searchStructured', ['query' => $combined])['hits'][0]['id'] ?? null) === $id, "{$label}: combined search");
    }
    assertTrue(str_contains($message(fn() => $call('searchStructured', ['query' => ['kind' => 'match_all'], 'need_facets' => true])), 'unknown '), "{$label}: unknown option in searchStructured");
    assertTrue($call('update', $mug['uuid'], ['state' => 'sold']) === ['count' => 1, 'missing' => []], "{$label}: update one");
    assertTrue($call('getDoc', $mug['uuid']) == ['state' => 'sold'] + $mug, "{$label}: update keeps other fields");
    assertTrue($call('update', 'none', ['price' => 1]) === ['count' => 0, 'missing' => ['none']], "{$label}: update missing");
    $many = $call('update', [['uuid' => 'p-1', 'price' => 2], ['uuid' => 'none', 'price' => 1]]);
    assertTrue($many === ['count' => 1, 'missing' => ['none']], "{$label}: update many");
    $report = $call('sync', [$mug, ['uuid' => 'p-2', 'name' => 'Item 2']]);
    assertTrue($report === ['written' => 1, 'unchanged' => 1, 'deleted' => 4], "{$label}: sync");
    $broken = static function () use ($mug): Generator {
        yield $mug;
        throw new RuntimeException('source failed');
    };
    assertTrue($message(fn() => $call('sync', $broken())) === 'source failed', "{$label}: broken sync rethrows");
    assertTrue(str_contains($message(fn() => $call('sync', [])), 'allow_empty'), "{$label}: empty sync refused");
    assertTrue(str_contains($message(fn() => $call('upsert', ['uuid' => 'x', 'nmae' => 'typo'])), 'did you mean `name`'), "{$label}: typo hint");
    assertTrue($call('delete', 'p-2') === 1 && $call('getDocs', ['p-2', $mug['uuid']]) == [null, $mug], "{$label}: delete");
}

const PRODUCTS = [
    'fields' => [
        'uuid' => 'text_id', 'name' => 'title', 'summary' => 'text', 'details' => 'text',
        'account_id' => 'customer', 'state' => 'filter', 'price' => 'number',
    ],
];

$repoRoot = dirname(__DIR__, 3);
$several = json_decode(file_get_contents($repoRoot . '/conformance/several-indexes.json'), true, 32, JSON_THROW_ON_ERROR);

/** Runs the table of tests that all clients share. */
function exerciseSeveral(array $table, callable $search, callable $complete, string $label): void
{
    foreach (['searches' => $search, 'completions' => $complete] as $kind => $call) {
        foreach ($table[$kind] as $case) {
            if ($label !== 'HTTP' && in_array('gone', $case['indexes'], true)) {
                continue;
            }
            $what = "{$label}: " . json_encode($case);
            try {
                $found = $call($case['indexes'], $case['query'] ?? $case['q'], $case['options'] ?? []);
            } catch (\RuntimeException | \InvalidArgumentException $e) {
                assertTrue(isset($case['error']) && str_contains($e->getMessage(), $case['error']), "{$what}: {$e->getMessage()}");
                continue;
            }
            assertTrue(!isset($case['error']), "{$what} is refused");
            if ($kind === 'completions') {
                assertTrue($found === $case['completions'], $what);
                continue;
            }
            $hits = $found['hits'];
            assertTrue(array_map(static fn(array $h): array => [$h['index'], $h['id']], $hits) === $case['hits'], $what);
            assertTrue($found['total_hits'] === ($case['total'] ?? count($hits)), "{$what}: total");
            assertTrue(($found['similar_words'] ?? null) === ($case['similar_words'] ?? null), "{$what}: similar words");
            assertTrue(($hits[0]['highlighted_title'] ?? null) === ($case['title'] ?? null), "{$what}: title");
        }
    }
}
$daemonBin = $repoRoot . '/target/release/talonsearchd' . (PHP_OS_FAMILY === 'Windows' ? '.exe' : '');
$tmpDir = sys_get_temp_dir() . '/talon_php_test_' . getmypid() . '_' . bin2hex(random_bytes(4));
mkdir($tmpDir, 0777, true);
$dataDir = $tmpDir . '/data';
$unixSock = PHP_OS_FAMILY === 'Windows' ? null : $tmpDir . '/http.sock';

$cmd = [$daemonBin, '--data-dir', $dataDir, '--http', '127.0.0.1:0'];
if ($unixSock !== null) {
    $cmd[] = '--http-unix';
    $cmd[] = $unixSock;
}

$proc = proc_open($cmd, [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
assertTrue(is_resource($proc), 'spawn talonsearchd');

$cleanup = static function () use (&$proc, &$pipes, $tmpDir): void {
    if (is_resource($proc)) {
        proc_terminate($proc);
        foreach ($pipes as $p) {
            if (is_resource($p)) {
                fclose($p);
            }
        }
        proc_close($proc);
        $proc = null;
    }
    if (is_dir($tmpDir)) {
        $it = new RecursiveIteratorIterator(
            new RecursiveDirectoryIterator($tmpDir, FilesystemIterator::SKIP_DOTS),
            RecursiveIteratorIterator::CHILD_FIRST,
        );
        foreach ($it as $item) {
            $item->isDir() ? rmdir($item->getPathname()) : unlink($item->getPathname());
        }
        rmdir($tmpDir);
    }
};

try {
    stream_set_blocking($pipes[1], false);
    $deadline = microtime(true) + 5.0;
    $out = '';
    while (microtime(true) < $deadline) {
        $chunk = fread($pipes[1], 4096);
        if (is_string($chunk) && $chunk !== '') {
            $out .= $chunk;
            if (str_contains($out, 'READY')) {
                break;
            }
        }
        usleep(5000);
    }
    assertTrue(str_contains($out, 'READY'), 'talonsearchd printed READY');
    // Before that, it said which port it got.
    $url = null;
    while ($url === null && ($line = fgets($pipes[2])) !== false) {
        $url = preg_match('~listening on (http://127\.0\.0\.1:\d+)~', $line, $found) === 1 ? $found[1] : null;
    }
    assertTrue($url !== null, 'talonsearchd said its address');

    // 1. HTTP TCP + Unix socket clients (ext-curl)
    $http = new TalonHttpClient($url);
    $uds = $unixSock !== null ? new TalonHttpClient('http://localhost', $unixSock) : $http;

    $health = $http->health();
    assertTrue(($health['ok'] ?? false) === true, 'health ok');
    assertTrue(
        TalonNativeIndex::version() === (($health['version'] ?? '') . '+' . ($health['git_sha'] ?? '')),
        'native version matches daemon health version+git_sha',
    );
    $bi = TalonNativeIndex::buildInfo();
    assertTrue(
        $bi['version'] === ($health['version'] ?? '') && $bi['git_sha'] === ($health['git_sha'] ?? ''),
        'native buildInfo matches daemon health',
    );
    $http->createIndex('articles', [
        'schema' => [
            'fields' => [
                'tenant_id' => 'customer', 'category' => 'filter', 'status' => 'filter', 'year' => 'number',
                'code' => 'code', 'title' => 'title', 'body' => 'text',
            ],
            'language' => 'english',
            'synonyms' => [['writeup', 'disciplinary']],
        ],
    ]);
    assertTrue($http->listIndexes() === ['articles'], 'listIndexes');

    $up = $http->upsert('articles', [
        [
            'id' => 1,
            'tenant_id' => 7,
            'category' => 'law',
            'status' => 'active',
            'year' => 2026,
            'code' => 'LAW-001',
            'title' => 'Paid Family Leave',
            'body' => 'Registered nurses qualify for paid family leave.',
        ],
        [
            'id' => 2,
            'tenant_id' => 7,
            'category' => 'form',
            'status' => 'active',
            'year' => 2025,
            'code' => 'MCQUEEN-02',
            'title' => 'Disciplinary Warning Form',
            'body' => 'Formal coaching and disciplinary documentation.',
        ],
    ]);
    assertTrue($up === 2, 'upsert 2 docs');

    $synHit = $uds->search('articles', 'writeup', ['highlight' => true]);
    assertTrue(($synHit['hits'][0]['id'] ?? 0) === 2, 'UDS synonym match');

    $ms = $uds->msearch('articles', [
        ['q' => 'family', 'include_docs' => true],
        ['q' => 'overtime', 'limit' => 5],
    ]);
    assertTrue(count($ms['results']) === 2, 'msearch count');
    assertTrue(($ms['results'][0]['hits'][0]['doc']['code'] ?? '') === 'LAW-001', 'include_docs');

    assertTrue(($http->getDoc('articles', 1)['code'] ?? '') === 'LAW-001', 'getDoc hit');
    assertTrue($http->getDoc('articles', 999999) === null, 'getDoc miss');
    $docs = $http->getDocs('articles', [1, 2, 999999]);
    assertTrue(($docs[0]['id'] ?? 0) === 1 && ($docs[1]['id'] ?? 0) === 2 && $docs[2] === null, 'getDocs batch');

    assertTrue($http->searchIds('articles', 'family | disciplinary') === ['total_hits' => 2, 'ids' => [1, 2]], 'searchIds with numbers');
    // More IDs than one call takes, and two documents that are too large for one answer.
    $http->createIndex('large');
    $http->upsert('large', array_map(static fn(int $id) => ['id' => $id, 'body' => str_repeat('large ', 1_500_000)], [1, 2]));
    $many = [1, ...array_fill(0, 1500, 7), 2, 1];
    $large = array_map(static fn(?array $d) => $d['id'] ?? 7, $http->getDocs('large', $many));
    assertTrue($large === $many && $http->getDocs('large', []) === [], 'getDocs of many and large documents');
    try {
        $http->search('large', str_repeat('a', 5 << 20));
        assertTrue(false, 'a search of 5 MiB is refused');
    } catch (TalonHttpException $e) {
        assertTrue($e->status === 413 && str_contains($e->getMessage(), '4 MiB at most'), "a search of 5 MiB: {$e->getMessage()}");
    }
    $http->deleteIndex('large');

    $http->upsert('articles', [
        [
            'id' => 3,
            'tenant_id' => 7,
            'category' => 'policy',
            'status' => 'active',
            'year' => 2026,
            'code' => 'POL-03',
            'title' => 'Travel Policy',
            'body' => 'Book early.',
        ],
    ]);
    assertTrue(($http->getDoc('articles', 3)['code'] ?? '') === 'POL-03', 'upsert');

    // Typed 400 error on unknown filter key
    $got400 = false;
    try {
        $http->search('articles', 'family', ['filter' => ['tenant' => 7]]);
    } catch (TalonHttpException $e) {
        $got400 = $e->status === 400;
    }
    assertTrue($got400, 'unknown filter key throws 400 TalonHttpException');

    $http->createIndex('products', ['schema' => PRODUCTS]);
    exerciseMapped(fn(string $m, mixed ...$a): mixed => $http->{$m}('products', ...$a), 'HTTP');
    foreach ($several['indexes'] as $name => $index) {
        $http->createIndex($name, ['schema' => $index['schema']]);
        $http->upsert($name, $index['docs']);
    }
    foreach ([$http, $uds] as $client) {
        exerciseSeveral($several, $client->searchIndexes(...), $client->completeIndexes(...), 'HTTP');
        $het = $client->msearchIndexes([
            ['index' => 'articles', 'q' => 'family', 'include_docs' => true],
            ['index' => 'products', 'q' => 'mug', 'filter' => ['account_id' => 7], 'include_docs' => true],
        ]);
        assertTrue(count($het['results']) === 2, 'msearchIndexes count');
        assertTrue(($het['results'][0]['hits'][0]['id'] ?? 0) === 1, 'msearchIndexes numeric id');
        assertTrue(($het['results'][1]['hits'][0]['id'] ?? '') === '0198c7a2/7e5b+7c31', 'msearchIndexes text_id');
    }
    $gotBadHet = false;
    try {
        $http->msearchIndexes([['index' => '', 'q' => 'family']]);
    } catch (\InvalidArgumentException) {
        $gotBadHet = true;
    }
    assertTrue($gotBadHet, 'msearchIndexes refuses empty index');
    $got404Het = false;
    try {
        $http->msearchIndexes([['index' => 'missing_idx', 'q' => 'family']]);
    } catch (TalonHttpException $e) {
        $got404Het = $e->status === 404 && $e->errorCode === 'index_not_found';
    }
    assertTrue($got404Het, 'msearchIndexes unknown index returns 404 index_not_found');
    foreach (array_keys($several['indexes']) as $name) {
        $http->deleteIndex($name);
    }
    $http->deleteIndex('products');

    // 2. Native ext-ffi live reader synced via state.shm + embedded standalone index
    if (extension_loaded('ffi')) {
        $live = TalonNativeIndex::openReadOnlyLive($dataDir . '/articles');
        try {
            assertTrue($live->searchIds('family') === $http->searchIds('articles', 'family'), 'searchIds in process');
            assertTrue($live->searchIds('nothing') === ['total_hits' => 0, 'ids' => []], 'searchIds without matches');
            $fast = $live->search('family | leave', [
                'limit' => 10,
                'filter' => ['tenant_id' => 7, 'status' => 'active'],
                'need_exact_total' => true,
            ]);
            assertTrue(($fast['hits'][0]['id'] ?? 0) === 1 && $fast['total_hits'] === 1, 'FFI fast search');

            // Tenant isolation on fast path: tenant 99 must return 0 hits!
            $otherTenant = $live->search('family | leave', [
                'limit' => 10,
                'filter' => ['tenant_id' => 99, 'status' => 'active'],
                'need_exact_total' => true,
            ]);
            assertTrue($otherTenant['total_hits'] === 0 && count($otherTenant['hits']) === 0, 'FFI tenant ACL isolation');

            // Unknown filter key rejected loudly
            $badFilterRejected = false;
            try {
                $live->search('family', ['filter' => ['tenant' => 7]]);
            } catch (RuntimeException) {
                $badFilterRejected = true;
            }
            assertTrue($badFilterRejected, 'FFI rejects unknown filter key');

            $refusal = '';
            try {
                $live->search('"' . str_repeat('family ', 257) . '"');
            } catch (RuntimeException $e) {
                $refusal = $e->getMessage();
            }
            assertTrue(str_contains($refusal, 'the most is 256'), 'FFI refuses a phrase of 257 words');

            $typo = $live->search('famliy', ['allow_typos' => true]);
            assertTrue($typo['similar_words'][0]['similar'][0] === 'family' && $live->search('famliy')['hits'] === [], 'FFI search with a typo');
            $meant = $live->search('famliy', ['suggest_spelling' => true]);
            assertTrue($meant['did_you_mean'] === 'family' && $meant['hits'] === [], 'FFI suggested spelling');

            $infix = $live->search('@(title,code) *ueen*');
            assertTrue(($infix['hits'][0]['id'] ?? 0) === 2, 'FFI infix');

            $infixOr = $live->search('*fami*|*ueen*');
            assertTrue(count($infixOr['hits']) >= 2, 'FFI multi-term infix OR');
            $infixAnd = $live->search('*fami* *leav*');
            assertTrue(($infixAnd['hits'][0]['id'] ?? 0) === 1 && count($infixAnd['hits']) === 1, 'FFI multi-term infix AND');

            $http->delete('articles', [2, 3]);
            assertTrue($live->getDoc(2) === null && $live->getDoc(3) === null, 'FFI state.shm sees delete');

            $http->persist('articles');
            $http->compact('articles');
            $after = $live->search('"paid family leave"', ['highlight' => true, 'include_docs' => true]);
            assertTrue(($after['hits'][0]['id'] ?? 0) === 1, 'FFI state.shm sees compact');
            assertTrue(str_contains((string) ($after['hits'][0]['snippet'] ?? ''), '<mark>'), 'FFI snippet');
            assertTrue(str_contains((string) ($after['hits'][0]['highlighted_title'] ?? ''), '<mark>'), 'FFI title');
            assertTrue(($after['hits'][0]['doc']['code'] ?? '') === 'LAW-001', 'FFI include_docs');

            // Standalone embedded openOrCreate + single-writer lock verification
            $embDir = $tmpDir . '/embedded';
            $customers = ['fields' => ['tenant_id' => 'customer', 'title' => 'title', 'body' => 'text', 'year' => 'number']];
            $emb = TalonNativeIndex::openOrCreate($embDir, $customers);
            $emb->persist();
            $lockBlocked = false;
            try {
                TalonNativeIndex::open($embDir);
            } catch (RuntimeException) {
                $lockBlocked = true;
            }
            assertTrue($lockBlocked, 'FFI writer.lock blocks second writer');
            $emb->upsert(['id' => 10, 'title' => 'Embedded PHP', 'body' => 'Zero IPC native search']);
            assertTrue(($emb->search('embedded')['hits'][0]['id'] ?? 0) === 10, 'embedded upsert+search');

            // PHP has no integer for the upper half of the IDs, which come as exact text.
            $large = [PHP_INT_MAX, '9223372036854775808', '18446744073709551615'];
            foreach ($large as $id) {
                $emb->upsert(['id' => $id, 'title' => 'gigantic']);
                $http->upsert('articles', ['id' => $id, 'title' => 'gigantic']);
            }
            $hitIds = static fn(array $found): array => array_column($found['hits'], 'id');
            foreach ([
                'FFI' => $emb->searchIds('gigantic')['ids'],
                'HTTP' => $http->searchIds('articles', 'gigantic')['ids'],
                'FFI hits without JSON' => $hitIds($emb->search('gigantic')),
                'FFI hits with JSON' => $hitIds($emb->search('gigantic', ['sort' => 'id'])),
                'HTTP hits' => $hitIds($http->search('articles', 'gigantic', ['sort' => 'id'])),
                'FFI documents' => array_column($emb->getDocs($large), 'id'),
                'HTTP documents' => array_column($http->getDocs('articles', $large), 'id'),
            ] as $where => $got) {
                assertTrue($got === $large, "{$where}: large IDs " . json_encode($got));
            }
            $emb->delete($large);
            $http->delete('articles', $large);

            // A filter means the same with JSON and without, which up to 256 hits come.
            $values = [null, '', ' ', 'active', 'acme', '7', '2024', "a\0b", 0, 7, 2024, -1, 2 ** 32, 1.5, 7.0, NAN, true, false,
                [], [7], ['active'], [null], ['not' => 'active'], ['min' => 2024], ['min' => null]];
            $listed = ['status' => 'filter', 'title' => 'title', 'year' => 'number'];
            foreach ([$listed, $listed + ['shop' => 'customer']] as $n => $fields) {
                $one = TalonNativeIndex::openOrCreate("{$tmpDir}/filters{$n}", ['fields' => $fields]);
                foreach ([['active', 7], ['acme', 8], ['', 0], ['true', 1]] as $i => [$status, $shop]) {
                    $doc = ['id' => $i, 'title' => 'alpha', 'status' => $status, 'year' => 2023 + $i % 2, 'shop' => $shop];
                    $one->upsert(array_intersect_key($doc, ['id' => true] + $fields));
                }
                $outcome = static function (mixed $filter, int $limit) use ($one): mixed {
                    try {
                        $found = $one->search('alpha', ['filter' => $filter, 'limit' => $limit]);
                        // JSON has fewer digits.
                        return [array_map(static fn(array $h): array => [$h['id'], round($h['score'], 5)], $found['hits']), $found['total_hits']];
                    } catch (\Throwable $e) {
                        return $e::class . ': ' . $e->getMessage();
                    }
                };
                $filters = [null, [], ['status'], [7], '', 'status', 0, 7, 0.0, false, true, new \stdClass(), new \ArrayObject(['shop' => 7]), ['shop' => 7, 'status' => null], ['status' => 'acme', 'year' => ['min' => null]]];
                foreach (['shop', 'status', 'year', 'title', 'nothing'] as $key) {
                    foreach ($values as $value) {
                        $filters[] = [$key => $value];
                    }
                }
                foreach ($filters as $filter) {
                    [$fast, $slow] = [$outcome($filter, 256), $outcome($filter, 257)];
                    assertTrue($fast === $slow, 'FFI filter ' . var_export([$fields, $filter, $fast, $slow], true));
                }
                $said = static function (array $options, int $limit) use ($one): string {
                    try {
                        $found = $one->search('alpha', $options + ['filter' => ['status' => 'active'], 'limit' => $limit]);
                        return 'total ' . $found['total_hits'];
                    } catch (Throwable $e) {
                        return preg_replace('/ at line 1 column \d+/', '', $e->getMessage());
                    }
                };
                $switches = ['need_exact_total', 'enable_proximity_boost', 'highlight', 'include_docs', 'explain'];
                $switches = [...$switches, 'profile', 'allow_typos', 'suggest_spelling', 'strict_syntax'];
                foreach ($switches as $name) {
                    foreach ([true, false] as $value) {
                        $both = [$said([$name => $value], 256), $said([$name => $value], 257)];
                        assertTrue(str_starts_with($both[0], 'total ') && $both[0] === $both[1], "$name can be on and off");
                    }
                    foreach (['false', 'true', '', 0, 1, []] as $value) {
                        $both = [$said([$name => $value], 256), $said([$name => $value], 257)];
                        assertTrue(!str_starts_with($both[0], 'total ') && $both[0] === $both[1], "$name is no switch: " . json_encode([$value, $both]));
                    }
                }
                foreach (['sort', 'after', 'facets', 'weights', 'exclude_terms', 'snippet_chars', 'search_timeout_ms'] as $name) {
                    $both = [$said([$name => false], 256), $said([$name => false], 257)];
                    assertTrue(!str_starts_with($both[0], 'total ') && $both[0] === $both[1], "$name is not false: " . json_encode($both));
                }
                foreach ([256, 257] as $limit) {
                    foreach (['', 'status', 0, 7, 0.0, false, true, new \stdClass(), new \ArrayObject(['shop' => 7])] as $filter) {
                        assertTrue($outcome($filter, $limit) === 'InvalidArgumentException: filter must be an associative array', 'FFI refuses a filter that is none');
                    }
                    assertTrue(str_contains((string) json_encode($outcome([7], $limit)), 'must be an object, not an array'), 'FFI refuses a list as a filter');
                }
                $all = ['query' => ['kind' => 'match_all'], 'filter' => []];
                assertTrue($one->searchStructured($all)['total_hits'] === 4 && $one->msearch([$all])['results'][0]['total_hits'] === 4, 'FFI takes an empty filter');
                $mine = $outcome(['shop' => 8], 256);
                assertTrue($n === 0 ? str_contains((string) $mine, 'unknown filter field `shop`') : $mine[1] === 1 && $mine[0][0][0] === 1, 'FFI filters by the customer');
                $one->close();
            }

            // A value can close the index while it becomes JSON.
            foreach ([256, 257] as $limit) {
                $one = TalonNativeIndex::openOrCreate($tmpDir . '/closing' . $limit, ['fields' => ['status' => 'filter']]);
                $closing = new class ($one) implements \JsonSerializable {
                    public function __construct(private TalonNativeIndex $index) {}

                    public function jsonSerialize(): string
                    {
                        $this->index->close();
                        return 'active';
                    }
                };
                try {
                    $one->search('*', ['limit' => $limit, 'filter' => ['status' => $closing]]);
                    $why = '';
                } catch (RuntimeException $e) {
                    $why = $e->getMessage();
                }
                assertTrue($why === 'TalonNativeIndex has been closed', "FFI search of an index that its filter closed: {$why}");
            }

            // A search that is stopped after two seconds is not run again.
            $one = TalonNativeIndex::openOrCreate($tmpDir . '/slow');
            $body = 'tea ' . str_repeat('mug ', 500);
            $one->upsert(array_map(static fn(int $id): array => ['id' => $id, 'body' => $body], range(1, 6000)));
            $started = microtime(true);
            try {
                $one->search('"' . str_repeat('mug ', 200) . 'tea"~32');
                $why = '';
            } catch (RuntimeException $e) {
                $why = $e->getMessage();
            }
            $took = microtime(true) - $started;
            assertTrue(str_contains($why, '`search_timeout_ms`') && $took < 3.5, "FFI stops a search once, after {$took} s: {$why}");
            $one->close();

            // Clone must be prohibited (prevents double-free), non-array filter must fail closed, NUL rejected
            $cloneBlocked = false;
            try {
                $_ = clone $emb;
            } catch (BadMethodCallException) {
                $cloneBlocked = true;
            }
            assertTrue($cloneBlocked, 'FFI prohibits cloning');
            $badFilterType = false;
            try {
                $emb->search('embedded', ['filter' => 'tenant=7']);
            } catch (InvalidArgumentException) {
                $badFilterType = true;
            }
            assertTrue($badFilterType, 'FFI rejects non-array filter');
            $http->createIndex('tenants', ['schema' => $customers]);
            $http->upsert('tenants', ['id' => 1, 'title' => 'embedded']);
            $all = ['query' => ['kind' => 'match_all'], 'filter' => []];
            assertTrue($http->searchStructured('tenants', $all)['total_hits'] === 1, 'HTTP takes an empty filter');
            assertTrue($http->msearch('tenants', [$all])['results'][0]['total_hits'] === 1, 'HTTP takes an empty filter in msearch');
            assertTrue($http->search('tenants', 'embedded', ['filter' => []])['total_hits'] === 1, 'HTTP takes an empty filter in search');
            $noTenant = static fn(mixed $v, bool $marks): array => ['filter' => ['tenant_id' => $v], 'highlight' => $marks];
            foreach ([[null, false], [null, true], ['', false], ['', true]] as [$tenant, $marks]) {
                foreach ([
                    'FFI search' => fn() => $emb->search('embedded', $noTenant($tenant, $marks)),
                    'FFI sync' => fn() => $emb->sync([], ['tenant_id' => $tenant], true),
                    'HTTP search' => fn() => $http->search('tenants', 'embedded', $noTenant($tenant, $marks)),
                    'HTTP sync' => fn() => $http->sync('tenants', [], ['tenant_id' => $tenant], true),
                ] as $label => $call) {
                    $refusal = '';
                    try {
                        $call();
                    } catch (\Throwable $e) {
                        $refusal = $e->getMessage();
                    }
                    assertTrue(str_contains($refusal, 'tenant_id'), "{$label} refuses an empty tenant: {$refusal}");
                }
            }
            $http->deleteIndex('tenants');
            $nulBlocked = false;
            try {
                $emb->search("emb\0edded");
            } catch (InvalidArgumentException) {
                $nulBlocked = true;
            }
            assertTrue($nulBlocked, 'FFI rejects embedded NUL');

            // An index of an earlier version: `open` names the function, which builds it again.
            $oldDir = $tmpDir . '/old';
            $oldIndex = __DIR__ . '/../../../crates/talonsearch-core/tests/formats/3/index';
            foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator($oldIndex, FilesystemIterator::SKIP_DOTS)) as $file) {
                $to = $oldDir . substr($file->getPathname(), strlen($oldIndex));
                @mkdir(dirname($to), 0777, true);
                copy($file->getPathname(), $to);
            }
            $refused = '';
            try {
                TalonNativeIndex::open($oldDir);
            } catch (RuntimeException $e) {
                $refused = $e->getMessage();
            }
            assertTrue(str_contains($refused, '`upgrade`'), "open of an old index names `upgrade`: {$refused}");
            $upgraded = TalonNativeIndex::upgrade($oldDir);
            assertTrue($upgraded->search('creme jose', ['need_exact_total' => true])['total_hits'] === 70, 'upgrade of an old index');
            $upgraded->close();

            $forms = TalonNativeIndex::createEmpty($tmpDir . '/forms', ['typed_words_first' => true]);
            $forms->upsert([['id' => 1, 'title' => 'jumps'], ['id' => 2, 'title' => 'jumping']]);
            foreach ([[[], [2, 1]], [['typed_words_first' => true], [2, 1]], [['typed_words_first' => false], [1, 2]]] as [$options, $wanted]) {
                foreach ([[], ['offset' => 0, 'search_timeout_ms' => 500]] as $more) {
                    $ids = array_column($forms->search('jumping', $options + $more)['hits'], 'id');
                    assertTrue($ids === $wanted, 'typed_words_first in a search: ' . json_encode([$options, $more, $ids]));
                }
            }
            $forms->close();
            $products = TalonNativeIndex::openOrCreate($tmpDir . '/products', PRODUCTS);
            exerciseMapped(fn(string $m, mixed ...$a): mixed => $products->{$m}(...$a), 'FFI');
            $opened = [];
            foreach ($several['indexes'] as $name => $index) {
                $opened[$name] = TalonNativeIndex::createEmpty("{$tmpDir}/several-{$name}", $index['schema']);
                $opened[$name]->upsert($index['docs']);
            }
            $named = static fn(array $names): array => array_combine($names, array_map(static fn(string $name): TalonNativeIndex => $opened[$name], $names));
            exerciseSeveral(
                $several,
                static fn(array $names, mixed ...$a): array => TalonNativeIndex::searchIndexes($named($names), ...$a),
                static fn(array $names, mixed ...$a): array => TalonNativeIndex::completeIndexes($named($names), ...$a),
                'FFI',
            );
            // PHP makes a number of this key.
            $found = TalonNativeIndex::searchIndexes(['2025' => $opened['y2025']], 'policy');
            assertTrue($found['hits'][0]['index'] === '2025', 'a name of digits stays a text');
            // The request is made into JSON before the handles are read.
            $closing = new class ($opened['y2025']) implements JsonSerializable {
                public function __construct(private TalonNativeIndex $index) {}

                public function jsonSerialize(): string
                {
                    $this->index->close();
                    return 'mu';
                }
            };
            try {
                TalonNativeIndex::searchIndexes(['gone' => $opened['y2025']], ['kind' => 'prefix', 'prefix' => $closing]);
                assertTrue(false, 'an index that the request closes is not searched');
            } catch (RuntimeException $e) {
                assertTrue($e->getMessage() === "index 'gone' has been closed", $e->getMessage());
            }
            array_map(static fn(TalonNativeIndex $index) => $index->close(), $opened);
            $products->close();

            $config = $tmpDir . '/talonsearch.json';
            file_put_contents($config, '{"data_dir": "data", "indexes": {"products": {"fields": {"name": "title", "price": "keep"}, "source": {"url": "$X", "table": "t"}}}}');
            $fromConfig = TalonNativeIndex::fromConfig('products', $config);
            $fromConfig->upsert(['id' => 1, 'name' => 'Mug', 'price' => 3]);
            $reader = TalonNativeIndex::fromConfig('products', $config, true);
            assertTrue(($reader->getDoc(1)['price'] ?? null) === 3, 'fromConfig');
            $reader->close();
            $fromConfig->close();

            $privateCfg = $tmpDir . '/private.json';
            $notes = static fn(string $role): string => '{"data_dir": "notes", "indexes": {"shops": {"fields": {"name": "title", "notes": "' . $role . '"}}}}';
            file_put_contents($privateCfg, $notes('text'));
            TalonNativeIndex::fromConfig('shops', $privateCfg)->close();
            foreach (['private', "private\u{85}html", "private\u{a0}html"] as $role) {
                file_put_contents($privateCfg, $notes($role));
                try {
                    TalonNativeIndex::fromConfig('shops', $privateCfg, true);
                    assertTrue(false, 'fromConfig readOnly must reject an index from before a field was private');
                } catch (RuntimeException $e) {
                    assertTrue(str_contains($e->getMessage(), 'before `notes` was `private`'), $e->getMessage());
                }
            }

            $strictCfg = $tmpDir . '/strict.json';
            file_put_contents($strictCfg, '{"data_dir": "strict_data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}}}}');
            $openShops = TalonNativeIndex::fromConfig('shops', $strictCfg);
            $openShops->upsert(['id' => 1, 'name' => 'Mug', 'shop' => 7]);
            $openShops->close();
            file_put_contents($strictCfg, '{"data_dir": "strict_data", "indexes": {"shops": {"fields": {"name": "title", "shop": "customer"}, "require_customer_filter": true}}}');
            try {
                TalonNativeIndex::fromConfig('shops', $strictCfg, true);
                assertTrue(false, 'fromConfig readOnly must reject require_customer_filter mismatch');
            } catch (RuntimeException $e) {
                assertTrue(str_contains($e->getMessage(), 'without `require_customer_filter`'), $e->getMessage());
            }
            $rmTree = static function (string $path) use (&$rmTree): void {
                if (!file_exists($path)) {
                    return;
                }
                if (is_dir($path)) {
                    foreach (scandir($path) ?: [] as $entry) {
                        if ($entry !== '.' && $entry !== '..') {
                            $rmTree($path . '/' . $entry);
                        }
                    }
                    rmdir($path);
                } else {
                    unlink($path);
                }
            };
            $rmTree($tmpDir . '/strict_data/shops');
            $strictShops = TalonNativeIndex::fromConfig('shops', $strictCfg);
            $strictShops->upsert([['id' => 1, 'name' => 'Mug', 'shop' => 7], ['id' => 2, 'name' => 'Mug', 'shop' => 8]]);
            $strictReader = TalonNativeIndex::fromConfig('shops', $strictCfg, true);
            try {
                $strictReader->search('mug');
                assertTrue(false, 'strict readOnly reader must reject unscoped search');
            } catch (RuntimeException $e) {
                assertTrue(str_contains($e->getMessage(), 'require_customer_filter'), $e->getMessage());
            }
            $scopedHits = $strictReader->search('mug', ['filter' => ['shop' => 7]])['hits'];
            assertTrue(count($scopedHits) === 1 && $scopedHits[0]['id'] === 1, 'strict readOnly scoped search');
            $strictReader->close();
            $strictShops->close();

            // Swapped customer/filter field roles must fail on readOnly open until rebuilt.
            $swapCfg = $tmpDir . '/swap.json';
            file_put_contents($swapCfg, '{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "region": "customer", "shop": "filter"}, "require_customer_filter": true}}}');
            $regionItems = TalonNativeIndex::fromConfig('items', $swapCfg);
            $regionItems->upsert(['id' => 1, 'name' => 'Mug', 'region' => 1, 'shop' => '7']);
            $regionItems->close();
            file_put_contents($swapCfg, '{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}, "require_customer_filter": true}}}');
            try {
                TalonNativeIndex::fromConfig('items', $swapCfg, true);
                assertTrue(false, 'fromConfig readOnly must reject swapped customer field');
            } catch (RuntimeException $e) {
                assertTrue(str_contains($e->getMessage(), 'customer field `region`, not `shop`'), $e->getMessage());
            }
            $rmTree($tmpDir . '/swap_data/items');
            $shopItems = TalonNativeIndex::fromConfig('items', $swapCfg);
            $shopItems->upsert([['id' => 1, 'name' => 'Mug', 'shop' => 7, 'region' => 'west'], ['id' => 2, 'name' => 'Mug', 'shop' => 8, 'region' => 'west']]);
            $shopReader = TalonNativeIndex::fromConfig('items', $swapCfg, true);
            $shopHits = $shopReader->search('mug', ['filter' => ['shop' => 7]])['hits'];
            assertTrue(count($shopHits) === 1 && $shopHits[0]['id'] === 1, 'swapped rebuild readOnly scoped search');
            $shopReader->close();

            // Malformed require_customer_filter values must fail strictly; bool and omitted succeed.
            foreach (['"true"', '"false"', '1', 'null'] as $bad) {
                file_put_contents($swapCfg, '{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}, "require_customer_filter": ' . $bad . '}}}');
                try {
                    TalonNativeIndex::fromConfig('items', $swapCfg, true);
                    assertTrue(false, 'malformed require_customer_filter must fail: ' . $bad);
                } catch (InvalidArgumentException $e) {
                    assertTrue(str_contains($e->getMessage(), 'must be a boolean'), $e->getMessage());
                }
            }
            foreach ([', "require_customer_filter": false', ''] as $suffix) {
                file_put_contents($swapCfg, '{"data_dir": "swap_data", "indexes": {"items": {"fields": {"name": "title", "shop": "customer", "region": "filter"}' . $suffix . '}}}');
                $okReader = TalonNativeIndex::fromConfig('items', $swapCfg, true);
                assertTrue(count($okReader->search('mug', ['filter' => ['shop' => 7]])['hits']) === 1, 'valid require_customer_filter config');
                $okReader->close();
            }
            $shopItems->close();

            $refusalOf = static function (callable $call): string {
                try {
                    $call();
                } catch (\Throwable $e) {
                    return $e->getMessage();
                }
                return 'no error';
            };
            $missingLib = $tmpDir . '/missing.so';
            $libBefore = getenv('TALONSEARCH_LIB_PATH');
            putenv("TALONSEARCH_LIB_PATH={$missingLib}");
            $refusal = $refusalOf(static fn() => TalonNativeIndex::version());
            assertTrue(str_contains($refusal, 'TALONSEARCH_LIB_PATH') && str_contains($refusal, $missingLib), $refusal);
            putenv('TALONSEARCH_LIB_PATH=');
            assertTrue(str_contains(TalonNativeIndex::version(), '+'), 'an empty library path means none');
            putenv($libBefore === false ? 'TALONSEARCH_LIB_PATH' : "TALONSEARCH_LIB_PATH={$libBefore}");
            $refusal = $refusalOf(static fn() => $emb->getDocs([1, -7]));
            assertTrue(str_contains($refusal, 'got -7'), $refusal);
            $refusal = $refusalOf(static fn() => $emb->search('leave', ['filter' => ['tenant_id' => -5]]));
            assertTrue(str_contains($refusal, 'got -5'), $refusal);

            $emb->close();
            $emb->close(); // idempotent double-close

            // state.shm writer_health: omitted when unset, lossless >2^53 source_lsn when set
            assertTrue(!array_key_exists('writer_health', $live->stats()), 'writer_health omitted when unset');
            assertTrue(!array_key_exists('writer_health', $http->stats('articles')), 'http writer_health omitted when unset');
            $shmFh = fopen("{$dataDir}/articles/state.shm", 'r+b');
            assertTrue($shmFh !== false, 'open state.shm');
            fseek($shmFh, 24);
            fwrite($shmFh, pack('PPPPP', 1, 1700000005000, 1700000004000, 9007199254741523, 2));
            fclose($shmFh);
            $expectedHealth = [
                'state' => 'ready',
                'heartbeat_ms' => 1700000005000,
                'last_sync_ms' => 1700000004000,
                'source_lsn' => '9007199254741523',
            ];
            assertTrue(($live->stats()['writer_health'] ?? null) === $expectedHealth, 'native writer_health');
            assertTrue(($http->stats('articles')['writer_health'] ?? null) === $expectedHealth, 'http writer_health');
        } finally {
            $live->close();
        }
    }

    // Atomic index aliases
    assertTrue($http->listAliases() === [], 'listAliases empty');
    $http->createIndex('articles_v2');
    $http->upsert('articles_v2', ['id' => 99, 'title' => 'Solar Lantern']);
    $created = $http->setAlias('live', 'articles');
    assertTrue($created === ['ok' => true, 'alias' => 'live', 'index' => 'articles', 'previous' => null], 'setAlias create');
    assertTrue($uds->listAliases() === ['live' => 'articles'], 'listAliases after create');
    assertTrue($uds->search('live', 'family')['hits'][0]['id'] === 1, 'search through alias v1');
    try {
        $http->deleteIndex('articles');
        assertTrue(false, 'deleteIndex while aliased should fail');
    } catch (TalonHttpException $e) {
        assertTrue($e->status === 409 && $e->errorCode === 'index_has_aliases', "deleteIndex aliased: {$e->getMessage()}");
    }
    try {
        $http->deleteIndex('live');
        assertTrue(false, 'deleteIndex on alias should fail');
    } catch (TalonHttpException $e) {
        assertTrue($e->status === 409 && $e->errorCode === 'is_alias', "deleteIndex on alias: {$e->getMessage()}");
    }
    $swapped = $http->setAlias('live', 'articles_v2');
    assertTrue($swapped === ['ok' => true, 'alias' => 'live', 'index' => 'articles_v2', 'previous' => 'articles'], 'setAlias swap');
    assertTrue($uds->search('live', 'lantern')['hits'][0]['id'] === 99, 'search through alias v2');
    // Alias-only reverse proxy: verify PHP keeps begin, batch, and commit on `/indexes/live/sync...`
    // while the server keeps the sync session pinned to `articles_v2` across a mid-sync alias swap.
    $probeSock = stream_socket_server('tcp://127.0.0.1:0', $errno, $errstr);
    assertTrue($probeSock !== false, "allocate proxy port: {$errstr}");
    $proxyAddr = stream_socket_get_name($probeSock, false);
    fclose($probeSock);
    assertTrue(is_string($proxyAddr) && $proxyAddr !== '', 'proxy address');
    $proxyLog = $tmpDir . '/proxy_paths.log';
    $proxyRouter = $tmpDir . '/proxy_router.php';
    file_put_contents($proxyRouter, <<<'PHP'
<?php
$log = getenv('PROXY_LOG');
$upstream = getenv('PROXY_UPSTREAM');
$method = $_SERVER['REQUEST_METHOD'] ?? 'GET';
$uri = $_SERVER['REQUEST_URI'] ?? '/';
file_put_contents($log, $method . ' ' . $uri . "\n", FILE_APPEND);
if (!str_starts_with($uri, '/indexes/live/sync')) {
    http_response_code(403);
    header('Content-Type: application/json');
    echo '{"ok":false,"code":"forbidden","error":"alias-only proxy"}';
    return;
}
$body = file_get_contents('php://input');
$ch = curl_init($upstream . $uri);
curl_setopt($ch, CURLOPT_CUSTOMREQUEST, $method);
curl_setopt($ch, CURLOPT_RETURNTRANSFER, true);
if ($body !== false && $body !== '') {
    curl_setopt($ch, CURLOPT_POSTFIELDS, $body);
    curl_setopt($ch, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
}
$resp = curl_exec($ch);
$status = (int) curl_getinfo($ch, CURLINFO_RESPONSE_CODE);
curl_close($ch);
http_response_code($status ?: 502);
header('Content-Type: application/json');
echo $resp === false ? '{"ok":false,"code":"proxy_error","error":"upstream failed"}' : $resp;
PHP);
    $proxyEnv = array_merge($_ENV, getenv(), ['PROXY_LOG' => $proxyLog, 'PROXY_UPSTREAM' => $url]);
    $proxyProc = proc_open(
        [PHP_BINARY, '-S', $proxyAddr, $proxyRouter],
        [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']],
        $proxyPipes,
        null,
        $proxyEnv,
    );
    assertTrue(is_resource($proxyProc), 'spawn PHP alias proxy');
    try {
        $ready = false;
        for ($i = 0; $i < 100; $i++) {
            $conn = @fsockopen('127.0.0.1', (int) explode(':', $proxyAddr)[1], $e1, $e2, 0.05);
            if (is_resource($conn)) {
                fclose($conn);
                $ready = true;
                break;
            }
            usleep(20_000);
        }
        assertTrue($ready, 'PHP alias proxy ready');
        $proxied = new TalonHttpClient('http://' . $proxyAddr);
        $swapMidSync = static function () use ($http): Generator {
            yield ['id' => 99, 'title' => 'Solar Lantern'];
            $http->setAlias('live', 'articles');
            yield ['id' => 100, 'title' => 'Camp Stove'];
        };
        assertTrue(
            $proxied->sync('live', $swapMidSync()) === ['written' => 1, 'unchanged' => 1, 'deleted' => 0],
            'sync stays on alias URL and pinned to canonical index across alias swap',
        );
        $proxied->close();
        $proxyPaths = file($proxyLog, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES) ?: [];
        assertTrue(count($proxyPaths) >= 3, 'PHP alias proxy saw begin/batch/commit');
        foreach ($proxyPaths as $entry) {
            assertTrue(
                preg_match('~^(POST|DELETE) /indexes/live/sync(/|$)~', $entry) === 1,
                "expected alias-only sync route, got {$entry}",
            );
        }
    } finally {
        proc_terminate($proxyProc);
        foreach ($proxyPipes as $p) {
            if (is_resource($p)) {
                fclose($p);
            }
        }
        proc_close($proxyProc);
    }
    assertTrue($http->stats('articles_v2')['documents'] === 2 && $http->getDoc('articles', 100) === null, 'sync landed on v2 only');
    assertTrue(($http->deleteAlias('live')['ok'] ?? false) === true, 'deleteAlias');
    assertTrue($http->listAliases() === [], 'listAliases empty after delete');

    // Numeric alias names ("0") are coerced to int keys by PHP's json_decode; strict_types=1
    // callers must be able to pass returned keys directly back to setAlias and deleteAlias.
    assertTrue(
        $http->setAlias('0', 'articles') === ['ok' => true, 'alias' => '0', 'index' => 'articles', 'previous' => null],
        'setAlias numeric key 0',
    );
    $numericAliases = $http->listAliases();
    assertTrue($numericAliases === [0 => 'articles'], 'listAliases numeric key 0');
    foreach ($numericAliases as $aliasKey => $targetIndex) {
        assertTrue($targetIndex === 'articles', 'numeric alias target');
        $repointed = $http->setAlias($aliasKey, 'articles_v2');
        assertTrue($repointed['alias'] === '0' && $repointed['index'] === 'articles_v2', 'setAlias via int key');
        assertTrue(($http->deleteAlias($aliasKey)['ok'] ?? false) === true, 'deleteAlias via int key');
    }
    assertTrue($http->listAliases() === [], 'listAliases empty after deleting numeric alias');

    $http->deleteIndex('articles_v2');

    $http->deleteIndex('articles');
    assertTrue($http->listIndexes() === [], 'deleteIndex');
    $http->close();
    if ($uds !== $http) {
        $uds->close();
    }
    echo "PHP client tests passed (ext-curl" . (extension_loaded('ffi') ? " + ext-ffi" : "") . ")\n";
} finally {
    $cleanup();
}
