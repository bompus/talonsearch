export { TalonHttpClient, type HttpClientOptions } from "./http.ts";
export { TalonIpcClient, type IpcConnectOptions } from "./ipc.ts";
export { registerTalonRoutes, type ElysiaLike, type SearchBackend } from "./elysia.ts";
export type {
  DocInput,
  FacetCounts,
  FieldMask,
  FilterSpec,
  IndexSchema,
  QueryKind,
  SearchHit,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";
