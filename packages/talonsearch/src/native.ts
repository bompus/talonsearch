import { CString, FFIType, dlopen, ptr, type Pointer } from "bun:ffi";
import type {
  DocInput,
  IndexSchema,
  SearchRequest,
  SearchResponse,
  SegmentMeta,
  SimpleSearchOptions,
} from "./types.ts";

interface FfiResponse {
  ok: boolean;
  search?: SearchResponse;
  meta?: SegmentMeta;
  count?: number;
  error?: string;
}

const FFI_SPEC = {
  talon_create_empty: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
  talon_build_and_open: {
    args: [FFIType.cstring, FFIType.cstring, FFIType.cstring, FFIType.u32],
    returns: FFIType.ptr,
  },
  talon_open: { args: [FFIType.cstring], returns: FFIType.ptr },
  talon_open_read_only_live: { args: [FFIType.cstring], returns: FFIType.ptr },
  talon_exec_json: { args: [FFIType.ptr, FFIType.cstring], returns: FFIType.ptr },
  talon_free_str: { args: [FFIType.ptr], returns: FFIType.void },
  talon_close: { args: [FFIType.ptr], returns: FFIType.void },
} as const;

type TalonLib = ReturnType<typeof dlopen<typeof FFI_SPEC>>;
const libCache = new Map<string, TalonLib>();

function loadLib(libPath: string): TalonLib {
  let cached = libCache.get(libPath);
  if (!cached) {
    cached = dlopen(libPath, FFI_SPEC);
    libCache.set(libPath, cached);
  }
  return cached;
}

function cstr(s: string): Buffer {
  return Buffer.from(`${s}\0`, "utf8");
}

/**
 * Ultra-low-latency in-process `bun:ffi` client for TalonSearch.
 * Supports both standalone read-write embedded mode and hybrid `openReadOnlyLive` shared-index mode
 * (zero-IPC reads synced automatically via `state.shm` against a co-located `talonsearchd` writer).
 */
export class TalonNativeIndex {
  private readonly lib: TalonLib;
  private handle: Pointer | bigint | null;

  private constructor(lib: TalonLib, handle: Pointer | bigint) {
    this.lib = lib;
    this.handle = handle;
  }

  static createEmpty(libPath: string, indexDir: string, schema?: IndexSchema): TalonNativeIndex {
    const lib = loadLib(libPath);
    const dBuf = cstr(indexDir);
    const sBuf = cstr(schema ? JSON.stringify(schema) : "");
    const h = lib.symbols.talon_create_empty(ptr(dBuf), ptr(sBuf));
    if (!h) {
      throw new Error(`talon_create_empty failed for ${indexDir}`);
    }
    return new TalonNativeIndex(lib, h);
  }

  static buildAndOpen(
    libPath: string,
    jsonlPath: string,
    indexDir: string,
    opts?: { schema?: IndexSchema; threads?: number },
  ): TalonNativeIndex {
    const lib = loadLib(libPath);
    const jBuf = cstr(jsonlPath);
    const dBuf = cstr(indexDir);
    const sBuf = cstr(opts?.schema ? JSON.stringify(opts.schema) : "");
    const h = lib.symbols.talon_build_and_open(ptr(jBuf), ptr(dBuf), ptr(sBuf), opts?.threads ?? 4);
    if (!h) {
      throw new Error(`talon_build_and_open failed for ${indexDir}`);
    }
    return new TalonNativeIndex(lib, h);
  }

  static open(libPath: string, indexDir: string): TalonNativeIndex {
    const lib = loadLib(libPath);
    const dBuf = cstr(indexDir);
    const h = lib.symbols.talon_open(ptr(dBuf));
    if (!h) {
      throw new Error(`talon_open failed for ${indexDir}`);
    }
    return new TalonNativeIndex(lib, h);
  }

  /**
   * Open a writer's index directory in zero-IPC `read_only_live` mode.
   * Automatically reflects live L0 WAL writes and L1 compactions via `state.shm` (~1 ns check).
   */
  static openReadOnlyLive(libPath: string, indexDir: string): TalonNativeIndex {
    const lib = loadLib(libPath);
    const dBuf = cstr(indexDir);
    const h = lib.symbols.talon_open_read_only_live(ptr(dBuf));
    if (!h) {
      throw new Error(`talon_open_read_only_live failed for ${indexDir}`);
    }
    return new TalonNativeIndex(lib, h);
  }

  private exec(payload: unknown): FfiResponse {
    if (!this.handle) {
      throw new Error("TalonNativeIndex handle is closed");
    }
    const pBuf = cstr(JSON.stringify(payload));
    const resPtr = this.lib.symbols.talon_exec_json(this.handle, ptr(pBuf));
    if (!resPtr) {
      throw new Error("talon_exec_json returned null");
    }
    const raw = new CString(resPtr).toString();
    this.lib.symbols.talon_free_str(resPtr);
    const parsed = JSON.parse(raw) as FfiResponse;
    if (!parsed.ok) {
      throw new Error(parsed.error ?? "talonsearch native error");
    }
    return parsed;
  }

  search(query: string, opts?: SimpleSearchOptions): SearchResponse {
    const r = this.exec({ op: "search_parsed", query, ...opts });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  searchStructured(request: SearchRequest): SearchResponse {
    const r = this.exec({ op: "search", request });
    return r.search ?? { hits: [], total_hits: 0 };
  }

  upsert(doc: DocInput): void {
    this.exec({ op: "upsert", doc });
  }

  upsertBatch(docs: DocInput[]): number {
    const r = this.exec({ op: "upsert_batch", docs });
    return r.count ?? docs.length;
  }

  delete(id: number): void {
    this.exec({ op: "delete", id });
  }

  compact(threads = 4): SegmentMeta {
    const r = this.exec({ op: "compact", threads });
    if (!r.meta) {
      throw new Error("compact returned no segment metadata");
    }
    return r.meta;
  }

  stats(): SegmentMeta {
    const r = this.exec({ op: "stats" });
    if (!r.meta) {
      throw new Error("stats returned no segment metadata");
    }
    return r.meta;
  }

  close(): void {
    if (this.handle) {
      this.lib.symbols.talon_close(this.handle);
      this.handle = null;
    }
  }
}
