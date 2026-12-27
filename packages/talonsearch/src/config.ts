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
