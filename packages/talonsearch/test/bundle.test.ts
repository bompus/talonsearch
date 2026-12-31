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

  test("reloads config on writeBundle for long-lived writer and reader handles and fails closed", () => {
    const dir = path.join(tmpDir, "long_lived_cfg");
    fs.mkdirSync(dir, { recursive: true });
    const config = path.join(dir, "talonsearch.json");

    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          docs: { fields: { title: "title", notes: "text" } },
        },
      }),
    );

    using writer = TalonNativeIndex.fromConfig<{ id: number; title: string; notes: string }>(
      "docs",
      { config },
    );
    writer.upsert({ id: 1, title: "Public", notes: "later marked private" });
    using reader = TalonNativeIndex.fromConfig("docs", { config, readOnly: true });

    // Mutate config on disk while BOTH writer and reader handles remain open.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          docs: { fields: { title: "title", notes: "private" } },
        },
      }),
    );

    const writerOut = path.join(dir, "writer-blocked.tsb");
    const readerOut = path.join(dir, "reader-blocked.tsb");
    expect(() => writer.writeBundle(writerOut)).toThrow(/private/);
    expect(() => reader.writeBundle(readerOut)).toThrow(/private/);
    expect(fs.existsSync(writerOut)).toBe(false);
    expect(fs.existsSync(readerOut)).toBe(false);

    // Moving data_dir in config while handles stay open must also fail closed.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "other-data-dir",
        indexes: {
          docs: { fields: { title: "title", notes: "text" } },
        },
      }),
    );
    const movedOut = path.join(dir, "moved-blocked.tsb");
    expect(() => writer.writeBundle(movedOut)).toThrow(/directory changed/);
    expect(() => reader.writeBundle(movedOut)).toThrow(/directory changed/);
    expect(fs.existsSync(movedOut)).toBe(false);

    // Removing the index entry or deleting config must also fail closed.
    fs.writeFileSync(config, JSON.stringify({ data_dir: "embedded", indexes: {} }));
    const removedOut = path.join(dir, "removed-blocked.tsb");
    expect(() => writer.writeBundle(removedOut)).toThrow(/no index "docs"/);
    expect(fs.existsSync(removedOut)).toBe(false);

    fs.rmSync(config);
    const missingCfgOut = path.join(dir, "missing-cfg-blocked.tsb");
    expect(() => reader.writeBundle(missingCfgOut)).toThrow();
    expect(fs.existsSync(missingCfgOut)).toBe(false);
  });

  test("enforces FieldList::eq group/disk ordering and supports empty fields: {}", () => {
    const dir = path.join(tmpDir, "field_order_cfg");
    fs.mkdirSync(dir, { recursive: true });
    const config = path.join(dir, "talonsearch.json");

    // 1. Empty `fields: {}` matches Rust's implicit `{ id: "id" }` and exports cleanly.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: { minimal: { fields: {} } },
      }),
    );
    {
      using writer = TalonNativeIndex.fromConfig("minimal", { config });
      writer.upsert({ id: 1 } as never);
      const minimalOut = path.join(dir, "minimal.tsb");
      expect(writer.writeBundle(minimalOut).documents).toBe(1);
      expect(fs.existsSync(minimalOut)).toBe(true);
    }

    // 2. Build an index with multiple searchable-group fields and multiple filter/numeric fields.
    const baseFields = {
      title: "title",
      summary: "text",
      body: "text",
      category: "filter",
      tag: "filter",
      color: "filter",
      price: "number",
      created: "date",
    };
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: { catalog: { fields: baseFields } },
      }),
    );
    using writer = TalonNativeIndex.fromConfig("catalog", { config });
    writer.upsert({
      id: 1,
      title: "Lamp",
      summary: "Desk lamp",
      body: "Warm LED",
      category: "lighting",
      tag: "desk",
      color: "brass",
      price: 49,
      created: 1_700_000_000,
    } as never);
    using reader = TalonNativeIndex.fromConfig("catalog", { config, readOnly: true });

    // Reordering fields within a searchable group (`body` before `summary`) must be rejected.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          catalog: {
            fields: {
              title: "title",
              body: "text",
              summary: "text",
              category: "filter",
              tag: "filter",
              color: "filter",
              price: "number",
              created: "date",
            },
          },
        },
      }),
    );
    const groupReorderOut = path.join(dir, "group-reorder.tsb");
    expect(() => reader.writeBundle(groupReorderOut)).toThrow(/fields/);
    expect(fs.existsSync(groupReorderOut)).toBe(false);

    // Changing the leading filter field (`tag` before `category`) must be rejected.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          catalog: {
            fields: {
              title: "title",
              summary: "text",
              body: "text",
              tag: "filter",
              category: "filter",
              color: "filter",
              price: "number",
              created: "date",
            },
          },
        },
      }),
    );
    const filterLeadOut = path.join(dir, "filter-lead.tsb");
    expect(() => reader.writeBundle(filterLeadOut)).toThrow(/fields/);
    expect(fs.existsSync(filterLeadOut)).toBe(false);

    // Changing the leading numeric/date field (`created` before `price`) must be rejected.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          catalog: {
            fields: {
              title: "title",
              summary: "text",
              body: "text",
              category: "filter",
              tag: "filter",
              color: "filter",
              created: "date",
              price: "number",
            },
          },
        },
      }),
    );
    const numLeadOut = path.join(dir, "num-lead.tsb");
    expect(() => reader.writeBundle(numLeadOut)).toThrow(/fields/);
    expect(fs.existsSync(numLeadOut)).toBe(false);

    // Harmless reordering that Rust `FieldList::eq` considers equal (moving `title` after `body`
    // and swapping non-leading filters `color`/`tag`) must be accepted.
    fs.writeFileSync(
      config,
      JSON.stringify({
        data_dir: "embedded",
        indexes: {
          catalog: {
            fields: {
              summary: "text",
              body: "text",
              title: "title",
              category: "filter",
              color: "filter",
              tag: "filter",
              price: "number",
              created: "date",
            },
          },
        },
      }),
    );
    const harmlessOut = path.join(dir, "harmless-order.tsb");
    expect(reader.writeBundle(harmlessOut).documents).toBe(1);
    expect(fs.existsSync(harmlessOut)).toBe(true);
  });

  test("preserves exact declaration order for integer-named and string-named fields", () => {
    for (const [label, initialFieldsJson, reversedFieldsJson] of [
      ["string_before_int", '{"summary":"text","2025":"text"}', '{"2025":"text","summary":"text"}'],
      ["int_before_string", '{"2025":"text","summary":"text"}', '{"summary":"text","2025":"text"}'],
    ] as const) {
      const dir = path.join(tmpDir, `int_key_${label}`);
      fs.mkdirSync(dir, { recursive: true });
      const config = path.join(dir, "talonsearch.json");

      // Write literal JSON so JS object key enumeration never reorders `"2025"` before `"summary"`.
      fs.writeFileSync(
        config,
        `{"data_dir":"embedded","indexes":{"docs":{"fields":${initialFieldsJson}}}}`,
      );

      using writer = TalonNativeIndex.fromConfig("docs", { config });
      writer.upsert({ id: 1, summary: "Annual report", "2025": "Highlights" } as never);
      using reader = TalonNativeIndex.fromConfig("docs", { config, readOnly: true });

      const unchangedOut = path.join(dir, "unchanged.tsb");
      expect(reader.writeBundle(unchangedOut).documents).toBe(1);
      expect(fs.existsSync(unchangedOut)).toBe(true);

      // Reversing `"2025"` and `"summary"` in config must be rejected without creating a file.
      fs.writeFileSync(
        config,
        `{"data_dir":"embedded","indexes":{"docs":{"fields":${reversedFieldsJson}}}}`,
      );
      const reversedOut = path.join(dir, "reversed.tsb");
      expect(() => reader.writeBundle(reversedOut)).toThrow(/fields/);
      expect(() => writer.writeBundle(reversedOut)).toThrow(/fields/);
      expect(fs.existsSync(reversedOut)).toBe(false);
    }
  });
});
