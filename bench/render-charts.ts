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

function makeBanner(theme: "dark" | "light"): string {
  const p = PALETTES[theme];

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 880 180" width="880" height="180" role="img" aria-labelledby="t d">
  <title id="t">TalonSearch — Full-text search in Rust. Embedded, HTTP, and live PostgreSQL CDC.</title>
  <desc id="d">TalonSearch banner highlighting Rust core with zero-dependency TypeScript client, embedded and HTTP transports, PostgreSQL CDC, and MIT license.</desc>
  <rect width="880" height="180" rx="14" fill="${p.panel}" stroke="${p.border}"/>
  <g transform="translate(44,44)">
    <polygon points="0,46 28,6 56,46 28,34" fill="${p.accent}"/>
    <polygon points="10,74 28,44 46,74 28,64" fill="${p.accent2}"/>
  </g>
  <text x="124" y="82" font-family="ui-sans-serif,system-ui,-apple-system,sans-serif" font-size="38" font-weight="800" fill="${p.text}">TalonSearch</text>
  <text x="126" y="112" font-family="ui-sans-serif,system-ui,-apple-system,sans-serif" font-size="17" font-weight="500" fill="${p.muted}">Full-text search in Rust. Embedded, HTTP, and live from Postgres.</text>
  <g font-family="ui-monospace,SFMono-Regular,monospace" font-size="12.5" font-weight="600">
    <rect x="126" y="130" width="176" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="214" y="147" text-anchor="middle" fill="${p.accent}">Rust + Zero-Dep TS</text>
    <rect x="312" y="130" width="194" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="409" y="147" text-anchor="middle" fill="${p.accent2}">Embedded · UDS · HTTP</text>
    <rect x="516" y="130" width="152" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="592" y="147" text-anchor="middle" fill="${p.text}">PostgreSQL CDC</text>
    <rect x="678" y="130" width="132" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="744" y="147" text-anchor="middle" fill="${p.muted}">MIT Licensed</text>
  </g>
</svg>
`;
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

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 ${height}" width="760" height="${height}" role="img" aria-labelledby="t d">
  <title id="t">Multi-Million Document Scaling (200K to 10M docs)</title>
  <desc id="d">TalonSearch build time, disk footprint, steady daemon RAM, and embedded p50 query latencies scaling from 200,000 to 10,000,000 documents.</desc>
  <rect width="760" height="${height}" rx="10" fill="${p.bg}" stroke="${p.border}"/>
  <text x="20" y="28" font-family="ui-sans-serif,system-ui,sans-serif" font-size="15" font-weight="700" fill="${p.text}">Multi-Million Document Scaling (200K → 10M docs)</text>
  <text x="20" y="47" font-family="ui-sans-serif,system-ui,sans-serif" font-size="12" fill="${p.muted}">12-thread bounded-wave builds (~650 B/doc Zipfian JSONL) · 10M docs in 31.2 s, 1.91 GB disk, 491 MB daemon RAM</text>
  <g font-family="ui-sans-serif,system-ui,sans-serif">
${headers}
${rows}
  </g>
  <text x="20" y="${height - 12}" font-family="ui-sans-serif,system-ui,sans-serif" font-size="11" fill="${p.muted}">Measured ${esc(scaling.date)} · source: bench/results/scaling-10m.json</text>
</svg>
`;
}

const docsDir = path.join(REPO_ROOT, "docs");
const assetsDir = path.join(docsDir, "assets");
fs.mkdirSync(assetsDir, { recursive: true });

// Deduplicate TalonSearch in disk/build comparisons (show Daemon row for single clean bar vs competitors)
const talonDaemon = shootout.engines.find((e) => e.id === "talonsearch_daemon");
const talonDiskMB = talonDaemon?.indexDiskMB ?? 34.55;
const talonBuildSec = talonDaemon?.buildSec ?? 0.487;

const diskEngines = shootout.engines
  .filter((e) => e.id !== "talonsearch_embedded")
  .map((e) => ({
    label: e.id === "talonsearch_daemon" ? "TalonSearch 0.1.0" : e.label,
    value: e.indexDiskMB,
    highlight: e.highlight,
    note: e.highlight ? "(#1 smallest)" : `(${(e.indexDiskMB / talonDiskMB).toFixed(1)}×)`,
  }))
  .sort((a, b) => a.value - b.value);

const buildEngines = shootout.engines
  .filter((e) => e.id !== "talonsearch_embedded")
  .map((e) => ({
    label: e.id === "talonsearch_daemon" ? "TalonSearch 0.1.0" : e.label,
    value: e.buildSec,
    highlight: e.highlight,
    note: e.highlight ? "(#1 fastest)" : `(${(e.buildSec / talonBuildSec).toFixed(1)}×)`,
  }))
  .sort((a, b) => a.value - b.value);

const shootoutFooter = `Measured ${shootout.date} on ${shootout.corpus.docs.toLocaleString()} docs (${shootout.corpus.rawJsonlMB} MB JSONL) · lower is better · source: bench/results/shootout-200k.json`;
const selfFooter = `Measured ${latest.date} on ${latest.docs.toLocaleString()} synthetic Zipfian docs · lower is better · source: bench/results/latest.json`;

for (const theme of ["dark", "light"] as const) {
  fs.writeFileSync(path.join(assetsDir, `banner-${theme}.svg`), makeBanner(theme));
  fs.writeFileSync(
    path.join(docsDir, `compare-disk-${theme}.svg`),
    makeBarChart(
      theme,
      "Index Size on Disk vs Competitors (200,000 docs, MB)",
      "Smaller index fits in OS page cache and cuts steady RAM",
      "MB",
      diskEngines,
      shootoutFooter,
    ),
  );
  fs.writeFileSync(
    path.join(docsDir, `compare-build-${theme}.svg`),
    makeBarChart(
      theme,
      "Full Index Build Time vs Competitors (200,000 docs, s)",
      "End-to-end load + index build time on the same 127.17 MB JSONL corpus",
      "s",
      buildEngines,
      shootoutFooter,
    ),
  );
  fs.writeFileSync(
    path.join(docsDir, `compare-latency-${theme}.svg`),
    makeCompareLatencySvg(theme),
  );
  fs.writeFileSync(path.join(docsDir, `scaling-${theme}.svg`), makeScalingSvg(theme));
  fs.writeFileSync(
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
  fs.writeFileSync(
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
console.log("Generated dual-theme SVG banners and comparison charts in docs/");
