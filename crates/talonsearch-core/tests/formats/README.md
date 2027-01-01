# One index of each earlier format

`StoredDocs` and `talonsearch export` get the documents out of indexes of formats `3`, `4`, `5`, `6`, `7`, `8`, `9`, `10`, `11` and `12`, and `TalonEngine::upgrade` builds them again. Each folder has the number of its format:

`9` is the same 70 documents built by the version before segment v2.3 (cont-free position blocks and packed docids land at `10`).

`10` is the same 70 documents built by segment v2.3 before packed position-stream tails (packed tails land at `11`).

`11` is the same 70 documents built by segment v2.3 before the zonemaps in `meta.json` (smallest and largest `year`, first and last dictionary stem; zonemaps land at `12`).

`12` is the same 70 documents built by segment v2.3 before the hash-chained manifest generations in `manifest.json` (`prev_hash`/`hash` land at `13`, the current format; segments are unchanged).

- `index` is the index as the program of that time left it, with its log.
- `documents.jsonl` has the documents that the same program read from it, as the engine keeps them, with the text ID as `key` and the values as they were sent as `extra`.

`8` was made by running `talonsearch upgrade` from commit `0a9d9e7a` on a copy of `7`. It has the same documents, with the 4-field (`heading` tier) format before CJK character bigram tokenization.

`7` was made by running `talonsearch upgrade` from commit `dde3c638` on a copy of `6`. It has the same documents, with possessive `'s`/`’s` stripping and 3-field (pre-`heading`) postings/dictionary/infix formats.

`6` was made by running `talonsearch upgrade` from `v0.1.1` on a copy of `5`. It has the same documents, stemmed with Snowball 3 before possessive `'s`/`’s` stripping.

`5` was made by running `talon_upgrade` from commit `3211f258` on a copy of `4`. It has the same documents and marks accents in the spelling list. Its stems come from rust-stemmers 1.2.0, before Snowball 3.

`4` has the same documents as `3`, with the spelling list from before it marked accents.

`3` has numeric IDs, 60 documents in one segment and 10 more in the log. A text-ID index made without a key needs an export with the version that wrote it and an import with this version, or a rebuild from source.

`2` is French with text IDs, a customer, and fields to filter by, from before each index had its own ID key. This version refuses it and says how to move the documents.

`1` has the settings from before one list said what each field is. This version cannot read it, and a test checks that it says so, and how to move the documents.

From the first release on, these stay for good. When `WORD_RULES` gets a new number, add an index that the version before made, and never make one of these again with a newer version.
