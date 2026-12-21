// Generates accessible dual-theme SVG banners and benchmark comparison charts in `docs/`
// directly from `bench/results/latest.json` and `bench/results/shootout-200k.json`.
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const latest = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/latest.json"), "utf8"),
) as {
  date: string;
  docs: number;
  rawMB?: number;
  buildSec: number;
  diskMB: number;
  nativeQueries: Record<string, number>;
  transportP50Ms: Record<string, number>;
};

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

function makeBarChart(
  theme: "dark" | "light",
  title: string,
  subtitle: string,
  unit: string,
  rows: { label: string; value: number; note?: string; highlight?: boolean }[],
  footer: string,
): string {
  const p = PALETTES[theme];
  const maxVal = Math.max(...rows.map((r) => r.value), 0.001) * 1.12;
  const rowH = 30;
  const topY = 70;
  const height = topY + rows.length * rowH + 34;
  const labelW = 200;
  const trackX = labelW + 12;
  const trackW = 370;

  const bars = rows
    .map((r, i) => {
      const y = topY + i * rowH;
      const w = Math.max(4, (r.value / maxVal) * trackW);
      const fill = r.highlight ? p.accent : p.accent2;
      const weight = r.highlight ? "700" : "500";
      const valStr =
        r.value < 0.1 ? r.value.toFixed(4) : r.value < 10 ? r.value.toFixed(2) : r.value.toFixed(1);
      const suffix = r.note ? `  ${r.note}` : "";
      return `  <text x="${labelW}" y="${y + 15}" text-anchor="end" font-size="12" font-weight="${weight}" fill="${r.highlight ? p.text : p.muted}">${esc(r.label)}</text>
  <rect x="${trackX}" y="${y + 2}" width="${trackW}" height="17" rx="4" fill="${p.barBg}"/>
  <rect x="${trackX}" y="${y + 2}" width="${w.toFixed(1)}" height="17" rx="4" fill="${fill}"/>
  <text x="${trackX + trackW + 10}" y="${y + 15}" font-family="ui-monospace,SFMono-Regular,monospace" font-size="11.5" font-weight="${weight}" fill="${r.highlight ? p.accent : p.text}">${valStr} ${esc(unit)}${esc(suffix)}</text>`;
    })
    .join("\n");

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 ${height}" width="760" height="${height}" role="img" aria-labelledby="t d">
  <title id="t">${esc(title)}</title>
  <desc id="d">${esc(subtitle)}</desc>
  <rect width="760" height="${height}" rx="10" fill="${p.bg}" stroke="${p.border}"/>
  <text x="20" y="30" font-family="ui-sans-serif,system-ui,sans-serif" font-size="15" font-weight="700" fill="${p.text}">${esc(title)}</text>
  <text x="20" y="49" font-family="ui-sans-serif,system-ui,sans-serif" font-size="12" fill="${p.muted}">${esc(subtitle)}</text>
  <g font-family="ui-sans-serif,system-ui,sans-serif">
${bars}
  </g>
  <text x="20" y="${height - 12}" font-family="ui-sans-serif,system-ui,sans-serif" font-size="11" fill="${p.muted}">${esc(footer)}</text>
</svg>
`;
}

/** Four sorted bar charts in one image: what the README leads with. */
function makeScorecardSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const engines = shootout.engines.filter((e) => e.id !== "talonsearch_embedded");
  const mb = (v: number): string =>
    v >= 1000 ? `${(v / 1000).toFixed(2)} GB` : `${v.toFixed(0)} MB`;
  const ms = (v: number): string => {
    if (v < 0.1) {
      return `${(v * 1000).toFixed(1)} µs`;
    }
    return v < 10 ? `${v.toFixed(2)} ms` : `${v.toFixed(1)} ms`;
  };
  const panels: {
    title: string;
    note: string;
    value: (e: ShootoutEngine) => number;
    format: (v: number) => string;
    log?: boolean;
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
      note: "median, log scale",
      value: (e) => e.p50Ms["Q1_common"] ?? 0,
      format: ms,
      log: true,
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
      const min = Math.min(...values);
      const barX = x0 + 164;
      const barW = 168;
      const width = (v: number): number =>
        panel.log
          ? 6 + (Math.log(v / min) / Math.log(max / min)) * (barW - 6)
          : Math.max(3, (v / max) * barW);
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
      const fresh = live < 0.1 ? `${(live * 1000).toFixed(0)} µs` : `${live.toPrecision(2)} ms`;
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
      return v === best ? `**${v}**` : String(v);
    });
    return `| ${label} | ${cells.join(" | ")} |`;
  });
  return `| Query ↓ | ${head.join(" | ")} |
| --- |${" --: |".repeat(head.length)}
${rows.join("\n")}`;
}

function makeCompareLatencySvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const engines = shootout.engines;
  const cols: { key: string; label: string }[] = [
    { key: "Q1_common", label: "Common" },
    { key: "Q3_or", label: "Bool OR" },
    { key: "Q4_phrase", label: "Phrase" },
    { key: "Q7_acl", label: "ACL" },
    { key: "Q8_fuzzy", label: "Fuzzy" },
    { key: "Q10_freshness", label: "Live Sync" },
  ];

  const rowH = 30;
  const topY = 82;
  const height = topY + engines.length * rowH + 38;
  const nameX = 18;
  const colStartX = 212;
  const colW = 88;

  const headers = cols
    .map(
      (c, ci) =>
        `  <text x="${colStartX + ci * colW + colW / 2}" y="68" text-anchor="middle" font-size="11.5" font-weight="700" fill="${p.muted}">${esc(c.label)}</text>`,
    )
    .join("\n");

  const rowsSvg = engines
    .map((e, ri) => {
      const y = topY + ri * rowH;
      const rowBg = e.highlight
        ? `  <rect x="10" y="${y - 4}" width="740" height="${rowH - 2}" rx="5" fill="${p.panel}" stroke="${p.accent}" stroke-opacity="0.45"/>\n`
        : ri % 2 === 1
          ? `  <rect x="10" y="${y - 4}" width="740" height="${rowH - 2}" rx="4" fill="${p.panel}" opacity="0.55"/>\n`
          : "";
      const nameWeight = e.highlight ? "700" : "500";
      const nameFill = e.highlight ? p.text : p.muted;
      const cells = cols
        .map((c, ci) => {
          const val = e.p50Ms[c.key];
          const cx = colStartX + ci * colW + colW / 2;
          if (val === null || val === undefined) {
            return `  <text x="${cx}" y="${y + 15}" text-anchor="middle" font-family="ui-monospace,SFMono-Regular,monospace" font-size="11.5" font-weight="600" fill="${p.warn}">N/A</text>`;
          }
          const formatted =
            val < 0.1
              ? `${(val * 1000).toFixed(1)} µs`
              : val < 10
                ? `${val.toFixed(2)} ms`
                : `${val.toFixed(1)} ms`;
          const fill = e.highlight ? p.accent : val <= 1.0 ? p.text : p.muted;
          const weight = e.highlight ? "700" : "500";
          return `  <text x="${cx}" y="${y + 15}" text-anchor="middle" font-family="ui-monospace,SFMono-Regular,monospace" font-size="11.5" font-weight="${weight}" fill="${fill}">${formatted}</text>`;
        })
        .join("\n");
      return `${rowBg}  <text x="${nameX}" y="${y + 15}" font-size="12" font-weight="${nameWeight}" fill="${nameFill}">${esc(e.label)}</text>\n${cells}`;
    })
    .join("\n");

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 ${height}" width="760" height="${height}" role="img" aria-labelledby="t d">
  <title id="t">Head-to-Head Query Latency (200,000 docs, p50)</title>
  <desc id="d">Median query latency across 6 core workloads comparing TalonSearch against 11 competing search engines and PostgreSQL extensions.</desc>
  <rect width="760" height="${height}" rx="10" fill="${p.bg}" stroke="${p.border}"/>
  <text x="18" y="28" font-family="ui-sans-serif,system-ui,sans-serif" font-size="15" font-weight="700" fill="${p.text}">Head-to-Head Query Latency (200,000 docs, p50)</text>
  <text x="18" y="47" font-family="ui-sans-serif,system-ui,sans-serif" font-size="12" fill="${p.muted}">Same frozen 200k corpus · 3-round isolated medians · lower is better · N/A = unsupported or broken</text>
  <g font-family="ui-sans-serif,system-ui,sans-serif">
${headers}
${rowsSvg}
  </g>
  <text x="18" y="${height - 12}" font-family="ui-sans-serif,system-ui,sans-serif" font-size="11" fill="${p.muted}">Measured ${esc(shootout.date)} on ${shootout.corpus.docs.toLocaleString()} docs (${shootout.corpus.rawJsonlMB} MB JSONL) · source: bench/results/shootout-200k.json</text>
</svg>
`;
}

