// Generates accessible dual-theme SVG banners and benchmark comparison charts in `docs/`
// and the comparison tables, from `bench/results/shootout-200k.json` and `scaling-10m.json`.
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
interface ShootoutEngine {
  id: string;
  label: string;
  version: string;
  license: string;
  highlight?: boolean;
  caps: number;
  buildSec: number;
  indexDiskMB: number;
  steadyRssMB: number;
  p50Ms: Record<string, number | null>;
}

const shootout = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/shootout-200k.json"), "utf8"),
) as {
  date: string;
  corpus: { docs: number; rawJsonlMB: number };
  engines: ShootoutEngine[];
};

/** Milliseconds as people read them: two decimals, and never a rounded zero. */
function ms(v: number): string {
  return v < 0.005 ? "under 0.01 ms" : `${v.toFixed(2)} ms`;
}
/** The same for a table cell whose header gives the unit. */
function msCell(v: number): string {
  return v < 0.005 ? "<0.01" : v.toFixed(2);
}

const isOurs = (e: ShootoutEngine): boolean => e.id.startsWith("talonsearch_");

/** Order for anything covering several measurements: ours first, then alphabetical. */
function compareEngines(a: ShootoutEngine, b: ShootoutEngine): number {
  if (isOurs(a) || isOurs(b)) {
    return Number(isOurs(b)) - Number(isOurs(a));
  }
  return a.label.localeCompare(b.label, "en", { ignorePunctuation: true, numeric: true });
}
shootout.engines.sort(compareEngines);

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

interface Palette {
  bg: string;
  panel: string;
  border: string;
  text: string;
  muted: string;
  accent: string;
  accent2: string;
  warn: string;
  barBg: string;
  grid: string;
}

const PALETTES: Record<"dark" | "light", Palette> = {
  dark: {
    bg: "#0d1117",
    panel: "#161b22",
    border: "#30363d",
    text: "#e6edf3",
    muted: "#9198a1",
    accent: "#3fb950",
    accent2: "#58a6ff",
    warn: "#f0883e",
    barBg: "#21262d",
    grid: "#30363d",
  },
  light: {
    bg: "#ffffff",
    panel: "#f6f8fa",
    border: "#d0d7de",
    text: "#1f2328",
    muted: "#59636e",
    accent: "#1a7f37",
    accent2: "#0969da",
    warn: "#bc4c00",
    barBg: "#eaeef2",
    grid: "#d8dee4",
  },
};

