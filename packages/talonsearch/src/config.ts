import { readFileSync } from "node:fs";
import path from "node:path";
import type { IndexSchema } from "./types.ts";

/** Reads one index's directory and schema from the `talonsearch.json` the `talonsearch` command uses. */
export function readIndexConfig(
  name: string,
  configPath = "talonsearch.json",
): { dir: string; schema: IndexSchema } {
  const config = JSON.parse(readFileSync(configPath, "utf8")) as {
    data_dir?: string;
    indexes?: Record<string, IndexSchema & { source?: unknown }>;
  };
  const indexes = config.indexes ?? {};
  const entry = Object.hasOwn(indexes, name) ? indexes[name] : undefined;
  if (!entry) {
    const known = Object.keys(indexes).join(", ");
    throw new Error(`no index "${name}" in ${configPath}; it has ${known || "none"}`);
  }
  const { source: _source, ...schema } = entry;
  let dataDir = config.data_dir ?? "talonsearch-data";
  if (dataDir.startsWith("$")) {
    const variable = dataDir.replace(/^\$\{?|\}$/g, "");
    const value = process.env[variable];
    if (!value) {
      throw new Error(`environment variable ${variable} is not set`);
    }
    dataDir = value;
  }
  return { dir: path.resolve(path.dirname(configPath), dataDir, name), schema };
}

export function readRequireCustomerFilter(schema: Record<string, unknown>): boolean {
  if (!Object.hasOwn(schema, "require_customer_filter")) {
    return false;
  }
  const value = schema["require_customer_filter"];
  if (typeof value !== "boolean") {
    throw new TypeError(
      `\`require_customer_filter\` must be a boolean, got ${value === null ? "null" : typeof value}`,
    );
  }
  return value;
}

export function customerFieldName(fields: unknown): string | undefined {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return undefined;
  }
  let found: string | undefined;
  for (const [name, spec] of Object.entries(fields)) {
    const words =
      typeof spec === "string"
        ? spec
        : typeof spec === "object" &&
            spec !== null &&
            typeof (spec as { is?: unknown }).is === "string"
          ? (spec as { is: string }).is
          : undefined;
    if (words?.trim().split(/\s+/).includes("customer")) {
      if (found !== undefined) {
        throw new Error(`\`fields\` has two of \`customer\`: \`${found}\` and \`${name}\``);
      }
      found = name;
    }
  }
  return found;
}

function fieldSpecParts(spec: unknown): { words: string[]; weight: number | undefined } | null {
  let rawWords: string;
  let weight: number | undefined;
  if (typeof spec === "string") {
    rawWords = spec;
  } else if (typeof spec === "object" && spec !== null && !Array.isArray(spec)) {
    const obj = spec as { is?: unknown; weight?: unknown };
    if (typeof obj.is !== "string") {
      return null;
    }
    rawWords = obj.is;
    weight =
      obj.weight === undefined
        ? undefined
        : typeof obj.weight === "number"
          ? Math.fround(obj.weight)
          : Number.NaN;
    if (weight !== undefined && Number.isNaN(weight)) {
      return null;
    }
  } else {
    return null;
  }
  const unique = new Set(rawWords.trim().split(/\s+/).filter(Boolean));
  // Matches Rust `Role::words()`: `html` implies `text` unless another group is set.
  if (unique.has("html")) {
    unique.delete("text");
  }
  return { words: [...unique].sort(), weight };
}

function normalizeFields(
  fields: unknown,
): Map<string, { words: string[]; weight: number | undefined }> | null {
  if (fields === undefined) {
    // Matches Rust `FieldList::default()`: `{ id: "id", title: "title", body: "text" }`.
    return new Map([
      ["id", { words: ["id"], weight: undefined }],
      ["title", { words: ["title"], weight: undefined }],
      ["body", { words: ["text"], weight: undefined }],
    ]);
  }
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return null;
  }
  const map = new Map<string, { words: string[]; weight: number | undefined }>();
  let hasId = false;
  for (const [name, spec] of Object.entries(fields)) {
    const parts = fieldSpecParts(spec);
    if (!parts) {
      return null;
    }
    if (parts.words.includes("id") || parts.words.includes("text_id")) {
      hasId = true;
    }
    map.set(name, parts);
  }
  // Matches Rust `FieldList::of`: implicit numeric `id` field when custom `fields` omits one.
  if (map.size > 0 && !hasId && !map.has("id")) {
    map.set("id", { words: ["id"], weight: undefined });
  }
  return map;
}

function hasPrivateField(fields: unknown): boolean {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return false;
  }
  for (const spec of Object.values(fields)) {
    const parts = fieldSpecParts(spec);
    if (parts?.words.includes("private")) {
      return true;
    }
  }
  return false;
}

function fieldsMatch(configured: unknown, stored: unknown): boolean {
  const cfgMap = normalizeFields(configured);
  const storedMap = normalizeFields(stored);
  if (!cfgMap || !storedMap || cfgMap.size !== storedMap.size) {
    return false;
  }
  for (const [name, cfgParts] of cfgMap) {
    const storedParts = storedMap.get(name);
    if (
      !storedParts ||
      cfgParts.weight !== storedParts.weight ||
      cfgParts.words.length !== storedParts.words.length ||
      cfgParts.words.some((w, i) => w !== storedParts.words[i])
    ) {
      return false;
    }
  }
  return true;
}

export function assertBundleConfigMatches(
  configuredName: string | undefined,
  configured: IndexSchema,
  stored: () => IndexSchema,
): void {
  const label = configuredName ? `index \`${configuredName}\`` : "this index";
  if (hasPrivateField(configured.fields)) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its config declares \`private\` fields`,
    );
  }
  if (!fieldsMatch(configured.fields, stored().fields)) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its configured \`fields\` differ from the built index; rebuild it first`,
    );
  }
}
