import { afterEach, describe, expect, it } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { buildThirdPartyNotices, writeThirdPartyNotices } from "./generate-third-party-notices";

const SCRIPT = join(import.meta.dir, "generate-third-party-notices.ts");
const LICENSES_DIR = join(import.meta.dir, "third-party-licenses");
const roots: string[] = [];

afterEach(() => {
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function tempRoot(label = "fixture"): string {
    const root = mkdtempSync(join(tmpdir(), `mc-notices-${label}-`));
    roots.push(root);
    return root;
}

function putFiles(base: string, files: Record<string, string>): void {
    for (const [rel, content] of Object.entries(files)) {
        const path = join(base, rel);
        mkdirSync(dirname(path), { recursive: true });
        writeFileSync(path, content);
    }
}

function putDep(
    root: string,
    relDir: string,
    pkg: Record<string, unknown>,
    files: Record<string, string> = {},
): string {
    const dir = join(root, relDir);
    mkdirSync(dir, { recursive: true });
    putFiles(dir, { "package.json": JSON.stringify(pkg), ...files });
    return dir;
}

function putApp(
    root: string,
    bundles: Record<string, string>,
    extra: Record<string, unknown> = {},
): string {
    const dir = join(root, "packages", "app");
    putFiles(dir, {
        "package.json": JSON.stringify({
            name: "@cortexkit/test-app",
            version: "1.0.0",
            license: "MIT",
            files: ["dist"],
            ...extra,
        }),
        ...bundles,
    });
    return dir;
}

function section(markdown: string, heading: string): string {
    const parts = markdown.split(/^## /m).slice(1);
    const found = parts.find((p) => p.split("\n", 1)[0] === heading);
    return found ? `## ${found}` : "";
}

function runCli(packageDir: string): { code: number; stderr: string } {
    const proc = Bun.spawnSync([process.execPath, SCRIPT, packageDir], {
        stdout: "pipe",
        stderr: "pipe",
    });
    return { code: proc.exitCode, stderr: Buffer.from(proc.stderr).toString("utf8") };
}

const MIT_TEXT =
    "MIT License\n\nCopyright (c) Test Author\n\nPermission is hereby granted, free of charge, to any person obtaining a copy...";
const MIT_BODY =
    "Permission is hereby granted, free of charge, to any person obtaining a copy";

describe("generate-third-party-notices", () => {
    it("lists bundled packages with name, version, link, licence id, full text and NOTICE", () => {
        const root = tempRoot();
        putDep(root, "node_modules/alpha", {
            name: "alpha",
            version: "1.2.3",
            license: "MIT",
            repository: { type: "git", url: "git+https://github.com/example/alpha.git" },
        }, { "LICENSE": MIT_TEXT, "NOTICE": "Alpha Notice\nKeep this attribution." });
        putDep(root, "node_modules/.bun/@scope+beta@2.0.0/node_modules/@scope/beta", {
            name: "@scope/beta",
            version: "2.0.0",
            license: { type: "BSD-3-Clause" },
            homepage: "https://beta.example.com",
        }, { "LICENSE.md": "BSD THREE CLAUSE FULL TEXT" });
        const app = putApp(root, {
            "dist/index.js": [
                "// ../../node_modules/alpha/src/a.js\nvar a = 1;",
                "// ../../node_modules/.bun/@scope+beta@2.0.0/node_modules/@scope/beta/index.js\nvar b = 2;",
            ].join("\n"),
        });

        const out = buildThirdPartyNotices({ packageDir: app });
        const alpha = section(out, "alpha");
        expect(alpha).toContain("- Version: 1.2.3");
        expect(alpha).toContain("- Link: https://github.com/example/alpha");
        expect(alpha).toContain("- License: MIT");
        expect(alpha).toContain(MIT_TEXT);
        expect(alpha).toContain("### NOTICE\n\nAlpha Notice\nKeep this attribution.");

        const beta = section(out, "@scope/beta");
        expect(beta).toContain("- Version: 2.0.0");
        expect(beta).toContain("- Link: https://beta.example.com");
        expect(beta).toContain("- License: BSD-3-Clause");
        expect(beta).toContain("BSD THREE CLAUSE FULL TEXT");
        expect(beta).not.toContain("### NOTICE");
    });

    it("lists both versions when two versions of a package are bundled", () => {
        const root = tempRoot();
        for (const v of ["1.0.0", "2.0.0"]) {
            putDep(root, `node_modules/.bun/multi@${v}/node_modules/multi`, {
                name: "multi", version: v, license: "MIT",
            }, { LICENSE: `LICENSE TEXT FOR ${v}` });
        }
        const app = putApp(root, {
            "dist/index.js": [
                "// ../../node_modules/.bun/multi@2.0.0/node_modules/multi/index.js\nvar m2 = 2;",
                "// ../../node_modules/.bun/multi@1.0.0/node_modules/multi/index.js\nvar m1 = 1;",
            ].join("\n"),
        });
        const out = buildThirdPartyNotices({ packageDir: app });
        expect(out).toContain("LICENSE TEXT FOR 1.0.0");
        expect(out).toContain("LICENSE TEXT FOR 2.0.0");
        expect(section(out, "multi")).toContain("- Version: 1.0.0");
        expect(out.indexOf("- Version: 1.0.0")).toBeLessThan(out.indexOf("- Version: 2.0.0"));
    });

    it("excludes dependencies that stay external, non-published files and @cortexkit/* packages", () => {
        const root = tempRoot();
        putDep(root, "node_modules/external-only", { name: "external-only", version: "9.0.0", license: "MIT" }, { LICENSE: "EXTERNAL LICENSE" });
        putDep(root, "node_modules/@cortexkit/ours", { name: "@cortexkit/ours", version: "1.0.0", license: "MIT" });
        putDep(root, "node_modules/unpublished-dep", { name: "unpublished-dep", version: "1.0.0", license: "MIT" }, { LICENSE: "UNPUBLISHED LICENSE" });
        const app = putApp(root, {
            "dist/index.js": [
                'import thing from "external-only";',
                "// ../../node_modules/@cortexkit/ours/dist/index.js\nvar ours = 1;",
                "// src/own.ts\nvar own = 2;",
            ].join("\n"),
            // Not in package.json `files` and outside `dist`: must not be scanned.
            "src/private.ts": "// ../../node_modules/unpublished-dep/index.js\nvar hidden = 1;",
        }, { dependencies: { "external-only": "^9.0.0" } });

        const out = buildThirdPartyNotices({ packageDir: app });
        expect(out).not.toContain("EXTERNAL LICENSE");
        expect(section(out, "external-only")).toBe("");
        expect(section(out, "@cortexkit/ours")).toBe("");
        expect(section(out, "unpublished-dep")).toBe("");
    });

    it("scans dist/v2, transformers builds and compiled TUI entries listed in files", () => {
        const root = tempRoot();
        const names = ["web-pkg", "wasm-pkg", "v2-pkg", "tui-pkg"];
        for (const name of names) {
            putDep(root, `node_modules/${name}`, { name, version: "1.0.0", license: "MIT" }, { LICENSE: `TEXT OF ${name}` });
        }
        const app = putApp(root, {
            "dist/transformers-web.js": "// ../../node_modules/web-pkg/index.js\n",
            "dist/transformers-node-wasm.js": "// ../../node_modules/wasm-pkg/index.js\n",
            "dist/v2/transformers-node-wasm.js": "// ../../node_modules/v2-pkg/index.js\n",
            "src/tui-compiled/entry.tsx": "// ../../node_modules/tui-pkg/index.js\n",
        }, { files: ["dist", "src/tui-compiled"] });

        const out = buildThirdPartyNotices({ packageDir: app });
        for (const name of names) expect(section(out, name)).toContain(`TEXT OF ${name}`);
    });

    it("detects packages inlined inside a prebuilt bundle via Bundled license information blocks", () => {
        const root = tempRoot();
        putDep(root, "node_modules/host-lib", { name: "host-lib", version: "1.0.0", license: "MIT" }, { LICENSE: MIT_TEXT });
        // Embedded copy nested under host-lib, plus a decoy hoisted version of the same name.
        putDep(root, "node_modules/host-lib/node_modules/onnxruntime-web", {
            name: "onnxruntime-web", version: "1.31.0-dev.test", license: "MIT",
            repository: "https://github.com/microsoft/onnxruntime.git",
        }, { "dist/ort.webgpu.bundle.min.mjs": "export default 1;" });
        putDep(root, "node_modules/onnxruntime-web", {
            name: "onnxruntime-web", version: "9.9.9", license: "MIT",
        }, { "dist/ort.webgpu.bundle.min.mjs": "export default 9;" });

        const app = putApp(root, {
            "dist/transformers.node.js": [
                "// ../../node_modules/host-lib/dist/index.js\nvar host = 1;",
                "/*! Bundled license information:\n\nonnxruntime-web/dist/ort.webgpu.bundle.min.mjs:\n  (*!\n   * ONNX Runtime Web v1.31.0-dev.test\n   * Copyright (c) Microsoft Corporation. All rights reserved.\n   * Licensed under the MIT License.\n   *)\n*/",
            ].join("\n"),
        });
        const out = buildThirdPartyNotices({ packageDir: app });
        const ort = section(out, "onnxruntime-web");
        expect(ort).toContain("- Version: 1.31.0-dev.test");
        expect(out).not.toContain("- Version: 9.9.9");
        // Ships no LICENSE file: MIT text comes from the recorded upstream fallback.
        expect(ort).toContain("Source: https://github.com/microsoft/onnxruntime/blob/v1.30.0/LICENSE");
        expect(ort).toContain("Copyright (c) Microsoft Corporation");
        expect(ort).toContain(MIT_BODY);
    });

    it("uses recorded upstream text when package.json names a standard licence but ships no text", () => {
        const root = tempRoot();
        putDep(root, "node_modules/onnxruntime-common", {
            name: "onnxruntime-common", version: "1.30.0", license: "MIT",
            repository: "https://github.com/Microsoft/onnxruntime.git",
        });
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/onnxruntime-common/dist/esm/index.js\n" });
        const out = buildThirdPartyNotices({ packageDir: app });
        expect(section(out, "onnxruntime-common")).toContain("Copyright (c) Microsoft Corporation");
        expect(section(out, "onnxruntime-common")).toContain(MIT_BODY);
        // Fallback texts exist on disk for every mapped package.
        for (const file of ["onnxruntime-MIT.txt", "opencode-MIT.txt", "pi-mono-MIT.txt", "langchain-textsplitters-MIT.txt", "ai-tokenizer-MIT.txt", "spleen-BSD-2-Clause.txt"]) {
            expect(readFileSync(join(LICENSES_DIR, file), "utf8")).toContain("Source: ");
        }
    });

    it("stops when licence text is missing and names the package (function and CLI build step)", () => {
        const root = tempRoot();
        putDep(root, "node_modules/no-text-pkg", { name: "no-text-pkg", version: "3.1.4", license: "MIT" });
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/no-text-pkg/index.js\n" });
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/no-text-pkg/);

        const cli = runCli(app);
        expect(cli.code).not.toBe(0);
        expect(cli.stderr).toContain("no-text-pkg");
        expect(() => readFileSync(join(app, "THIRD_PARTY_NOTICES.md"), "utf8")).toThrow();
    });

    it("stops when a mapped fallback file is missing and names the package", () => {
        const root = tempRoot();
        putDep(root, "node_modules/onnxruntime-common", { name: "onnxruntime-common", version: "1.30.0", license: "MIT" });
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/onnxruntime-common/index.js\n" });
        const emptyLicenses = join(root, "empty-licenses");
        mkdirSync(emptyLicenses, { recursive: true });
        expect(() => buildThirdPartyNotices({ packageDir: app, licensesDir: emptyLicenses })).toThrow(/onnxruntime-common/);
    });

    it("stops on unknown or missing licences even when a licence file ships", () => {
        const root = tempRoot();
        putDep(root, "node_modules/odd-license", { name: "odd-license", version: "1.0.0", license: "LicenseRef-Proprietary" }, { LICENSE: "Custom terms" });
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/odd-license/index.js\n" });
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/odd-license/);

        rmSync(join(root, "node_modules/odd-license/package.json"));
        putDep(root, "node_modules/no-field", { name: "no-field", version: "1.0.0" }, { LICENSE: MIT_TEXT });
        writeFileSync(join(app, "dist/index.js"), "// ../../node_modules/no-field/index.js\n");
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/no-field/);
    });

    for (const license of ["GPL-3.0", "GPL-2.0-only", "AGPL-3.0", "LGPL-3.0", "SSPL-1.0", "Sustainable Use License", "(MIT OR GPL-3.0)"]) {
        it(`stops on copyleft licence ${license} with the package's name`, () => {
            const root = tempRoot();
            putDep(root, "node_modules/restricted-lib", { name: "restricted-lib", version: "1.0.0", license }, { LICENSE: "Full licence text" });
            const app = putApp(root, { "dist/index.js": "// ../../node_modules/restricted-lib/index.js\n" });
            expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/restricted-lib/);
            expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/uses copyleft licence/);
            const cli = runCli(app);
            expect(cli.code).not.toBe(0);
            expect(cli.stderr).toContain("restricted-lib");
        });
    }

    it("stops on copyleft even when fallback text exists or package.json mislabels the licence", () => {
        const root = tempRoot();
        // Copyleft must stop in every case, even where a fallback file is mapped.
        putDep(root, "node_modules/onnxruntime-common", { name: "onnxruntime-common", version: "1.0.0", license: "GPL-3.0" });
        putDep(root, "node_modules/mislabelled", { name: "mislabelled", version: "1.0.0", license: "MIT" }, {
            LICENSE: "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007",
        });
        const app = putApp(root, {
            "dist/index.js": "// ../../node_modules/onnxruntime-common/index.js\n",
        });
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/onnxruntime-common/);
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/uses copyleft licence/);

        writeFileSync(join(app, "dist/index.js"), "// ../../node_modules/mislabelled/index.js\n");
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/mislabelled/);
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/uses copyleft licence/);
    });

    it("produces identical bytes for the same input across directories and creation order (sorted, no dates, no local paths)", () => {
        const make = (label: string, reverse: boolean): string => {
            const root = tempRoot(label);
            const pkgs = [
                { name: "zeta", dir: "node_modules/zeta", version: "1.0.0", text: "ZETA LICENSE" },
                { name: "alpha", dir: "node_modules/alpha", version: "1.0.0", text: "ALPHA LICENSE" },
            ];
            for (const p of reverse ? [...pkgs].reverse() : pkgs) {
                putDep(root, p.dir, { name: p.name, version: p.version, license: "MIT" }, { LICENSE: p.text });
            }
            const lines = (reverse ? [...pkgs].reverse() : pkgs).map((p) => `// ../../${p.dir}/index.js\nvar v = 1;`);
            // Put banners in an order opposite to package-name order on one run.
            const app = putApp(root, { "dist/index.js": lines.join("\n") });
            return writeThirdPartyNotices({ packageDir: app });
        };
        const firstPath = make("first", false);
        const secondPath = make("second-location", true);
        const first = readFileSync(firstPath, "utf8");
        const second = readFileSync(secondPath, "utf8");
        expect(first).toBe(second);
        expect(first).toContain("ZETA LICENSE");
        expect(first).toContain("ALPHA LICENSE");
        expect(first.indexOf("## alpha")).toBeLessThan(first.indexOf("## zeta"));
        expect(first).not.toContain(tmpdir());
        expect(first).not.toContain("node_modules/zeta/");
        expect(first).not.toMatch(/\b20\d\d-\d\d-\d\d\b/);

        // CRLF licence files must not change output bytes on Windows checkouts.
        const root = tempRoot("crlf");
        putDep(root, "node_modules/crlf-pkg", { name: "crlf-pkg", version: "1.0.0", license: "MIT" }, { LICENSE: "Line one\r\nLine two\r\n" });
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/crlf-pkg/index.js\n" });
        const lf = buildThirdPartyNotices({ packageDir: app });
        writeFileSync(join(root, "node_modules/crlf-pkg/LICENSE"), "Line one\nLine two\n");
        expect(buildThirdPartyNotices({ packageDir: app })).toBe(lf);
    });

    it("lists fixed vendored source attributions only for packages bundling the matching source file", () => {
        const root = tempRoot();
        const bare = putApp(root, { "dist/index.js": "// src/own.ts\nvar a = 1;\n" });
        const bareOut = buildThirdPartyNotices({ packageDir: bare });
        for (const heading of ["@langchain/textsplitters", "OpenCode", "pi-mono", "ai-tokenizer", "Spleen"]) {
            expect(section(bareOut, heading)).toBe("");
        }

        const app = putApp(root, {
            "dist/index.js": [
                "// ../plugin/src/features/magic-context/overflow-detection.ts\nvar a = 1;",
                "// src/features/magic-context/recursive-text-splitter.ts\nvar b = 2;",
                "// ../plugin/src/hooks/magic-context/token-count-exact.ts\nvar c = 3;",
            ].join("\n"),
        });
        const out = buildThirdPartyNotices({ packageDir: app });
        expect(section(out, "OpenCode")).toContain("Copyright (c) 2025 opencode");
        expect(section(out, "OpenCode")).toContain(MIT_BODY);
        const pi = section(out, "pi-mono");
        expect(pi).toContain("Copyright (c) 2025 Mario Zechner");
        expect(pi).toContain("Copyright (c) 2026 Earendil Inc.");
        expect(pi).toContain("- License: MIT");
        const lc = section(out, "@langchain/textsplitters");
        expect(lc).toContain("Copyright (c) LangChain, Inc.");
        expect(lc).toContain("- Link: https://github.com/langchain-ai/langchainjs");
        expect(section(out, "ai-tokenizer")).toContain("Copyright (c) 2025 Coder Technologies Inc.");
        // Spleen marker was not bundled into this fixture.
        expect(section(out, "Spleen")).toBe("");

        writeFileSync(join(app, "dist/index.js"), "// src/features/magic-context/mural/mural-font.generated.ts\n");
        const spleen = section(buildThirdPartyNotices({ packageDir: app }), "Spleen");
        expect(spleen).toContain("- License: BSD-2-Clause");
        expect(spleen).toContain("Copyright (c) 2018-2026, Frederic Cambus");
        expect(spleen).toContain("All rights reserved.");
        expect(spleen).toContain("Redistribution and use in source and binary forms");
    });

    it("fails closed when a module banner names a package that is not installed", () => {
        const root = tempRoot();
        const app = putApp(root, { "dist/index.js": "// ../../node_modules/ghost-pkg/index.js\n" });
        expect(() => buildThirdPartyNotices({ packageDir: app })).toThrow(/ghost-pkg/);
    });
});
