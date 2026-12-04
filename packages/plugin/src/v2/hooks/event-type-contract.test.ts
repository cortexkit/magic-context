import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import ts from "typescript";
import { OUTPUT_EVENT_TYPES } from "../hidden-model-activity";
import { USAGE_EVENT_TYPES } from "./context";

function comparedEventNames(file: string, isLoop: (node: ts.Node) => boolean): string[] {
    const source = ts.createSourceFile(
        file,
        readFileSync(new URL(file, import.meta.url), "utf8"),
        ts.ScriptTarget.Latest,
        true,
    );
    const names = new Set<string>();
    const isEventType = (node: ts.Expression) =>
        ts.isPropertyAccessExpression(node) &&
        node.name.text === "type" &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "event";
    const addName = (node: ts.Expression) => {
        if (ts.isStringLiteralLike(node)) names.add(node.text);
    };
    const visit = (node: ts.Node, inside = false): void => {
        inside ||= isLoop(node);
        if (inside) {
            if (ts.isBinaryExpression(node)) {
                switch (node.operatorToken.kind) {
                    case ts.SyntaxKind.EqualsEqualsToken:
                    case ts.SyntaxKind.EqualsEqualsEqualsToken:
                    case ts.SyntaxKind.ExclamationEqualsToken:
                    case ts.SyntaxKind.ExclamationEqualsEqualsToken:
                        if (isEventType(node.left)) addName(node.right);
                        if (isEventType(node.right)) addName(node.left);
                }
            } else if (ts.isSwitchStatement(node) && isEventType(node.expression)) {
                for (const clause of node.caseBlock.clauses)
                    if (ts.isCaseClause(clause)) addName(clause.expression);
            } else if (
                ts.isCallExpression(node) &&
                ts.isPropertyAccessExpression(node.expression) &&
                node.expression.name.text === "startsWith" &&
                isEventType(node.expression.expression) &&
                node.arguments[0]
            ) {
                // `type.startsWith("x.")` reads a whole family of event names, but the
                // host delivers only the exact names in the subscription list. Collect
                // the prefix as if it were a compared name: the tests below then fail
                // unless it is itself a listed name, so a family test cannot slip in.
                addName(node.arguments[0]);
            }
        }
        ts.forEachChild(node, (child) => visit(child, inside));
    };
    visit(source);
    return [...names];
}

test("the usage event body only compares names in its subscription filter", () => {
    const names = comparedEventNames(
        "./context.ts",
        (node) =>
            ts.isVariableDeclaration(node) &&
            ts.isIdentifier(node.name) &&
            node.name.text === "usageDone",
    );
    expect(names).toContain("session.execution.succeeded");
    expect(names.filter((name) => !USAGE_EVENT_TYPES.includes(name))).toEqual([]);
});

test("the hidden output event body only compares names in its subscription filter", () => {
    const names = comparedEventNames(
        "../hidden-model-activity.ts",
        (node) =>
            ts.isMethodDeclaration(node) &&
            ts.isIdentifier(node.name) &&
            (node.name.text === "consume" || node.name.text === "observe"),
    );
    expect(names).toContain("session.tool.input.started");
    expect(names.filter((name) => !OUTPUT_EVENT_TYPES.includes(name))).toEqual([]);
});
