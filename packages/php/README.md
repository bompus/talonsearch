# TalonSearch for PHP (`talonsearch/talonsearch`)

Zero-dependency PHP 8.1+ client for [TalonSearch](https://github.com/bompus/talonsearch) with two transports:

- **`TalonHttpClient`** (`ext-curl`) — persistent keep-alive HTTP/1.1 client supporting both TCP and Unix domain sockets (`CURLOPT_UNIX_SOCKET_PATH`), ideal for PHP-FPM or shared hosts where `ext-ffi` is disabled.
- **`TalonNativeIndex`** (`ext-ffi`) — in-process search and zero-IPC `openReadOnlyLive` (`state.shm`) reader calling `libtalonsearch_ffi` directly via preallocated zero-JSON C buffers (`talon_search_filtered`), ideal for FrankenPHP, Laravel Octane, Swoole, or CLI workers.

## Install

```bash
composer config repositories.talonsearch vcs https://github.com/bompus/talonsearch
composer require talonsearch/talonsearch:^0.2
```

`TalonNativeIndex` also needs `libtalonsearch_ffi` from the matching [GitHub Release archive](https://github.com/bompus/talonsearch/releases); `TalonHttpClient` does not. See [Install](https://docs.bompus.com/talonsearch/install/).

## Quick start

### HTTP / Unix socket (`ext-curl`)

```php
use TalonSearch\TalonHttpClient;

$client = new TalonHttpClient(
    baseUrl: 'http://localhost',
    unixSocket: '/tmp/talonsearch.sock', // omit for TCP http://127.0.0.1:7700
);

$client->createIndex('articles', ['schema' => ['fields' => [
    'title' => 'title', 'body' => 'text', 'status' => 'filter', 'tenant_id' => 'customer',
]]]);
$client->upsert('articles', [
    ['id' => 1, 'tenant_id' => 7, 'status' => 'active', 'title' => 'Paid Family Leave', 'body' => '...'],
]);
$res = $client->search('articles', '"paid family leave"', [
    'limit' => 20,
    'filter' => ['tenant_id' => 7, 'status' => 'active'],
    'highlight' => true,
]);
$res['hits'][0]['highlighted_title']; // <mark>Paid Family Leave</mark>, and the best part of the text in 'snippet'
```

### In-process & zero-IPC live reader (`ext-ffi`)

```php
use TalonSearch\TalonNativeIndex;

$idx = TalonNativeIndex::openReadOnlyLive('./data/articles');
$res = $idx->search('family | leave', ['limit' => 20, 'filter' => ['tenant_id' => 7]]);
$doc = $idx->getDoc(1);
$idx->close();
```

## All matching IDs, for your database

`searchIds` returns every ID that a search matches, not ranked, so that your database can filter, sort and page:

```php
$found = $client->searchIds('articles', 'family leave', ['filter' => ['tenant_id' => 7]]);
$rows = $pdo->prepare('SELECT * FROM articles WHERE id = ANY(?::bigint[]) ORDER BY created LIMIT 20');
$rows->execute(['{' . implode(',', $found['ids']) . '}']);
```

A numeric ID above `PHP_INT_MAX` comes as text, such as `'18446744073709551615'`, here and in hits and documents, and every method takes it like that. PHP takes 16 bytes or more for each ID: with millions, set a `limit` or raise `memory_limit`. [More about it](https://github.com/bompus/talonsearch/blob/main/docs/searching.md#all-matching-ids-for-your-database).

## Adding and changing documents

Both clients have the same calls. The HTTP client takes the index name first.

```php
$client->upsert('products', $rows);               // one document, a list, or a generator
$client->update('products', 1, ['price' => 9]);   // only the price changes
$client->sync('products', $allRows);              // the index now matches exactly
$client->delete('products', [4, 5]);
```

Create the index with [`fields`](https://github.com/bompus/talonsearch/blob/main/docs/fields.md) to say what each field of your documents is. Without Composer, load every file in `packages/php/src/`.
