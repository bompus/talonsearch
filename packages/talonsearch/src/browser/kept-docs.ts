/**
 * The documents of an index in the browser's own storage, for `browser-worker.ts`.
 *
 * They are numbered entries, each a command for the engine: documents to add, or IDs to delete. Every tab
 * runs them in their order and so has the same index. Only a transaction that also reads `about` adds
 * entries, and the browser runs those one after the other, whichever tab they are from.
 */

/** What the storage says about the entries. */
export interface About {
  /** Differs when the index was deleted and made again. */
  id: string;
  /** The settings that the documents fit, as JSON, or empty. */
  schema: string;
  /** The number of the last entry. */
  last: number;
  /** The entries after `from` and up to `to` have all documents that there were at `from`. There are none
   * before them. */
  rewritten: { from: number; to: number };
}

/** How far a tab has read. */
export interface Place {
  at: number;
  /** The `rewritten.to` that it read from. */
  to: number;
}

export interface Entries {
  about: About;
  commands: Uint8Array[];
  place: Place;
  /** There are no more after these. */
  isLast: boolean;
}

/** The storage no longer has this index. */
export class Gone extends Error {}

/** About how many bytes to read at once. */
const READ_BYTES = 8 << 20;
const MOST_AT_ONCE = 1000;

export const databaseName = (index: string): string => `talonsearch:${index}`;

