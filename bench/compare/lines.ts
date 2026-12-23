import fs from "node:fs";
/** The lines of a file of any size, read 8 MiB at a time. */
export function* corpusLines(file: string): Generator<string> {
  const fd = fs.openSync(file, "r");
  const buf = Buffer.allocUnsafe(8 << 20);
  let rest = Buffer.alloc(0);
  for (;;) {
    const n = fs.readSync(fd, buf);
    if (n === 0) {
      break;
    }
    const all = Buffer.concat([rest, buf.subarray(0, n)]);
    let from = 0;
    let at = all.indexOf(10);
    while (at >= 0) {
      if (at > from) {
        yield all.toString("utf8", from, at);
      }
      from = at + 1;
      at = all.indexOf(10, from);
    }
    rest = Buffer.from(all.subarray(from));
  }
  fs.closeSync(fd);
  if (rest.length > 0) {
    yield rest.toString("utf8");
  }
}
export function* corpusBatches(file: string, size: number): Generator<string[]> {
  let b: string[] = [];
  for (const l of corpusLines(file)) {
    b.push(l);
    if (b.length >= size) {
      yield b;
      b = [];
    }
  }
  if (b.length > 0) {
    yield b;
  }
}
