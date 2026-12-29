// Downloads the texts of the search quality test and checks the SHA-256 of each file.
// Usage: bun bench/quality/download.ts [--texts <folder>]
// A file that is there with the right checksum is not downloaded again.
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";

export interface Source {
  /** Name in the texts folder. */
  file: string;
  /** Data set, revision and path on huggingface.co, or a full URL. */
  from: string;
  sha256: string;
}

export const FORUMS = [
  "android",
  "english",
  "gaming",
  "physics",
  "programmers",
  "unix",
  "webmasters",
  "wordpress",
] as const;

const FORUM_FILES: Record<(typeof FORUMS)[number], [revision: string, ...sums: string[]]> = {
  android: [
    "e03f271e3f4a75f49787c838a62f671b35bc9004",
    "2300f8885d3b0b8b614b3b166f1b69ed381faaefd28b69caa7127d05cd198006",
    "7ec52ae637ddc4400b0557e5786b5c68e3a693e076fe21315c239de4f3c2c3d9",
    "8965c2259e76144f857a36b197f2dedf073e838c5196e6720990ba10251e322b",
  ],
  english: [
    "fa6afc4ce926dafd42b7b7c0a19ae40c4632d895",
    "a828d718c40dd436a3dfd5ab6f5991a59cbb2c43ec90e183f6a593c12835a686",
    "f72b8201ab20147ace217555ebcc55af4a709406586d375abb4d4102633e76be",
    "d9377c26abd502f470a5ff331e36209662fc5d091fe824201e663620b5434b6a",
  ],
  gaming: [
    "1c9769860b1d666aae049c6ba60d76ecb244253e",
    "8d4b279e1c825c66385ffa02f80d1b40620eed162c9b8bd144e320924e041b6d",
    "c12f054cbb883f51859ed2ea1426390a743569355a5b71e0cf69edceec2e606c",
    "a39736b2be1cf8922ed3a7c56017c02a5492131cc75156d77c6c3825124ba4dc",
  ],
  physics: [
    "9c2faaa08d173bccf24e1cc3fc1e39bf3caea961",
    "82e45070b77af4f98d2c47c8afc44501f8b4543bd182a5ccab9cba26b3eb51ef",
    "5d346ab87d6c1ba0611cdc26263db5f2ff6ca19718d7141e642b4f63fe37def3",
    "3550c476a608c75550dfdda2a9d9551416f514660e6268b8153131d80df393df",
  ],
  programmers: [
    "339629ee116f204b54b1cfd50b9084199a6d415c",
    "8ccab1a30048df7a873dcd1d41ee441f44cbbad430d427fc148051fe3836abd7",
    "ffe238c984b80ac12be76af230835fe6412280b14ab9baa89e630d358bbc8426",
    "ed69afa873c64d34298792d694c82c4293e4b7e3c6ea3edc7a73662d4b0cba76",
  ],
  unix: [
    "3197b09145642430d9db451fcdc1e1987e54d74c",
    "fd1c0922dc036962440cfc9d440574ca0e22bfcbc5f6059072e7339fdb8d569e",
    "2ed3a6d73a03c06213e5f05f74126d7187528e9d26917d8562d312226947aea9",
    "a7bd24ce081b0bb892602e9b0067017dc66fd03e7593563ad095cb3cd05e92ed",
  ],
  webmasters: [
    "c691d4af16c19a79df7ee93bfbd12cc186a5bc92",
    "a9a6805b080fbee8d0b42d4a351db22dedd8e4dec33dc2ad70a293fa5d62155d",
    "adcb482ace5bbae01d9199cb93cf411f99321274ef0408906128d35351bc26d4",
    "6b56b9ff5ee60346934d12453dab985648c01ad2b2c67abec1d225e08ecc28de",
  ],
  wordpress: [
    "6117bc4829afb46d0af6ad6106d1f942e1048281",
    "089b11077372513eca8cc16653485aff1f232f8be18d8c6263be4b3b2bda0078",
    "aaa1339b6b322a94cc26f60d93fb833433629f9f587efc1a54439dc06eb0cb3c",
    "bfd319c103eac106e054399160f874466a018b54548b6a474645ed80a2281b78",
  ],
};

const SCIFACT = "mteb/scifact/resolve/cf10ab6856b15b0e670ef8ae5dae4e266c12d035";
const REPORTS = "launch/gov_report/resolve/32feeaede49fed993aef070bc4da09263fd0429a/data";

/** Builds the corpus/queries/qrels sources for a set of CQADupStack forums. */
export function forumSources<T extends string>(
  forums: readonly T[],
  files: Record<T, [revision: string, ...sums: string[]]>,
): Source[] {
  return forums.flatMap((forum) => {
    const [revision, corpus = "", queries = "", judged = ""] = files[forum];
    const base = `mteb/cqadupstack-${forum}/resolve/${revision}`;
    return [
      { file: `${forum}-corpus.jsonl`, from: `${base}/corpus.jsonl`, sha256: corpus },
      { file: `${forum}-queries.jsonl`, from: `${base}/queries.jsonl`, sha256: queries },
      { file: `${forum}-test.tsv`, from: `${base}/qrels/test.tsv`, sha256: judged },
    ];
  });
}