export function done<T>(request: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

/** A transaction, which ends by itself when nothing more is asked of it. */
export class Kept {
  readonly #transaction: IDBTransaction;
  readonly #about: IDBObjectStore;
  readonly #entries: IDBObjectStore;
  readonly finished: Promise<void>;

  constructor(transaction: IDBTransaction) {
    this.#transaction = transaction;
    this.#about = transaction.objectStore("about");
    this.#entries = transaction.objectStore("entries");
    this.finished = new Promise((resolve, reject) => {
      transaction.oncomplete = () => resolve();
      transaction.onabort = () => reject(transaction.error ?? new Error("the save was stopped"));
    });
    // Whoever needs it waits for it.
    this.finished.catch(() => {});
  }

  async about(): Promise<About> {
    const about = (await done(this.#about.get("index"))) as About | undefined;
    if (!about) {
      throw new Gone();
    }
    return about;
  }

  /** The next entries for a tab that is at `place`, or nothing when it has to start again without one. */
  async read(place: Place | undefined, count: number): Promise<Entries | undefined> {
    const about = await this.about();
    const { from, to } = about.rewritten;
    let at = place?.at ?? from;
    if (place && place.to !== to) {
      if (at !== from) {
        return undefined;
      }
      at = to;
    }
    const after = IDBKeyRange.lowerBound(at, true);
    const commands: Uint8Array[] =
      at < about.last ? await done(this.#entries.getAll(after, count)) : [];
    at += commands.length;
    return {
      about,
      commands,
      place: { at, to },
      isLast: at >= about.last || commands.length === 0,
    };
  }

  setAbout(about: About): void {
    this.#about.put(about, "index");
  }

  async add(command: Uint8Array, number: number): Promise<void> {
    await done(this.#entries.put(command, number));
  }

  deleteEntries(): void {
    this.#entries.clear();
  }

  abort(): void {
    try {
      this.#transaction.abort();
    } catch {
      // It has ended.
    }
  }
}

export class KeptDocs {
  readonly #name: string;
  readonly #version: number;
  #db: IDBDatabase;
  /** The `id` of `About`. */
  readonly #id: string;
  readonly #onGone: () => void;
  /** How many entries to read at once. */
  #count = 1;

  private constructor(name: string, db: IDBDatabase, id: string, onGone: () => void) {
    this.#name = name;
    this.#version = db.version;
    this.#id = id;
    this.#onGone = onGone;
    this.#db = this.#watch(db);
  }

  /** Opens what is kept, or starts with nothing. `schema` counts only for a new index. */
  static async open(
    name: string,
    schema: string,
    onGone: () => void,
    strict = false,
  ): Promise<{ docs: KeptDocs; about: About }> {
    const create = (transaction: IDBTransaction) => {
      const about: About = {
        id: `${Date.now()}-${Math.random()}`,
        schema,
        last: 0,
        rewritten: { from: 0, to: 0 },
      };
      transaction.db.createObjectStore("entries");
      transaction.db.createObjectStore("about").put(about, "index");
    };
    const db = await openKeptDatabase(name, strict, create);
    const about = await new Kept(db.transaction(STORES)).about();
    return { docs: new KeptDocs(name, db, about.id, onGone), about };
  }

  /** `strict` waits for the disk itself. */
  async begin(
    mode: "readonly" | "readwrite",
    durability: "relaxed" | "strict" = "relaxed",
  ): Promise<Kept> {
    const begin = () => new Kept(this.#db.transaction(STORES, mode, { durability }));
    try {
      return begin();
    } catch {
      // A browser can close the connection by itself, for example while the page sleeps.
      this.#db.close();
      this.#db = this.#watch(
        await openDatabase(this.#name, this.#version, () => {
          throw new Gone();
        }),
      );
      const { id } = await new Kept(this.#db.transaction(STORES)).about();
      if (id !== this.#id) {
        throw new Gone();
      }
      return begin();
    }
  }

  /** `Kept.read`, of as many entries as are about `READ_BYTES`. */
  async read(kept: Kept, place: Place | undefined): Promise<Entries | undefined> {
    const entries = await kept.read(place, this.#count);
    if (entries && entries.commands.length === this.#count) {
      const bytes = entries.commands.reduce((sum, c) => sum + c.length, 0);
      const wanted = Math.floor((this.#count * READ_BYTES) / Math.max(bytes, 1));
      this.#count = Math.max(1, Math.min(wanted, this.#count * 8, MOST_AT_ONCE));
    }
    return entries;
  }

  close(): void {
    this.#db.close();
  }

  #watch(db: IDBDatabase): IDBDatabase {
    // Another tab deletes it, which waits until all others have closed it.
    db.onversionchange = () => {
      db.close();
      this.#onGone();
    };
    // The user can have deleted it.
    db.onclose = () => {
      this.begin("readonly").catch((e: unknown) => {
        if (e instanceof Gone) {
          this.#onGone();
        }
      });
    };
    return db;
  }
}

const STORES = ["about", "entries"];
const PLAIN_VERSION = 1;
const STRICT_VERSION = 2;

class NeedsStrictCreate extends Error {}
class ExistingPlain extends Error {}

function isVersionError(e: unknown): boolean {
  return e instanceof DOMException && e.name === "VersionError";
}

/**
 * Strict (`require_customer_filter: true`) indexes use IndexedDB version 2 so an older v1 worker
 * fails immediately with `VersionError` instead of opening and downgrading `about.schema`.
 * Existing permissive indexes remain at version 1 and are never upgraded in place.
 */
async function openKeptDatabase(
  name: string,
  strict: boolean,
  create: (transaction: IDBTransaction) => void,
): Promise<IDBDatabase> {
  if (!strict) {
    try {
      return await openDatabase(name, PLAIN_VERSION, (tx) => create(tx));
    } catch (e) {
      if (!isVersionError(e)) {
        throw e;
      }
      return openDatabase(name, STRICT_VERSION, () => {
        throw new Gone();
      });
    }
  }
  try {
    return await openDatabase(name, PLAIN_VERSION, () => {
      throw new NeedsStrictCreate();
    });
  } catch (e) {
    if (!(e instanceof NeedsStrictCreate) && !isVersionError(e)) {
      throw e;
    }
  }
  try {
    return await openDatabase(name, STRICT_VERSION, (tx, oldVersion) => {
      if (oldVersion !== 0) {
        throw new ExistingPlain();
      }
      create(tx);
    });
  } catch (e) {
    if (e instanceof ExistingPlain) {
      return openDatabase(name, PLAIN_VERSION, () => {
        throw new Gone();
      });
    }
    throw e;
  }
}

function openDatabase(
  name: string,
  version: number,
  upgrade: (transaction: IDBTransaction, oldVersion: number) => void,
): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(databaseName(name), version);
    let refused: unknown;
    request.onupgradeneeded = (event) => {
      const transaction = request.transaction!;
      try {
        upgrade(transaction, event.oldVersion);
      } catch (e) {
        refused = e;
        transaction.abort();
      }
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(refused ?? request.error);
  });
}
