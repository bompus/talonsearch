# TalonSearch documentation

New to TalonSearch? Do these two in order:

1. [Install it](install.md) for your language.
2. [Make a first search](first-search.md): put three products in an index, search them, then do the same over HTTP and from your own code.

## Fill an index

- [Your fields](fields.md): map your own field names, keep extra fields, filter, and set the language.
- [Adding and changing documents](documents.md): write, update, delete and sync, in every language.
- [`talonsearch.json` and the `talonsearch` command](config.md): describe your indexes in one file, and fill them from PostgreSQL, MySQL or MariaDB.
- [Search a WordPress site or a shop](several-tables.md): one view over several tables, step by step.

## Search

- [Searching](searching.md): the query syntax, options, typing mistakes, completing words, and related documents.
- [Search routes for a website](search-routes.md): let visitors search, each with only the documents they may see.
- [Ways to connect](ways-to-connect.md): inside your app, over HTTP, or as a live reader beside a writer.
- [Search in the browser](browser.md): the engine in a web page, with documents kept between visits.
- [HTTP API](http-api.md): every route of the server.
- [TalonSearch in an Android app](android.md): search on the phone, without a server.
- [TalonSearch inside SQLite](sqlite.md): search with `MATCH` in a virtual table.

## Keep it running

- [Troubleshooting](troubleshooting.md): what an error means and what to do.
- [Finding slow searches](slow-searches.md): what was slow, and where the time went.
- [Backing up and restoring](backups.md): save indexes while they are being served.
- [Several search servers](several-servers.md): keep answering when one server or the database stops.

## Compare and look inside

- [Benchmarks](benchmarks.md): 12 search engines on the same documents, and how it was measured.
- [Feature comparison](comparison.md): how TalonSearch compares to 11 other search engines on platforms, features, sync, and trade-offs.
- [Architecture](architecture.md): the code, the file format, and how searches and writes work.
