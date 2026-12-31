// Generates accessible dual-theme SVG benchmark charts in `docs/`
// and the comparison tables, from `bench/results/compare-10m.json`, `scaling-10m.json`
// and `version-delta.json` (the per-release version-delta chart).
import fs from "node:fs";
import path from "node:path";
import { esc, FONT, PALETTES } from "./chart-style.ts";

const REPO_ROOT = path.resolve(import.meta.dir, "..");

/** One engine at one number of documents. */
interface Engine {
  id: string;
  label: string;
  version: string;
  license: string;
  /** How many of the ten kinds of search it has. */
  caps: number;
  runs: number;
  buildSec: number;
  indexDiskMB: number;
  memoryMB: number;
  p50Ms: Record<string, number | null>;
}

/** What the README and the first charts show. */
const HEADLINE = 1_000_000;
const AT_SCALE = 10_000_000;

/** Milliseconds for a cell whose header gives the unit: a third decimal under 0.1, where two would
 * make times that are several times apart look the same. */
function msCell(v: number): string {
  return v < 0.0005 ? "<0.001" : v.toFixed(v < 0.0995 ? 3 : 2);
}
function ms(v: number): string {
  return `${v < 1000 ? msCell(v) : Math.round(v).toLocaleString("en-US")} ms`;
}

const isOurs = (e: Engine): boolean => e.id.startsWith("talonsearch_");

/** Order for anything covering several measurements: ours first, then alphabetical. */
function compareEngines(a: Engine, b: Engine): number {
  if (isOurs(a) || isOurs(b)) {
    return Number(isOurs(b)) - Number(isOurs(a));
  }
  return a.label.localeCompare(b.label, "en", { ignorePunctuation: true, numeric: true });
}

/** The same documents in 12 engines at three sizes, all set up for one server. */
const compare = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/compare-10m.json"), "utf8"),
) as {
  date: string;
  engines: Pick<Engine, "id" | "label" | "version" | "license" | "caps">[];
  sizes: {
    docs: number;
    engines: Omit<Engine, "label" | "version" | "license" | "caps">[];
  }[];
};

function enginesAt(docs: number): Engine[] {
  const size = compare.sizes.find((s) => s.docs === docs)!;
  return compare.engines
    .map((e) => {
      const m = size.engines.find((x) => x.id === e.id);
      if (!m) {
        throw new Error(`${e.id} was not measured at ${docs} documents`);
      }
      return { ...e, ...m };
    })
    .toSorted(compareEngines);
}

interface ScalingTier {
  docs: number;
  label: string;
  rawMB: number;
  segments: number;
  buildSec: number;
  docsPerSec: number;
  diskMB: number;
  bytesPerDoc: number;
  daemonRssMB: number;
  embeddedUs: Record<string, number>;
  daemonUs: Record<string, number>;
}

const scaling = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/scaling-10m.json"), "utf8"),
) as {
  date: string;
  threads: number;
  tiers: ScalingTier[];
};

/** Every saved size is in MiB, whatever its field is called. */
function mib(v: number): string {
  return v >= 1024 ? `${(v / 1024).toFixed(2)} GiB` : `${v.toFixed(0)} MiB`;
}

/** "2 isolated runs (3 for PGroonga)": what most engines have, then the exceptions. */
function runs(engines: Engine[], noun: string): string {
  const counts = engines.map((e) => e.runs).toSorted((a, b) => a - b);
  const usual = counts[counts.length >> 1]!;
  const others = engines.filter((e) => e.runs !== usual).map((e) => `${e.runs} for ${e.label}`);
  return `${usual}${noun}${others.length > 0 ? ` (${others.join(", ")})` : ""}`;
}

