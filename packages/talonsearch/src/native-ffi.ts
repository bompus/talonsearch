import type * as BunFfiModule from "bun:ffi";
import type { Pointer } from "bun:ffi";
import {
  cstr,
  encodeCStringInto,
  keepAlive,
  type NativeBackend,
  type NativeBuildInfo,
} from "./native-core.ts";

export type BunFfi = Pick<
  typeof BunFfiModule,
  "CString" | "FFIType" | "dlopen" | "ptr" | "toArrayBuffer"
>;

/**
 * Loads the native library with Bun's FFI. The caller passes `bun:ffi`, because one entry point
 * imports it statically and the other must also load in Node.js, which does not have it.
 */
export function loadBunBackend(ffi: BunFfi, resolvedPath: string): NativeBackend {
  const { CString, FFIType, dlopen, ptr, toArrayBuffer } = ffi;
  const lib = dlopen(resolvedPath, {
    talon_version: { args: [], returns: FFIType.ptr },
    talon_from_javascript: { args: [], returns: FFIType.void },
    talon_build_info: { args: [], returns: FFIType.ptr },
    talon_last_error: { args: [], returns: FFIType.ptr },
    talon_create_empty: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
    talon_open_or_create: { args: [FFIType.cstring, FFIType.cstring], returns: FFIType.ptr },
    talon_build_and_open: {
      args: [FFIType.cstring, FFIType.cstring, FFIType.cstring, FFIType.u32],
      returns: FFIType.ptr,
    },
    talon_open: { args: [FFIType.cstring], returns: FFIType.ptr },
    talon_upgrade: { args: [FFIType.cstring], returns: FFIType.ptr },
    talon_open_read_only_live: { args: [FFIType.cstring], returns: FFIType.ptr },
    talon_search_fast: {
      args: [
        FFIType.ptr,
        FFIType.cstring,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.u32,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
        FFIType.ptr,
      ],
      returns: FFIType.u32,
    },
    talon_exec_json: { args: [FFIType.ptr, FFIType.cstring], returns: FFIType.ptr },
    talon_exec_json_several: {
      args: [FFIType.ptr, FFIType.u32, FFIType.cstring],
      returns: FFIType.ptr,
    },
    talon_search_ids: {
      args: [FFIType.ptr, FFIType.cstring, FFIType.ptr],
      returns: FFIType.ptr,
    },
    talon_free_ids: { args: [FFIType.ptr, FFIType.u64], returns: FFIType.void },
    talon_free_str: { args: [FFIType.ptr], returns: FFIType.void },
    talon_close: { args: [FFIType.ptr], returns: FFIType.void },
  });

  const syms = lib.symbols;
  const takeText = (text: Pointer | bigint | null): string | null => {
    if (!text) {
      return null;
    }
    const raw = new CString(text).toString();
    syms.talon_free_str(text);
    return raw;
  };
  // It refuses numbers that may have been rounded.
  syms.talon_from_javascript();

  return {
    version: () => new CString(syms.talon_version()).toString(),
    buildInfo: () => JSON.parse(new CString(syms.talon_build_info()).toString()) as NativeBuildInfo,
    createEmpty(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      const index = syms.talon_create_empty(ptr(d), ptr(s));
      keepAlive(d, s);
      return index;
    },
    openOrCreate(indexDir, schemaJson) {
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      const index = syms.talon_open_or_create(ptr(d), ptr(s));
      keepAlive(d, s);
      return index;
    },
    buildAndOpen(jsonlPath, indexDir, schemaJson, threads) {
      const j = cstr(jsonlPath);
      const d = cstr(indexDir);
      const s = cstr(schemaJson);
      const index = syms.talon_build_and_open(ptr(j), ptr(d), ptr(s), threads);
      keepAlive(j, d, s);
      return index;
    },
    open(indexDir) {
      const d = cstr(indexDir);
      const index = syms.talon_open(ptr(d));
      keepAlive(d);
      return index;
    },
    upgrade(indexDir) {
      const d = cstr(indexDir);
      const index = syms.talon_upgrade(ptr(d));
      keepAlive(d);
      return index;
    },
    openReadOnlyLive(indexDir) {
      const d = cstr(indexDir);
      const index = syms.talon_open_read_only_live(ptr(d));
      keepAlive(d);
      return index;
    },
    bindFastSearch(handle, outIds, outScores, outTotal) {
      const h = handle as Pointer;
      const idsPtr = ptr(outIds);
      const scoresPtr = ptr(outScores);
      const totalPtr = ptr(outTotal);
      // Their addresses are taken once, so they must never move. Bun may move the memory of a small
      // typed array, but not of one made over its own ArrayBuffer.
      const queryScratch = new Uint8Array(new ArrayBuffer(512));
      const statusScratch = new Uint8Array(new ArrayBuffer(128));
      const categoryScratch = new Uint8Array(new ArrayBuffer(128));
      const queryScratchPtr = ptr(queryScratch);
      const statusScratchPtr = ptr(statusScratch);
      const categoryScratchPtr = ptr(categoryScratch);
      return (query, limit, flags, tenantId, yearMin, yearMax, status, category) => {
        const qBuf = encodeCStringInto(query, queryScratch);
        const qPtr = qBuf === queryScratch ? queryScratchPtr : ptr(qBuf);
        let stPtr: Pointer | null = null;
        let stBuf: Uint8Array = statusScratch;
        if (status !== null) {
          stBuf = encodeCStringInto(status, statusScratch);
          stPtr = stBuf === statusScratch ? statusScratchPtr : ptr(stBuf);
        }
        let catPtr: Pointer | null = null;
        let catBuf: Uint8Array = categoryScratch;
        if (category !== null) {
          catBuf = encodeCStringInto(category, categoryScratch);
          catPtr = catBuf === categoryScratch ? categoryScratchPtr : ptr(catBuf);
        }
        const count = syms.talon_search_fast(
          h,
          qPtr,
          limit,
          flags,
          tenantId,
          yearMin,
          yearMax,
          stPtr,
          catPtr,
          idsPtr,
          scoresPtr,
          totalPtr,
        );
        // Text too long for the kept buffers is in temporary ones.
        if (qBuf !== queryScratch || stBuf !== statusScratch || catBuf !== categoryScratch) {
          keepAlive(qBuf, stBuf, catBuf);
        }
        if (count === 0) {
          const errPtr = syms.talon_last_error();
          if (errPtr) {
            throw new Error(`talonsearch: ${new CString(errPtr).toString()}`);
          }
        }
        return count;
      };
    },
    execJson(handle, command) {
      const resPtr = syms.talon_exec_json(handle as Pointer, ptr(command));
      keepAlive(command);
      return takeText(resPtr);
    },
    execJsonSeveral(handles, command) {
      const list = new BigUint64Array(new ArrayBuffer(handles.length * 8));
      list.set(handles.map((handle) => BigInt(handle as Pointer)));
      const resPtr = syms.talon_exec_json_several(ptr(list), handles.length, ptr(command));
      keepAlive(command, new Uint8Array(list.buffer));
      return takeText(resPtr);
    },
    searchIds(handle, command) {
      const length = new BigUint64Array(new ArrayBuffer(8));
      const found = syms.talon_search_ids(handle as Pointer, ptr(command), ptr(length));
      keepAlive(command);
      if (!found) {
        const errPtr = syms.talon_last_error();
        throw new Error(errPtr ? new CString(errPtr).toString() : "talon_search_ids returned null");
      }
      const words = Number(length[0]);
      try {
        return toArrayBuffer(found, 0, words * 8).slice(0);
      } finally {
        syms.talon_free_ids(found, words);
      }
    },
    close(handle) {
      syms.talon_close(handle as Pointer);
    },
    lastError() {
      const errPtr = syms.talon_last_error();
      return errPtr ? new CString(errPtr).toString() : null;
    },
  };
}
