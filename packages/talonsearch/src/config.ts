import { readFileSync } from "node:fs";
import path from "node:path";
import type { IndexSchema } from "./types.ts";

/** The value of the environment variable that a setting like `$NAME` or `${NAME}` names. */
function fromEnvironment(setting: string): { variable: string; value: string | undefined } {
  const variable = setting.replace(/^\$\{?|\}$/g, "");
  return { variable, value: process.env[variable] };
}

/**
 * Reads one index's directory and schema from the `talonsearch.json` the `talonsearch` command uses. Refuses
 * to open one for writing on a server with copies: the leader's next state would undo the writes.
 */
export function readIndexConfig(
  name: string,
  configPath = "talonsearch.json",
  readOnly = false,
): { dir: string; schema: IndexSchema } {
  const config = JSON.parse(readFileSync(configPath, "utf8")) as {
    data_dir?: string;
    cluster?: { leader?: string } | null;
    indexes?: Record<string, IndexSchema & { source?: unknown }>;
  };
  const leader = config.cluster?.leader;
  if (leader && !readOnly) {
    const at = (leader.startsWith("$") && fromEnvironment(leader).value) || leader;
    throw new Error(
      `the server of ${configPath} has copies, which take no writes: write to the leader, ${at}, or open the index with readOnly`,
    );
  }
  const entry = config.indexes?.[name];
  if (!entry) {
    const known = Object.keys(config.indexes ?? {}).join(", ");
    throw new Error(`no index "${name}" in ${configPath}; it has ${known || "none"}`);
  }
  const { source: _source, ...schema } = entry;
  let dataDir = config.data_dir ?? "talonsearch-data";
  if (dataDir.startsWith("$")) {
    const { variable, value } = fromEnvironment(dataDir);
    if (!value) {
      throw new Error(`environment variable ${variable} is not set`);
    }
    dataDir = value;
  }
  return { dir: path.resolve(path.dirname(configPath), dataDir, name), schema };
}