/** Four sorted bar charts in one image: what the README leads with. */
function makeScorecardSvg(theme: "dark" | "light", docs: number): string {
  const p = PALETTES[theme];
  const engines = enginesAt(docs).filter((e) => e.id !== "talonsearch_embedded");
  const panels: {
    title: string;
    note: string;
    value: (e: Engine) => number;
    format: (v: number) => string;
  }[] = [
    {
      title: "Index size on disk",
      note: `from ${mib(scaling.tiers.find((t) => t.docs === docs)!.rawMB)} of JSON`,
      value: (e) => e.indexDiskMB,
      format: mib,
    },
    {
      title: "Server memory",
      note: "after nine kinds of search, on settings for a 32 GB server",
      value: (e) => e.memoryMB,
      format: mib,
    },
    {
      title: "Time to build the index",
      note: "load and index all documents",
      value: (e) => e.buildSec,
      format: (v) => `${v.toFixed(2)} s`,
    },
    {
      title: "Search for a common word",
      note: "median time to an answer",
      value: (e) => e.p50Ms["Q1_common"] ?? 0,
      format: ms,
    },
  ];
  const places = panels
    .map((panel) => {
      const sorted = engines.toSorted((a, b) => panel.value(a) - panel.value(b));
      return `${panel.title}: TalonSearch is number ${sorted.findIndex(isOurs) + 1}.`;
    })
    .join(" ");
  // GitHub scales the chart to the column, so a narrower canvas means larger text at every width.
  const W = 796;
  const panelW = 374;
  const labelW = 156;
  for (const e of engines) {
    // 0.545 em a character is the width of the longest name in DejaVu Sans, the widest likely fallback font.
    if (!isOurs(e) && e.label.length * 12 * 0.545 > labelW) {
      throw new Error(`${e.label}: the name does not fit the scorecard's label column`);
    }
  }
  const rowH = 21;
  const panelH = 62 + engines.length * rowH + 10;
  const H = 72 + 2 * panelH + 16 + 54;
  const body = panels
    .map((panel, pi) => {
      const x0 = 16 + (pi % 2) * (panelW + 16);
      const y0 = 72 + Math.floor(pi / 2) * (panelH + 16);
      const sorted = engines.toSorted((a, b) => panel.value(a) - panel.value(b));
      const values = sorted.map(panel.value);
      const ours = panel.value(engines.find(isOurs)!);
      const max = Math.max(...values);
      const barX = x0 + labelW + 8;
      const barW = 84;
      const width = (v: number): number => Math.max(3, (v / max) * barW);
      const rows = sorted
        .map((e, i) => {
          const v = panel.value(e);
          const y = y0 + 62 + i * rowH;
          const mine = isOurs(e);
          const times = v / ours;
          const factor =
            times < 0.95
              ? times.toFixed(2)
              : times < 10
                ? times.toFixed(1)
                : Math.round(times).toLocaleString("en-US");
          const band = mine
            ? `  <rect x="${x0 + 6}" y="${y - 2}" width="${panelW - 12}" height="${rowH}" rx="5" fill="${p.accent}" fill-opacity="0.16"/>\n`
            : "";
          return `${band}  <text x="${barX - 8}" y="${y + 12}" text-anchor="end" font-size="12" font-weight="${mine ? 700 : 400}" fill="${mine ? p.text : p.muted}">${esc(mine ? "TalonSearch" : e.label)}</text>
  <rect x="${barX}" y="${y + 2}" width="${width(v).toFixed(1)}" height="13" rx="3" fill="${mine ? p.accent : p.others}"/>
  <text x="${(barX + width(v) + 6).toFixed(1)}" y="${y + 12.5}" font-size="11.5" font-weight="${mine ? 700 : 500}" fill="${mine ? p.accent : p.text}">${esc(panel.format(v))}</text>
  <text x="${x0 + panelW - 12}" y="${y + 12.5}" text-anchor="end" font-size="11.5" fill="${p.muted}">${mine ? "" : `${factor}×`}</text>`;
        })
        .join("\n");
      return `  <rect x="${x0}" y="${y0}" width="${panelW}" height="${panelH}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="${x0 + 16}" y="${y0 + 26}" font-size="15" font-weight="700" fill="${p.text}">${esc(panel.title)} ↓</text>
  <text x="${x0 + 16}" y="${y0 + 44}" font-size="11.5" fill="${p.muted}">${esc(panel.note)}</text>
${rows}`;
    })
    .join("\n");
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">TalonSearch against 11 search engines on the same ${docs.toLocaleString("en-US")} documents</title>
  <desc id="d">Four bar charts, each sorted best to worst: index size on disk, server memory, build time and common-word search latency. ${esc(places)}</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="ui-sans-serif,system-ui,-apple-system,Segoe UI,sans-serif">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">Same ${docs.toLocaleString("en-US")} documents, 12 engines</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">Each chart is sorted best to worst. Lower is better. × compares with TalonSearch.</text>
${body}
  <text x="16" y="${H - 28}" font-size="11" fill="${p.muted}">Medians of ${esc(runs(engines, " isolated runs"))}, measured ${esc(compare.date)}.</text>
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">TalonSearch runs as a server over a Unix socket; SQLite FTS5 runs in process.</text>
  </g>
</svg>
`;
}

/** Every query type for every engine, with the time in each cell and a color for how long it is. */
function makeQueriesSvg(theme: "dark" | "light", docs: number): string {
  const p = PALETTES[theme];
  const engines = enginesAt(docs);
  const queries: [string, string, string][] = [
    ["Q1_common", "Common word", "overtime"],
    ["Q2_stem", "Word forms", "nurses"],
    ["Q3_or", "Either word", "family | leave"],
    ["Q4_phrase", "Phrase", '"paid family leave"'],
    ["Q5_infix", "Part of a word", "*ueen*"],
    ["Q6_rare", "Rare word", "subpoena"],
    ["Q7_acl", "With 3 filters", "handbook"],
    ["Q8_fuzzy", "With a typo", "reimbursment~1"],
    ["Q9_snippet", "With snippets", '"registered nurse"'],
    ["Q10_freshness", "New document", "write, then find"],
  ];
  const bands: { below: number; label: string; color: string; opacity: number }[] = [
    { below: 0.1, label: "under 0.1 ms", color: p.accent, opacity: 0.5 },
    { below: 1, label: "0.1 to 1 ms", color: p.accent, opacity: 0.18 },
    { below: 10, label: "1 to 10 ms", color: p.warn, opacity: 0.16 },
    { below: 100, label: "10 to 100 ms", color: p.warn, opacity: 0.38 },
    { below: Infinity, label: "100 ms or more", color: p.warn, opacity: 0.6 },
  ];
  const nameW = 178;
  const colW = 76;
  const rowH = 27;
  const top = 128;
  const W = nameW + queries.length * colW + 16;
  const H = top + engines.length * rowH + 40;
  const legend = [...bands, { label: "not available", color: p.barBg, opacity: 1 }]
    .map(
      (b, i) =>
        `  <rect x="${16 + i * 128}" y="62" width="14" height="14" rx="3" fill="${b.color}" fill-opacity="${b.opacity}"/><text x="${36 + i * 128}" y="73.5" font-size="11.5" fill="${p.muted}">${b.label}</text>`,
    )
    .join("\n");
  const head = queries
    .map(([, name, example], i) => {
      const x = nameW + i * colW + colW / 2;
      return `  <text x="${x}" y="105" text-anchor="middle" font-size="10.5" font-weight="700" fill="${p.text}">${esc(name)}</text>
  <text x="${x}" y="119" text-anchor="middle" font-size="8" fill="${p.muted}">${esc(example)}</text>`;
    })
    .join("\n");
  const rows = engines
    .map((e, r) => {
      const y = top + r * rowH;
      const mine = isOurs(e);
      const where = e.id === "talonsearch_daemon" ? "server" : "in process";
      const cells = queries
        .map(([key], i) => {
          const v = e.p50Ms[key] ?? null;
          const x = nameW + i * colW;
          const band = v === null ? undefined : bands.find((b) => v < b.below);
          return `  <rect x="${x + 1.5}" y="${y + 1.5}" width="${colW - 3}" height="${rowH - 3}" rx="4" fill="${band?.color ?? p.barBg}" fill-opacity="${band?.opacity ?? 1}"/><text x="${x + colW / 2}" y="${y + 17.5}" text-anchor="middle" font-size="11.5" font-weight="${mine ? 700 : 400}" fill="${v === null ? p.muted : p.text}">${v === null ? "–" : esc(v < 100 ? msCell(v) : Math.round(v).toLocaleString("en-US"))}</text>`;
        })
        .join("\n");
      return `  <text x="${nameW - 10}" y="${y + 17.5}" text-anchor="end" font-size="12" font-weight="${mine ? 700 : 400}" fill="${mine ? p.accent : p.text}">${esc(mine ? `TalonSearch, ${where}` : e.label)}</text>
${cells}`;
    })
    .join("\n");
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">Median time of 10 kinds of search in 12 engines on ${docs.toLocaleString("en-US")} documents, in milliseconds</title>
  <desc id="d">A grid with a row for each engine and a column for each kind of search. TalonSearch is the first two rows, in process and as a server. The tables on the page have every number.</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="${FONT}">
  <text x="16" y="30" font-size="19" font-weight="700" fill="${p.text}">Ten kinds of search, 12 engines</text>
  <text x="16" y="50" font-size="12.5" fill="${p.muted}">Median milliseconds on ${docs.toLocaleString("en-US")} documents. Lower is better.</text>
${legend}
${head}
${rows}
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">SQLite FTS5 also runs in process. The other engines are servers.</text>
  </g>
</svg>
`;
}

