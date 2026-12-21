<?php

declare(strict_types=1);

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

$repoRoot = dirname(__DIR__, 3);
$daemonBin = $repoRoot . '/target/release/talonsearchd' . (PHP_OS_FAMILY === 'Windows' ? '.exe' : '');
$tmpDir = sys_get_temp_dir() . '/talon_php_test_' . getmypid() . '_' . bin2hex(random_bytes(4));
mkdir($tmpDir, 0777, true);
$dataDir = $tmpDir . '/data';
$port = 19100 + (getmypid() % 900);
$unixSock = PHP_OS_FAMILY === 'Windows' ? null : $tmpDir . '/http.sock';

$cmd = [$daemonBin, '--data-dir', $dataDir, '--http', "127.0.0.1:{$port}"];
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

    // 1. HTTP TCP + Unix socket clients (ext-curl)
    $http = new TalonHttpClient("http://127.0.0.1:{$port}");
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
            'stemmer' => 'english',
            'min_infix_len' => 2,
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
    assertTrue(($up['count'] ?? 0) === 2, 'upsert 2 docs');

    $synHit = $uds->search('articles', 'writeup', ['highlight_body' => true]);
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

    $http->ingestSegment('articles', [
        [
            'id' => 3,
            'tenant_id' => 7,
            'category' => 'policy',
            'status' => 'active',
            'year' => 2026,
            'code' => 'SEG-03',
            'title' => 'Segment Ingest Policy',
            'body' => 'Direct immutable segment ingest.',
        ],
    ]);
    assertTrue(($http->getDoc('articles', 3)['code'] ?? '') === 'SEG-03', 'ingestSegment');

    // Typed 400 error on unknown filter key
    $got400 = false;
    try {
        $http->search('articles', 'family', ['filter' => ['tenant' => 7]]);
    } catch (TalonHttpException $e) {
        $got400 = $e->status === 400;
    }
    assertTrue($got400, 'unknown filter key throws 400 TalonHttpException');

    // 2. Native ext-ffi live reader synced via state.shm + embedded standalone index
    if (extension_loaded('ffi')) {
        $live = TalonNativeIndex::openReadOnlyLive($dataDir . '/articles');
        try {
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
            } catch (InvalidArgumentException) {
                $badFilterRejected = true;
            }
            assertTrue($badFilterRejected, 'FFI rejects unknown filter key');

            $infix = $live->search('@(title,code) *ueen*');
            assertTrue(($infix['hits'][0]['id'] ?? 0) === 2, 'FFI infix');

            $infixOr = $live->search('*fami*|*ueen*');
            assertTrue(count($infixOr['hits']) >= 2, 'FFI multi-term infix OR');
            $infixAnd = $live->search('*fami* *leav*');
            assertTrue(($infixAnd['hits'][0]['id'] ?? 0) === 1 && count($infixAnd['hits']) === 1, 'FFI multi-term infix AND');

            $http->deleteBatch('articles', [2, 3]);
            assertTrue($live->getDoc(2) === null && $live->getDoc(3) === null, 'FFI state.shm sees deleteBatch');

            $http->compact('articles');
            $after = $live->search('"paid family leave"', ['highlight_body' => true, 'include_docs' => true]);
            assertTrue(($after['hits'][0]['id'] ?? 0) === 1, 'FFI state.shm sees compact');
            assertTrue(str_contains((string) ($after['hits'][0]['snippet'] ?? ''), '<mark>'), 'FFI snippet');
            assertTrue(($after['hits'][0]['doc']['code'] ?? '') === 'LAW-001', 'FFI include_docs');

            // Standalone embedded openOrCreate + single-writer lock verification
            $embDir = $tmpDir . '/embedded';
            $emb = TalonNativeIndex::openOrCreate($embDir);
            $lockBlocked = false;
            try {
                TalonNativeIndex::open($embDir);
            } catch (RuntimeException) {
                $lockBlocked = true;
            }
            assertTrue($lockBlocked, 'FFI writer.lock blocks second writer');
            $emb->upsert(['id' => 10, 'title' => 'Embedded PHP', 'body' => 'Zero IPC native search']);
            assertTrue(($emb->search('embedded')['hits'][0]['id'] ?? 0) === 10, 'embedded upsert+search');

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
            $nulBlocked = false;
            try {
                $emb->search("emb\0edded");
            } catch (InvalidArgumentException) {
                $nulBlocked = true;
            }
            assertTrue($nulBlocked, 'FFI rejects embedded NUL');

            $emb->close();
            $emb->close(); // idempotent double-close
        } finally {
            $live->close();
        }
    }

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
