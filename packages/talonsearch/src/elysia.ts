import type { DocInput, SearchResponse, SimpleSearchOptions } from "./types.ts";

export interface SearchBackend {
  search: (query: string, opts?: SimpleSearchOptions) => SearchResponse | Promise<SearchResponse>;
  upsert?: (doc: DocInput) => void | Promise<unknown>;
}

/** Minimal structural type matching Elysia's `.get()`/`.post()` chain without adding a runtime dependency. */
export interface ElysiaLike<TApp> {
  get: (
    path: string,
    handler: (ctx: { query: Record<string, string | undefined> }) => unknown,
  ) => TApp;
  post: (path: string, handler: (ctx: { body: unknown }) => unknown) => TApp;
}

/**
 * Mounts zero-dependency search routes (`GET <prefix>?q=...`, `POST <prefix>/documents`)
 * onto any Bun/Elysia app using either a zero-IPC `TalonNativeIndex` (embedded or `read_only_live`)
 * or a `TalonHttpClient` / `TalonIpcClient`.
 */
export function registerTalonRoutes<TApp extends ElysiaLike<TApp>>(
  app: TApp,
  backend: SearchBackend,
  prefix = "/api/search",
): TApp {
  const cleanPrefix = prefix.replace(/\/+$/, "");
  let next = app.get(cleanPrefix, async ({ query }) => {
    const q = (query["q"] ?? "").trim();
    if (!q) {
      return { hits: [], total_hits: 0 };
    }
    const limit = query["limit"] ? Number(query["limit"]) : 20;
    const tenantId = query["tenant_id"] ? Number(query["tenant_id"]) : undefined;
    const status = query["status"];
    const category = query["category"];
    return backend.search(q, {
      limit: Number.isFinite(limit) && limit > 0 ? limit : 20,
      filter: {
        ...(tenantId !== undefined && Number.isFinite(tenantId) ? { tenant_id: tenantId } : {}),
        ...(status ? { status } : {}),
        ...(category ? { category } : {}),
      },
      need_exact_total: true,
    });
  });

  if (typeof backend.upsert === "function") {
    const upsertFn = backend.upsert.bind(backend);
    next = next.post(`${cleanPrefix}/documents`, async ({ body }) => {
      await upsertFn(body as DocInput);
      return { ok: true };
    });
  }
  return next;
}
