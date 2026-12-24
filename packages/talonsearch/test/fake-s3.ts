// An S3 service for tests, as a process of its own: `bun fake-s3.ts <settings as JSON>` prints its
// port. It checks every signature from the bytes it received. POST /set changes settings and returns
// the paths, queries and ranges requested since the last time, with PUT before those that store. GET
// /held answers with the path of the request that is held, once there is one, and GET /objects with
// what is stored.
import { createHash, createHmac } from "node:crypto";
import http from "node:http";

/** What goes wrong with one request. */
export interface Fault {
  /** Answers this status, and stores nothing. */
  status?: number;
  /** Hangs up after half of the body. */
  cut?: boolean;
  /** Sends half of the body and then nothing. Of a PUT, answers nothing and stores nothing. */
  hold?: boolean;
  /** Does what was asked, and hangs up without an answer. */
  drop?: boolean;
  /** The first byte is another one. */
  flip?: boolean;
  /** Answers only when this many such requests are open at once. */
  meet?: number;
}

export interface Settings {
  id: string;
  secret: string;
  token?: string;
  region: string;
  bucket: string;
  /** Contents in base64, by key. Null is still listed, but gone. */
  objects: Record<string, string | null>;
  /** Names in one page of a listing. */
  page: number;
  /** Seconds that its clock is ahead. */
  ahead: number;
  /** `from` becomes `to` in every answer. */
  change?: { from: string; to: string } | null;
  /** For the requests with `on` in their path, in the order they come. */
  faults?: { on: string; each: (Fault | null)[] } | null;
  /** What a request for a range gets instead: the whole object, or a part from the byte before. */
  ranges?: "whole" | "wrong" | null;
}

const sha256 = (data: string | Buffer): string => createHash("sha256").update(data).digest("hex");
const hmac = (key: string | Buffer, data: string): Buffer =>
  createHmac("sha256", key).update(data).digest();
