/** One search, written for each client. */
export interface Search {
  q: string;
  filter: Record<string, string | boolean | { max: number }>;
  sort: string;
  correct_typos: boolean;
}

/** How a language writes the values of a search. Its text is what a visitor typed. */
interface Writer {
  text(value: string): string;
  yes: string;
  no: string;
  map(entries: [string, string][]): string;
}

const doubled = (value: string) => JSON.stringify(value.toWellFormed());
const joined = (entries: [string, string][], between: string) =>
  entries.map(([k, v]) => k + between + v).join(", ");

const ts: Writer = {
  text: doubled,
  yes: "true",
  no: "false",
  map: (entries) =>
    `{ ${joined(
      entries.map(([k, v]) => [/^[A-Za-z_$][\w$]*$/.test(k) ? k : doubled(k), v]),
      ": ",
    )} }`,
};
const python: Writer = {
  text: doubled,
  yes: "True",
  no: "False",
  map: (entries) => `{${joined(quoted(entries, doubled), ": ")}}`,
};
const single = (value: string) => `'${value.replace(/[\\']/g, "\\$&")}'`;
const php: Writer = {
  text: single,
  yes: "true",
  no: "false",
  map: (entries) => `[${joined(quoted(entries, single), " => ")}]`,
};
const go: Writer = {
  text: doubled,
  yes: "true",
  no: "false",
  map: (entries) => `map[string]any{${joined(quoted(entries, doubled), ": ")}}`,
};

function quoted(entries: [string, string][], text: (value: string) => string): [string, string][] {
  return entries.map(([k, v]) => [text(k), v]);
}

function filterIn(writer: Writer, filter: Search["filter"]): string | undefined {
  const entries = Object.entries(filter).map(([name, value]): [string, string] => [
    name,
    typeof value === "string"
      ? writer.text(value)
      : typeof value === "boolean"
        ? value
          ? writer.yes
          : writer.no
        : writer.map([["max", String(value.max)]]),
  ]);
  return entries.length > 0 ? writer.map(entries) : undefined;
}

/** The options that are in use, one on each line. */
function options(
  writer: Writer,
  search: Search,
  line: (name: string, value: string) => string,
): string {
  const filter = filterIn(writer, search.filter);
  return [
    filter && line("filter", filter),
    search.sort && line("sort", writer.text(search.sort)),
    search.correct_typos && line("correct_typos", writer.yes),
    line("highlight", writer.yes),
    line("include_docs", writer.yes),
  ]
    .filter(Boolean)
    .join("\n");
}

/** The body of `POST /indexes/products/search`. */
export function body({ q, filter, sort, correct_typos }: Search): Record<string, unknown> {
  return {
    q,
    ...(Object.keys(filter).length > 0 && { filter }),
    ...(sort && { sort }),
    ...(correct_typos && { correct_typos }),
    highlight: true,
    include_docs: true,
  };
}

export const languages: Record<string, (search: Search) => string> = {
  TypeScript: (search) => `import { TalonHttpClient } from "talonsearch";

const client = new TalonHttpClient({ baseUrl: "http://127.0.0.1:7700" });
const products = client.index("products");
const found = await products.search(${ts.text(search.q)}, {
${options(ts, search, (name, value) => `  ${name}: ${value},`)}
});`,

  Python: (search) => `from talonsearch import TalonHttpClient

with TalonHttpClient("http://127.0.0.1:7700") as client:
    found = client.search(
        "products",
        ${python.text(search.q)},
${options(python, search, (name, value) => `        ${name}=${value},`)}
    )`,

  PHP: (search) => `use TalonSearch\\TalonHttpClient;

$client = new TalonHttpClient('http://127.0.0.1:7700');
$found = $client->search('products', ${php.text(search.q)}, [
${options(php, search, (name, value) => `    '${name}' => ${value},`)}
]);`,

  Go: (search) => {
    const filter = filterIn(go, search.filter);
    const lines = [
      filter && `Filter: &talonsearch.FilterSpec{Fields: ${filter}},`,
      search.sort && `Sort: []string{${go.text(search.sort)}},`,
      search.correct_typos && "CorrectTypos: true,",
      "Highlight: true,",
      "IncludeDocs: true,",
    ].filter(Boolean);
    return `client := talonsearch.NewTalonHttpClient("http://127.0.0.1:7700")
found, err := client.Search(ctx, "products", ${go.text(search.q)}, &talonsearch.SearchOptions{
${lines.map((line) => `\t${line}`).join("\n")}
})`;
  },

  curl: (search) => {
    const json = JSON.stringify(body(search), null, 2).replaceAll("'", "'\\''");
    return `curl http://127.0.0.1:7700/indexes/products/search \\
  -H 'Content-Type: application/json' \\
  -d '${json}'`;
  },
};