/** How search time, build time, disk and memory grow with the number of documents. */
function makeScalingSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const { tiers } = scaling;
  const most = tiers.at(-1)!.docs;
  const lines: [string, string, string][] = [
    ["Q5_infix", "Part of a word", p.warn],
    ["Q4_phrase", "Phrase", p.accent2],
    ["Q3_or", "Either word", p.text],
    ["Q7_acl", "Filtered", p.muted],
    ["Q1_common", "Common word", p.accent],
  ];
  interface Panel {
    title: string;
    note: string;
    max: number;
    step: number;
    unit: string;
    series: { label: string; color: string; values: number[]; format: (v: number) => string }[];
  }
  const one = (values: number[], format: (v: number) => string): Panel["series"] => [
    { label: "", color: p.accent, values, format },
  ];
  const panels: Panel[] = [
    {
      title: "Search time",
      note: "median, in process",
      max: 0.2,
      step: 0.05,
      unit: "ms",
      series: lines.map(([key, label, color]) => ({
        label,
        color,
        values: tiers.map((t) => (t.embeddedUs[key] ?? 0) / 1000),
        format: msCell,
      })),
    },
    {
      title: "Time to build the index",
      note: `${scaling.threads} threads`,
      max: 15,
      step: 5,
      unit: "s",
      series: one(
        tiers.map((t) => t.buildSec),
        (v) => `${v.toFixed(1)} s`,
      ),
    },
    {
      title: "Index size on disk",
      note: "stored text included",
      max: 2000,
      step: 500,
      unit: "MiB",
      series: one(
        tiers.map((t) => t.diskMB),
        (v) => `${Math.round(v).toLocaleString("en-US")} MiB`,
      ),
    },
    {
      title: "Server memory",
      note: "resident, after every query has run",
      max: 100,
      step: 25,
      unit: "MiB",
      series: one(
        tiers.map((t) => t.daemonRssMB),
        (v) => `${v.toFixed(0)} MiB`,
      ),
    },
  ];
  const W = 960;
  const panelW = 455;
  const panelH = 236;
  const H = 72 + 2 * panelH + 16 + 40;
  const body = panels
    .map((panel, pi) => {
      const x0 = 16 + (pi % 2) * (panelW + 18);
      const y0 = 72 + Math.floor(pi / 2) * (panelH + 16);
      const left = x0 + 52;
      const plotW = panelW - 52 - 128;
      const base = y0 + panelH - 32;
      const plotH = panelH - 32 - 62;
      const x = (docs: number): number => left + (docs / most) * plotW;
      const y = (v: number): number => base - (v / panel.max) * plotH;
      if (panel.series.some((s) => s.values.some((v) => v > panel.max))) {
        throw new Error(`${panel.title}: a value is above the top of the chart`);
      }
      const grid = Array.from({ length: Math.round(panel.max / panel.step) + 1 }, (_, i) => {
        const v = i * panel.step;
        const text = panel.step < 1 ? v.toFixed(2) : v.toLocaleString("en-US");
        return `  <line x1="${left}" x2="${left + plotW}" y1="${y(v).toFixed(1)}" y2="${y(v).toFixed(1)}" stroke="${p.grid}"/><text x="${left - 7}" y="${(y(v) + 4).toFixed(1)}" text-anchor="end" font-size="10.5" fill="${p.muted}">${text}</text>`;
      }).join("\n");
      const ticks = tiers
        .filter((t) => t.docs !== 1_000_000)
        .map(
          (t) =>
            `  <text x="${x(t.docs).toFixed(1)}" y="${base + 17}" text-anchor="middle" font-size="10.5" fill="${p.muted}">${esc(t.label.replace(" docs", ""))}</text>`,
        )
        .join("\n");
      // End labels keep their order and move apart where they would overlap.
      const ends = panel.series
        .map((s) => ({ ...s, last: s.values.at(-1)!, at: y(s.values.at(-1)!) }))
        .toSorted((a, b) => a.at - b.at);
      ends.forEach((s, i) => {
        s.at = Math.max(s.at, i > 0 ? ends[i - 1]!.at + 15 : 0);
      });
      const drawn = ends
        .map((s) => {
          const points = s.values.map((v, i) => [x(tiers[i]!.docs), y(v)] as const);
          return `  <polyline points="${points.map((q) => q.map((n) => n.toFixed(1)).join(",")).join(" ")}" fill="none" stroke="${s.color}" stroke-width="2.2" stroke-linejoin="round"/>
${points.map(([px, py]) => `  <circle cx="${px.toFixed(1)}" cy="${py.toFixed(1)}" r="3" fill="${s.color}"/>`).join("\n")}
  <text x="${(left + plotW + 10).toFixed(1)}" y="${(s.at + 4).toFixed(1)}" font-size="11.5" font-weight="600" fill="${s.color}">${esc(s.label ? `${s.format(s.last)} ${s.label}` : s.format(s.last))}</text>`;
        })
        .join("\n");
      return `  <rect x="${x0}" y="${y0}" width="${panelW}" height="${panelH}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="${x0 + 16}" y="${y0 + 26}" font-size="15" font-weight="700" fill="${p.text}">${esc(panel.title)} (${panel.unit}) ↓</text>
  <text x="${x0 + 16}" y="${y0 + 44}" font-size="11.5" fill="${p.muted}">${esc(panel.note)}</text>
${grid}
${ticks}
${drawn}`;
    })
    .join("\n");
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">TalonSearch from 200,000 to 10 million documents</title>
  <desc id="d">Four line charts against the number of documents. Build time and index size grow in step with it. Search time and server memory grow more slowly. The table under the chart has every number.</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="${FONT}">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">From 200,000 to 10 million documents</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">50 times the documents. Lower is better.</text>
