# Search quality test

Scores how well TalonSearch ranks, so that a change to the ranking can be compared with the build before it. Nobody has to judge results.

```sh
bun bench/quality/download.ts                      # once, about 380 MB, checked by SHA-256
bun bench/quality/run.ts --out before.json         # about half a minute and 5 GB of memory
TALONSEARCH_LIB_PATH=/path/to/changed/libtalonsearch_ffi.so \
  bun bench/quality/run.ts --out after.json
bun bench/quality/run.ts compare before.json after.json
bun test ./bench/quality/                          # the measures and the makers of spellings
```

The texts go to `tmp/quality-texts`, which Git ignores; `--texts <folder>` names another place. Without `TALONSEARCH_LIB_PATH` the test builds and scores the release library of this checkout. It stops when that path does not exist, when another TalonSearch library is loaded (checked on Linux), when a text is not the recorded one, and when every search of a kind returns nothing.

## Two methods

**Judged searches.** People wrote the searches and marked the documents that answer them. These measure quality directly.

**Known items.** The test takes a document, makes a search from it and looks at which rank the document comes back. This shows what a change does to one kind of search, such as one with a typo. It does not show whether people would be happier with the results.

When the two disagree about a change, believe the judged searches.

## Kinds of searches

Up to 500 of each kind for each collection. A _typical_ word is in at least two and at most 5% of the documents, has 4 to 15 letters, is not on a list of common words, and appears at least twice in the document.

| Kind              | The search                                                                                                          | Right answer            |
| ----------------- | ------------------------------------------------------------------------------------------------------------------- | ----------------------- |
| `judged`          | what a person wrote; in the forums limited to the forum it was asked in                                             | what people marked      |
| `summary`         | a sentence of the authors' own summary, which is not indexed and shares no six words in a row with the document     | the document            |
| `words`           | 2 to 4 typical words, not in the order of the text                                                                  | the document            |
| `form`            | the same, one word in another regular form (plural, tense) that the collection uses and the document does not       | the document            |
| `form_irregular`  | the same for forms such as `children` for `child`                                                                   | the document            |
| `extra`           | a search of `words` and one word that the document lacks, from another document that shares a word of the search    | the document            |
| `typo`            | typical words, one with two letters swapped, a letter missing, doubled, or replaced by its neighbor on the keyboard | the document            |
| `typo_alone`      | one mistyped word with `~1`                                                                                         | all with the word meant |
| `title`           | 2 or 3 words of the title                                                                                           | the document            |
| `body`            | as many words of the same document that are only in its body                                                        | the document            |
| `passage`         | 3 words from 30 running words, each at most twice in the document                                                   | the document            |
| `joined`          | a word written joined (`setup`) where the document writes it apart or with a hyphen, and typical words              | the document            |
| `apart`           | the opposite, half of them with a space and half with a hyphen                                                      | the document            |
| `customer_rare`   | limited to one forum: a word that is at least four times rarer there than overall, and ordinary words               | the document            |
| `customer_common` | limited to one forum: a word that is at least four times more common there than overall, and ordinary words         | the document            |

Kinds that change one word also ask the search without the change. The column `unaltered` has its MRR@10, so the difference is what the change costs.

## Measures

- **MRR@10**: 1 divided by the rank of the first right document, 0 when it is not in the first ten.
- **recall@10** and **recall@100**: the share of the right documents in the first 10 and 100.
- **nDCG@10**, only for judged searches: rewards every right document in the first ten, more when it is higher.

The numbers in parentheses are a 95% interval from 2,000 bootstrap samples of the searches. `compare` samples the differences of the same searches in both builds (a paired bootstrap) and says `better`, `worse` or `no clear change`. It compares more than a hundred numbers, so expect a few to be called clear by chance: trust a change that shows in several collections or measures. It refuses files made from different searches.

The same build gives the same file, byte for byte. The makers of searches never ask the engine, so a changed ranking gets the same searches.

A second table shows what stands above the right document. Its columns are explained at `causes` in [run.ts](run.ts). They count words by the texts, without the engine, and overlap.

## Where this is unfair

