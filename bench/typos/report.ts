// Turns the results of run.ts into tables, on standard output, and a chart for light and dark pages.
//   bun bench/typos/report.ts <results.json> [folder for typos-light.svg and typos-dark.svg]
import fs from "node:fs";
import path from "node:path";
import { esc, FONT, PALETTES } from "../chart-style.ts";
import type { Form } from "./engines.ts";
import type { Results, Scores } from "./run.ts";

const LABELS: Record<string, string> = {
  talonsearch: "TalonSearch",
  elasticsearch: "Elasticsearch",
  manticore: "Manticore Search",
  meilisearch: "Meilisearch",
  typesense: "Typesense",
};
const COLLECTIONS: Record<string, string> = {
  forums: "Forum questions",
  reports: "Government reports",
};

interface Bar {
  engine: string;
  /** A second, pale bar behind the first. */
  behind?: number;
  value: number;
}

interface Panel {
  title: string;
  note: string;
  lowerIsBetter?: boolean;
  bars: Bar[];
}

const percent = (share: number) => (share * 100).toFixed(0);

function readResults(file: string): Results {
  const results = JSON.parse(fs.readFileSync(file, "utf8")) as Results;
  if (!results.engines["talonsearch"]) {
    throw new Error(
      `${file} has no results of TalonSearch; run bun bench/typos/run.ts talonsearch`,
    );
  }
  return results;
}

function panels({ engines }: Results): Panel[] {
  const from = (collection: string, bar: (s: Scores) => Omit<Bar, "engine"> | undefined) =>
    Object.entries(engines).flatMap(([engine, e]) => {
      const scores = e.collections[collection]?.on;
      const found = scores && bar(scores);
      return found ? [{ engine, ...found }] : [];
    });
  const pairs = (form: Form) =>
    Object.entries(COLLECTIONS).map(([collection, title]) => ({
      title: `${title}, ${form} ${form === "any" ? "word" : "words"}`,
      note: "right document in the first ten, spelled right → misspelled",
      bars: from(collection, ({ words }) => {
        const s = words[form];
        return s && { behind: s.meant, value: s.typed };
      }),
    }));
  return [
    ...pairs("any"),
    ...pairs("all"),
    {
      title: "One misspelled word alone",
      note: "forums: the first document has the word that was meant",
      bars: from("forums", ({ alone }) => ({ value: alone.right })),
    },
    {
      title: "A word that no document has",
      note: "forums: finds something all the same, which is wrong",
      lowerIsBetter: true,
      bars: from("forums", ({ unknown }) => ({ value: unknown.answered })),
    },
  ];
}

