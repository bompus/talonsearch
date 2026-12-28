# One index of each earlier format

`StoredDocs` and `talonsearch export` get the documents out of an index of format `2`, and `TalonEngine::upgrade` builds it again. Each folder has the number of its format:

- `index` is the index as the program of that time left it, with its log.
- `documents.jsonl` has the documents that the same program read from it, as the engine keeps them, with the text ID as `key` and the values as they were sent as `extra`.

`2` is French with text IDs, a customer, and fields to filter by. It has three segments with documents that were deleted or written again, and more of both in the log.

`1` has the settings from before one list said what each field is. This version cannot read it, and a test checks that it says so, and how to move the documents.

Before the first release, the form of the settings and of the stored documents changed without a new number, and `2` was made again with them. So an index of that number with older settings is refused as `1` is.

From the first release on, these stay for good. When `WORD_RULES` gets a new number, add an index that the version before made, and never make one of these again with a newer version.
