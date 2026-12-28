/**
 * A piece of the page, for a file (`toHtml`) and for a browser (`toNode`), so that both show the same. Texts and
 * attributes can be what a visitor typed: neither way reads them as HTML.
 */
export type Tree =
  | string
  | [tag: string, attributes: Record<string, string | boolean>, ...children: Tree[]];

const VOID = new Set(["input"]);
const SIGNS: Record<string, string> = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" };
const escape = (text: string) => text.replace(/[&<>"]/g, (sign) => SIGNS[sign]!);

export function toHtml(tree: Tree): string {
  if (typeof tree === "string") {
    return escape(tree);
  }
  const [tag, attributes, ...children] = tree;
  const written = Object.entries(attributes)
    .filter(([, value]) => value !== false)
    .map(([name, value]) => (value === true ? ` ${name}` : ` ${name}="${escape(String(value))}"`));
  const open = `<${tag}${written.join("")}>`;
  return VOID.has(tag) ? open : `${open}${children.map(toHtml).join("")}</${tag}>`;
}

export function toNode(tree: Tree): Node {
  if (typeof tree === "string") {
    return document.createTextNode(tree);
  }
  const [tag, attributes, ...children] = tree;
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) {
    if (value !== false) {
      element.setAttribute(name, value === true ? "" : value);
    }
  }
  element.append(...children.map(toNode));
  return element;
}
