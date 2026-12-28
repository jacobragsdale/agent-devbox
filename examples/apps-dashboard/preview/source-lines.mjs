// Finds where positions in built pages come from, with the source maps of a second build of the same pages.
//
//   source-lines.mjs DIR < [{"file":"assets/index-abc.js","line":65,"column":56211}, ...]
//
// Prints one entry for each position, in order: {"file": absolute source path, "line": N}, or null when unknown.
import { existsSync, readFileSync } from "node:fs";
import { SourceMap } from "node:module";
import path from "node:path";

const dir = path.resolve(process.argv[2]);
const maps = new Map();

function mapOf(file) {
  if (!maps.has(file)) {
    const at = path.resolve(dir, `${file}.map`);
    const known = at.startsWith(`${dir}/`) && existsSync(at);
    maps.set(file, known ? { from: path.dirname(at), map: new SourceMap(JSON.parse(readFileSync(at, "utf8"))) } : null);
  }
  return maps.get(file);
}

const found = JSON.parse(readFileSync(0, "utf8")).map(({ column, file, line }) => {
  const known = mapOf(file);
  const entry = known?.map.findEntry(line - 1, column - 1);
  return entry?.originalSource === undefined
    ? null
    : { file: path.resolve(known.from, entry.originalSource), line: entry.originalLine + 1 };
});
process.stdout.write(JSON.stringify(found));