${body}
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">Measured ${esc(scaling.date)} on one machine with 24 processor threads. Medians of 3 builds and 5 rounds of searches.</text>
  </g>
</svg>
`;
}

/** How a common search and memory grow in every engine, each step of the scale ten times the last. */
function makeGrowthSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const sizes = compare.sizes.map((s) => s.docs);
  const at = sizes.map((docs) => enginesAt(docs).filter((e) => e.id !== "talonsearch_embedded"));
  const panels: {
    title: string;
    note: string;
    low: number;
    high: number;
    value: (e: Engine) => number;
    format: (v: number) => string;
    tick: (v: number) => string;
  }[] = [
    {
      title: "Search for a common word",
      note: "median time",
      low: 0.001,
      high: 10_000,
      value: (e) => e.p50Ms["Q1_common"] ?? 0,
      format: ms,
      tick: (v) => `${Number(v.toPrecision(1)).toLocaleString("en-US")} ms`,
    },
    {
      title: "Server memory",
      note: "after nine kinds of search, on settings for a 32 GB server",
      low: 10,
      high: 100_000,
      value: (e) => e.memoryMB,
      format: mib,
      tick: (v) => `${v.toLocaleString("en-US")} MiB`,
    },
  ];
  const W = 960;
  const panelW = 455;
  const panelH = 340;
  const H = 72 + panelH + 54;
  // The sizes that differ from the first are named.
  const runCounts = sizes
    .map((docs, i) => ({ docs, text: runs(at[i]!, i === 0 ? " runs" : "") }))
    .filter(({ text }, i) => i === 0 || text !== runs(at[0]!, ""))
    .map(({ docs, text }, i) =>
      i === 0 ? text : `${text} at ${docs.toLocaleString("en-US")} documents`,
    )
    .join(", ");
  const body = panels
    .map((panel, pi) => {
      const x0 = 16 + pi * (panelW + 18);
      const y0 = 72;
      const left = x0 + 76;
      const plotW = panelW - 76 - 196;
      const base = y0 + panelH - 34;
      const plotH = panelH - 34 - 64;
      const log = (v: number, a: number, b: number): number => Math.log(v / a) / Math.log(b / a);
      const x = (docs: number): number => left + log(docs, sizes[0]!, sizes.at(-1)!) * plotW;
      const y = (v: number): number => base - log(v, panel.low, panel.high) * plotH;
      const steps = Math.round(Math.log10(panel.high / panel.low));
      const grid = Array.from({ length: steps + 1 }, (_, i) => {
        const v = panel.low * 10 ** i;
        return `  <line x1="${left}" x2="${left + plotW}" y1="${y(v).toFixed(1)}" y2="${y(v).toFixed(1)}" stroke="${p.grid}"/><text x="${left - 7}" y="${(y(v) + 4).toFixed(1)}" text-anchor="end" font-size="10.5" fill="${p.muted}">${esc(panel.tick(v))}</text>`;
      }).join("\n");
      const ticks = sizes
        .map(
          (docs) =>
            `  <text x="${x(docs).toFixed(1)}" y="${base + 18}" text-anchor="middle" font-size="10.5" fill="${p.muted}">${docs < 1_000_000 ? `${docs / 1000}K` : `${docs / 1_000_000}M`}</text>`,
        )
        .join("\n");
      const lines = at[0]!.map((e) => {
        const values = at.map((engines) => panel.value(engines.find((x) => x.id === e.id)!));
        if (values.some((v) => v < panel.low || v > panel.high)) {
          throw new Error(`${panel.title}: ${e.label} is off the chart`);
        }
        return { e, values, label: y(values.at(-1)!) };
      });
      // End labels keep their order and share the room when they would overlap.
      const ends = lines.toSorted((a, b) => a.label - b.label);
      const gap = 15;
      ends.forEach((l, i) => {
        l.label = Math.max(l.label, i > 0 ? ends[i - 1]!.label + gap : 0);
      });
      const over = ends.at(-1)!.label - base;
      if (over > 0) {
        ends.at(-1)!.label = base;
        for (let i = ends.length - 2; i >= 0; i--) {
          ends[i]!.label = Math.min(ends[i]!.label, ends[i + 1]!.label - gap);
        }
      }
      const drawn = ends
        .toSorted((a, b) => Number(isOurs(a.e)) - Number(isOurs(b.e)))
        .map(({ e, values, label }) => {
          const mine = isOurs(e);
          const color = mine ? p.accent : p.others;
          const end = values.at(-1)!;
          const right = left + plotW;
          return `  <polyline points="${values.map((v, i) => `${x(sizes[i]!).toFixed(1)},${y(v).toFixed(1)}`).join(" ")}" fill="none" stroke="${color}" stroke-opacity="${mine ? 1 : 0.7}" stroke-width="${mine ? 3 : 1.6}" stroke-linejoin="round"/>
  <path d="M${right + 3} ${y(end).toFixed(1)}L${right + 13} ${label.toFixed(1)}" stroke="${p.muted}" stroke-opacity="0.6" fill="none"/>
  <text x="${right + 17}" y="${(label + 4).toFixed(1)}" font-size="11.5" font-weight="${mine ? 700 : 400}" fill="${mine ? p.accent : p.text}">${esc(`${panel.format(end)}  ${mine ? "TalonSearch" : e.label}`)}</text>`;
        })
        .join("\n");
      return `  <rect x="${x0}" y="${y0}" width="${panelW}" height="${panelH}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="${x0 + 16}" y="${y0 + 26}" font-size="15" font-weight="700" fill="${p.text}">${esc(panel.title)} ↓</text>
  <text x="${x0 + 16}" y="${y0 + 44}" font-size="11.5" fill="${p.muted}">${esc(panel.note)}</text>
