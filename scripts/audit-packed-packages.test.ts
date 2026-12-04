import { describe, expect, it } from "bun:test";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { resolve } from "node:path";
import ts from "../packages/plugin/node_modules/typescript/lib/typescript.js";
import {
    auditPackedReport,
    type AuditReport,
    classifyHighFindings,
    inspectPackedPackage,
} from "./audit-packed-packages";

const ROOT = "@cortexkit/opencode-magic-context";
const advisory = (id: string) => ({
    source: 1,
    title: "toml-node advisory",
    url: `https://github.com/advisories/${id}`,
});

function forbiddenSourceImport(path: string, code: string): string | undefined {
    const file = ts.createSourceFile(path, code, ts.ScriptTarget.Latest);
    function visit(node: ts.Node): string | undefined {
        let specifier: ts.Node | undefined;
        let typeOnly = false;
        if (ts.isImportDeclaration(node)) {
            specifier = node.moduleSpecifier;
            typeOnly = node.importClause?.isTypeOnly === true;
        } else if (ts.isExportDeclaration(node)) {
            specifier = node.moduleSpecifier;
            typeOnly = node.isTypeOnly;
        } else if (ts.isImportEqualsDeclaration(node) && ts.isExternalModuleReference(node.moduleReference)) {
            specifier = node.moduleReference.expression;
            typeOnly = node.isTypeOnly;
        } else if (ts.isImportTypeNode(node) && ts.isLiteralTypeNode(node.argument)) {
            specifier = node.argument.literal;
            typeOnly = true;
        } else if (ts.isCallExpression(node) && (
            node.expression.kind === ts.SyntaxKind.ImportKeyword ||
            (ts.isIdentifier(node.expression) && node.expression.text === "require")
        )) {
            specifier = node.arguments[0];
        }
        if (specifier && ts.isStringLiteralLike(specifier)) {
            const name = specifier.text;
            if (name === "cross-spawn" || name.startsWith("cross-spawn/")) return name;
            if (!typeOnly && (name === "@opencode-ai/sdk" || name.startsWith("@opencode-ai/sdk/"))) return name;
        }
        return ts.forEachChild(node, visit);
    }
    return visit(file);
}

describe("published npm package sources", () => {
    it("flags a fixture with a runtime SDK import but accepts import type", () => {
        const path = "fixture.ts";
        expect(forbiddenSourceImport(path, 'import { Config } from "@opencode-ai/sdk/v2";')).toBe("@opencode-ai/sdk/v2");
        expect(forbiddenSourceImport(path, 'import type { Config } from "@opencode-ai/sdk/v2";')).toBeUndefined();
        expect(forbiddenSourceImport(path, 'const sdk = require("@opencode-ai/sdk");')).toBe("@opencode-ai/sdk");
        expect(forbiddenSourceImport(path, 'type Config = import("@opencode-ai/sdk").Config;')).toBeUndefined();
        expect(forbiddenSourceImport(path, 'import type { SpawnOptions } from "cross-spawn";')).toBe("cross-spawn");
    });

    it("uses the SDK only for types and never imports cross-spawn", async () => {
        const root = resolve(import.meta.dir, "..");
        const sources = new Bun.Glob("**/*.{ts,tsx,mts,cts,js,jsx,mjs,cjs}");
        const paths = ["packages/plugin/index.js", "packages/plugin/tui.js"];
        // The plugin, Pi extension and CLI publish bundles from src. The plugin
        // also ships source entry points and bundles code from retina-local-fs.
        for (const name of ["plugin", "pi-plugin", "cli", "retina-local-fs"]) {
            const directory = `packages/${name}/src`;
            for (const path of sources.scanSync({ cwd: resolve(root, directory) })) {
                if (/\.(?:test|spec)\.[^.]+$/.test(path) || path.split("/").includes("__tests__")) continue;
                paths.push(`${directory}/${path}`);
            }
        }
        const violations: string[] = [];
        for (const path of paths) {
            const name = forbiddenSourceImport(path, await Bun.file(resolve(root, path)).text());
            if (name) violations.push(`${path}: ${name}`);
        }
        expect(violations).toEqual([]);
    });
});
const TOML_ADVISORIES = [
    "GHSA-4qx8-w7c3-pj3p",
    "GHSA-9j65-hcg3-gc64",
    "GHSA-9qmh-m7c6-f92p",
    "GHSA-h895-cgqg-jf52",
].map(advisory);

