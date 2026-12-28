// The documents and the misspellings of the comparison. README.md says where they come from.
import fs from "node:fs";
import path from "node:path";
import { inflateRawSync } from "node:zlib";
import { SOURCES as QUALITY, type Source } from "../quality/download.ts";
import { readForums, readReports, split, type Collection } from "../quality/texts.ts";

/** No setting of the engine was ever chosen by these. */
const FORUMS = ["gis", "mathematica", "stats", "tex"] as const;

const FORUM_FILES: Record<(typeof FORUMS)[number], [revision: string, ...sums: string[]]> = {
  gis: [
    "080d0534a7c9fa7b856e77b752c042a6ddbd9714",
    "dad17e0c065599b52ec97f3bd1640c20c1d15d4a0668c880c4894bffe82f0e7b",
    "1849471231dd6b92161e6c1f4b8c363263155cbed3474158487e857d1dc513c5",
    "45a27e08f2371d72dcffff27a7d5d66e282fa2f022e6f46e2b7dc3f1dbf66b2e",
  ],
  mathematica: [
    "fc1af0b6c82dfd3a2aabfb4d9606ba7226268f05",
    "df548167e3440135e2e8edfaac8f52f4c55d43759bd4fe2f3c131b2511a6cfef",
    "4d748c5b4febd4e08d7db8225eef61aea5811623a64689ffbee762fa39677917",
    "328d123124f9cffde8508a39c05954ec8dce81fd1eae8658b729022c374cd342",
  ],
  stats: [
    "6b474f6f6dca1fe17f197f04500b537417692250",
    "aed80c72173ea443c8c5ee1f7c9a82d1470b7cd20e940435f71643047232feae",
    "64234d6a4fe3539d0b85c554cbd1241574e5fdbe292d916c3be54ddd94358494",
    "819b62de1d83923cf83def7f161726e7bff88f69c0840cb391b50c2f7f0f89e8",
  ],
  tex: [
    "2b6f1e278efc77f54ab343b200f5fc7fcd2fc934",
    "bd4de687fde897ccf6d69a75d6e48cb776f790b362d2791ed7ae4be316a03dc8",
    "a5cda9e7e0479c2fe356f97edcc3056a778a120df47110154eb8145ef8d1ed74",
    "ec6952e95a549782a8d3b304ef0effaf12f24c567a7cbc0ae9f6d6328a43ff04",
  ],
};

const MISSPELLINGS: Source = {
  file: "webis-qspell-17.zip",
  from: "https://zenodo.org/api/records/3256201/files/corpus-webis-qspell-17.zip/content",
  sha256: "2fdacc1025da22b061e99e90604b7915102dfbdf45441cfb4ea3239f7ca5893b",
};

export const SOURCES: Source[] = [
  MISSPELLINGS,
  ...QUALITY.filter((s) => s.file.startsWith("reports-")),
  ...FORUMS.flatMap((forum) => {
    const [revision, corpus = "", queries = "", judged = ""] = FORUM_FILES[forum];
    const base = `mteb/cqadupstack-${forum}/resolve/${revision}`;
    return [
      { file: `${forum}-corpus.jsonl`, from: `${base}/corpus.jsonl`, sha256: corpus },
      { file: `${forum}-queries.jsonl`, from: `${base}/queries.jsonl`, sha256: queries },
      { file: `${forum}-test.tsv`, from: `${base}/qrels/test.tsv`, sha256: judged },
    ];
  }),
];

export function readCollections(folder: string): Collection[] {
  return [readForums(folder, FORUMS, "forums"), readReports(folder)];
}

/** The text of the one file in a zip archive. */
function unzipped(archive: Buffer): string {
  // The central directory, found from its end, has the sizes; the file's own header can lack them.
  const end = archive.lastIndexOf(Buffer.from([0x50, 0x4b, 5, 6]));
  const entry = archive.readUInt32LE(end + 16);
  const size = archive.readUInt32LE(entry + 20);
  const header = archive.readUInt32LE(entry + 42);
  const from = header + 30 + archive.readUInt16LE(header + 26) + archive.readUInt16LE(header + 28);
  return inflateRawSync(archive.subarray(from, from + size)).toString("utf8");
}

export interface Misspellings {
  /** What people typed for a word that they meant. */
  of: Map<string, string[]>;
  /** Every word of the searches as they were meant. */
  words: Set<string>;
}

/**
 * Compares searches as people typed them with what they meant, one `id;typed;meant;…` in a line.
 * Those with another number of words are left out, because it is not clear which word is which.
 */
export function misspellings(csv: string): Misspellings {
  const of = new Map<string, Set<string>>();
  const words = new Set<string>();
  for (const line of csv.split("\n")) {
    const [, typed = "", meant = ""] = line.split(";");
    const a = split(typed);
    const b = split(meant);
    b.filter((w) => /^[a-z]{4,}$/.test(w)).forEach((w) => words.add(w));
    if (a.length !== b.length) {
      continue;
    }
    b.forEach((right, i) => {
      const wrong = a[i] ?? "";
      if (wrong !== right && /^[a-z]{3,}$/.test(wrong) && /^[a-z]{4,}$/.test(right)) {
        of.set(right, (of.get(right) ?? new Set()).add(wrong));
      }
    });
  }
  return { of: new Map([...of].map(([right, wrong]) => [right, [...wrong]])), words };
}

export function readMisspellings(folder: string): Misspellings {
  return misspellings(unzipped(fs.readFileSync(path.join(folder, MISSPELLINGS.file))));
}