${grid}
${ticks}
${drawn}`;
    })
    .join("\n");
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">12 engines from 200,000 to 10 million documents</title>
  <desc id="d">Two line charts on scales where each step is ten times the last: the time of a common search, and server memory. The tables on the page have every number.</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="${FONT}">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">12 engines from 200,000 to 10 million documents</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">Each line on the scale is ten times the one below it. Lower is better.</text>
${body}
  <text x="16" y="${H - 28}" font-size="11" fill="${p.muted}">Medians of ${esc(runCounts)}, measured ${esc(compare.date)}.</text>
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">TalonSearch runs as a server over a Unix socket; SQLite FTS5 runs in process.</text>
  </g>
</svg>
`;
}

/** The machine-readable record behind the version-delta chart: one family per metric kind. */
const versionDelta = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/version-delta.json"), "utf8"),
) as {
  previous: { label: string; ref: string };
  current: { label: string; ref: string };
  date: string;
  docs: { timed: number; instructions: number; cjk: number };
  instructions: {
    id: string;
    label: string;
    previous: number;
    current: number;
    changePercent: number;
  }[];
  timed: { id: string; label: string; previousMs: number; currentMs: number }[];
  memory: {
    id: string;
    label: string;
    previousMiB: number;
    currentMiB: number;
    changePercent: number;
  }[];
  diskBuild: { id: string; label: string; unit: string; previous: number; current: number }[];
  currentOnly: { id: string; label: string; currentMs: number; docs: number }[];
};

/** Signed percent with the rounding the tables use; a value that rounds to zero reads +0.0%. */
function deltaPct(row: { previous: number; current: number; changePercent?: number }): number {
  return row.changePercent ?? (row.current / row.previous - 1) * 100;
}
function fmtDeltaPct(pct: number, digits: number): string {
  const body = Math.abs(pct).toFixed(digits);
  return `${pct < 0 && Number(body) !== 0 ? "-" : "+"}${body}%`;
}

/**
 * Percent change from the previous release to current, one panel per family.
 * Instruction counts are their own panel: they do not stand in for timed
 * performance, memory or disk, so no family is plotted as a proxy for another.
 */
function makeVersionDeltaSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const { previous, current, date, docs } = versionDelta;
  const int = (v: number): string => v.toLocaleString("en-US", { maximumFractionDigits: 0 });
  const deltaRows = <
    R extends { label: string; previous: number; current: number; changePercent?: number },
  >(
    rows: R[],
    absolute: (r: R) => string,
  ) =>
    rows
      .map((r) => {
        if (!(r.previous > 0) || !Number.isFinite(r.current)) {
          throw new Error(
            `${r.label}: version-delta needs a positive previous and a finite current`,
          );
        }
        return { label: r.label, pct: deltaPct(r), absolute: absolute(r) };
      })
      .toSorted((a, b) => a.pct - b.pct);
  interface Panel {
    title: string;
    note: string;
    digits: number;
    rows: { label: string; pct: number; absolute: string }[];
  }
  const panels: Panel[] = [
    {
      title: "Timed searches (% change) ↓",
      note: `Median in process at ${docs.timed.toLocaleString("en-US")} documents; most changes are within run-to-run noise.`,
      digits: 1,
      rows: deltaRows(
        versionDelta.timed.map((r) => ({
          label: r.label,
          previous: r.previousMs,
          current: r.currentMs,
        })),
        (r) => `${ms(r.previous)} → ${ms(r.current)}`,
      ),
    },
    {
      title: "Processor instructions (% change) ↓",
      note: `${docs.instructions.toLocaleString("en-US")} documents, one core; write and merge are single operations, not searches.`,
      digits: 2,
      rows: deltaRows(versionDelta.instructions, (r) => `${int(r.previous)} → ${int(r.current)}`),
    },
    {
      title: "Peak memory (% change) ↓",
      note: "Most memory in one process, same count harness.",
      digits: 2,
      rows: deltaRows(
        versionDelta.memory.map((r) => ({
          label: r.label,
          previous: r.previousMiB,
          current: r.currentMiB,
          changePercent: r.changePercent,
        })),
        (r) => `${r.previous.toFixed(1)} MiB → ${r.current.toFixed(1)} MiB`,
      ),
    },
    {
      title: "Build time and index size (% change) ↓",
      note: `At ${docs.timed.toLocaleString("en-US")} documents; the axis is percent change and the units differ per row.`,
      digits: 1,
      rows: deltaRows(versionDelta.diskBuild, (r) =>
        r.unit === "s"
          ? `${r.previous.toFixed(3)} s → ${r.current.toFixed(3)} s`
          : `${r.previous.toFixed(2)} MiB → ${r.current.toFixed(2)} MiB`,
      ),
    },
  ];
  const W = 960;
  const panelW = W - 32;
  const plotLeft = 300;
  const plotRight = 660;
  const zeroX = (plotLeft + plotRight) / 2;
  const halfW = (plotRight - plotLeft) / 2;
  const rowH = 21;
  const headH = 62;
  const axisH = 30;
  const panelH = (rows: number): number => headH + rows * rowH + axisH;
  const body: string[] = [];
  let y = 72;
  for (const panel of panels) {
    const x0 = 16;
    const maxAbs = Math.max(...panel.rows.map((r) => Math.abs(r.pct)));
    // At most four ticks a side, so labels never collide however large a future change is.
    const step =
      maxAbs <= 5
        ? 2.5
        : maxAbs <= 20
          ? 5
          : maxAbs <= 40
            ? 10
            : maxAbs <= 100
              ? 25
              : Math.ceil(maxAbs / 20) * 5;
    const limit = Math.max(step, Math.ceil(maxAbs / step) * step);
    const xFor = (pct: number): number => zeroX + (pct / limit) * halfW;
    const axisY = y + headH + panel.rows.length * rowH + 6;
    const ticks: number[] = [];
    for (let t = -limit; t <= limit + 1e-9; t += step) {
      ticks.push(t);
    }
    const tickText = ticks
      .map((t) => {
        const label = t === 0 ? "0%" : `${t > 0 ? "+" : "-"}${Number(Math.abs(t).toFixed(1))}%`;
        return `  <text x="${xFor(t).toFixed(1)}" y="${axisY + 17}" text-anchor="middle" font-size="10.5" fill="${p.muted}">${label}</text>`;
      })
      .join("\n");
    const rows = panel.rows
      .map((r, i) => {
        const ry = y + headH + i * rowH;
        const endX = xFor(r.pct);
        const bar =
          r.pct < 0
            ? `  <rect x="${endX.toFixed(1)}" y="${ry + 2}" width="${(zeroX - endX).toFixed(1)}" height="13" rx="3" fill="${p.accent}"/>`
            : r.pct > 0
              ? `  <rect x="${zeroX}" y="${ry + 2}" width="${(endX - zeroX).toFixed(1)}" height="13" rx="3" fill="${p.warn}"/>`
              : `  <rect x="${zeroX - 1}" y="${ry + 2}" width="2" height="13" fill="${p.muted}"/>`;
        const pctLabel = fmtDeltaPct(r.pct, panel.digits);
        const pctW = pctLabel.length * 6.5;
        // A long bar's label would crowd the row name (or the values column), so it sits inside the bar.
        const pctText =
          r.pct < 0
            ? endX - 6 - pctW < plotLeft - 2
              ? `  <text x="${zeroX - 6}" y="${ry + 12.5}" text-anchor="end" font-size="11.5" font-weight="600" fill="${p.bg}">${pctLabel}</text>`
              : `  <text x="${(endX - 6).toFixed(1)}" y="${ry + 12.5}" text-anchor="end" font-size="11.5" font-weight="600" fill="${p.accent}">${pctLabel}</text>`
            : r.pct > 0 && endX + 6 + pctW > plotRight + 14
              ? `  <text x="${zeroX + 6}" y="${ry + 12.5}" font-size="11.5" font-weight="600" fill="${p.bg}">${pctLabel}</text>`
              : `  <text x="${(endX + 6).toFixed(1)}" y="${ry + 12.5}" font-size="11.5" font-weight="600" fill="${r.pct > 0 ? p.warn : p.muted}">${pctLabel}</text>`;
        return `  <text x="${plotLeft - 10}" y="${ry + 12}" text-anchor="end" font-size="12" fill="${p.text}">${esc(r.label)}</text>
${bar}
${pctText}
  <text x="${plotRight + 16}" y="${ry + 12.5}" font-size="11" fill="${p.muted}">${esc(r.absolute)}</text>`;
      })
      .join("\n");
    body.push(`  <rect x="${x0}" y="${y}" width="${panelW}" height="${panelH(panel.rows.length)}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="${x0 + 16}" y="${y + 26}" font-size="15" font-weight="700" fill="${p.text}">${esc(panel.title)}</text>
  <text x="${x0 + 16}" y="${y + 44}" font-size="11.5" fill="${p.muted}">${esc(panel.note)}</text>
  <line x1="${zeroX}" x2="${zeroX}" y1="${y + headH - 8}" y2="${axisY}" stroke="${p.border}"/>
${rows}
  <line x1="${plotLeft}" x2="${plotRight}" y1="${axisY}" y2="${axisY}" stroke="${p.border}"/>
${tickText}`);
    y += panelH(panel.rows.length) + 16;
  }
  // Features with no baseline: current values only, never an invented change.
  const coRows = versionDelta.currentOnly
    .map((r, i) => {
      const ry = y + headH + i * rowH;
      return `  <text x="${plotLeft - 10}" y="${ry + 12}" text-anchor="end" font-size="12" fill="${p.text}">${esc(r.label)}</text>
  <text x="${plotRight + 16}" y="${ry + 12.5}" font-size="11.5" fill="${p.muted}">${esc(ms(r.currentMs))} at ${int(r.docs)} documents</text>`;
    })
    .join("\n");
  body.push(`  <rect x="16" y="${y}" width="${panelW}" height="${panelH(versionDelta.currentOnly.length) - axisH + 14}" rx="10" fill="${p.panel}" stroke="${p.border}"/>
  <text x="32" y="${y + 26}" font-size="15" font-weight="700" fill="${p.text}">New since ${esc(previous.label)} (current only) — no baseline</text>
  <text x="32" y="${y + 44}" font-size="11.5" fill="${p.muted}">No ${esc(previous.label)} value exists for these, so no change is shown.</text>
${coRows}`);
  y += panelH(versionDelta.currentOnly.length) - axisH + 14 + 16;
  const H = y + 52;
  const [timedPanel, instrPanel, memPanel, diskPanel] = panels as [Panel, Panel, Panel, Panel];
  const at = (panel: Panel, i: number): string =>
    `${panel.rows[i]!.label} ${fmtDeltaPct(panel.rows[i]!.pct, panel.digits)}`;
  const desc = `Four percent-change panels plus a current-only list, each panel sorted by percent change from ${previous.label} to ${current.label.toLowerCase()}, lower is better (left of 0%). Timed searches: best ${at(timedPanel, 0)}, worst ${at(timedPanel, timedPanel.rows.length - 1)}; most are within run-to-run noise at ${int(docs.timed)} documents. Instructions: best ${at(instrPanel, 0)}, worst ${at(instrPanel, instrPanel.rows.length - 1)}. Peak memory: from ${fmtDeltaPct(memPanel.rows[0]!.pct, memPanel.digits)} to ${fmtDeltaPct(memPanel.rows.at(-1)!.pct, memPanel.digits)}. Build and disk: ${diskPanel.rows.map((r) => `${r.label} ${fmtDeltaPct(r.pct, diskPanel.digits)}`).join(", ")}. ${versionDelta.currentOnly.length} newer features are listed with current values only and no invented baseline. The tables on the page have every number.`;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-labelledby="t d">
  <title id="t">TalonSearch since ${esc(previous.label)}: percent change in timed searches, instructions, memory, build time and index size</title>
  <desc id="d">${esc(desc)}</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="${FONT}">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">Since ${esc(previous.label)}</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">Percent change to ${esc(current.label.toLowerCase())}; left of 0% is better in every panel. Measured ${esc(date)}.</text>
