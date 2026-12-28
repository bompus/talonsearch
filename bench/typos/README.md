# Misspelled searches in five engines

Asks TalonSearch, Elasticsearch, Manticore Search, Meilisearch and Typesense the same searches twice: as people meant them, and with one word as somebody really misspelled it.

```sh
export COMPARE_DIR=/data/engines                     # see bench/compare/README.md
bun bench/typos/run.ts                               # every engine, one after the other
bun bench/typos/run.ts --out new.json talonsearch    # only one
bun bench/typos/report.ts tmp/typos.json charts      # tables, and a chart for light and dark pages
bun test ./bench/typos/
```

`run.ts` first downloads what is missing, about 340 MB, and checks it by SHA-256. The texts go to `tmp/quality-texts` and the results to `tmp/typos.json`, which Git ignores; `--texts <folder>` and `--out <file>` name other places. The results have the version of each engine as it reports it itself. `TALONSEARCH_LIB_PATH` names another build of TalonSearch. It needs Linux on x86-64.

This compares answers, not speed: other work on the machine does not change them.

## The searches

| Kind        | The search                                                                                 | Counted                                                                  |
| ----------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------ |
| `words`     | 2 to 4 words of a document, one misspelled, with any word enough and with all words needed | the document is in the first ten                                         |
| `questions` | a question that somebody asked in a forum, one word misspelled                             | a question that people marked as the same is in the first ten            |
| `correct`   | such a question without a mistake                                                          | nDCG@10, which shows whether handling typos spoils searches without them |
| `alone`     | one misspelled word that no document has                                                   | the first document has the word that was meant, another word, or nothing |
| `unknown`   | a real word of which no document has any form                                              | whether something is found, which is always wrong                        |

Up to 1,000 of each kind and collection. Everything is asked with the engine's handling of typos on and off.

## Settings

Every engine searches the fields `title` and `body` with the same weight and with English stemming. The rest is the default, except:

- **TalonSearch**: `allow_typos: true`. For all words, `AND` between them.
- **Elasticsearch**: `multi_match` with `fuzziness: AUTO`. For all words, one such query for each word, because `operator: and` wants all words in one field.
- **Manticore Search**: `OPTION fuzzy=1` with the `min_infix_len` that it needs, and `expand_keywords`. It has no figures for any word: with `fuzzy=1`, `|` between the words finds what all words find.
- **Meilisearch**: `matchingStrategy: all` for all words, and the default `last` for any word. That one leaves out words from the end until there are enough results.
- **Typesense**: `drop_tokens_threshold: 0` for all words, and the default for any word, which leaves out words only when there are too few results.

So "any word" is not quite the same in each engine. It is what each offers for it.

## Where this is unfair

- **We chose the settings of TalonSearch with this kind of search**, and nobody tuned the other engines for it. We chose them with other forums and with the misspellings of other words. `isHeldOut` in [searches.ts](searches.ts) picks the words that are left for this comparison. The reports are the same documents as when we chose.
- **The searches of `words` are made from a document.** They compare engines, but say nothing about how often people are happy. `questions` and `correct` are what people really asked.
- **The right document has every word**, which helps an engine that puts documents with all words first.
- **The misspellings are of web searches** from 2006, in English. A search with two misspelled words is not in here.
- **Words run together or apart** (`searchengine`) are not in here either.
- **An answer to an unknown word can be useful**, for example a name with another spelling. It counts as wrong.

## Texts

Nothing of them is in this repository. [texts.ts](texts.ts) has the exact revisions and checksums.

- **Misspellings**: [Webis-QSpell-17](https://zenodo.org/records/3256201), 54,772 web searches (AOL, 2006) that two people checked for spelling, CC BY 4.0. Only pairs with the same number of words are used.
- **Forums**: the parts gis, mathematica, stats and tex of [CQADupStack](https://github.com/D1Doris/CQADupStack), questions on Stack Exchange until September 2014 with the duplicates that users marked. The data set is under Apache 2.0, and the posts under [CC BY-SA 2.5 or 3.0](https://stackoverflow.com/help/licensing), depending on their date.
- **Reports**: [GovReport](https://gov-report-data.github.io/), long reports of two offices of the United States Congress, CC BY 4.0.
