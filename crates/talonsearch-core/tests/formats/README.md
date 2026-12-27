# One index of each earlier format

`StoredDocs` and `talonsearch export` get the documents out of an index of any earlier format, and `TalonEngine::upgrade` builds it again, so these stay for good. Each folder has the number of its format:

- `index` is the index as the program of that time left it, with its log.
- `documents.jsonl` has the documents that the same program read from it, in the engine's own field names, with the text ID as `key` and the stored fields as `extra`.

`1` was made by commit 8f522e47: French, own field names, text IDs, three segments with documents that were deleted or written again, and more of both in the log.

When `WORD_RULES` gets a new number, add an index that the version before made, and never make one of these again with a newer version.
