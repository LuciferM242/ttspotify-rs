// Builds the YouTube sidecar the bot ships: src/youtube/sidecar.bundle.js from
// sidecar.ts, with every dependency inlined except jsdom, which loads a worker
// file at run time and cannot be bundled. Also writes the import map and
// lockfile the bundle runs with, cut down from sidecar.ts's own to jsdom, so
// jsdom and its dependencies stay at the versions sidecar.ts was tested with.
//
//   deno run -A scripts/bundle-sidecar.ts           rebuild
//   deno run -A scripts/bundle-sidecar.ts --check   fail if anything is stale
import { dirname, fromFileUrl, join, resolve } from "jsr:@std/path@1";

const DIR = join(dirname(fromFileUrl(import.meta.url)), "..", "src", "youtube");
const SOURCE = join(DIR, "sidecar.ts");
const CONFIG = join(DIR, "sidecar_deno.json");
const LOCK = join(DIR, "sidecar_deno.lock");
const EXTERNAL = "jsdom";

const OUT_BUNDLE = join(DIR, "sidecar.bundle.js");
const OUT_CONFIG = join(DIR, "sidecar_bundle_deno.json");
const OUT_LOCK = join(DIR, "sidecar_bundle_deno.lock");

type Lock = {
  version: string;
  specifiers: Record<string, string>;
  npm: Record<string, { dependencies?: string[]; optionalDependencies?: string[] } & Record<string, unknown>>;
  workspace: { dependencies: string[] };
};

async function bundle(): Promise<string> {
  const tmp = await Deno.makeTempDir();
  try {
    const out = join(tmp, "sidecar.js");
    const run = await new Deno.Command(Deno.execPath(), {
      args: [
        "bundle", "--minify", "--external", EXTERNAL, "--sourcemap=external",
        "--config", CONFIG, "--lock", LOCK, "--frozen", SOURCE, "-o", out,
      ],
      stdout: "piped",
      stderr: "piped",
    }).output();
    if (!run.success) throw new Error(`deno bundle failed:\n${new TextDecoder().decode(run.stderr)}`);
    const code = (await Deno.readTextFile(out)).replace(/\n\/\/# sourceMappingURL=.*\n?$/, "\n");
    const map = JSON.parse(await Deno.readTextFile(`${out}.map`)) as { sources: string[] };
    return (await notice(map.sources.map((s) => resolve(tmp, s)))) + code;
  } finally {
    await Deno.remove(tmp, { recursive: true });
  }
}

/** A comment naming every bundled npm package with its licence text. */
async function notice(sources: string[]): Promise<string> {
  const packages = new Map<string, string>();
  for (const source of sources) {
    const path = source.replaceAll("\\", "/");
    const m = path.match(/^(.*\/registry\.npmjs\.org\/(@[^/]+\/[^/]+|[^/@][^/]*)\/([^/]+))\//);
    if (m) packages.set(`${m[2]}@${m[3]}`, m[1]);
  }
  const names = [...packages.keys()].sort();
  const parts = [
    "/*!",
    " * Built from sidecar.ts by scripts/bundle-sidecar.ts; do not edit.",
    " *",
    " * Bundled npm packages and their licences:",
  ];
  for (const name of names) {
    const meta = JSON.parse(await Deno.readTextFile(join(packages.get(name)!, "package.json")));
    const license = String(meta.license ?? "see below");
    parts.push(` *   ${name} ${license.startsWith("(") ? license : `(${license})`}`);
  }
  for (const name of names) {
    const dir = packages.get(name)!;
    const file = [...Deno.readDirSync(dir)]
      .map((e) => e.name)
      .find((n) => /^(licen[cs]e|copying)(\.(md|txt))?$/i.test(n));
    // A package that ships no licence file has its texts kept beside this script.
    const bare = name.slice(0, name.indexOf("@", 1)).replace("/", "+");
    const kept = join(dirname(fromFileUrl(import.meta.url)), "sidecar-licenses", `${bare}.txt`);
    const path = file ? join(dir, file) : kept;
    const raw = await Deno.readTextFile(path).catch(() => {
      throw new Error(`${name} ships no licence file and ${kept} is missing`);
    });
    const text = raw.replaceAll("*/", "* /").trim();
    parts.push(" *", ` * ${name}:`, " *");
    for (const line of text.split(/\r?\n/)) parts.push(line ? ` * ${line}` : " *");
  }
  parts.push(" */", "");
  return parts.join("\n");
}

/** Import map and lockfile holding only the external package and what it needs. */
async function externalOnly(): Promise<{ config: string; lock: string }> {
  const config = JSON.parse(await Deno.readTextFile(CONFIG)) as { imports: Record<string, string> };
  const spec = config.imports[EXTERNAL];
  if (!spec) throw new Error(`${CONFIG} does not import ${EXTERNAL}`);
  const lock = JSON.parse(await Deno.readTextFile(LOCK)) as Lock;

  const keys = Object.keys(lock.npm);
  // A dependency is "name" or "name@version"; a key may add "_peer..." after the version.
  const keyOf = (dep: string) => {
    if (lock.npm[dep]) return dep;
    const found = keys.filter((k) => k.slice(0, k.indexOf("@", 1)) === dep || k.startsWith(`${dep}_`));
    if (found.length !== 1) throw new Error(`cannot resolve ${dep} in ${LOCK}`);
    return found[0];
  };
  const keep = new Set<string>();
  const queue = [`${EXTERNAL}@${lock.specifiers[spec]}`];
  while (queue.length) {
    const key = keyOf(queue.pop()!);
    if (keep.has(key)) continue;
    keep.add(key);
    const entry = lock.npm[key];
    queue.push(...(entry.dependencies ?? []), ...(entry.optionalDependencies ?? []));
  }
  const npm = Object.fromEntries(keys.filter((k) => keep.has(k)).map((k) => [k, lock.npm[k]]));
  const out: Lock = {
    version: lock.version,
    specifiers: { [spec]: lock.specifiers[spec] },
    npm,
    workspace: { dependencies: [spec] },
  };
  return {
    config: `${JSON.stringify({ imports: { [EXTERNAL]: spec } }, null, 2)}\n`,
    lock: `${JSON.stringify(out, null, 2)}\n`,
  };
}

const check = Deno.args.includes("--check");
const { config, lock } = await externalOnly();
const outputs: [string, string][] = [[OUT_BUNDLE, await bundle()], [OUT_CONFIG, config], [OUT_LOCK, lock]];
let stale = false;
for (const [path, body] of outputs) {
  // Git may check these out with CRLF line endings.
  const current = (await Deno.readTextFile(path).catch(() => "")).replaceAll("\r\n", "\n");
  if (current === body) continue;
  if (check) {
    console.error(`stale: ${path}`);
    stale = true;
  } else {
    await Deno.writeTextFile(path, body);
    console.log(`wrote ${path}`);
  }
}
if (stale) {
  console.error("Run: deno run -A scripts/bundle-sidecar.ts");
  Deno.exit(1);
}