- **The right document is one of many.** Two typical words are often in dozens of documents that answer just as well, and only one counts. So a known-item score has a ceiling below 1 that nobody knows. Compare builds, not kinds, and never read a score as a share of happy users.
- **Typical words favor what the ranking already does.** Words that a document repeats and few others have are what BM25 rewards. The words are therefore drawn at random among those that qualify, not by a weight, but `words` stays easier than real searches. `passage`, `title` and `summary` do not ask for repeated words.
- **The document has every word** in `words`, `title`, `body` and `passage`. A ranking that puts documents with more of the words first can only win there. Judge that idea by `judged`, `summary` and `extra`, and by the column `more words below`.
- **The search uses the document's own form of a word**, except in `form` and `form_irregular`. A ranking that prefers the exact form can only win elsewhere. Those two kinds show the harm.
- **Random words are not a question.** People choose words that belong together; the test does not know which do.
- **The rules for forms and the engine's stemmer know the same endings.** `form` therefore looks good. `form_irregular` has forms that a stemmer does not know. The engine knows the plurals among them, such as `children`, and not the verbs.
- **Joined words are found by spelling.** Some pairs are not the same word (`act in` and `actin`).
- **Typos are drawn evenly** from four kinds and never hit the first letter. Real typos are not that even.
- **A forum stands for a customer.** Forums differ more in topic than two offices of one company do.
- **The people who judged did not see every document.** An unmarked document can be a good answer. The marks of the forums are duplicates that users reported, which leaves many out.
- **Posts quote each other.** Many forum posts name the question they repeat. A judged search is left out when a right document has all its words in a row in its title or text, but shorter or changed quotes stay and make some searches too easy.
- **Nothing here rewards new documents.** Only the reports have a year, and no search asks for recent ones. `close second` shows how often a rule that puts the newer of two similar scores first could move the right document from the first place.
- **The test is English**, and the documents have no `code`, `status` or `category`.

A ranking tuned until this test is happy fits this test. Look at the searches that got worse before believing a gain.

`bench/corpus.ts` is not used. Its documents are put together from 16 topics and 6 filler sentences: among 20,000 of them, only nine words are typical in the sense above, so a search cannot tell one document from another.

## Texts

Nothing of them is in this repository. `download.ts` has the exact revisions and checksums.

| Collection | Documents | Words in the median document | Judged searches | Download |
| ---------- | --------: | ---------------------------: | --------------: | -------: |
| `scifact`  |     5,183 |                          213 |           1,107 |     8 MB |
| `forums`   |   292,404 |                           97 |           6,498 |   250 MB |
| `reports`  |     1,947 |                        7,699 |               - |   124 MB |

- **scifact**: [SciFact](https://github.com/allenai/scifact), abstracts of research papers and claims that experts wrote and checked against them. The [license file](https://github.com/allenai/scifact/blob/master/LICENSE.md) gives the claims and judgments CC BY 4.0 and the abstracts ODC-By 1.0. Copy in the BEIR layout: [mteb/scifact](https://huggingface.co/datasets/mteb/scifact). The training and test claims are both used, because nothing is trained here.
- **forums**: [CQADupStack](https://github.com/D1Doris/CQADupStack), questions of eight Stack Exchange forums until September 2014, with the duplicates that users marked. The data set is under Apache 2.0, and the posts under [CC BY-SA 2.5 or 3.0](https://stackoverflow.com/help/licensing), depending on their date. Copies in the BEIR layout: [mteb/cqadupstack-android](https://huggingface.co/datasets/mteb/cqadupstack-android) and its siblings for english, gaming, physics, programmers, unix, webmasters and wordpress.
- **reports**: [GovReport](https://gov-report-data.github.io/), reports of the Congressional Research Service and the Government Accountability Office with the summaries of their authors, CC BY 4.0. The test and validation parts of [launch/gov_report](https://huggingface.co/datasets/launch/gov_report). These are the long documents: one in ten has more than 14,861 words.

Not used: NFCorpus allows [academic use only](https://www.cl.uni-heidelberg.de/statnlpgroup/nfcorpus/), and FiQA states no license.