${body.join("\n")}
  <text x="16" y="${H - 42}" font-size="11" fill="${p.muted}">Percentages come from bench/results/version-delta.json; instruction and memory percentages use unrounded harness values.</text>
  <text x="16" y="${H - 28}" font-size="11" fill="${p.muted}">Shown millisecond, MiB and second values are rounded as in the tables.</text>
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">Instruction counts do not stand in for timed performance, memory or disk: each family above is measured separately.</text>
  </g>
</svg>
`;
}

/** What each engine could not do, or did poorly, in the ten test queries. */
const GAPS: Record<string, string> = {
  pg_search: "Ties can change order between runs",
  pg_textsearch: "Slow typo matching",
  manticore_rt: "Typo matching needs its Buddy helper program",
  meilisearch: "Finds only some forms of a word; substring search is experimental and unranked",
  sphinx: "No typo matching; live updates need a second index type",
  sqlite_fts5: "No typo matching; filters run after the search",
  pg_native: "Slow typo matching; ties can change order between runs",
  typesense: "No phrases with word forms",
  pgroonga: "Typo matching only when nothing else matches",
};

/** Checked on 2026-12-28; docs/benchmarks.md has the sources. */
const IN_BROWSER: Record<string, string> = {
  talonsearch: "Yes",
  sqlite_fts5: "Yes",
  pg_native: "With PGlite",
  pg_textsearch: "With PGlite",
};

function featureTable(): string {
  const rows = enginesAt(HEADLINE)
    .filter((e) => e.id !== "talonsearch_embedded")
    .map((e) => {
      const live = e.p50Ms["Q10_freshness"] ?? 0;
      const fresh = ms(live);
      const gaps = GAPS[e.id] ?? "None";
      const name = isOurs(e) ? "TalonSearch" : e.label;
      const inBrowser = IN_BROWSER[isOurs(e) ? "talonsearch" : e.id] ?? "No";
      const cells = [name, e.version, e.license, `${e.caps}/10`, gaps, inBrowser, fresh];
      return `| ${cells.map((c) => (isOurs(e) ? `**${c}**` : c)).join(" | ")} |`;
    });
  return `| Engine | Version | License | Query types | Gaps | Runs in the browser | Finds a new document in |
