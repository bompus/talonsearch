import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const OPENAPI_PATH = path.join(REPO_ROOT, "docs/openapi.yaml");
const SERVER_LIB_PATH = path.join(REPO_ROOT, "crates/talonsearchd/src/lib.rs");
const SERVER_IDS_PATH = path.join(REPO_ROOT, "crates/talonsearchd/src/ids.rs");

interface OpenApiParam {
  name?: string;
  in?: string;
  $ref?: string;
}

interface OpenApiOperation {
  operationId?: string;
  parameters?: OpenApiParam[];
  responses?: Record<string, { content?: Record<string, unknown>; $ref?: string }>;
}

interface OpenApiDoc {
  openapi: string;
  info: { title: string; version: string };
  paths: Record<string, Record<string, unknown>>;
  components?: {
    parameters?: Record<string, OpenApiParam>;
    responses?: Record<string, { content?: Record<string, unknown> }>;
    schemas?: Record<string, unknown>;
  };
}

const HTTP_METHODS = new Set(["get", "post", "put", "patch", "delete", "head", "options"]);

function loadSpec(): OpenApiDoc {
  const raw = fs.readFileSync(OPENAPI_PATH, "utf8");
  return Bun.YAML.parse(raw) as OpenApiDoc;
}

function parseServerRoutes(): string[] {
  const src = fs.readFileSync(SERVER_LIB_PATH, "utf8");
  const match = src.match(/\\"routes\\":\[([^\]]+)\]/);
  expect(match).not.toBeNull();
  const rawList = `[${match![1]!.replaceAll('\\"', '"')}]`;
  const entries = JSON.parse(rawList) as string[];
  const routes: string[] = ["GET /"];
  for (const entry of entries) {
    const space = entry.indexOf(" ");
    expect(space).toBeGreaterThan(0);
    const methods = entry.slice(0, space).split("|");
    const openApiPath = entry.slice(space + 1).replace(/:([a-zA-Z0-9_]+)/g, "{$1}");
    for (const method of methods) {
      routes.push(`${method} ${openApiPath}`);
    }
  }
  return routes.sort();
}

function extractRustConstString(filePath: string, constName: string): string[] {
  const src = fs.readFileSync(filePath, "utf8");
  const re = new RegExp(`const\\s+${constName}:\\s*&str\\s*=\\s*"([^"]+)";`);
  const match = src.match(re);
  expect(match).not.toBeNull();
  return match![1]!
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

function resolvePointer(root: unknown, ref: string): unknown {
  expect(ref.startsWith("#/")).toBe(true);
  const parts = ref
    .slice(2)
    .split("/")
    .map((p) => p.replaceAll("~1", "/").replaceAll("~0", "~"));
  let cur: unknown = root;
  for (const part of parts) {
    if (cur === null || typeof cur !== "object" || !(part in cur)) {
      return undefined;
    }
    cur = (cur as Record<string, unknown>)[part];
  }
  return cur;
}

function collectRefs(node: unknown, out: string[]): void {
  if (Array.isArray(node)) {
    for (const item of node) {
      collectRefs(item, out);
    }
    return;
  }
  if (node !== null && typeof node === "object") {
    for (const [k, v] of Object.entries(node)) {
      if (k === "$ref" && typeof v === "string") {
        out.push(v);
      } else {
        collectRefs(v, out);
      }
    }
  }
}

function queryParamNames(spec: OpenApiDoc, pathKey: string, method: string): Set<string> {
  const pathItem = spec.paths[pathKey];
  expect(pathItem).toBeDefined();
  const op = pathItem![method] as OpenApiOperation | undefined;
  expect(op).toBeDefined();
  const names = new Set<string>();
  for (const raw of op!.parameters ?? []) {
    const param = raw.$ref ? (resolvePointer(spec, raw.$ref) as OpenApiParam | undefined) : raw;
    expect(param).toBeDefined();
    if (param!.in === "query" && param!.name) {
      names.add(param!.name);
    }
  }
  return names;
}

describe("docs/openapi.yaml", () => {
  test("parses as OpenAPI 3.1.0 with valid internal $refs and unique operationIds", () => {
    const spec = loadSpec();
    expect(spec.openapi).toBe("3.1.0");
    expect(spec.info.title).toContain("TalonSearch");
    expect(spec.info.version).toBeTruthy();

    const refs: string[] = [];
    collectRefs(spec, refs);
    expect(refs.length).toBeGreaterThan(0);
    for (const ref of refs) {
      expect(resolvePointer(spec, ref)).toBeDefined();
    }

    const opIds = new Set<string>();
    for (const [pathKey, item] of Object.entries(spec.paths)) {
      for (const [key, val] of Object.entries(item)) {
        if (!HTTP_METHODS.has(key)) {
          continue;
        }
        const op = val as OpenApiOperation;
        expect(op.operationId, `${key.toUpperCase()} ${pathKey} missing operationId`).toBeTruthy();
        expect(opIds.has(op.operationId!)).toBe(false);
        opIds.add(op.operationId!);
      }
    }
  });

  test("covers every HTTP route exposed by talonsearchd with no drift", () => {
    const spec = loadSpec();
    const serverRoutes = parseServerRoutes();
    const specRoutes: string[] = [];
    for (const [pathKey, item] of Object.entries(spec.paths)) {
      for (const key of Object.keys(item)) {
        if (HTTP_METHODS.has(key)) {
          specRoutes.push(`${key.toUpperCase()} ${pathKey}`);
        }
      }
    }
    specRoutes.sort();
    expect(specRoutes).toEqual(serverRoutes);
  });

  test("documents every GET query parameter supported by search, complete, and ids", () => {
    const spec = loadSpec();
    const getOptions = extractRustConstString(SERVER_LIB_PATH, "GET_OPTIONS");
    const completeOptions = extractRustConstString(SERVER_LIB_PATH, "COMPLETE_OPTIONS");
    const idsOptions = extractRustConstString(SERVER_IDS_PATH, "OPTIONS");

    const searchParams = queryParamNames(spec, "/indexes/{name}/search", "get");
    for (const opt of getOptions) {
      expect(searchParams.has(opt), `missing GET /indexes/{name}/search param: ${opt}`).toBe(true);
    }

    const completeParams = queryParamNames(spec, "/indexes/{name}/complete", "get");
    for (const opt of completeOptions) {
      expect(completeParams.has(opt), `missing GET /indexes/{name}/complete param: ${opt}`).toBe(
        true,
      );
    }

    const idsParams = queryParamNames(spec, "/indexes/{name}/ids", "get");
    for (const opt of idsOptions) {
      expect(idsParams.has(opt), `missing GET /indexes/{name}/ids param: ${opt}`).toBe(true);
    }
  });

  test("documents v0.2.0 search options and dual JSON/binary /ids responses", () => {
    const spec = loadSpec();
    const searchBase = resolvePointer(spec, "#/components/schemas/SearchRequestBase") as {
      properties: Record<string, unknown>;
    };
    expect(searchBase.properties).toHaveProperty("default_operator");
    expect(searchBase.properties).toHaveProperty("prefix_last_term");
    expect(searchBase.properties).toHaveProperty("include_private");

    const idsOk = resolvePointer(spec, "#/components/responses/MatchingIdsOk") as {
      content: Record<string, unknown>;
    };
    expect(idsOk.content).toHaveProperty("application/json");
    expect(idsOk.content).toHaveProperty("application/octet-stream");
  });
});
