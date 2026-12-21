import { describe, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { generateBanners } from "../../../scripts/make-banners.mjs";

const rootDir = fileURLToPath(new URL("../../..", import.meta.url));
const docsDir = join(rootDir, "docs");
const assetsDir = join(docsDir, "assets");

function readPngDimensions(path: string): { width: number; height: number } {
  const buf = readFileSync(path);
  expect(buf.subarray(0, 8).toString("hex")).toBe("89504e470d0a1a0a");
  return {
    width: buf.readUInt32BE(16),
    height: buf.readUInt32BE(20),
  };
}

describe("visual assets and README brand alignment", () => {
  test("committed SVG banners match scripts/make-banners.mjs output and dimensions", () => {
    const dir = mkdtempSync(join(tmpdir(), "talonsearch-banners-"));
    try {
      const generated = generateBanners({ outDir: dir, renderPng: false });
      expect(generated).toEqual(["banner-dark.svg", "banner-light.svg", "social-preview.svg"]);
      for (const file of generated) {
        const committed = readFileSync(join(assetsDir, file), "utf8");
        const fresh = readFileSync(join(dir, file), "utf8");
        expect(committed).toBe(fresh);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }

    for (const file of ["banner-dark.svg", "banner-light.svg"]) {
      const svg = readFileSync(join(assetsDir, file), "utf8");
      expect(svg).toContain('width="1280" height="320" viewBox="0 0 1280 320"');
      expect(svg).not.toMatch(/MIT Licensed/i);
    }

    const socialSvg = readFileSync(join(assetsDir, "social-preview.svg"), "utf8");
    expect(socialSvg).toContain('width="1280" height="640" viewBox="0 0 1280 640"');
    expect(socialSvg).toContain("github.com/bompus/talonsearch");

    const pngDims = readPngDimensions(join(assetsDir, "social-preview.png"));
    expect(pngDims).toEqual({ width: 1280, height: 640 });
  });

  test("every SVG asset has role='img', aria-labelledby, and non-empty title/desc", () => {
    const bannerSvgs = readdirSync(assetsDir)
      .filter((f) => f.endsWith(".svg"))
      .map((f) => join(assetsDir, f));
    const chartSvgs = readdirSync(docsDir)
      .filter((f) => f.endsWith(".svg"))
      .map((f) => join(docsDir, f));

    expect(bannerSvgs.length).toBeGreaterThanOrEqual(3);
    expect(chartSvgs.length).toBeGreaterThanOrEqual(2);

    const seenBannerIds = new Set<string>();
    for (const file of [...bannerSvgs, ...chartSvgs]) {
      const svg = readFileSync(file, "utf8");
      expect(svg).toMatch(/\brole="img"/);
      const labelledBy = /\baria-labelledby="([^"]+)"/.exec(svg);
      expect(labelledBy?.[1]).toBeTruthy();
      const [titleId, descId] = (labelledBy?.[1] ?? "").trim().split(/\s+/);
      expect(titleId).toBeTruthy();
      expect(descId).toBeTruthy();
      if (bannerSvgs.includes(file)) {
        expect(seenBannerIds.has(titleId!)).toBe(false);
        expect(seenBannerIds.has(descId!)).toBe(false);
        seenBannerIds.add(titleId!);
        seenBannerIds.add(descId!);
      }
      expect(svg).toMatch(new RegExp(`<title id="${titleId}">[^<]+</title>`));
      const descMatch = new RegExp(`<desc id="${descId}">([^<]+)</desc>`).exec(svg);
      expect(descMatch?.[1]).toBeTruthy();
      expect(descMatch?.[1]).not.toMatch(/\bNaN\b/);
    }
  });

  test("README uses cache-busted dual-theme SVGs, badgen MIT badge, and brand sections", () => {
    const readme = readFileSync(join(rootDir, "README.md"), "utf8");
    expect(readme).toMatch(/srcset="docs\/assets\/banner-dark\.svg\?v=\d+"/);
    expect(readme).toMatch(/src="docs\/assets\/banner-light\.svg\?v=\d+"/);
    expect(readme).toContain('width="100%"');
    expect(readme).toContain("https://badgen.net/badge/license/MIT/blue");
    expect(readme).not.toContain("img.shields.io");
    expect(readme).toContain("## Sponsoring");
    expect(readme).toContain("## Security");
    expect(readme).toContain("## License");
    expect(readme).not.toMatch(/^---$/m);
  });
});
