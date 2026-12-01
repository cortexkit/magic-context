import { expect, test } from "bun:test";
import { dirname, relative, resolve } from "node:path";
import ts from "typescript";

const root = resolve(import.meta.dir, "../..");
const helperPath = "src/opencode-runner/spawn";
const helperName = "configureOfflineOpenCode1Boot";
const onlineSites = new Map([
    ["src/opencode2-runner/spawn.ts:options.cli ?? CLI", "OpenCode 2 loads local plugins without npm."],
]);
const opaqueNonHostSites = new Map([
    ["src/pi-runner/rpc-client.ts:invocation.command", "Pi or OMP RPC; the command and prefix come from resolvePiHostInvocation."],
    ["tests/issue-586-pi-responses-orphans.test.ts:invocation.command", "Pi RPC; the command and prefix come from resolvePiHostInvocation."],
    ["tests/pi-child-tool-boundary.test.ts:command", "The Pi subagent runner supplies the executable and argv."],
]);
const mixedSite = "src/primary-request-capture.ts:options.cli";
const launchMethods = /^(spawn|spawnSync|execFile|execFileSync)$/;
const childProcessModule = /^(node:)?child_process$/;

test("every OpenCode serve launch configures offline boot or has a named exception", () => {
    const files = ["src", "tests"].flatMap((dir) =>
        ts.sys.readDirectory(resolve(root, dir), [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]),
    );
    const program = ts.createProgram(files, { allowJs: true, noResolve: true, noLib: true });
    const checker = program.getTypeChecker();
    const exceptions = new Map(onlineSites);
    const opaqueExceptions = new Map(opaqueNonHostSites);
    const failures: string[] = [];

    function declaration(node: ts.Node) {
        return checker.getSymbolAtLocation(node)?.declarations?.[0];
    }

    function constant(node: ts.Expression): ts.Expression {
        if (ts.isParenthesizedExpression(node) || ts.isAsExpression(node) || ts.isSatisfiesExpression(node)) {
            return constant(node.expression);
        }
        if (ts.isIdentifier(node)) {
            const decl = declaration(node);
            if (decl && ts.isVariableDeclaration(decl) && decl.initializer &&
                (decl.parent.flags & ts.NodeFlags.Const) && decl.getStart() < node.getStart()) {
                return constant(decl.initializer);
            }
        }
        return node;
    }

    function hasServe(node: ts.Expression): boolean {
        const value = constant(node);
        if (ts.isStringLiteralLike(value)) return value.text === "serve";
        if (ts.isArrayLiteralExpression(value)) return value.elements.some(hasServe);
        if (ts.isSpreadElement(value)) return hasServe(value.expression);
        if (ts.isConditionalExpression(value)) return hasServe(value.whenTrue) || hasServe(value.whenFalse);
        return false;
    }

    function importPath(decl: ts.Node): string {
        for (let node = decl.parent; node; node = node.parent) {
            if (ts.isImportDeclaration(node) && ts.isStringLiteral(node.moduleSpecifier)) {
                return node.moduleSpecifier.text;
            }
        }
        return "";
    }

    function launchStyle(expression: ts.Expression): "node" | "bun" | undefined {
        const callee = constant(expression);
        if (ts.isPropertyAccessExpression(callee) && launchMethods.test(callee.name.text)) {
            if (callee.expression.getText() === "Bun") return "bun";
            const decl = declaration(callee.expression);
            if (decl && childProcessModule.test(importPath(decl))) return "node";
        } else if (ts.isIdentifier(callee)) {
            const decl = declaration(callee);
            if (decl && ts.isImportSpecifier(decl) && launchMethods.test((decl.propertyName ?? decl.name).text)) {
                if (childProcessModule.test(importPath(decl))) return "node";
                if (importPath(decl) === "bun") return "bun";
            }
        }
    }

    function property(expression: ts.Expression | undefined, name: string): ts.Expression | undefined {
        const object = expression && constant(expression);
        if (!object || !ts.isObjectLiteralExpression(object)) return;
        // A later spread or computed field could override the env passed to the child.
        for (const field of [...object.properties].reverse()) {
            if (ts.isSpreadAssignment(field) || (field.name && ts.isComputedPropertyName(field.name))) return;
            if (ts.isPropertyAssignment(field) && field.name.getText().replace(/^['"]|['"]$/g, "") === name) {
                return field.initializer;
            }
        }
    }

    function isConfigured(env: ts.Expression | undefined, source: ts.SourceFile): boolean {
        if (!env || !ts.isCallExpression(env) || !ts.isIdentifier(env.expression)) return false;
        const decl = declaration(env.expression);
        if (!decl) return false;
        if (ts.isFunctionDeclaration(decl)) {
            return decl.name?.text === helperName && source.fileName === resolve(root, `${helperPath}.ts`);
        }
        return ts.isImportSpecifier(decl) && (decl.propertyName ?? decl.name).text === helperName &&
            resolve(dirname(source.fileName), importPath(decl).replace(/\.ts$/, "")) === resolve(root, helperPath);
    }

    let launches = 0;
    for (const source of program.getSourceFiles()) {
        const path = relative(root, source.fileName);
        function visit(node: ts.Node) {
            if (ts.isCallExpression(node)) {
                const style = launchStyle(node.expression);
                const command = node.arguments[0];
                if (style && command) {
                    const bunCommand = style === "bun" && property(command, "cmd");
                    const argv = style === "bun" ? bunCommand || command : node.arguments[1];
                    const args = argv && constant(argv);
                    const array = args && ts.isArrayLiteralExpression(args) ? args : undefined;
                    const executable = style === "bun" ? array?.elements[0] : command;
                    const first = array?.elements[style === "bun" ? 1 : 0];
                    const target = executable?.getText() ?? command.getText();
                    const site = `${path}:${target}`;
                    const line = source.getLineAndCharacterOfPosition(node.getStart()).line + 1;
                    if (argv && hasServe(argv)) {
                        launches++;
                        const options = bunCommand ? command : node.arguments[style === "bun" ? 1 : 2];
                        const env = property(options, "env");
                        // `primary-request-capture.ts` starts either an OpenCode 1 or an OpenCode 2
                        // host from one spawn call. Only OpenCode 1 waits on the npm registry at
                        // start, so its env must be the configured one in the `generation === 1` arm.
                        const mixed = site === mixedSite && env && ts.isConditionalExpression(env) &&
                            /^generation\s*===\s*1$/.test(env.condition.getText()) && isConfigured(env.whenTrue, source);
                        if (!exceptions.delete(site) && !mixed && !isConfigured(env, source)) {
                            failures.push(`${path}:${line}: pass ${helperName}(env) as the spawn env`);
                        }
                    } else if (argv && (!array || (first && !ts.isStringLiteralLike(constant(first))))) {
                        const value = executable && constant(executable);
                        const nonHost = value && (value.getText() === "process.execPath" ||
                            (ts.isStringLiteralLike(value) && /^(cargo|git|lsof|script|timeout)$/.test(value.text)));
                        if (!nonHost && !opaqueExceptions.delete(site)) {
                            failures.push(`${path}:${line}: make the child command's first argument explicit so OpenCode serve can be checked`);
                        }
                    }
                }
            }
            ts.forEachChild(node, visit);
        }
        visit(source);
    }
    expect(launches).toBeGreaterThan(0);
    expect([...failures, ...[...exceptions.keys(), ...opaqueExceptions.keys()].map((site) => `Unused OpenCode launch exception: ${site}`)]).toEqual([]);
});
