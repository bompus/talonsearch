<?php

// Asks an index the searches of a file and prints the answers. usage: client.php <repository> <index> <file>
declare(strict_types=1);

use TalonSearch\TalonNativeIndex;

require_once $argv[1] . '/packages/php/src/JsonBatches.php';
require_once $argv[1] . '/packages/php/src/TalonNativeIndex.php';

$asked = json_decode((string) file_get_contents($argv[3]), true, 512, JSON_THROW_ON_ERROR);
$index = TalonNativeIndex::openReadOnlyLive($argv[2]);
echo json_encode([
    'searches' => array_map(static fn(array $s): array => $index->search($s[0], $s[1]), $asked['searches']),
    'structured' => array_map(static fn(array $r): array => $index->searchStructured($r), $asked['structured']),
    'completions' => array_map(static fn(string $q): array => $index->complete($q), $asked['completions']),
], JSON_THROW_ON_ERROR);
