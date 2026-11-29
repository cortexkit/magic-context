import { expect, test } from "bun:test";
import { join } from "node:path";
import ts from "typescript";

test("context dispatch rejects unrequested types in the loop and in a new helper", () => {
    const context = join(import.meta.dir, "context.ts");
    const helper = join(import.meta.dir, "extra-context-handler.ts");
    const adjacent = (name: string) => join(import.meta.dir, name);
    const options = {
        noResolve: true,
        lib: ["lib.es2022.d.ts"],
        types: [],
        strict: true,
        module: ts.ModuleKind.ESNext,
        moduleResolution: ts.ModuleResolutionKind.Bundler,
    };
    const host = ts.createCompilerHost(options);
    const source = host.readFile(context);
    if (!source) throw new Error("context source is unavailable");
    const dispatch = "hiddenModelActivity.observe(event);";
    expect(source.split(dispatch)).toHaveLength(2);
    const files = new Map([
        [
            context,
            `import { extraHandler } from "./extra-context-handler";
const EXTRA_RELOAD = "session.status";
${source.replace(
    dispatch,
    () => `${dispatch}
                        if (event.type === EXTRA_RELOAD) queriedModels.clear();
                        if (event.type === "session.status") queriedModels.clear();
                        extraHandler(event);`,
)}`,
        ],
        [
            helper,
            `import { observeSyntheticAdmissionEvent } from "./channel2";
type Input<T> = T extends (context: infer _Context, event: infer Event) => void ? Event : never;
export function extraHandler(event: Input<typeof observeSyntheticAdmissionEvent>) {
    if (event.type === "session.revert.extra") return true;
    return event.type === "session.revert.staged";
}`,
        ],
    ]);
    const readFile = host.readFile;
    const fileExists = host.fileExists;
    host.readFile = (path) => files.get(path) ?? readFile(path);
    host.fileExists = (path) => files.has(path) || fileExists(path);
    host.getSourceFile = (path, languageVersion) => {
        const text = host.readFile(path);
        return text === undefined ? undefined : ts.createSourceFile(path, text, languageVersion);
    };
    const program = ts.createProgram(
        [
            context,
            helper,
            adjacent("channel2.ts"),
            adjacent("overflow-recovery.ts"),
            adjacent("../hidden-model-activity.ts"),
            adjacent("context-event-types.ts"),
        ],
        options,
        host,
    );
    const comparisons = (path: string, marker: string) => {
        const file = program.getSourceFile(path);
        if (!file) throw new Error(`compiler did not load source for ${marker}`);
        return program
            .getSemanticDiagnostics(file)
            .filter(({ start }) => {
                if (start === undefined) return false;
                const { line } = file.getLineAndCharacterOfPosition(start);
                const lineStart = file.getPositionOfLineAndCharacter(line, 0);
                return file.text.slice(lineStart).split("\n", 1)[0]?.includes(marker);
            })
            .map(({ code }) => code);
    };
    expect({
        constant: comparisons(context, "event.type === EXTRA_RELOAD"),
        literal: comparisons(context, 'event.type === "session.status"'),
        helperCall: comparisons(context, "extraHandler(event)"),
        helperRevert: comparisons(helper, 'event.type === "session.revert.extra"'),
        knownRevert: comparisons(helper, 'event.type === "session.revert.staged"'),
    }).toEqual({
        constant: [2367],
        literal: [2367],
        helperCall: [],
        helperRevert: [2367],
        knownRevert: [],
    });
});
