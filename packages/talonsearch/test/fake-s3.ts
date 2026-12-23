// An S3 service for tests, as a process of its own: `bun fake-s3.ts <settings as JSON>` prints its
// port. It checks every signature from the bytes it received. POST /set changes settings and returns
// the paths and queries requested since the last time.
import { createHash, createHmac } from "node:crypto";
import http from "node:http";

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
  const names = Object.keys(req.headers).filter((n) => n === "host" || n.startsWith("x-amz-"));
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
      : `<Contents><Key>${name}</Key><ETag>&quot;0&quot;</ETag><Size>1</Size></Contents>`;
  });
  const more = end < all.length;
  const next = more ? `<NextContinuationToken>+/=&amp;${end}</NextContinuationToken>` : "";
  return `<?xml version="1.0" encoding="UTF-8"?>\n<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>${set.bucket}</Name><Prefix>${escapeXml(prefix)}</Prefix><IsTruncated>${more}</IsTruncated>${entries.join("")}${next}</ListBucketResult>`;
}

if (import.meta.main) {
  let set: Settings = JSON.parse(process.argv[2] ?? "");
  let seen: string[] = [];
  const answer = (req: http.IncomingMessage, body: Buffer): [number, string] => {
    if (req.url === "/set") {
      set = { ...set, ...JSON.parse(body.toString()) };
      const requests = JSON.stringify(seen);
      seen = [];
      return [200, requests];
    }
    seen.push(decodeURIComponent(req.url ?? ""));
    const url = new URL(req.url ?? "", "http://localhost");
    const key = decodeURIComponent(url.pathname.split("/").slice(2).join("/"));
    const object = set.objects[key];
    const isList = url.searchParams.get("list-type") === "2";
    const missing = key ? object == null : !isList;
    const no =
      refusal(set, req, body) ??
      (missing ? [key ? 404 : 400, key ? "NoSuchKey" : "InvalidArgument"] : null);
    if (no) {
      const [status, code, more = ""] = no;
      return [status, `<Error><Code>${code}</Code><Message>No: ${code}</Message>${more}</Error>`];
    }
    const good =
      object == null ? listing(set, url.searchParams) : Buffer.from(object, "base64").toString();
    return [200, good];
  };
  const server = http.createServer((req, res) => {
    const parts: Buffer[] = [];
    req.on("data", (part: Buffer) => parts.push(part));
    req.on("end", () => {
      const [status, whole] = answer(req, Buffer.concat(parts));
      const text = set.change ? whole.replaceAll(set.change.from, set.change.to) : whole;
      res.setHeader("Date", new Date(Date.now() + set.ahead * 1000).toUTCString());
      res.writeHead(status).end(text);
    });
  });
  server.listen(0, "127.0.0.1", () => console.log((server.address() as { port: number }).port));
}
