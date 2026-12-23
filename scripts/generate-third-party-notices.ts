#!/usr/bin/env bun
/**
 * Writes THIRD_PARTY_NOTICES.md for one published package from its built JavaScript.
 *
 * Bun puts a `// <source path>` banner above each bundled module, so scanning the
 * JavaScript named by package.json `files` finds the npm packages whose code is in
 * the bundles — not packages npm merely installs beside us (external imports leave
 * no module banner), and not our own @cortexkit/* packages. Third-party code ported
 * into our own source files has no module banner; VENDORED lists those by source file.
 *
 * Copyleft, unknown or missing licences stop the build. Packages that declare a
 * standard licence in package.json but ship no licence file use FALLBACK_LICENSES:
 * verbatim upstream licence texts in third-party-licenses/ beside this script,
 * each starting with a Source line recording where the text came from.
 */
import { existsSync, readdirSync, readFileSync, realpathSync, statSync, writeFileSync } from "node:fs";
import { isAbsolute, dirname, join, resolve } from "node:path";

type Pkg = Record<string, unknown>;
type NoticeOptions = { packageDir: string; licensesDir?: string };
const DEFAULT_LICENSES_DIR = join(import.meta.dir, "third-party-licenses");
const STANDARD = new Set("0BSD Apache-2.0 BSD-2-Clause BSD-3-Clause CC0-1.0 ISC MIT MIT-0 Unlicense Zlib".split(" "));
const COPYLEFT_ID = /\b(?:AGPL|LGPL|GPL|SSPL)(?:v\d+(?:\.\d+)?|-[\w.+-]+)?\b|GNU (?:Affero |Lesser )?General Public License|Server Side Public License|Sustainable Use Licen[cs]e/i;
const COPYLEFT_TEXT = /GNU (?:Affero |Lesser )?General Public License|Server Side Public License|Sustainable Use Licen[cs]e/i;
const BANNER = /^\/\/ ([^\s]+)[ \t]*$/gm;
// Upstream prebundles (e.g. @huggingface/transformers) inline further packages whose
// module banners Bun cannot emit; their Bundled license information blocks name them.
const BUNDLED_NOTICE = /\/\*!\s*Bundled license information:([\s\S]*?)\*\//g;
const BUNDLED_ENTRY = /^\s*([^\s:*]+\/[^\n:]+):\s*$/gm;

const FALLBACK_LICENSES: Record<string, { file: string; link: string }> = {
    "@opencode-ai/plugin": { file: "opencode-MIT.txt", link: "https://github.com/sst/opencode" },
    "onnxruntime-common": { file: "onnxruntime-MIT.txt", link: "https://github.com/microsoft/onnxruntime" },
    "onnxruntime-web": { file: "onnxruntime-MIT.txt", link: "https://github.com/microsoft/onnxruntime" },
};

// Third-party code ported into our src/ files; `marker` (the source file's banner
// suffix) keeps an entry out of packages that do not bundle that source file.
const VENDORED = [
    { name: "@langchain/textsplitters", version: "1.0.1", license: "MIT", link: "https://github.com/langchain-ai/langchainjs", marker: "src/features/magic-context/recursive-text-splitter.ts", file: "langchain-textsplitters-MIT.txt" },
    { name: "OpenCode", version: "unknown", license: "MIT", link: "https://github.com/sst/opencode", marker: "src/features/magic-context/overflow-detection.ts", file: "opencode-MIT.txt" },
    { name: "pi-mono", version: "unknown", license: "MIT", link: "https://github.com/earendil-works/pi-mono", marker: "src/features/magic-context/overflow-detection.ts", file: "pi-mono-MIT.txt" },
    { name: "ai-tokenizer", version: "1.0.6", license: "MIT", link: "https://github.com/coder/ai-tokenizer", marker: "src/hooks/magic-context/token-count-exact.ts", file: "ai-tokenizer-MIT.txt" },
    { name: "Spleen", version: "5x8", license: "BSD-2-Clause", link: "https://github.com/fcambus/spleen", marker: "src/features/magic-context/mural/mural-font.generated.ts", file: "spleen-BSD-2-Clause.txt" },
];

const str = (v: unknown): string => (typeof v === "string" ? v : "");
const readText = (p: string): string => readFileSync(p, "utf8").replace(/\r\n/g, "\n").trim();
const readPkg = (dir: string): Pkg => JSON.parse(readFileSync(join(dir, "package.json"), "utf8")) as Pkg;
// Code-unit order: localeCompare would tie output bytes to the host's ICU/locale.
const cmp = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);

