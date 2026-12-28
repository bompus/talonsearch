// Colors, font and escaping that the generated charts share.
export interface Palette {
  bg: string;
  panel: string;
  border: string;
  text: string;
  muted: string;
  accent: string;
  /** Bars and lines of the other engines. */
  others: string;
  accent2: string;
  warn: string;
  barBg: string;
  grid: string;
}

export const PALETTES: Record<"dark" | "light", Palette> = {
  dark: {
    bg: "#0d1117",
    panel: "#161b22",
    border: "#30363d",
    text: "#e6edf3",
    muted: "#9198a1",
    accent: "#2dd4bf",
    others: "#6e7681",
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
    accent: "#0f766e",
    others: "#6e7681",
    accent2: "#0969da",
    warn: "#bc4c00",
    barBg: "#eaeef2",
    grid: "#d8dee4",
  },
};

export function esc(s: string): string {
  return s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

export const FONT = "ui-sans-serif,system-ui,-apple-system,Segoe UI,sans-serif";