/**
 * The shape npm audit reports for the packed plugin: three advisories since
 * 2026-10-23 and the prototype-pollution one since 2026-11-11.
 */
function tomlChain(): NonNullable<AuditReport["vulnerabilities"]> {
    return {
        toml: { severity: "high", via: [...TOML_ADVISORIES] },
        effect: { severity: "high", via: ["toml"] },
        "@opencode-ai/plugin": { severity: "high", via: ["effect"] },
        [ROOT]: { severity: "high", via: ["@opencode-ai/plugin"] },
    };
}

describe("packed audit exceptions", () => {
    it("accepts the documented toml advisories along OpenCode's plugin path", () => {
        const result = classifyHighFindings({ vulnerabilities: tomlChain() }, ROOT);
        expect(result.refused).toEqual([]);
        expect(result.accepted).toHaveLength(4);
        expect(result.unusedExceptions).toEqual(["zod", "effect", "cross-spawn"]);
    });

    it("refuses a toml advisory that is not on the list", () => {
        const vulnerabilities = tomlChain();
        vulnerabilities.toml = {
            severity: "high",
            via: [...TOML_ADVISORIES, advisory("GHSA-0000-0000-0000")],
        };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toContain("toml (high)");
        expect(result.refused).toContain(`${ROOT} (high)`);
    });

    it("refuses a new advisory on a package along the path", () => {
        const vulnerabilities = tomlChain();
        vulnerabilities.effect = { severity: "high", via: ["toml", advisory("GHSA-1111-1111-1111")] };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toContain("effect (high)");
        expect(result.refused).toContain("@opencode-ai/plugin (high)");
        expect(result.refused).toContain(`${ROOT} (high)`);
    });

    it("refuses toml reached through a package outside the documented path", () => {
        const vulnerabilities = tomlChain();
        vulnerabilities["some-other-dependency"] = { severity: "high", via: ["toml"] };
        vulnerabilities[ROOT] = { severity: "high", via: ["@opencode-ai/plugin", "some-other-dependency"] };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toContain("some-other-dependency (high)");
        expect(result.refused).toContain(`${ROOT} (high)`);
    });

    it("refuses an unrelated critical finding", () => {
        const vulnerabilities = { ...tomlChain(), lodash: { severity: "critical", via: [advisory("GHSA-x")] } };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toEqual(["lodash (critical)"]);
    });

    it("reports an exception that no longer matches anything", () => {
        const result = classifyHighFindings({ vulnerabilities: {} }, ROOT);
        expect(result.accepted).toEqual([]);
        expect(result.refused).toEqual([]);
        expect(result.unusedExceptions).toEqual(["toml", "zod", "effect", "cross-spawn"]);
    });

    /** The shape npm audit reported for the packed plugin on 2026-11-10. */
    const effectCookieAdvisory = (range = ">=4.0.0-beta.0 <4.0.0-beta.103") => ({
        source: 2,
        title: "Effect: Cookie attribute injection",
        url: "https://github.com/advisories/GHSA-chp3-j5qr-2vfr",
        severity: "moderate",
        range,
    });

    it("effect exception accepts its own advisory together with the toml path", () => {
        const vulnerabilities = tomlChain();
        vulnerabilities.effect = { severity: "high", via: [effectCookieAdvisory(), "toml"] };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toEqual([]);
        expect(result.accepted).toHaveLength(4);
        expect(result.unusedExceptions).toEqual(["zod", "cross-spawn"]);
    });

    it("effect exception refuses a widened advisory range", () => {
        const vulnerabilities = tomlChain();
        vulnerabilities.effect = {
            severity: "high",
            via: [effectCookieAdvisory(">=4.0.0-beta.0 <4.0.0-rc.120"), "toml"],
        };
        const result = classifyHighFindings({ vulnerabilities }, ROOT);
        expect(result.refused).toContain("effect (high)");
        expect(result.refused).toContain(`${ROOT} (high)`);
    });

    it("effect exception does not cover a second advisory or an unaccepted dependency", () => {
        const second = tomlChain();
        second.effect = {
            severity: "high",
            via: [effectCookieAdvisory(), advisory("GHSA-1111-1111-1111"), "toml"],
        };
        expect(classifyHighFindings({ vulnerabilities: second }, ROOT).refused).toContain("effect (high)");

        const otherDependency = tomlChain();
        otherDependency.effect = { severity: "high", via: [effectCookieAdvisory(), "toml", "some-parser"] };
        otherDependency["some-parser"] = { severity: "high", via: [advisory("GHSA-2222-2222-2222")] };
        expect(classifyHighFindings({ vulnerabilities: otherDependency }, ROOT).refused).toContain("effect (high)");

        const newToml = tomlChain();
        newToml.toml = { severity: "high", via: [...TOML_ADVISORIES, advisory("GHSA-0000-0000-0000")] };
        newToml.effect = { severity: "high", via: [effectCookieAdvisory(), "toml"] };
        expect(classifyHighFindings({ vulnerabilities: newToml }, ROOT).refused).toContain("effect (high)");
    });

    it("zod exception accepts only its documented advisory", () => {
        const chain = () => ({
            ...tomlChain(),
            zod: {
                severity: "high",
                via: [advisory("GHSA-mrhx-c7xc-m3w5")],
                nodes: ["node_modules/@opencode-ai/plugin/node_modules/zod"],
            },
            "@opencode-ai/plugin": { severity: "high", via: ["effect", "zod"] },
        });
        const accepted = classifyHighFindings({ vulnerabilities: chain() }, ROOT);
        expect(accepted.refused).toEqual([]);
        expect(accepted.accepted).toHaveLength(5);
        expect(accepted.unusedExceptions).toEqual(["effect", "cross-spawn"]);
        for (const name of ["zod", "@opencode-ai/plugin", ROOT]) {
            const vulnerabilities: NonNullable<AuditReport["vulnerabilities"]> = chain();
            vulnerabilities[name].via?.push(advisory("GHSA-new-advisory"));
            const result = classifyHighFindings({ vulnerabilities }, ROOT);
            expect(result.refused).toContain(`${name} (high)`);
            expect(result.refused).toContain(`${ROOT} (high)`);
        }
        const vulnerabilities = { ...chain(), unrelated: { severity: "critical", via: [advisory("GHSA-new")] } };
        expect(classifyHighFindings({ vulnerabilities }, ROOT).refused).toEqual(["unrelated (critical)"]);
    });

    it("zod exception accepts only OpenCode's nested dependency path", () => {
        const chain = (): NonNullable<AuditReport["vulnerabilities"]> => ({
            zod: {
                severity: "high",
                via: [advisory("GHSA-mrhx-c7xc-m3w5")],
                nodes: ["node_modules/@opencode-ai/plugin/node_modules/zod"],
            },
            "@opencode-ai/plugin": { severity: "high", via: ["zod"] },
            [ROOT]: { severity: "high", via: ["@opencode-ai/plugin"] },
        });
        for (const nodes of [
            [],
            ["node_modules/zod"],
            ["node_modules/some-other-dependency/node_modules/zod"],
            ["node_modules/@opencode-ai/plugin/node_modules/zod", "node_modules/zod"],
        ]) {
            const vulnerabilities = chain();
            vulnerabilities.zod.nodes = nodes;
            const result = classifyHighFindings({ vulnerabilities }, ROOT);
            expect(result.refused).toContain("zod (high)");
            expect(result.refused).toContain(`${ROOT} (high)`);
        }
        const missingNodes = chain();
        delete missingNodes.zod.nodes;
        expect(classifyHighFindings({ vulnerabilities: missingNodes }, ROOT).refused).toContain("zod (high)");
        for (const via of [["zod"], ["@opencode-ai/plugin", "zod"], ["some-other-dependency"]]) {
            const vulnerabilities = chain();
            vulnerabilities[ROOT].via = via;
            vulnerabilities["some-other-dependency"] = { severity: "high", via: ["zod"] };
            expect(classifyHighFindings({ vulnerabilities }, ROOT).refused).toContain(`${ROOT} (high)`);
        }
        const fixed = chain();
        delete fixed.zod;
        delete fixed["@opencode-ai/plugin"];
        delete fixed[ROOT];
        expect(classifyHighFindings({ vulnerabilities: fixed }, ROOT).unusedExceptions).toContain("zod");
    });

    /**
     * The report npm audit gives for the packed plugin. `advisories` is how many
     * of the three cross-spawn advisories it lists, in the order npm began
     * reporting them: one on 2026-12-01, the second and the third on 2026-12-04.
     * Every earlier report must stay accepted.
     */
    const injectionAdvisory = (id: string, severity: string, range: string, cwe: unknown) => ({
        ...advisory(id),
        title: "cross-spawn advisory",
        severity,
        range,
        cwe,
    });
    const crossSpawnChain = (advisories = 3): NonNullable<AuditReport["vulnerabilities"]> => ({
        ...tomlChain(),
        "cross-spawn": {
            severity: "critical",
            via: [
                injectionAdvisory("GHSA-ghv9-86vm-4v8m", "critical", ">=7.0.0 <7.1.0", ["CWE-78"]),
                injectionAdvisory("GHSA-m6qr-m48x-3xhh", "high", ">=7.0.4 <7.1.0", ["CWE-88"]),
                injectionAdvisory("GHSA-w3gc-668g-rf8f", "high", ">=7.0.0 <7.1.1", ["CWE-78"]),
            ].slice(0, advisories),
        },
        "@opencode-ai/sdk": { severity: "critical", via: ["cross-spawn"] },
        "@opencode-ai/plugin": { severity: "critical", via: ["@opencode-ai/sdk", "effect"] },
        [ROOT]: { severity: "critical", via: ["@opencode-ai/plugin", "@opencode-ai/sdk"] },
    });

    async function withTarball<T>(
        use: (tarball: Blob) => Promise<T>,
        path = "package/dist/index.js",
        code = 'const deps = { "@opencode-ai/sdk": "1.17.11" };',
    ): Promise<T> {
        const scratch = resolve(import.meta.dir, "../target/scratch");
        await mkdir(scratch, { recursive: true });
        const directory = await mkdtemp(`${scratch}/packed-audit-test-`);
        try {
            const tarball = resolve(directory, "package.tgz");
            await Bun.Archive.write(tarball, { [path]: code }, { compress: "gzip" });
            return await use(Bun.file(tarball));
        } finally {
            await rm(directory, { recursive: true, force: true });
        }
    }
    const packed = (path?: string, code?: string) => withTarball(inspectPackedPackage, path, code);
    const crossSpawnReport = (vulnerabilities = crossSpawnChain()): AuditReport => ({
        metadata: { vulnerabilities: { high: 2, critical: 4 } },
        vulnerabilities,
    });

    it("accepts the three published injection advisories on the SDK paths", async () => {
        const proof = await packed();
        expect(proof.failure).toBeNull();
        for (const advisories of [1, 2, 3]) {
            const result = classifyHighFindings(
                { vulnerabilities: crossSpawnChain(advisories) },
                ROOT,
                proof,
            );
            expect(result.refused).toEqual([]);
            expect(result.accepted).toHaveLength(6);
            expect(result.acceptedCrossSpawn).toHaveLength(advisories);
            expect(result.unusedExceptions).toEqual(["zod", "effect"]);
        }
    });

    it("accepts and prints a fourth injection advisory at a new range", async () => {
        const vulnerabilities = crossSpawnChain();
        vulnerabilities["cross-spawn"].via?.push(
            injectionAdvisory("GHSA-4444-4444-4444", "high", "<8.0.0", ["CWE-78"]),
        );
        const lines: string[] = [];
        await withTarball((tarball) =>
            auditPackedReport(crossSpawnReport(vulnerabilities), ROOT, tarball, (line) => lines.push(line)),
        );
        const reason = "because the packed plugin starts no process through the SDK";
        expect(lines.filter((line) => line.endsWith(reason))).toEqual([
            `[packed-audit] ${ROOT}: accepted GHSA-ghv9-86vm-4v8m severity=critical range=>=7.0.0 <7.1.0 cwe=CWE-78 ${reason}`,
            `[packed-audit] ${ROOT}: accepted GHSA-m6qr-m48x-3xhh severity=high range=>=7.0.4 <7.1.0 cwe=CWE-88 ${reason}`,
            `[packed-audit] ${ROOT}: accepted GHSA-w3gc-668g-rf8f severity=high range=>=7.0.0 <7.1.1 cwe=CWE-78 ${reason}`,
            `[packed-audit] ${ROOT}: accepted GHSA-4444-4444-4444 severity=high range=<8.0.0 cwe=CWE-78 ${reason}`,
        ]);
    });

    it("uses each audited package's own tarball proof", async () => {
        const findings = crossSpawnChain();
        const report: AuditReport = {
            metadata: { vulnerabilities: { critical: 2 } },
            vulnerabilities: {
                "cross-spawn": findings["cross-spawn"],
                "@opencode-ai/sdk": findings["@opencode-ai/sdk"],
            },
        };
        const lines: string[] = [];
        const log = (line: string) => lines.push(line);
        const used = await withTarball(
            (tarball) => auditPackedReport(report, "@example/clean", tarball, log),
            "package/dist/cli.js",
            "#!/usr/bin/env node\nexport {};",
        );
        expect(used.has("cross-spawn")).toBe(true);
        expect(lines.filter((line) =>
            line.startsWith("[packed-audit] @example/clean: accepted GHSA-") &&
            line.endsWith("because the packed package starts no process through the SDK"),
        )).toHaveLength(3);

        await expect(withTarball(
            (tarball) => auditPackedReport(report, "@example/runtime-sdk", tarball, log),
            "package/dist/runtime.js",
            '#!/usr/bin/env node\nimport "@opencode-ai/sdk/v2";',
        )).rejects.toThrow(
            "Packed package proof failed: package/dist/runtime.js: runtime import of @opencode-ai/sdk/v2",
        );
        expect(lines.some((line) => line.startsWith("[packed-audit] @example/runtime-sdk: accepted"))).toBe(false);
    });

    it("accepts an advisory carrying multiple allowed weakness ids", async () => {
        const vulnerabilities = crossSpawnChain();
        vulnerabilities["cross-spawn"].via?.push(
            injectionAdvisory("GHSA-4444-4444-4444", "high", "*", ["CWE-77", "CWE-88"]),
        );
        expect(classifyHighFindings({ vulnerabilities }, ROOT, await packed()).refused).toEqual([]);
    });

    for (const [label, cwe] of [
        ["CWE-506", ["CWE-506"]],
        ["CWE-1333", ["CWE-1333"]],
        ["no weakness ids", undefined],
        ["an empty weakness list", []],
        ["mixed allowed and forbidden ids", ["CWE-78", "CWE-506"]],
        ["an unreadable weakness list", "CWE-78"],
        ["an unreadable weakness id", ["CWE-78", 78]],
    ] as const) {
        it(`refuses a cross-spawn advisory with ${label}`, async () => {
            const vulnerabilities = crossSpawnChain();
            vulnerabilities["cross-spawn"].via?.push(
                injectionAdvisory("GHSA-4444-4444-4444", "high", "<8.0.0", cwe),
            );
            const result = classifyHighFindings({ vulnerabilities }, ROOT, await packed());
            expect(result.refused).toContain("cross-spawn (critical)");
            expect(result.refused).toContain(`${ROOT} (critical)`);
            expect(result.acceptedCrossSpawn).toEqual([]);
        });
    }

    for (const [label, path, code, match] of [
        ["cross-spawn text", "package/dist/chunks/worker.js", '// "cross-spawn"', "cross-spawn"],
        ["a static SDK import", "package/src/tui/entry.mjs", 'import "@opencode-ai/sdk/v2";', "@opencode-ai/sdk/v2"],
        ["a dynamic SDK import", "package/dist/worker.mjs", 'await import("@opencode-ai/sdk");', "@opencode-ai/sdk"],
        ["an SDK require", "package/dist/worker.cjs", 'require("@opencode-ai/sdk/server");', "@opencode-ai/sdk/server"],
        ["createOpencodeServer", "package/dist/v2/server.js", "fn = createOpencodeServer;", "createOpencodeServer"],
        ["createOpencodeTui", "package/dist/tui.js", "fn = createOpencodeTui;", "createOpencodeTui"],
        ["createOpencode", "package/index.js", "createOpencode ();", "createOpencode ("],
    ] as const) {
        it(`refuses the three advisories when the packed plugin contains ${label}`, async () => {
            const lines: string[] = [];
            const report = crossSpawnReport();
            const proof = await packed(path, code);
            const result = classifyHighFindings(report, ROOT, proof);
            expect(result.refused).toContain("cross-spawn (critical)");
            expect(result.acceptedCrossSpawn).toEqual([]);
            expect(proof.failure).toContain(match);
            await expect(withTarball(
                (tarball) => auditPackedReport(report, ROOT, tarball, (line) => lines.push(line)),
                path,
                code,
            )).rejects.toThrow(
                `Packed package proof failed: ${path}:`,
            );
            expect(lines.some((line) => line.includes("because the packed plugin"))).toBe(false);
        });
    }

    it("refuses the SDK chain when there is no packed JavaScript proof", async () => {
        expect(classifyHighFindings(crossSpawnReport(), ROOT).refused).toContain("cross-spawn (critical)");
        await expect(withTarball(
            (tarball) => auditPackedReport(crossSpawnReport(), ROOT, tarball, () => {}),
            "package/dist/index.d.ts",
            "export {};",
        )).rejects.toThrow(
            "the packed package contains no JavaScript to check",
        );
    });

    it("refuses cross-spawn reached through another dependency", async () => {
        const otherPath = crossSpawnChain();
        otherPath["some-other-dependency"] = { severity: "critical", via: ["cross-spawn"] };
        otherPath[ROOT].via = ["@opencode-ai/plugin", "@opencode-ai/sdk", "some-other-dependency"];
        const otherResult = classifyHighFindings({ vulnerabilities: otherPath }, ROOT, await packed());
        expect(otherResult.refused).toContain("some-other-dependency (critical)");
        expect(otherResult.refused).toContain("cross-spawn (critical)");
        expect(otherResult.refused).toContain(`${ROOT} (critical)`);
    });

    for (const name of ["@opencode-ai/sdk", "@opencode-ai/plugin"]) {
        it(`refuses an own injection advisory on ${name}`, async () => {
            const vulnerabilities = crossSpawnChain();
            vulnerabilities[name].via?.push(injectionAdvisory("GHSA-sdk-own", "critical", "*", ["CWE-78"]));
            const result = classifyHighFindings({ vulnerabilities }, ROOT, await packed());
            expect(result.refused).toContain(`${name} (critical)`);
            expect(result.refused).toContain(`${ROOT} (critical)`);
        });
    }
});
