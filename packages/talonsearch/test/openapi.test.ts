import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dir, "../../..");
const OPENAPI_PATH = path.join(REPO_ROOT, "docs/openapi.yaml");
const SERVER_LIB_PATH = path.join(REPO_ROOT, "crates/talonsearchd/src/lib.rs");
const SERVER_IDS_PATH = path.join(REPO_ROOT, "crates/talonsearchd/src/ids.rs");

interface OpenApiSchema {
  default?: unknown;
  $ref?: string;
}

interface OpenApiParam {
  name?: string;
  in?: string;
  schema?: OpenApiSchema;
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

  test("documents v0.2.0 search options, heading tier, heterogeneous /msearch, and dual /ids responses", () => {
    const spec = loadSpec();
    const searchBase = resolvePointer(spec, "#/components/schemas/SearchRequestBase") as {
      properties: Record<string, { default?: unknown }>;
    };
    expect(searchBase.properties).toHaveProperty("default_operator");
    expect(searchBase.properties).toHaveProperty("prefix_last_term");
    expect(searchBase.properties).toHaveProperty("include_private");
    expect(searchBase.properties).toHaveProperty("group_by");
    expect(searchBase.properties["highlight_escape_html"]?.default).toBe(false);

    const searchHit = resolvePointer(spec, "#/components/schemas/SearchHit") as {
      properties: Record<string, unknown>;
    };
    expect(searchHit.properties).toHaveProperty("group_hits");
    expect(searchHit.properties).toHaveProperty("group_total");

    // Heading searchable field tier across FieldMask, TermExplain, and SegmentMeta.
    const fieldMask = resolvePointer(spec, "#/components/schemas/FieldMask") as {
      enum: string[];
    };
    expect(fieldMask.enum).toContain("heading");

    const termExplain = resolvePointer(spec, "#/components/schemas/TermExplain") as {
      required: string[];
      properties: Record<string, unknown>;
    };
    expect(termExplain.required).toContain("tf_heading");
    expect(termExplain.properties).toHaveProperty("tf_heading");

    const segmentMeta = resolvePointer(spec, "#/components/schemas/SegmentMeta") as {
      required: string[];
      properties: Record<string, unknown>;
    };
    expect(segmentMeta.required).toContain("avgdl_heading");
    expect(segmentMeta.properties).toHaveProperty("avgdl_heading");

    // Top-level heterogeneous POST /msearch item schema requires non-empty `index` and composes SearchRequestBase.
    const heteroItem = resolvePointer(
      spec,
      "#/components/schemas/HeterogeneousMultiSearchItem",
    ) as {
      allOf: Array<{
        $ref?: string;
        required?: string[];
        properties?: { index?: { type?: string; minLength?: number } };
      }>;
      unevaluatedProperties: boolean;
    };
    expect(heteroItem.unevaluatedProperties).toBe(false);
    expect(heteroItem.allOf.map((part) => part.$ref)).toContain(
      "#/components/schemas/SearchRequestBase",
    );
    const indexPart = heteroItem.allOf.find((part) => part.properties?.index);
    expect(indexPart?.required).toEqual(["index"]);
    expect(indexPart?.properties?.index?.type).toBe("string");
    expect(indexPart?.properties?.index?.minLength).toBe(1);

    const idsOk = resolvePointer(spec, "#/components/responses/MatchingIdsOk") as {
      headers: Record<string, unknown>;
      content: Record<string, unknown>;
    };
    expect(idsOk.content).toHaveProperty("application/json");
    expect(idsOk.content).toHaveProperty("application/octet-stream");
    expect(idsOk.headers).toHaveProperty("X-TalonSearch-Id-Type");

    const idsReq = resolvePointer(spec, "#/components/schemas/IdsRequestBody") as {
      properties: Record<string, { default?: unknown }>;
    };
    expect(idsReq.properties["include_scores"]?.default).toBe(false);
    expect(idsReq.properties).toHaveProperty("typed_words_first");

    const idsResp = resolvePointer(spec, "#/components/schemas/MatchingIdsResponse") as {
      properties: Record<string, unknown>;
    };
    expect(idsResp.properties).toHaveProperty("scores");
  });