function publishedFiles(packageDir: string, pkg: Pkg): string[] {
    const listed = Array.isArray(pkg.files) ? pkg.files.filter((e): e is string => typeof e === "string" && !e.startsWith("!")) : [];
    const found = new Set<string>();
    const visit = (p: string): void => {
        if (!existsSync(p)) return;
        if (statSync(p).isDirectory()) for (const n of readdirSync(p).sort(cmp)) visit(join(p, n));
        else if (/\.(?:[cm]?js|jsx|ts|tsx)$/.test(p) && !/\.d\.[cm]?ts$/.test(p)) found.add(p);
    };
    for (const entry of new Set([...listed, "dist"])) visit(join(packageDir, entry));
    return [...found].sort(cmp);
}

function licenseLabel(pkg: Pkg): string {
    const raw = pkg.license ?? pkg.licenses;
    const one = (v: unknown): string => str(v) || (v && typeof v === "object" ? str((v as Pkg).type) : "");
    return Array.isArray(raw) ? raw.map(one).filter(Boolean).join(" OR ") : one(raw).trim();
}

function packageLink(pkg: Pkg, fallback?: string): string {
    const repo = pkg.repository;
    const url = str(repo) || (repo && typeof repo === "object" ? str((repo as Pkg).url) : "");
    if (url) return url.replace(/^git\+/, "").replace(/^git:\/\//, "https://").replace(/^git@github\.com:/, "https://github.com/").replace(/^github:/, "https://github.com/").replace(/\.git$/, "");
    return str(pkg.homepage) || fallback || `https://www.npmjs.com/package/${str(pkg.name)}`;
}

function packageBody(dir: string, dep: Pkg, licensesDir: string): string {
    const name = str(dep.name), version = str(dep.version) || "unknown", label = licenseLabel(dep);
    const copyleft = (): Error => new Error(`Bundled package ${name}@${version} uses copyleft licence (${label || "see licence text"})`);
    if (COPYLEFT_ID.test(label)) throw copyleft();
    const files = readdirSync(dir).filter((f) => statSync(join(dir, f)).isFile());
    const texts = files.filter((f) => /^(?:licen[cs]e|copying)(?:[._-].*)?$/i.test(f)).sort(cmp).map((f) => readText(join(dir, f)));
    if (texts.some((t) => COPYLEFT_TEXT.test(t))) throw copyleft();
    const tokens = label.split(/\s+(?:OR|AND)\s+|[()]/).map((t) => t.trim()).filter(Boolean);
    if (tokens.length === 0 || !tokens.every((t) => STANDARD.has(t))) {
        throw new Error(`Bundled package ${name}@${version} has unknown licence "${label || "(missing)"}"`);
    }
    let fallbackLink: string | undefined;
    if (texts.length === 0) {
        const fb = FALLBACK_LICENSES[name];
        if (!fb || !existsSync(join(licensesDir, fb.file))) {
            throw new Error(`Bundled package ${name}@${version} ships no licence file (declared ${label}) and no upstream licence text is recorded for it`);
        }
        texts.push(readText(join(licensesDir, fb.file)));
        fallbackLink = fb.link;
    }
    const notices = files.filter((f) => /^notice(?:[._-].*)?$/i.test(f)).sort(cmp).map((f) => readText(join(dir, f))).join("\n\n");
    const meta = `- Version: ${version}\n- Link: ${packageLink(dep, fallbackLink)}\n- License: ${label}`;
    return `${meta}\n\n${texts.join("\n\n")}${notices ? `\n\n### NOTICE\n\n${notices}` : ""}`;
}

// Resolve a package embedded inside another package's prebuilt file by walking
// ancestor node_modules directories from every package already known to be bundled.
function resolveEmbedded(name: string, subpath: string, version: string, fromDirs: string[]): string | undefined {
    const candidates = new Set<string>();
    for (const start of fromDirs) {
        for (let dir = resolve(start); ; dir = dirname(dir)) {
            const pkgDir = join(dir, "node_modules", name);
            if (existsSync(join(pkgDir, "package.json")) && existsSync(join(pkgDir, subpath))) {
                candidates.add(realpathSync(pkgDir));
            }
            if (dirname(dir) === dir) break;
        }
    }
    return [...candidates].filter((c) => !version || str(readPkg(c).version) === version).sort(cmp)[0];
}

export function buildThirdPartyNotices(options: NoticeOptions): string {
    const packageDir = resolve(options.packageDir), licensesDir = options.licensesDir ?? DEFAULT_LICENSES_DIR;
    const bundled = new Map<string, { dir: string; pkg: Pkg }>(), seenDirs = new Set<string>(), sourceBanners: string[] = [];
    const embedded: { name: string; subpath: string; version: string }[] = [];
    const addDir = (realDir: string): void => {
        if (seenDirs.has(realDir)) return;
        seenDirs.add(realDir);
        const found = readPkg(realDir);
        const key = `${str(found.name)}@${str(found.version)}`;
        if (!bundled.has(key)) bundled.set(key, { dir: realDir, pkg: found });
    };
    for (const file of publishedFiles(packageDir, readPkg(packageDir))) {
        const code = readFileSync(file, "utf8");
        for (const m of code.matchAll(BANNER)) {
            const norm = m[1].replace(/\\/g, "/");
            if (!norm.includes("node_modules/")) sourceBanners.push(norm);
            const parts = norm.split("/"), idx = parts.lastIndexOf("node_modules");
            if (idx < 0 || !parts[idx + 1]) continue;
            const first = parts[idx + 1], scoped = first.startsWith("@");
            if (scoped && !parts[idx + 2]) continue;
            const name = scoped ? `${first}/${parts[idx + 2]}` : first;
            if (name.startsWith("@cortexkit/")) continue;
            const relRoot = parts.slice(0, scoped ? idx + 3 : idx + 2).join("/");
            const candidates = isAbsolute(relRoot) ? [relRoot] : [resolve(packageDir, relRoot), resolve(process.cwd(), relRoot)];
            const dir = candidates.find((c) => existsSync(join(c, "package.json")) && readPkg(c).name === name);
            if (!dir) throw new Error(`Bundled module path "${norm}" in ${file} does not locate package "${name}"`);
            addDir(realpathSync(dir));
        }
        for (const block of code.matchAll(BUNDLED_NOTICE)) {
            const entries = [...block[1].matchAll(BUNDLED_ENTRY)].map((m) => m[1]);
            const ver = entries.length === 1 ? block[1].match(/\bv(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/)?.[1] ?? "" : "";
            for (const entry of entries) {
                const parts = entry.split("/");
                const len = parts[0].startsWith("@") ? 2 : 1;
                const name = parts.slice(0, len).join("/"), subpath = parts.slice(len).join("/");
                if (!name.startsWith("@cortexkit/") && subpath) embedded.push({ name, subpath, version: ver });
            }
        }
    }
    for (const item of embedded) {
        const dir = resolveEmbedded(item.name, item.subpath, item.version, [...seenDirs, packageDir]);
        if (!dir) throw new Error(`Embedded bundled package "${item.name}" (${item.version || "unknown version"}) could not be located`);
        addDir(dir);
    }
    const entries: { sort: string; text: string }[] = [];
    for (const { dir, pkg: dep } of bundled.values()) {
        entries.push({ sort: `${str(dep.name)}\0${str(dep.version)}`, text: `## ${str(dep.name)}\n\n${packageBody(dir, dep, licensesDir)}` });
    }
    for (const v of VENDORED) {
        if (!sourceBanners.some((b) => b.endsWith(v.marker))) continue;
        const meta = `- Version: ${v.version}\n- Link: ${v.link}\n- License: ${v.license}\n- Origin: Source file ${v.marker}`;
        entries.push({ sort: `${v.name}\0${v.version}`, text: `## ${v.name}\n\n${meta}\n\n${readText(join(licensesDir, v.file))}` });
    }
    entries.sort((a, b) => cmp(a.sort, b.sort));
    const header = "# Third-Party Notices\n\nThis package includes code from the open source projects listed below. Packages installed alongside this package by npm carry their own licences.";
    return `${header}\n\n${entries.map((e) => e.text).join("\n\n---\n\n")}\n`;
}

export function writeThirdPartyNotices(options: NoticeOptions): string {
    const out = join(resolve(options.packageDir), "THIRD_PARTY_NOTICES.md");
    writeFileSync(out, buildThirdPartyNotices(options), "utf8");
    return out;
}

if (import.meta.main) {
    try {
        const target = resolve(process.argv[2] ?? process.cwd());
        writeThirdPartyNotices({ packageDir: target });
        console.log(`third-party notices: wrote ${join(target, "THIRD_PARTY_NOTICES.md")}`);
    } catch (error) {
        console.error(error instanceof Error ? error.message : String(error));
        process.exit(1);
    }
}