| --- | --- | --- | :-: | --- | --- | --: |
${rows.join("\n")}`;
}

function scalingTable(): string {
  // The saved scaling search times are in microseconds.
  const cols: [string, (t: ScalingTier) => string][] = [
    ["Documents", (t) => t.label],
    ["Raw JSON (MiB)", (t) => t.rawMB.toLocaleString("en-US")],
    ["Build (s)", (t) => t.buildSec.toFixed(2)],
    ["Documents per second", (t) => t.docsPerSec.toLocaleString("en-US")],
    ["Index on disk (MiB)", (t) => t.diskMB.toLocaleString("en-US", { minimumFractionDigits: 1 })],
    ["Server memory (MiB)", (t) => t.daemonRssMB.toFixed(1)],
    ...(
      [
        ["Q1_common", "Common word"],
        ["Q3_or", "Boolean OR"],
        ["Q4_phrase", "Phrase"],
        ["Q5_infix", "Substring"],
        ["Q7_acl", "Filtered"],
        ["Q10_freshness", "Write, then find"],
      ] as const
    ).map(([key, label]): [string, (t: ScalingTier) => string] => [
      `${label} (ms)`,
      (t) => msCell((t.embeddedUs[key] ?? 0) / 1000),
    ]),
  ];
  const rows = scaling.tiers.map((t) => `| ${cols.map(([, f]) => f(t)).join(" | ")} |`);
  return `| ${cols.map(([h]) => h).join(" | ")} |
|${" --: |".repeat(cols.length)}
${rows.join("\n")}`;
}

/** Every number behind the comparison charts at one size. */
function compareTable(docs: number): string {
  const names = [
    "Common",
    "Word forms",
    "Either",
    "Phrase",
    "Part of a word",
    "Rare",
    "Filtered",
    "Typo",
    "Snippets",
    "New document",
  ];
  const engines = enginesAt(docs);
  const keys = Object.keys(engines[0]!.p50Ms);
  const best = keys.map((k) => Math.min(...engines.map((e) => e.p50Ms[k] ?? Infinity)));
  const rows = engines.map((e) => {
    const name = isOurs(e)
      ? `**TalonSearch (${e.id === "talonsearch_daemon" ? "server" : "in process"})**`
      : e.label;
    const times = keys.map((k, i) => {
      const v = e.p50Ms[k] ?? null;
      const text =
        v === null ? "N/A" : v < 1000 ? msCell(v) : Math.round(v).toLocaleString("en-US");
      return v === best[i] ? `**${text}**` : text;
    });
    const mb = (v: number): string => Math.round(v).toLocaleString("en-US");
    return `| ${[name, e.buildSec.toFixed(1), mb(e.indexDiskMB), mb(e.memoryMB), ...times].join(" | ")} |`;
  });
  return `| Engine | Build (s) | Index (MiB) | Memory (MiB) | ${names.join(" (ms) | ")} (ms) |
| --- |${" --: |".repeat(names.length + 3)}
${rows.join("\n")}`;
}

const docsDir = path.join(REPO_ROOT, "docs");
const checkOnly = process.argv.includes("--check");
const stale: string[] = [];

/** Writes a generated file, or with `--check` notes that it is out of date. */
function emit(file: string, content: string): void {
  if (!checkOnly) {
    fs.writeFileSync(file, content);
  } else if (!fs.existsSync(file) || fs.readFileSync(file, "utf8") !== content) {
    stale.push(path.relative(REPO_ROOT, file));
  }
}

/** Fills a table between markers. Padding is ignored, because the formatter adds it. */
function emitTable(file: string, marker: string, table: string): void {
  const abs = path.join(REPO_ROOT, file);
  const text = fs.readFileSync(abs, "utf8");
  const start = `<!-- ${marker}:start -->`;
  const a = text.indexOf(start);
  const b = text.indexOf(`<!-- ${marker}:end -->`);
  if (a < 0 || b < a) {
    throw new Error(`${file} has no ${marker} markers`);
  }
  const squash = (t: string): string => t.replace(/-{2,}/g, "-").replace(/\s+/g, " ").trim();
  if (squash(text.slice(a + start.length, b)) !== squash(table)) {
    emit(abs, `${text.slice(0, a + start.length)}\n\n${table}\n\n${text.slice(b)}`);
  }
}

/** Puts the date of the comparison after "measured on". */
function emitDate(file: string): void {
  const abs = path.join(REPO_ROOT, file);
  const text = fs.readFileSync(abs, "utf8");
  const dated = text.replace(
    /measured on \d{4}-\d\d-\d\d(?: (?:and|to) \d{4}-\d\d-\d\d)?/,
    `measured on ${compare.date}`,
  );
  if (!dated.includes(`measured on ${compare.date}`)) {
    throw new Error(`${file} does not say when the engines were measured`);
  }
  if (dated !== text) {
    emit(abs, dated);
  }
}

for (const theme of ["dark", "light"] as const) {
  emit(path.join(docsDir, `scorecard-${theme}.svg`), makeScorecardSvg(theme, HEADLINE));
  emit(path.join(docsDir, `queries-${theme}.svg`), makeQueriesSvg(theme, HEADLINE));
  emit(path.join(docsDir, `scaling-${theme}.svg`), makeScalingSvg(theme));
  emit(path.join(docsDir, `growth-${theme}.svg`), makeGrowthSvg(theme));
  emit(path.join(docsDir, `queries-10m-${theme}.svg`), makeQueriesSvg(theme, AT_SCALE));
  emit(path.join(docsDir, `scorecard-10m-${theme}.svg`), makeScorecardSvg(theme, AT_SCALE));
  emit(path.join(docsDir, `version-delta-${theme}.svg`), makeVersionDeltaSvg(theme));
}
emitDate("README.md");
emitDate("docs/benchmarks.md");
emitTable("docs/benchmarks.md", "engines", featureTable());
emitTable("docs/benchmarks.md", "scaling", scalingTable());
emitTable("docs/benchmarks.md", "compare-200k", compareTable(200_000));
emitTable("docs/benchmarks.md", "compare-1m", compareTable(1_000_000));
emitTable("docs/benchmarks.md", "compare-10m", compareTable(10_000_000));
if (stale.length > 0) {
  console.error(`out of date: ${stale.join(", ")}. Run \`bun run bench:charts\``);
  process.exit(1);
}
console.log(checkOnly ? "charts and tables are up to date" : "wrote charts and tables");
