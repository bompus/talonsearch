/** What every engine in the browser has to do here, and the browser's storage for those without their own. */

export interface Doc {
  id: number;
  tenant_id: number;
  category: string;
  status: string;
  year: number;
  code: string;
  title: string;
  body: string;
}

/** The searches, which each arm writes in its own way. */
export const SEARCHES = {
  word: "overtime",
  "both words": "nurse staffing",
  "either word": "family leave",
  phrase: "paid family leave",
  filtered: "handbook",
  typo: "reimbursment",
} as const;
export type Search = keyof typeof SEARCHES;
export const FILTER = { tenant_id: 7, status: "active", from: 2023 };
export const LIMIT = 20;

export interface Found {
  ids: number[];
  /** All matches, where the engine counts them anyway. */
  total?: number;
}

export interface Arm {
  /** Starts the engine with no documents. */
  create(): Promise<void>;
  /** Resolves once the documents can be found, and are kept for the next visit. */
  fill(docs: Doc[]): Promise<void>;
  /** What a page does at the next visit, until all documents can be found. */
  reopen(): Promise<void>;
  /** The best 20, or nothing when the engine has no such search. */
  search(kind: Search): Promise<Found> | undefined;
  count(kind: Search): Promise<number>;
  /** The index as a static site would download it: documents, bundle, or serialized index. */
  payload?(): Promise<Uint8Array>;
}

function wait<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function store(mode: IDBTransactionMode): Promise<IDBObjectStore> {
  const request = indexedDB.open("kept", 1);
  request.onupgradeneeded = () => request.result.createObjectStore("index");
  return (await wait(request)).transaction("index", mode).objectStore("index");
}

/** Keeps the whole index as one value. */
export async function keep(index: unknown): Promise<void> {
  const to = await store("readwrite");
  to.put(index, "index");
  await new Promise<void>((resolve, reject) => {
    to.transaction.oncomplete = () => resolve();
    to.transaction.onabort = () => reject(to.transaction.error);
  });
}

export async function kept(): Promise<unknown> {
  return wait((await store("readonly")).get("index") as IDBRequest<unknown>);
}
