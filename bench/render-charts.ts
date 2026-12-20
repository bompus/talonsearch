// Generates accessible dual-theme SVG charts (`docs/*-{dark,light}.svg`) and vector banners
// (`docs/assets/banner-{dark,light}.svg`) from `bench/results/latest.json`.
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "..");
const latest = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, "bench/results/latest.json"), "utf8"),
) as {
  date: string;
  docs: number;
  buildSec: number;
  diskMB: number;
  nativeQueries: Record<string, number>;
  transportP50Ms: Record<string, number>;
};

interface Palette {
  bg: string;
  panel: string;
  border: string;
  text: string;
  muted: string;
  accent: string;
  accent2: string;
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
    barBg: "#eaeef2",
    grid: "#d8dee4",
  },
};

function esc(s: string): string {
  return s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function makeBanner(theme: "dark" | "light"): string {
  const p = PALETTES[theme];
  const kwUs = (latest.transportP50Ms["native_embedded_ms"] ?? 0) * 1000;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 880 180" width="880" height="180" role="img" aria-labelledby="t d">
  <title id="t">TalonSearch — Sub-millisecond Rust Search Engine</title>
  <desc id="d">TalonSearch banner highlighting SIMD-BP128 postings, Zstd dictionary compression, front-coded dictionaries, and live WAL/SHM sync.</desc>
  <rect width="880" height="180" rx="14" fill="${p.panel}" stroke="${p.border}"/>
  <g transform="translate(44,44)">
    <polygon points="0,46 28,6 56,46 28,34" fill="${p.accent}"/>
    <polygon points="10,74 28,44 46,74 28,64" fill="${p.accent2}"/>
  </g>
  <text x="124" y="84" font-family="ui-sans-serif,system-ui,-apple-system,sans-serif" font-size="38" font-weight="800" fill="${p.text}">TalonSearch</text>
  <text x="126" y="114" font-family="ui-sans-serif,system-ui,-apple-system,sans-serif" font-size="16" fill="${p.muted}">SIMD-BP128 · Zstd Dictionaries · Front-Coded Dict · Hybrid Live WAL/SHM · PostgreSQL CDC</text>
  <g font-family="ui-monospace,SFMono-Regular,monospace" font-size="12.5" font-weight="600">
    <rect x="126" y="130" width="168" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="210" y="147" text-anchor="middle" fill="${p.accent}">${kwUs.toFixed(1)} µs embedded p50</text>
    <rect x="306" y="130" width="176" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="394" y="147" text-anchor="middle" fill="${p.accent2}">${latest.buildSec.toFixed(2)} s build (${(latest.docs / 1000).toFixed(0)}k docs)</text>
    <rect x="494" y="130" width="146" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="567" y="147" text-anchor="middle" fill="${p.text}">${latest.diskMB.toFixed(2)} MB on disk</text>
    <rect x="652" y="130" width="168" height="26" rx="6" fill="${p.bg}" stroke="${p.border}"/>
    <text x="736" y="147" text-anchor="middle" fill="${p.muted}">0 runtime npm deps</text>
  </g>
</svg>
`;
}

function makeBarChart(
  theme: "dark" | "light",
  title: string,
  subtitle: string,
  unit: string,
  rows: { label: string; value: number; highlight?: boolean }[],
): string {
  const p = PALETTES[theme];
  const maxVal = Math.max(...rows.map((r) => r.value), 0.001) * 1.15;
  const rowH = 32;
  const topY = 72;
  const height = topY + rows.length * rowH + 34;
  const labelW = 190;
  const trackX = labelW + 12;
  const trackW = 420;

  const bars = rows
    .map((r, i) => {
      const y = topY + i * rowH;
      const w = Math.max(4, (r.value / maxVal) * trackW);
      const fill = r.highlight ? p.accent : p.accent2;
      const weight = r.highlight ? "700" : "500";
      return `  <text x="${labelW}" y="${y + 15}" text-anchor="end" font-size="12.5" font-weight="${weight}" fill="${r.highlight ? p.text : p.muted}">${esc(r.label)}</text>
  <rect x="${trackX}" y="${y + 2}" width="${trackW}" height="18" rx="4" fill="${p.barBg}"/>
  <rect x="${trackX}" y="${y + 2}" width="${w.toFixed(1)}" height="18" rx="4" fill="${fill}"/>
  <text x="${trackX + trackW + 12}" y="${y + 15}" font-family="ui-monospace,SFMono-Regular,monospace" font-size="12" font-weight="${weight}" fill="${r.highlight ? p.accent : p.text}">${r.value.toFixed(r.value < 0.1 ? 4 : 3)} ${esc(unit)}</text>`;
    })
    .join("\n");

  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 740 ${height}" width="740" height="${height}" role="img" aria-labelledby="t d">
  <title id="t">${esc(title)}</title>
  <desc id="d">${esc(subtitle)}</desc>
  <rect width="740" height="${height}" rx="10" fill="${p.bg}" stroke="${p.border}"/>
  <text x="20" y="30" font-family="ui-sans-serif,system-ui,sans-serif" font-size="15" font-weight="700" fill="${p.text}">${esc(title)}</text>
  <text x="20" y="50" font-family="ui-sans-serif,system-ui,sans-serif" font-size="12" fill="${p.muted}">${esc(subtitle)}</text>
  <g font-family="ui-sans-serif,system-ui,sans-serif">
${bars}
  </g>
  <text x="20" y="${height - 12}" font-family="ui-sans-serif,system-ui,sans-serif" font-size="11" fill="${p.muted}">Measured ${esc(latest.date)} on ${latest.docs.toLocaleString()} docs · lower is better · source: bench/results/latest.json</text>
</svg>
`;
}

const docsDir = path.join(REPO_ROOT, "docs");
const assetsDir = path.join(docsDir, "assets");
fs.mkdirSync(assetsDir, { recursive: true });

for (const theme of ["dark", "light"] as const) {
  fs.writeFileSync(path.join(assetsDir, `banner-${theme}.svg`), makeBanner(theme));
  fs.writeFileSync(
    path.join(docsDir, `speed-${theme}.svg`),
    makeBarChart(
      theme,
      "TalonSearch Transport Latency (p50, ms)",
      "Same index queried via embedded FFI, hybrid read_only_live (state.shm), IPC UDS, and HTTP UDS",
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
        { label: "Daemon IPC (Unix sock)", value: latest.transportP50Ms["ipc_unix_ms"] ?? 0 },
        { label: "Daemon HTTP (Unix sock)", value: latest.transportP50Ms["http_unix_ms"] ?? 0 },
      ],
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
    ),
  );
}
console.log("Generated dual-theme SVG banners and charts in docs/");