const escapeUrl = (s: string): string =>
  encodeURIComponent(s).replace(
    /[!'()*]/g,
    (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`,
  );
const escapeXml = (s: string): string =>
  s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;" })[c] ?? "&#34;");

/** Why the request is refused: a status, a code and what AWS adds to the answer. */
function refusal(
  set: Settings,
  req: http.IncomingMessage,
  body: Buffer,
): [number, string, string?] | undefined {
  const [path = "", query = ""] = (req.url ?? "").split("?");
  const h = (name: string): string => String(req.headers[name] ?? "");
  const auth =
    /^AWS4-HMAC-SHA256 Credential=([^/]+)\/([^,]+), SignedHeaders=([^,]+), Signature=([0-9a-f]{64})$/.exec(
      h("authorization"),
    );
  if (!auth) {
    return [403, "AccessDenied"];
  }
  const [, id, scope, signed = "", signature] = auth;
  const date = h("x-amz-date");
  const time = date.replace(/^(....)(..)(..T..)(..)(..Z)$/, "$1-$2-$3:$4:$5");
  if (!(Math.abs(Date.parse(time) - Date.now() - set.ahead * 1000) <= 900_000)) {
    return [403, "RequestTimeTooSkewed"];
  }
  if (id !== set.id || h("x-amz-security-token") !== (set.token ?? "")) {
    return [403, "InvalidAccessKeyId", `<AWSAccessKeyId>${id}</AWSAccessKeyId>`];
  }
  if (scope !== `${date.slice(0, 8)}/${set.region}/s3/aws4_request`) {
    return [400, "AuthorizationHeaderMalformed", `<Region>${set.region}</Region>`];
  }
  const names = Object.keys(req.headers).filter(
    (n) => ["host", "range"].includes(n) || n.startsWith("x-amz-"),
  );
  const canonical = [
    req.method,
    path
      .split("/")
      .map((p) => escapeUrl(decodeURIComponent(p)))
      .join("/"),
    query
      .split("&")
      .filter(Boolean)
      .map((p) => p.split("=").map((s) => escapeUrl(decodeURIComponent(s))))
      .toSorted(([a = "", b = ""], [c = "", d = ""]) =>
        a === c ? (b < d ? -1 : 1) : a < c ? -1 : 1,
      )
      .map(([name, value = ""]) => `${name}=${value}`)
      .join("&"),
    ...signed.split(";").map((n) => `${n}:${h(n)}`),
    "",
    signed,
    h("x-amz-content-sha256"),
  ].join("\n");
  const text = `AWS4-HMAC-SHA256\n${date}\n${scope}\n${sha256(canonical)}`;
  const key = scope.split("/").reduce<string | Buffer>(hmac, `AWS4${set.secret}`);
  if (
    hmac(key, text).toString("hex") !== signature ||
    signed !== names.toSorted().join(";") ||
    h("x-amz-content-sha256") !== sha256(body)
  ) {
    const echo = `<AWSAccessKeyId>${id}</AWSAccessKeyId><SignatureProvided>${signature}</SignatureProvided>`;
    return [403, "SignatureDoesNotMatch", echo];
  }
  return path.split("/")[1] === set.bucket ? undefined : [404, "NoSuchBucket"];
}

function listing(set: Settings, query: URLSearchParams): string {
  const prefix = query.get("prefix") ?? "";
  const delimiter = query.get("delimiter");
  const found = new Set<string>();
  for (const key of Object.keys(set.objects).filter((k) => k.startsWith(prefix))) {
    const end = delimiter ? key.indexOf(delimiter, prefix.length) : -1;
    found.add(end < 0 ? key : key.slice(0, end + 1));
  }
  // A token with characters that must be escaped in XML and in a query.
  const token = query.get("continuation-token");
  const start = token ? Number(token.replace("+/=&", "")) : 0;
  const end = start + set.page;
  const all = [...found].toSorted();
  const entries = all.slice(start, end).map((key) => {
    const name = escapeXml(key);
    return key !== prefix && key.endsWith("/")
      ? `<CommonPrefixes><Prefix>${name}</Prefix></CommonPrefixes>`
      : `<Contents><Key>${name}</Key><ETag>&quot;0&quot;</ETag><Size>${Buffer.from(set.objects[key] ?? "", "base64").length}</Size></Contents>`;
  });
  const more = end < all.length;
  const next = more ? `<NextContinuationToken>+/=&amp;${end}</NextContinuationToken>` : "";
  return `<?xml version="1.0" encoding="UTF-8"?>\n<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>${set.bucket}</Name><Prefix>${escapeXml(prefix)}</Prefix><IsTruncated>${more}</IsTruncated>${entries.join("")}${next}</ListBucketResult>`;
}

if (import.meta.main) {
  let set: Settings = JSON.parse(process.argv[2] ?? "");
  let seen: string[] = [];
  let matched = 0;
  let held = Promise.withResolvers<string>();
  const waiting: (() => void)[] = [];
  const answer = (
    req: http.IncomingMessage,
    body: Buffer,
    fault?: Fault | null,
  ): [number, string | Buffer, string?] => {
    if (req.url === "/set") {
      set = { ...set, ...JSON.parse(body.toString()) };
      const requests = JSON.stringify(seen);
      seen = [];
      matched = 0;
      held = Promise.withResolvers();
      return [200, requests];
    }
    if (req.url === "/objects") {
      return [200, JSON.stringify(set.objects)];
    }
    const { range } = req.headers;
    const isPut = req.method === "PUT";
    seen.push(
      (isPut ? "PUT " : "") + decodeURIComponent(req.url ?? "") + (range ? ` ${range}` : ""),
    );
    const url = new URL(req.url ?? "", "http://localhost");
    const key = decodeURIComponent(url.pathname.split("/").slice(2).join("/"));
    const object = set.objects[key];
    const isList = url.searchParams.get("list-type") === "2";
    const missing = key ? object == null && !isPut : !isList;
    const no =
      refusal(set, req, body) ??
      (missing ? [key ? 404 : 400, key ? "NoSuchKey" : "InvalidArgument"] : null);
    if (no) {
      const [status, code, more = ""] = no;
      return [status, `<Error><Code>${code}</Code><Message>No: ${code}</Message>${more}</Error>`];
    }
    if (isPut) {
      if (!fault?.status && !fault?.hold) {
        set.objects[key] = body.toString("base64");
      }
      return [200, ""];
    }
    if (object == null) {
      return [200, listing(set, url.searchParams)];
    }
    const whole = Buffer.from(object, "base64");
    if (!range || set.ranges === "whole") {
      return [200, whole];
    }
    const start = Number(/^bytes=(\d+)-$/.exec(range)?.[1]) - (set.ranges === "wrong" ? 1 : 0);
    if (!(start < whole.length)) {
      return [416, "<Error><Code>InvalidRange</Code></Error>"];
    }
    return [206, whole.subarray(start), `bytes ${start}-${whole.length - 1}/${whole.length}`];
  };
  const server = http.createServer((req, res) => {
    const parts: Buffer[] = [];
    req.on("data", (part: Buffer) => parts.push(part));
    req.on("end", () => {
      if (req.url === "/held") {
        void held.promise.then((url) => res.end(url));
        return;
      }
      const { on, each } = set.faults ?? { on: "", each: [] };
      const isOurs = ["/set", "/objects"].includes(req.url ?? "");
      const isFor = !isOurs && decodeURIComponent(req.url ?? "").includes(on);
      const fault = isFor ? each[matched++] : null;
      const [status, whole, range] = answer(req, Buffer.concat(parts), fault);
      if (fault?.drop) {
        res.socket?.destroy();
        return;
      }
      if (fault?.hold && req.method === "PUT") {
        held.resolve(decodeURIComponent(req.url ?? ""));
        return;
      }
      const text =
        set.change && typeof whole === "string"
          ? whole.replaceAll(set.change.from, set.change.to)
          : whole;
      let data = Buffer.from(text);
      if (fault?.flip) {
        data[0]! ^= 1;
      }
      if (fault?.status) {
        data = Buffer.from("<Error><Code>Fault</Code></Error>");
      }
      res.setHeader("Date", new Date(Date.now() + set.ahead * 1000).toUTCString());
      res.setHeader("Content-Length", data.length);
      if (range) {
        res.setHeader("Content-Range", range);
      }
      const send = (): void => {
        res.writeHead(fault?.status ?? status);
        if (!fault?.cut && !fault?.hold) {
          res.end(data);
          return;
        }
        res.write(data.subarray(0, data.length / 2), () => {
          if (fault.cut) {
            res.socket?.end();
          } else {
            held.resolve(decodeURIComponent(req.url ?? ""));
          }
        });
      };
      if (!fault?.meet) {
        send();
      } else if (waiting.push(send) === fault.meet) {
        waiting.splice(0).forEach((go) => go());
      }
    });
  });
  server.listen(0, "127.0.0.1", () => console.log((server.address() as { port: number }).port));
}