export const SOURCES: Source[] = [
  {
    file: "scifact-corpus.jsonl",
    from: `${SCIFACT}/corpus.jsonl`,
    sha256: "f0d32db0d156b526d75921ed7a76f2cb912902631c87248c5c97c617bad0b60c",
  },
  {
    file: "scifact-queries.jsonl",
    from: `${SCIFACT}/queries.jsonl`,
    sha256: "9db7df096f7414435d52bafcbacf814c30cea50eb565c1e8fa6d11440759bba8",
  },
  {
    file: "scifact-train.tsv",
    from: `${SCIFACT}/qrels/train.tsv`,
    sha256: "a53f2114831916c096b6c37d9e54da68cef4efdcdbd5ed46533601af972acf1d",
  },
  {
    file: "scifact-test.tsv",
    from: `${SCIFACT}/qrels/test.tsv`,
    sha256: "0864bb985e0ca2367ba217977e72004d549054b2b06666ed9d4825ac7c21284c",
  },
  {
    file: "reports-crs-test.jsonl",
    from: `${REPORTS}/crs_test.jsonl`,
    sha256: "bef184f1f4249ee4f145214b9f836a277152d5074395b879bd9ea891c519dece",
  },
  {
    file: "reports-crs-valid.jsonl",
    from: `${REPORTS}/crs_valid.jsonl`,
    sha256: "f56ff5bdbf381c053f106deadd566ad0ae3324b78c0d6ebe83c69121ecbdd24a",
  },
  {
    file: "reports-gao-test.jsonl",
    from: `${REPORTS}/gao_test.jsonl`,
    sha256: "5285ee273ae430003c1e8fdb45ed7c6757349c114d2cae45160845ef60a49a94",
  },
  {
    file: "reports-gao-valid.jsonl",
    from: `${REPORTS}/gao_valid.jsonl`,
    sha256: "9cae7d5fecbcb507d1e84ecf8d476f26796d50a6690ac7c79fabe7b0e13a9b16",
  },
  ...forumSources(FORUMS, FORUM_FILES),
];

/** The folder after `--texts`, or `tmp/quality-texts` in the repository, which Git ignores. */
export function textsFolder(args: string[]): string {
  const at = args.indexOf("--texts");
  const given = at >= 0 ? args[at + 1] : undefined;
  if (at >= 0 && !given) {
    throw new Error("--texts needs a folder");
  }
  return path.resolve(given ?? path.join(import.meta.dir, "../../tmp/quality-texts"));
}

function sha256(file: string): string {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

/** Throws unless every text is in `folder` with its recorded checksum. */
export function checkTexts(folder: string, sources = SOURCES): void {
  for (const s of sources) {
    const file = path.join(folder, s.file);
    if (!fs.existsSync(file) || sha256(file) !== s.sha256) {
      throw new Error(
        `${file} is missing or not the recorded one; run bun bench/quality/download.ts --texts ${folder}`,
      );
    }
  }
}

async function download(folder: string, s: Source): Promise<void> {
  const file = path.join(folder, s.file);
  if (fs.existsSync(file) && sha256(file) === s.sha256) {
    return;
  }
  const url = s.from.startsWith("https:") ? s.from : `https://huggingface.co/datasets/${s.from}`;
  const res = await fetch(url, {
    signal: AbortSignal.timeout(600_000),
  });
  if (!res.ok) {
    throw new Error(`${s.from}: HTTP ${res.status}`);
  }
  const part = `${file}.part`;
  fs.writeFileSync(part, new Uint8Array(await res.arrayBuffer()));
  const got = sha256(part);
  if (got !== s.sha256) {
    fs.rmSync(part);
    throw new Error(`${s.from}: SHA-256 is ${got}, expected ${s.sha256}`);
  }
  fs.renameSync(part, file);
  console.log(`${s.file} ${fs.statSync(file).size} bytes`);
}

/** Downloads what is not in `folder` yet, four files at a time. */
export async function downloadAll(folder: string, sources = SOURCES): Promise<void> {
  fs.mkdirSync(folder, { recursive: true });
  const waiting = [...sources];
  await Promise.all(
    Array.from({ length: 4 }, async () => {
      for (let s = waiting.shift(); s; s = waiting.shift()) {
        await download(folder, s);
      }
    }),
  );
  checkTexts(folder, sources);
  console.log(`${sources.length} files are ready in ${folder}`);
}

if (import.meta.main) {
  await downloadAll(textsFolder(process.argv.slice(2)));
}