  test("enforces structured schema invariants (discriminator, facets, q/query, unique indexes, combined)", () => {
    const spec = loadSpec();

    // QueryKind discriminator maps all 8 variants to named component schemas.
    const queryKind = resolvePointer(spec, "#/components/schemas/QueryKind") as {
      discriminator: { propertyName: string; mapping: Record<string, string> };
      oneOf: Array<{ $ref?: string }>;
    };
    expect(queryKind.discriminator.propertyName).toBe("kind");
    const expectedKinds = [
      "terms",
      "phrase",
      "prefix",
      "infix",
      "infix_terms",
      "fuzzy",
      "combined",
      "match_all",
    ];
    expect(Object.keys(queryKind.discriminator.mapping).sort()).toEqual([...expectedKinds].sort());
    const mappedRefs = Object.values(queryKind.discriminator.mapping);
    for (const ref of mappedRefs) {
      expect(resolvePointer(spec, ref)).toBeDefined();
    }
    expect(queryKind.oneOf.map((v) => v.$ref).sort()).toEqual([...mappedRefs].sort());

    // FacetSpec separates string, value-count, calendar-period, and explicit-buckets forms.
    const facetSpec = resolvePointer(spec, "#/components/schemas/FacetSpec") as {
      oneOf: Array<{ type?: string; $ref?: string }>;
    };
    expect(facetSpec.oneOf).toHaveLength(4);
    expect(facetSpec.oneOf[0]?.type).toBe("string");
    const facetValue = resolvePointer(spec, "#/components/schemas/FacetValueSpec") as {
      additionalProperties: boolean;
      properties: Record<string, { default?: unknown; maximum?: number }>;
    };
    expect(facetValue.additionalProperties).toBe(false);
    expect(facetValue.properties["limit"]?.default).toBe(10);
    expect(facetValue.properties["limit"]?.maximum).toBe(1000);
    expect(facetValue.properties).not.toHaveProperty("buckets");
    expect(facetValue.properties).not.toHaveProperty("every");

    const facetPeriod = resolvePointer(spec, "#/components/schemas/FacetPeriodSpec") as {
      additionalProperties: boolean;
      required: string[];
      properties: Record<string, { default?: unknown }>;
    };
    expect(facetPeriod.additionalProperties).toBe(false);
    expect(facetPeriod.required).toEqual(["field", "every"]);
    expect(facetPeriod.properties["limit"]?.default).toBe(1000);
    expect(facetPeriod.properties).not.toHaveProperty("buckets");

    const facetBuckets = resolvePointer(spec, "#/components/schemas/FacetBucketsSpec") as {
      additionalProperties: boolean;
      required: string[];
      properties: Record<string, unknown>;
    };
    expect(facetBuckets.additionalProperties).toBe(false);
    expect(facetBuckets.required).toEqual(["field", "buckets"]);
    expect(facetBuckets.properties).not.toHaveProperty("limit");
    expect(facetBuckets.properties).not.toHaveProperty("every");

    // SearchRequestBase (used by SearchRequestBody, MultiIndexSearchRequest, msearch) and IdsRequestBody
    // both enforce mutually exclusive q vs query.
    const expectedMutualExclusion = [
      { required: ["q"], not: { required: ["query"] } },
      { required: ["query"], not: { required: ["q"] } },
    ];
    for (const schemaRef of [
      "#/components/schemas/SearchRequestBase",
      "#/components/schemas/IdsRequestBody",
    ]) {
      const schema = resolvePointer(spec, schemaRef) as { oneOf?: unknown };
      expect(schema.oneOf).toEqual(expectedMutualExclusion);
    }
    const searchBody = resolvePointer(spec, "#/components/schemas/SearchRequestBody") as {
      allOf: Array<{ $ref?: string }>;
    };
    expect(searchBody.allOf.map((item) => item.$ref)).toContain(
      "#/components/schemas/SearchRequestBase",
    );

    // Multi-index requests share MultiIndexNames with uniqueItems: true.
    const multiIndexNames = resolvePointer(spec, "#/components/schemas/MultiIndexNames") as {
      minItems: number;
      maxItems: number;
      uniqueItems: boolean;
    };
    expect(multiIndexNames.minItems).toBe(1);
    expect(multiIndexNames.maxItems).toBe(64);
    expect(multiIndexNames.uniqueItems).toBe(true);
    for (const reqRef of [
      "#/components/schemas/MultiIndexSearchRequest",
      "#/components/schemas/MultiIndexCompleteRequest",
    ]) {
      const req = resolvePointer(spec, reqRef) as {
        allOf: Array<{ properties?: { indexes?: { $ref?: string } } }>;
      };
      const indexesProp = req.allOf.find((part) => part.properties?.indexes)?.properties?.indexes;
      expect(indexesProp?.$ref).toBe("#/components/schemas/MultiIndexNames");
    }

    // QueryCombined requires at least one non-empty clause array.
    const queryCombined = resolvePointer(spec, "#/components/schemas/QueryCombined") as {
      anyOf: Array<{ required: string[]; properties: Record<string, { minItems?: number }> }>;
    };
    const clauses = queryCombined.anyOf.map((branch) => {
      expect(branch.required).toHaveLength(1);
      const clause = branch.required[0]!;
      expect(branch.properties[clause]?.minItems).toBe(1);
      return clause;
    });
    expect(clauses.sort()).toEqual(["all", "any", "none", "prefer"]);

    // Structured object `query` restricts text-only options to neutral values, and `/ids` also
    // disallows `highlight: true` on structured queries.
    const searchBase = resolvePointer(spec, "#/components/schemas/SearchRequestBase") as {
      if?: { required?: string[]; properties?: { query?: { type?: string } } };
      then?: {
        properties?: Record<string, { const?: unknown }>;
      };
    };
    expect(searchBase.if?.required).toEqual(["query"]);
    expect(searchBase.if?.properties?.query?.type).toBe("object");
    expect(searchBase.then?.properties?.["strict_syntax"]?.const).toBe(false);
    expect(searchBase.then?.properties?.["default_operator"]?.const).toBe("or");
    expect(searchBase.then?.properties?.["prefix_last_term"]?.const).toBe(false);

    const idsBody = resolvePointer(spec, "#/components/schemas/IdsRequestBody") as {
      if?: { required?: string[]; properties?: { query?: { type?: string } } };
      then?: {
        properties?: {
          query?: { properties?: { highlight?: { const?: unknown } } };
          strict_syntax?: { const?: unknown };
          default_operator?: { const?: unknown };
          prefix_last_term?: { const?: unknown };
        };
      };
    };
    expect(idsBody.if?.required).toEqual(["query"]);
    expect(idsBody.if?.properties?.query?.type).toBe("object");
    expect(idsBody.then?.properties?.query?.properties?.highlight?.const).toBe(false);
    expect(idsBody.then?.properties?.strict_syntax?.const).toBe(false);
    expect(idsBody.then?.properties?.default_operator?.const).toBe("or");
    expect(idsBody.then?.properties?.prefix_last_term?.const).toBe(false);

    // QueryInfixTerms caps raw needles at 1,024 and enforces 64 unique needles when require_all is true.
    const infixTerms = resolvePointer(spec, "#/components/schemas/QueryInfixTerms") as {
      properties: { needles: { maxItems: number } };
      if?: {
        required?: string[];
        properties?: { require_all?: { const?: unknown }; needles?: { uniqueItems?: boolean } };
      };
      then?: { properties?: { needles?: { maxItems?: number } } };
    };
    expect(infixTerms.properties.needles.maxItems).toBe(1024);
    expect(infixTerms.if?.required).toEqual(["require_all"]);
    expect(infixTerms.if?.properties?.require_all?.const).toBe(true);
    expect(infixTerms.if?.properties?.needles?.uniqueItems).toBe(true);
    expect(infixTerms.then?.properties?.needles?.maxItems).toBe(64);
  });

  test("omits machine default values from GET query parameters that can shadow filter fields", () => {
    const spec = loadSpec();
    for (const [pathKey, item] of Object.entries(spec.paths)) {
      const getOp = item["get"] as OpenApiOperation | undefined;
      if (!getOp) {
        continue;
      }
      for (const raw of getOp.parameters ?? []) {
        const param = raw.$ref ? (resolvePointer(spec, raw.$ref) as OpenApiParam | undefined) : raw;
        expect(param).toBeDefined();
        if (param!.in !== "query") {
          continue;
        }
        const rawSchema = param!.schema;
        expect(rawSchema, `GET ${pathKey} param ${param!.name} missing schema`).toBeDefined();
        expect(
          "default" in rawSchema!,
          `GET ${pathKey} query param ${param!.name} must not emit machine default`,
        ).toBe(false);
        if (rawSchema!.$ref) {
          const target = resolvePointer(spec, rawSchema!.$ref) as OpenApiSchema | undefined;
          expect(target).toBeDefined();
          expect(
            "default" in target!,
            `GET ${pathKey} query param ${param!.name} inherits machine default from ${rawSchema!.$ref}`,
          ).toBe(false);
        }
      }
    }
  });
});
