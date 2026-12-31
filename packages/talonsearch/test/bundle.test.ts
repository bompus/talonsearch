import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TalonNativeIndex } from "../src/native.ts";

describe("TalonNativeIndex.writeBundle with fromConfig", () => {
  let tmpDir: string;

  beforeAll(() => {
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "talon-bundle-cfg-"));
  });

  afterAll(() => {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });

  test("refuses bundle export when config marks a field private or changes fields without rebuilding", () => {
    const dir = path.join(tmpDir, "notes_cfg");
    fs.mkdirSync(dir, { recursive: true });
    const config = path.join(dir, "talonsearch.json");

    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          docs: { fields: { title: "title", notes: "text", body: "text html" } },
        },
      }),
    );

    {
      using writer = TalonNativeIndex.fromConfig<{
        id: number;
        title: string;
        notes: string;
        body: string;
      }>("docs", { config });
      writer.upsert({
        id: 1,
        title: "Public title",
        notes: "sensitive draft note",
        body: "<p>hello</p>",
      });
      writer.compact(1);
    }

    // Unchanged public config exports cleanly via readOnly fromConfig handle.
    const validBundle = path.join(dir, "valid.tsb");
    {
      using reader = TalonNativeIndex.fromConfig("docs", { config, readOnly: true });
      const stats = reader.writeBundle(validBundle);
      expect(stats.documents).toBe(1);
      expect(stats.bytes).toBeGreaterThan(0);
      expect(fs.existsSync(validBundle)).toBe(true);
    }

    // Marking `notes` as `private` in config without rebuilding must refuse writeBundle and create no file.
    for (const privateSpec of ["private", "private html", { is: "private" }]) {
      fs.writeFileSync(
        config,
        JSON.stringify({
          data_dir: "embedded",
          indexes: {
            docs: { fields: { title: "title", notes: privateSpec, body: "text html" } },
          },
        }),
      );
      const blockedBundle = path.join(dir, "blocked-private.tsb");
      using reader = TalonNativeIndex.fromConfig("docs", { config, readOnly: true });
      expect(() => reader.writeBundle(blockedBundle)).toThrow(/private/);
      expect(fs.existsSync(blockedBundle)).toBe(false);
    }

    // Changing a field role or removing a field in config without rebuilding must also refuse writeBundle.
    for (const driftedFields of [
      { title: "title", notes: "keep", body: "text html" },
      { title: "title", body: "text html" },
    ]) {
      fs.writeFileSync(
        config,
        JSON.stringify({
          data_dir: "embedded",
          indexes: {
            docs: { fields: driftedFields },
          },
        }),
      );
      const driftBundle = path.join(dir, "blocked-drift.tsb");
      using reader = TalonNativeIndex.fromConfig("docs", { config, readOnly: true });
      expect(() => reader.writeBundle(driftBundle)).toThrow(/fields/);
      expect(fs.existsSync(driftBundle)).toBe(false);
    }

    // Default plain schema (no `fields` key) also exports cleanly via readOnly fromConfig.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: { plain: {} },
      }),
    );
    {
      using writer = TalonNativeIndex.fromConfig("plain", { config });
      writer.upsert({ id: 1, title: "Plain doc", body: "Default schema" });
    }
    const plainBundle = path.join(dir, "plain.tsb");
    {
      using reader = TalonNativeIndex.fromConfig("plain", { config, readOnly: true });
      expect(reader.writeBundle(plainBundle).documents).toBe(1);
      expect(fs.existsSync(plainBundle)).toBe(true);
    }
  });
});