function esc(s: string): string {
  return s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

/** Four sorted bar charts in one image: what the README leads with. */
function makeScorecardSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const engines = shootout.engines.filter((e) => e.id !== "talonsearch_embedded");
  const mb = (v: number): string =>
    v >= 1000 ? `${(v / 1000).toFixed(2)} GB` : `${v.toFixed(0)} MB`;
  const panels: {
    title: string;
    note: string;
    value: (e: ShootoutEngine) => number;
    format: (v: number) => string;
  }[] = [
    {
      title: "Index size on disk",
      note: `from ${shootout.corpus.rawJsonlMB.toFixed(0)} MB of JSON, stored text included`,
      value: (e) => e.indexDiskMB,
      format: mb,
    },
    {
      title: "Server memory",
      note: "resident, after every query has run",
      value: (e) => e.steadyRssMB,
      format: mb,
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
  const W = 960;
  const panelW = 455;
  const rowH = 21;
  const panelH = 74 + engines.length * rowH + 14;
  const H = 72 + 2 * panelH + 16 + 40;
  const body = panels
    .map((panel, pi) => {
      const x0 = 16 + (pi % 2) * (panelW + 18);
      const y0 = 72 + Math.floor(pi / 2) * (panelH + 16);
      const sorted = engines.toSorted((a, b) => panel.value(a) - panel.value(b));
      const values = sorted.map(panel.value);
      const ours = panel.value(engines.find(isOurs)!);
      const max = Math.max(...values);
      const barX = x0 + 164;
      const barW = 168;
      const width = (v: number): number => Math.max(3, (v / max) * barW);
      const rows = sorted
        .map((e, i) => {
          const v = panel.value(e);
          const y = y0 + 62 + i * rowH;
          const mine = isOurs(e);
          const times = v / ours;
          const factor = times < 10 ? times.toFixed(1) : Math.round(times).toLocaleString("en-US");
          return `  <text x="${barX - 8}" y="${y + 12}" text-anchor="end" font-size="12" font-weight="${mine ? 700 : 400}" fill="${mine ? p.text : p.muted}">${esc(mine ? "TalonSearch" : e.label)}</text>
  <rect x="${barX}" y="${y + 2}" width="${width(v).toFixed(1)}" height="13" rx="3" fill="${mine ? p.accent : p.accent2}" fill-opacity="${mine ? 1 : 0.55}"/>
  <text x="${(barX + width(v) + 6).toFixed(1)}" y="${y + 12.5}" font-size="11.5" font-weight="${mine ? 700 : 500}" fill="${mine ? p.accent : p.text}">${panel.format(v)}</text>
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
  <title id="t">TalonSearch against 11 search engines on the same 200,000 documents</title>
  <desc id="d">Four bar charts, each sorted best to worst: index size on disk, server memory, build time and common-word search latency. TalonSearch is first in all four.</desc>
  <rect width="${W}" height="${H}" rx="12" fill="${p.bg}"/>
  <g font-family="ui-sans-serif,system-ui,-apple-system,Segoe UI,sans-serif">
  <text x="16" y="32" font-size="19" font-weight="700" fill="${p.text}">Same ${shootout.corpus.docs.toLocaleString("en-US")} documents, 12 engines</text>
  <text x="16" y="53" font-size="12.5" fill="${p.muted}">Each chart is sorted best to worst. Lower is better. × compares with TalonSearch.</text>
${body}
  <text x="16" y="${H - 14}" font-size="11" fill="${p.muted}">Medians of 3 isolated runs, measured ${esc(shootout.date)}. TalonSearch runs as a server over a Unix socket; SQLite FTS5 runs in process.</text>
  </g>
</svg>
`;
}

/** What each engine could not do, or did poorly, in the ten test queries. */
const GAPS: Record<string, string> = {
  pg_search: "Ties can change order between runs",
  pg_textsearch: "No phrases; slow typo matching",
  manticore_rt: "Typo matching needs its Buddy helper",
  meilisearch: "No substring search",
  sphinx: "No typo matching; live updates need a second index type",
  sqlite_fts5: "No typo matching; filters run after the search",
  pg_native: "Slow typo matching; ties can change order between runs",
  typesense: "No phrases with word forms",
  pgroonga: "No typo matching",
};

function featureTable(): string {
  const rows = shootout.engines
    .filter((e) => e.id !== "talonsearch_embedded")
    .map((e) => {
      const live = e.p50Ms["Q10_freshness"] ?? 0;
      const fresh = ms(live);
      const gaps = GAPS[e.id] ?? "None";
      const cells = [isOurs(e) ? "TalonSearch" : e.label, e.license, `${e.caps}/10`, gaps, fresh];
      return `| ${cells.map((c) => (isOurs(e) ? `**${c}**` : c)).join(" | ")} |`;
    });
  return `| Engine | License | Query types | Gaps | Finds a new document in |
| --- | --- | :-: | --- | --: |
${rows.join("\n")}`;
}

function latencyTable(): string {
  const queries: [string, string][] = [
    ["Q1_common", "**Q1** Common (`overtime`)"],
    ["Q2_stem", "**Q2** Stem (`nurses`, 41,807 hits)"],
    ["Q3_or", "**Q3** Boolean OR (`family \\| leave`)"],
    ["Q4_phrase", '**Q4** Phrase (`"paid family leave"`)'],
    ["Q5_infix", "**Q5** Infix (`*ueen*`, 488 hits)"],
    ["Q6_rare", "**Q6** Rare (`subpoena`, 393 hits)"],
    ["Q7_acl", "**Q7** ACL (`handbook` + 3 filters)"],
    ["Q8_fuzzy", "**Q8** Fuzzy (`reimbursment~1`)"],
    ["Q9_snippet", '**Q9** Snippet (`"registered nurse"`)'],
    ["Q10_freshness", "**Q10** Live freshness (write + query)"],
  ];
  const head = shootout.engines.map((e) => {
    if (!isOurs(e)) {
      return e.label;
    }
    return `**TalonSearch (${e.id === "talonsearch_daemon" ? "server" : "in process"})**`;
  });
  const rows = queries.map(([key, label]) => {
    const vals = shootout.engines.map((e) => e.p50Ms[key] ?? null);
    const best = Math.min(...vals.filter((v) => v !== null));
    const cells = vals.map((v) => {
      if (v === null) {
        return "N/A";
      }
      return v === best ? `**${msCell(v)}**` : msCell(v);
    });
    return `| ${label} | ${cells.join(" | ")} |`;
  });
  return `| Query (ms, ↓) | ${head.join(" | ")} |
| --- |${" --: |".repeat(head.length)}
${rows.join("\n")}`;
}

function buildTable(): string {
  const rows = shootout.engines
    .filter((e) => e.id !== "talonsearch_embedded")
    .toSorted((a, b) => Number(isOurs(b)) - Number(isOurs(a)) || a.buildSec - b.buildSec)
    .map((e) => {
      const cells = [
        isOurs(e) ? "TalonSearch" : e.label,
        e.version,
        e.license,
        `${e.caps}/10`,
        e.buildSec.toFixed(2),
        e.indexDiskMB.toFixed(2),
        e.steadyRssMB.toFixed(1),
      ];
      return `| ${cells.map((c) => (isOurs(e) ? `**${c}**` : c)).join(" | ")} |`;
    });
  return `| Engine | Version | License | Query types | Build (s) ↓ | Index on disk (MB) ↓ | Server memory (MB) ↓ |
| --- | --- | --- | :-: | --: | --: | --: |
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
    ["Server memory (MB)", (t) => t.daemonRssMB.toFixed(1)],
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

for (const theme of ["dark", "light"] as const) {
  emit(path.join(docsDir, `scorecard-${theme}.svg`), makeScorecardSvg(theme));
}
emitTable("docs/benchmarks.md", "engines", featureTable());
emitTable("docs/benchmarks.md", "build", buildTable());
emitTable("docs/benchmarks.md", "latency", latencyTable());
emitTable("docs/benchmarks.md", "scaling", scalingTable());
if (stale.length > 0) {
  console.error(`out of date: ${stale.join(", ")}. Run \`bun run bench:charts\``);
  process.exit(1);
}
console.log(checkOnly ? "charts and tables are up to date" : "wrote charts and tables");
