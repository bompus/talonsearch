import { readFileSync, realpathSync } from "node:fs";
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

type SearchGroup = "title" | "heading" | "code" | "text";
type OwnKind = "filter" | "numeric";

interface NormalizedRole {
  words: string[];
  weight: number | undefined;
  isId: boolean;
  isPrivate: boolean;
  group: SearchGroup | null;
  kind: OwnKind | null;
}

interface NormalizedFields {
  list: [string, NormalizedRole][];
  byName: Map<string, NormalizedRole>;
}

const SEARCH_GROUPS: readonly SearchGroup[] = ["title", "code", "text", "heading"];

function fieldSpecParts(spec: unknown): NormalizedRole | null {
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
  const isId = unique.has("id") || unique.has("text_id");
  const isPrivate = unique.has("private");
  let group: SearchGroup | null = null;
  if (unique.has("title")) {
    group = "title";
  } else if (unique.has("heading")) {
    group = "heading";
  } else if (unique.has("code")) {
    group = "code";
  } else if (unique.has("text") || (unique.has("html") && !isPrivate)) {
    group = "text";
  }
  let kind: OwnKind | null = null;
  if (unique.has("filter")) {
    kind = "filter";
  } else if (unique.has("number") || unique.has("date")) {
    kind = "numeric";
  }
  // Matches Rust `Role::words()`: `html` implies `text` unless another group is set.
  if (unique.has("html")) {
    unique.delete("text");
  }
  return { words: [...unique].sort(), weight, isId, isPrivate, group, kind };
}

function normalizeFields(fields: unknown): NormalizedFields | null {
  if (fields === undefined) {
    // Matches Rust `FieldList::default()`: `{ id: "id", title: "title", body: "text" }`.
    return normalizeFields({ id: "id", title: "title", body: "text" });
  }
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return null;
  }
  const list: [string, NormalizedRole][] = [];
  const byName = new Map<string, NormalizedRole>();
  let hasId = false;
  for (const [name, spec] of Object.entries(fields)) {
    const parts = fieldSpecParts(spec);
    if (!parts) {
      return null;
    }
    if (parts.isId) {
      hasId = true;
    }
    list.push([name, parts]);
    byName.set(name, parts);
  }
  // Matches Rust `FieldList::of`: unconditionally insert implicit numeric `id` at position 0
  // whenever no field has `id` or `text_id` (including empty `{}`).
  if (!hasId) {
    if (byName.has("id")) {
      return null;
    }
    const implicitId: NormalizedRole = {
      words: ["id"],
      weight: undefined,
      isId: true,
      isPrivate: false,
      group: null,
      kind: null,
    };
    list.unshift(["id", implicitId]);
    byName.set("id", implicitId);
  }
  return { list, byName };
}

function hasPrivateField(fields: unknown): boolean {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return false;
  }
  for (const spec of Object.values(fields)) {
    const parts = fieldSpecParts(spec);
    if (parts?.isPrivate) {
      return true;
    }
  }
  return false;
}

function sameNames(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((name, i) => name === b[i]);
}

function diskNames(fields: NormalizedFields): [string | null, string | null] {
  let firstFilter: string | null = null;
  let firstNumeric: string | null = null;
  for (const [name, role] of fields.list) {
    if (role.kind === "filter" && firstFilter === null) {
      firstFilter = name;
    } else if (role.kind === "numeric" && firstNumeric === null) {
      firstNumeric = name;
    }
  }
  return [firstFilter, firstNumeric];
}

/** Matches Rust `FieldList::eq` (role equality + order within searchable groups, private fields, and disk order). */
function fieldsMatch(configured: unknown, stored: unknown): boolean {
  const cfg = normalizeFields(configured);
  const st = normalizeFields(stored);
  if (!cfg || !st || cfg.list.length !== st.list.length) {
    return false;
  }
  for (const [name, cfgRole] of cfg.list) {
    const stRole = st.byName.get(name);
    if (
      !stRole ||
      cfgRole.weight !== stRole.weight ||
      cfgRole.words.length !== stRole.words.length ||
      cfgRole.words.some((w, i) => w !== stRole.words[i])
    ) {
      return false;
    }
  }
  for (const group of SEARCH_GROUPS) {
    const cfgGroup = cfg.list.filter(([, r]) => r.group === group).map(([n]) => n);
    const stGroup = st.list.filter(([, r]) => r.group === group).map(([n]) => n);
    if (!sameNames(cfgGroup, stGroup)) {
      return false;
    }
  }
  const cfgPrivate = cfg.list.filter(([, r]) => r.isPrivate).map(([n]) => n);
  const stPrivate = st.list.filter(([, r]) => r.isPrivate).map(([n]) => n);
  if (!sameNames(cfgPrivate, stPrivate)) {
    return false;
  }
  const [cfgFilter, cfgNumeric] = diskNames(cfg);
  const [stFilter, stNumeric] = diskNames(st);
  return cfgFilter === stFilter && cfgNumeric === stNumeric;
}

export function canonicalDirPath(dir: string): string {
  const resolved = path.resolve(dir);
  try {
    return realpathSync(resolved);
  } catch {
    return resolved;
  }
}

export interface ConfigSource {
  name: string;
  configPath: string;
  dir: string;
}

export function assertLiveBundleConfigMatches(
  source: ConfigSource,
  stored: () => IndexSchema,
): void {
  const { dir, schema } = readIndexConfig(source.name, source.configPath);
  const label = `index \`${source.name}\``;
  if (canonicalDirPath(dir) !== source.dir) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its configured directory changed; reopen it first`,
    );
  }
  if (hasPrivateField(schema.fields)) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its config declares \`private\` fields`,
    );
  }
  const currentStored = stored();
  if (!fieldsMatch(schema.fields, currentStored.fields)) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its configured \`fields\` differ from the built index; rebuild it first`,
    );
  }
  if (
    readRequireCustomerFilter(schema as Record<string, unknown>) !==
    (currentStored.require_customer_filter === true)
  ) {
    throw new Error(
      `cannot create a browser bundle from ${label} because its configured \`require_customer_filter\` differs from the built index; rebuild it first`,
    );
  }
}