function fmtUs(us: number): string {
  return us < 1000 ? `${us.toFixed(1)} µs` : `${(us / 1000).toFixed(2)} ms`;
}

function makeScalingSvg(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const cols = [
    { label: "Build", x: 146 },
    { label: "Disk", x: 226 },
    { label: "Daemon RAM", x: 320 },
    { label: "Phrase", x: 422 },
    { label: "Bool OR", x: 510 },
    { label: "ACL", x: 598 },
    { label: "Live Sync", x: 694 },
  ];
  const rowH = 34;
  const topY = 82;
  const height = topY + scaling.tiers.length * rowH + 38;

  const headers = cols
    .map(
      (c) =>
        `  <text x="${c.x}" y="66" text-anchor="middle" font-size="11.5" font-weight="700" fill="${p.muted}">${esc(c.label)}</text>`,
    )
    .join("\n");

  const rows = scaling.tiers
    .map((t, ri) => {
      const y = topY + ri * rowH;
      const highlight = ri === scaling.tiers.length - 1;
      const bg = highlight
        ? `  <rect x="10" y="${y - 4}" width="740" height="${rowH - 4}" rx="5" fill="${p.panel}" stroke="${p.accent}" stroke-opacity="0.5"/>\n`
        : ri % 2 === 1
          ? `  <rect x="10" y="${y - 4}" width="740" height="${rowH - 4}" rx="4" fill="${p.panel}" opacity="0.55"/>\n`
          : "";
      const diskStr =
        t.diskMB >= 1024 ? `${(t.diskMB / 1024).toFixed(2)} GB` : `${t.diskMB.toFixed(0)} MB`;
      const vals = [
        `${t.buildSec.toFixed(2)} s`,
        diskStr,
        `${t.daemonRssMB.toFixed(0)} MB`,
        fmtUs(t.embeddedUs["Q4_phrase"] ?? 0),
        fmtUs(t.embeddedUs["Q3_or"] ?? 0),
        fmtUs(t.embeddedUs["Q7_acl"] ?? 0),
        fmtUs(t.embeddedUs["Q10_freshness"] ?? 0),
      ];
      const cells = vals
        .map(
          (v, ci) =>
            `  <text x="${cols[ci]!.x}" y="${y + 16}" text-anchor="middle" font-family="ui-monospace,SFMono-Regular,monospace" font-size="11.5" font-weight="${highlight ? "700" : "500"}" fill="${highlight ? p.accent : p.text}">${esc(v)}</text>`,
        )
        .join("\n");
      return `${bg}  <text x="20" y="${y + 16}" font-size="12.5" font-weight="${highlight ? "700" : "600"}" fill="${p.text}">${esc(t.label)}</text>\n${cells}`;
    })
    .join("\n");

  const tenM = scaling.tiers.find((t) => t.docs === 10_000_000) ?? scaling.tiers.at(-1)!;
  const tenMDisk =
    tenM.diskMB >= 1024 ? `${(tenM.diskMB / 1024).toFixed(2)} GB` : `${tenM.diskMB.toFixed(0)} MB`;

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 ${height}" width="760" height="${height}" role="img" aria-labelledby="t d">
  <title id="t">Multi-Million Document Scaling (200K to 10M docs)</title>
  <desc id="d">TalonSearch build time, disk footprint, steady daemon RAM, and embedded p50 query latencies scaling from 200,000 to 10,000,000 documents.</desc>
  <rect width="760" height="${height}" rx="10" fill="${p.bg}" stroke="${p.border}"/>
  <text x="20" y="28" font-family="ui-sans-serif,system-ui,sans-serif" font-size="15" font-weight="700" fill="${p.text}">Multi-Million Document Scaling (200K → 10M docs)</text>
  <text x="20" y="47" font-family="ui-sans-serif,system-ui,sans-serif" font-size="12" fill="${p.muted}">${scaling.threads}-thread bounded-wave builds (Protocol v2 corpus, ~666 B/doc) · 10M docs in ${tenM.buildSec.toFixed(1)} s, ${tenMDisk} disk, ${tenM.daemonRssMB.toFixed(0)} MB daemon RAM</text>
  <g font-family="ui-sans-serif,system-ui,sans-serif">
${headers}
${rows}
  </g>
  <text x="20" y="${height - 12}" font-family="ui-sans-serif,system-ui,sans-serif" font-size="11" fill="${p.muted}">Measured ${esc(scaling.date)} · source: bench/results/scaling-10m.json</text>
</svg>
`;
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

const selfFooter = `Measured ${latest.date} on ${latest.docs.toLocaleString()} Protocol v2 docs · lower is better · source: bench/results/latest.json`;

for (const theme of ["dark", "light"] as const) {
  emit(path.join(docsDir, `scorecard-${theme}.svg`), makeScorecardSvg(theme));
  emit(path.join(docsDir, `compare-latency-${theme}.svg`), makeCompareLatencySvg(theme));
  emit(path.join(docsDir, `scaling-${theme}.svg`), makeScalingSvg(theme));
  emit(
    path.join(docsDir, `speed-${theme}.svg`),
    makeBarChart(
      theme,
      "TalonSearch Transport Latency (p50, ms)",
      "Same index queried via zero-JSON embedded FFI, hybrid read_only_live (state.shm), and HTTP UDS",
      "ms",
      [
        {
          label: "Native FFI (embedded)",
          value: latest.transportP50Ms["native_embedded_ms"] ?? 0,
          highlight: true,
        },
        {
          label: "Hybrid read_only_live",
          value: latest.transportP50Ms["hybrid_live_reader_ms"] ?? 0,
          highlight: true,
        },
        { label: "Daemon HTTP (Unix sock)", value: latest.transportP50Ms["http_unix_ms"] ?? 0 },
      ],
      selfFooter,
    ),
  );
  emit(
    path.join(docsDir, `queries-${theme}.svg`),
    makeBarChart(
      theme,
      "TalonSearch Query Archetype Latency (Native FFI p50, ms)",
      "All 9 search archetypes on the deterministic synthetic benchmark corpus",
      "ms",
      [
        {
          label: "Rare term (subpoena)",
          value: latest.nativeQueries["rare_term_ms"] ?? 0,
          highlight: true,
        },
        {
          label: "Common keyword",
          value: latest.nativeQueries["keyword_common_ms"] ?? 0,
          highlight: true,
        },
        { label: "Fuzzy typo (~1)", value: latest.nativeQueries["fuzzy_typo_ms"] ?? 0 },
        { label: "English stemming", value: latest.nativeQueries["stemming_ms"] ?? 0 },
        { label: "Infix (*ueen*)", value: latest.nativeQueries["infix_admin_ms"] ?? 0 },
        { label: "Boolean OR + proximity", value: latest.nativeQueries["boolean_or_ms"] ?? 0 },
        { label: "ACL filtered (Roaring)", value: latest.nativeQueries["filtered_acl_ms"] ?? 0 },
        { label: "Exact phrase", value: latest.nativeQueries["phrase_ms"] ?? 0 },
        { label: "Phrase + snippet highlight", value: latest.nativeQueries["snippet_ms"] ?? 0 },
      ],
      selfFooter,
    ),
  );
}
emitTable("README.md", "engines", featureTable());
emitTable("docs/benchmarks.md", "latency", latencyTable());
if (stale.length > 0) {
  console.error(`out of date: ${stale.join(", ")}. Run \`bun run bench:charts\``);
  process.exit(1);
}
console.log(checkOnly ? "charts and tables are up to date" : "wrote charts and tables");
