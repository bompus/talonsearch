import { readFileSync, realpathSync } from "node:fs";
import path from "node:path";
import type { IndexSchema } from "./types.ts";

/** Reads one index's directory, parsed schema, and order-preserving raw schema JSON from `talonsearch.json`. */
export function readIndexConfig(
  name: string,
  configPath = "talonsearch.json",
): { dir: string; schema: IndexSchema; schemaJson: string } {
  const raw = readFileSync(configPath, "utf8");
  const config = JSON.parse(raw) as {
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
  const schemaJson = extractIndexSchemaJson(raw, name);
  return { dir: path.resolve(path.dirname(configPath), dataDir, name), schema, schemaJson };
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
  const [found, other] = fieldsThatAre("customer", fields);
  if (other !== undefined) {
    throw new Error(`\`fields\` has two of \`customer\`: \`${found}\` and \`${other}\``);
  }
  return found;
}

/** The names of the fields that are `word`, beside whatever else they are. */
export function fieldsThatAre(word: string, fields: unknown): string[] {
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    return [];
  }
  const found: string[] = [];
  for (const [name, spec] of Object.entries(fields)) {
    const words =
      typeof spec === "string"
        ? spec
        : typeof spec === "object" &&
            spec !== null &&
            typeof (spec as { is?: unknown }).is === "string"
          ? (spec as { is: string }).is
          : undefined;
    if (words?.split(/[\s\u0085]+/).includes(word)) {
      found.push(name);
    }
  }
  return found;
}

function skipJsonWs(raw: string, pos: number): number {
  let i = pos;
  while (i < raw.length) {
    const c = raw.charCodeAt(i);
    if (c === 0x20 || c === 0x09 || c === 0x0a || c === 0x0d) {
      i += 1;
    } else {
      break;
    }
  }
  return i;
}

function scanJsonStringEnd(raw: string, start: number): number {
  let i = start + 1;
  while (i < raw.length) {
    const c = raw.charCodeAt(i);
    if (c === 0x5c) {
      i += 2;
      continue;
    }
    if (c === 0x22) {
      return i + 1;
    }
    i += 1;
  }
  throw new Error("unterminated JSON string");
}

function scanJsonValueEnd(raw: string, start: number): number {
  const first = raw.charCodeAt(start);
  if (first === 0x22) {
    return scanJsonStringEnd(raw, start);
  }
  if (first === 0x7b || first === 0x5b) {
    let depth = 0;
    let i = start;
    while (i < raw.length) {
      const c = raw.charCodeAt(i);
      if (c === 0x22) {
        i = scanJsonStringEnd(raw, i);
        continue;
      }
      if (c === 0x7b || c === 0x5b) {
        depth += 1;
      } else if (c === 0x7d || c === 0x5d) {
        depth -= 1;
        if (depth === 0) {
          return i + 1;
        }
      }
      i += 1;
    }
    throw new Error("unterminated JSON container");
  }
  let i = start;
  while (i < raw.length) {
    const c = raw.charCodeAt(i);
    if (
      c === 0x2c ||
      c === 0x7d ||
      c === 0x5d ||
      c === 0x20 ||
      c === 0x09 ||
      c === 0x0a ||
      c === 0x0d
    ) {
      break;
    }
    i += 1;
  }
  return i;
}

interface RawJsonMember {
  key: string;
  memberSlice: string;
  valueStart: number;
}

function readObjectMembers(raw: string, objStart: number): RawJsonMember[] {
  let i = skipJsonWs(raw, objStart);
  if (raw.charCodeAt(i) !== 0x7b) {
    throw new Error("expected JSON object");
  }
  i = skipJsonWs(raw, i + 1);
  const members: RawJsonMember[] = [];
  if (raw.charCodeAt(i) === 0x7d) {
    return members;
  }
  while (i < raw.length) {
    const keyStart = skipJsonWs(raw, i);
    const keyEnd = scanJsonStringEnd(raw, keyStart);
    const key = JSON.parse(raw.slice(keyStart, keyEnd)) as string;
    const colon = skipJsonWs(raw, keyEnd);
    const valueStart = skipJsonWs(raw, colon + 1);
    const valueEnd = scanJsonValueEnd(raw, valueStart);
    members.push({ key, memberSlice: raw.slice(keyStart, valueEnd), valueStart });
    const next = skipJsonWs(raw, valueEnd);
    if (raw.charCodeAt(next) === 0x2c) {
      i = next + 1;
    } else {
      break;
    }
  }
  return members;
}

/**
 * Extracts `indexes[name]` as raw JSON with only `source` omitted, preserving exact key
 * declaration order (including integer keys like `"2025"` before/after non-numeric keys) so Rust
 * parses `FieldList` identically to `talonsearch` CLI.
 */
function extractIndexSchemaJson(raw: string, name: string): string {
  const top = readObjectMembers(raw, 0);
  let indexesStart: number | undefined;
  for (const m of top) {
    if (m.key === "indexes") {
      indexesStart = m.valueStart;
    }
  }
  if (indexesStart === undefined) {
    throw new Error(`no index "${name}" in config`);
  }
  const indexMembers = readObjectMembers(raw, indexesStart);
  let entryStart: number | undefined;
  for (const m of indexMembers) {
    if (m.key === name) {
      entryStart = m.valueStart;
    }
  }
  if (entryStart === undefined) {
    throw new Error(`no index "${name}" in config`);
  }
  const kept = readObjectMembers(raw, entryStart)
    .filter((m) => m.key !== "source")
    .map((m) => m.memberSlice);
  return `{${kept.join(",")}}`;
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

/**
 * Reloads `source.configPath` and verifies `source.name` still points at the opened index
 * directory, returning its raw order-preserving schema JSON for Rust `FieldList::eq` validation.
 */
export function readLiveBundleSchemaJson(source: ConfigSource): string {
  const { dir, schemaJson } = readIndexConfig(source.name, source.configPath);
  if (canonicalDirPath(dir) !== source.dir) {
    throw new Error(
      `cannot create a browser bundle from index \`${source.name}\` because its configured directory changed; reopen it first`,
    );
  }
  return schemaJson;
}
