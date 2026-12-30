// The preview's build settings: the app's own vite.config.ts, with two changes. The pages come out byte for byte as in a
// release; the image's build compares the two.
//
// 1. Basis UI's preset writes a .gz and a .br beside every built file. The app's backend serves only the plain files, so
//    the copies are never read, and Brotli takes half of the build's time. They are left out, and so is Vite's report of
//    compressed sizes.
// 2. In a release the packages lie inside the project, and there Tailwind also reads the texts beside the sources that
//    Basis UI's stylesheets name (a README, type declarations) and makes the classes they mention. Here the packages are
//    links to folders outside the project, where it reads only what is named, so those folders are named too.
//
// perch-preview passes this file with `vp build --config ... --configLoader native`. Native loading writes no temporary
// file beside it, so it can stay on the image's read-only root.
import { readFileSync, realpathSync } from "node:fs";
import path from "node:path";

import app from "/work/repo/frontend/vite.config.ts";

const ui = realpathSync("/work/repo/frontend/node_modules/@basis/ui");
const scanned = ["src/styles/styles.css", "analytics/styles.css"].flatMap((sheet) =>
  [...readFileSync(path.join(ui, sheet), "utf8").matchAll(/^@source "([^"*]+)/gmu)].map(([, folder]) =>
    path.resolve(ui, path.dirname(sheet), folder),
  ),
);

const sourcesOfARelease = {
  enforce: "pre",
  name: "perch-preview:sources",
  transform(code, id) {
    return id.endsWith(".css") && /@import\s+["']@basis\/ui\/styles\.css["']/u.test(code)
      ? { code: `${code}\n${scanned.map((folder) => `@source "${folder}";`).join("\n")}\n`, map: null }
      : null;
  },
};

async function flat(plugins) {
  const list = await plugins;
  return Array.isArray(list) ? (await Promise.all(list.map(flat))).flat() : [list];
}

export default async (env) => {
  const config = await (typeof app === "function" ? app(env) : app);
  const plugins = await flat(config.plugins ?? []);
  return {
    ...config,
    build: { ...config.build, reportCompressedSize: false },
    plugins: [sourcesOfARelease, ...plugins.filter((plugin) => plugin && plugin.name !== "basis:precompress")],
  };
};