function chart(theme: "dark" | "light", results: Results): string {
  const p = PALETTES[theme];
  const all = panels(results);
  const W = 796;
  const panelW = 374;
  const barX = 132;
  const barW = 160;
  const rowH = 21;
  const panelH = 62 + Object.keys(results.engines).length * rowH + 10;
  const top = 72;
  const H = top + Math.ceil(all.length / 2) * (panelH + 16) + 38;
  const places: string[] = [];
  const body = all.map((panel, i) => {
    const x = 16 + (i % 2) * (panelW + 16);
    const y = top + Math.floor(i / 2) * (panelH + 16);
    const sign = panel.lowerIsBetter ? 1 : -1;
    const bars = panel.bars.toSorted((a, b) => sign * (a.value - b.value));
    const place = bars.findIndex((b) => b.engine === "talonsearch") + 1;
    places.push(`${panel.title}: TalonSearch is number ${place} of ${bars.length}.`);
    const rows = bars.map(({ engine, value, behind }, row) => {
      const at = y + 62 + row * rowH;
      const isOurs = engine === "talonsearch";
      const color = isOurs ? p.accent : p.others;
      const bar = (share: number, opacity: number) =>
        `<rect x="${x + barX}" y="${at + 2}" width="${Math.max(2, share * barW).toFixed(1)}" height="13" rx="3" fill="${color}" fill-opacity="${opacity}"/>`;
      const text = behind === undefined ? percent(value) : `${percent(behind)} → ${percent(value)}`;
      const end = x + barX + Math.max(value, behind ?? 0) * barW + 6;
      const weight = isOurs ? 700 : 400;
      return `  <text x="${x + barX - 8}" y="${at + 12}" text-anchor="end" font-size="12" font-weight="${weight}" fill="${isOurs ? p.text : p.muted}">${esc(LABELS[engine] ?? engine)}</text>
  ${behind === undefined ? "" : bar(behind, 0.35)}${bar(value, 1)}
  <text x="${end.toFixed(1)}" y="${at + 12.5}" font-size="11.5" font-weight="${weight}" fill="${isOurs ? p.accent : p.text}">${text}%</text>`;
    });
    return `  <rect x="${x}" y="${y}" width="${panelW}" height="${panelH}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="${x + 16}" y="${y + 26}" font-size="15" font-weight="700" fill="${p.text}">${esc(panel.title)} ${panel.lowerIsBetter ? "↓" : "↑"}</text>
  <text x="${x + 16}" y="${y + 44}" font-size="11.5" fill="${p.muted}">${esc(panel.note)}</text>
${rows.join("\n")}`;
  });
  const dates = [...new Set(Object.values(results.engines).map((e) => e.date))].toSorted();
  const versions = Object.entries(results.engines)
    .filter(([engine]) => engine !== "talonsearch")
    .map(([engine, e]) => `${LABELS[engine] ?? engine} ${e.version}`);
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">What a misspelled word costs in ${Object.keys(results.engines).length} search engines</title>
  <desc id="d">Six bar charts in percent, each sorted best to worst. ${esc(places.join(" "))}</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="${FONT}">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">Misspelled by people, asked in ${Object.keys(results.engines).length} engines</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">The pale bar is the same search spelled right. ↑ higher is better, ↓ lower is better.</text>
${body.join("\n")}
  <text x="16" y="${H - 28}" font-size="11" fill="${p.muted}">${esc(versions.join(", "))}. Measured ${esc(dates.join(" to "))}.</text>
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">Manticore Search is missing where any word is enough: with typos, it always wants all words.</text>
  </g>
</svg>
`;
}

function table(results: Results, collection: string): string {
  const pair = (s: Scores, kind: "words" | "questions", form: Form) => {
    const score = s[kind]?.[form];
    return score ? `${percent(score.meant)} → ${percent(score.typed)}` : "–";
  };
  const isForums = collection === "forums";
  const rows = Object.entries(results.engines).flatMap(([engine, e]) => {
    const both = e.collections[collection];
    if (!both) {
      return [];
    }
    const { on, off } = both;
    const cells = [
      `${LABELS[engine] ?? engine} ${e.version}`,
      pair(on, "words", "any"),
      pair(on, "words", "all"),
      `${pair(off, "words", "any")}, ${pair(off, "words", "all")}`,
      ...(isForums
        ? [
            pair(on, "questions", "any"),
            `${((on.correct?.ndcg ?? 0) * 100).toFixed(1)} (${((off.correct?.ndcg ?? 0) * 100).toFixed(1)})`,
          ]
        : []),
      `${percent(on.alone.right)} / ${percent(on.alone.wrong)}`,
      `${percent(on.unknown.answered)} (${percent(off.unknown.answered)})`,
    ];
    return [`| ${cells.join(" | ")} |`];
  });
  const head = [
    "Engine",
    "Any word",
    "All words",
    "Typos off: any, all",
    ...(isForums ? ["People's questions", "Correct questions, nDCG@10 (typos off)"] : []),
    "Word alone: right / wrong",
    "Unknown word answered (typos off)",
  ];
  return `| ${head.join(" | ")} |\n|${" --- |".repeat(head.length)}\n${rows.join("\n")}`;
}

function counts(results: Results, collection: string): string {
  const s = results.engines["talonsearch"]?.collections[collection]?.on;
  const documents = (results.documents[collection] ?? 0).toLocaleString("en-US");
  const kinds = [
    `${s?.words.any?.searches} searches with a misspelled word`,
    ...(s?.questions ? [`${s.questions.any?.searches} questions with one`] : []),
    ...(s?.correct ? [`${s.correct.searches} correct questions`] : []),
    `${s?.alone.searches} misspelled words alone`,
    `${s?.unknown.searches} unknown words`,
  ];
  return `${documents} documents, ${kinds.join(", ")}. In percent; "a → b" is spelled right → misspelled.`;
}

const [file, folder] = process.argv.slice(2);
if (!file) {
  throw new Error("usage: bun bench/typos/report.ts <results.json> [folder for the charts]");
}
const results = readResults(file);
for (const [collection, title] of Object.entries(COLLECTIONS)) {
  console.log(`## ${title}\n\n${counts(results, collection)}\n\n${table(results, collection)}\n`);
}
if (folder) {
  fs.mkdirSync(folder, { recursive: true });
  for (const theme of ["light", "dark"] as const) {
    fs.writeFileSync(path.join(folder, `typos-${theme}.svg`), chart(theme, results));
  }
}
