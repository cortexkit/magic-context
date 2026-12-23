import { describe, expect, test } from "bun:test";
import { type ToolDefinition, tool } from "@opencode-ai/plugin";
import * as newerZod from "zod";
import { attachArgumentJsonSchemas } from "./argument-json-schemas";

const z = tool.schema;

function withArgs(args: ToolDefinition["args"]): ToolDefinition {
    return { description: "test tool", args, execute: async () => "" };
}

function attached(args: ToolDefinition["args"]): ToolDefinition["args"] {
    return attachArgumentJsonSchemas(withArgs(args)).args;
}

function attachedSchema(schema: ToolDefinition["args"][string]): unknown {
    return schema._zod.toJSONSchema?.();
}

/** What a host does that builds one object from our arguments with its own zod copy. */
function convertWith(copy: unknown, args: ToolDefinition["args"]): Record<string, unknown> {
    const host = copy as typeof z;
    return host.toJSONSchema(host.object(args)).properties as Record<string, unknown>;
}

describe("a tool argument's attached JSON Schema", () => {
    test("carries the help text, also for an optional argument", () => {
        const args = attached({
            question: z.string().describe("Q"),
            count: z.number().optional().describe("O"),
        });
        // Key order counts: the tool list is part of the cached prompt.
        expect(JSON.stringify(attachedSchema(args.question))).toBe(
            '{"description":"Q","type":"string"}',
        );
        expect(JSON.stringify(attachedSchema(args.count))).toBe(
            '{"description":"O","type":"number"}',
        );
    });

    test("covers the fields of an object argument without touching the fields", () => {
        const field = z.string().describe("inner");
        const args = attached({ options: z.object({ field }).describe("outer") });
        expect(attachedSchema(args.options)).toEqual({
            type: "object",
            description: "outer",
            properties: { field: { type: "string", description: "inner" } },
            required: ["field"],
            additionalProperties: false,
        });
        expect(field._zod.toJSONSchema).toBeUndefined();
    });

    test("differs from zod's own conversion only by the missing $schema", () => {
        const make = () => z.enum(["a", "b"]).default("a").describe("choice");
        const { $schema, ...own } = z.toJSONSchema(make());
        expect($schema).toBeString();
        expect(JSON.stringify(attachedSchema(attached({ make: make() }).make))).toBe(
            JSON.stringify(own),
        );
    });

    test("is the same on every call, even if a caller changes the result", () => {
        const { question } = attached({ question: z.string().describe("Q") });
        const first = attachedSchema(question) as Record<string, unknown>;
        first.description = "changed";
        expect(attachedSchema(question)).toEqual({ description: "Q", type: "string" });
    });

    test("still answers after a call that threw", () => {
        const { when } = attached({ when: z.date().describe("D") });
        const attachedFunction = when._zod.toJSONSchema;
        expect(attachedFunction).toBeFunction();
        for (let call = 0; call < 2; call += 1) {
            expect(() => attachedSchema(when)).toThrow("Date cannot be represented");
            expect(when._zod.toJSONSchema).toBe(attachedFunction);
        }
        // The link that makes newer zod copies throw must be hidden again as well.
        expect(when._zod.parent).toBeUndefined();
    });

    test("never replaces a function that is already there", () => {
        const own = () => ({ type: "string", format: "special" });
        const authored = z.string().describe("Q");
        authored._zod.toJSONSchema = own;
        const definition = withArgs({ authored, plain: z.string().describe("P") });

        expect(attachArgumentJsonSchemas(definition)).toBe(definition);
        const afterFirstRun = definition.args.plain._zod.toJSONSchema;
        attachArgumentJsonSchemas(definition);

        expect(authored._zod.toJSONSchema).toBe(own);
        expect(definition.args.plain._zod.toJSONSchema).toBe(afterFirstRun);
        expect(attachedSchema(definition.args.plain)).toEqual({ description: "P", type: "string" });
    });

    test("does nothing for a tool without arguments", () => {
        expect(attached({})).toEqual({});
    });
});

describe("converting arguments with a second zod copy", () => {
    const make = () => ({
        last: z.string().min(2).describe("added last"),
        first: z.string().describe("added first").optional(),
        nested: z.object({ field: z.number().describe("inner") }).describe("outer"),
        list: z.array(z.string()).describe("list").optional().describe("outermost"),
    });

    test("loses every help text at the top when nothing is attached", () => {
        expect(newerZod.z).not.toBe(z as unknown as typeof newerZod.z);
        const properties = convertWith(newerZod, make());
        expect(JSON.stringify(properties)).not.toContain("added last");
        expect(JSON.stringify(properties)).not.toContain("outer");
    });

    for (const [name, copy] of [
        ["the copy our tools use", z],
        ["a newer copy", newerZod],
    ] as const) {
        test(`keeps every help text with ${name}`, () => {
            const args = attached(make());
            const expected = Object.fromEntries(
                Object.entries(args).map(([key, schema]) => [key, attachedSchema(schema)]),
            );
            // Twice, because a host may build its tool list again for each request.
            for (let round = 0; round < 2; round += 1) {
                const converted = convertWith(copy, args);
                expect(JSON.stringify(converted)).toBe(JSON.stringify(expected));
            }
            const text = JSON.stringify(expected);
            for (const help of ["added last", "added first", "inner", "outer", "outermost"]) {
                expect(text).toContain(`"${help}"`);
            }
        });
    }
});

test("an argument keeps the metadata it inherited from the schema it was copied from", () => {
    const base = z.string().meta({ title: "Title", id: "argument-json-schemas-base" });
    const copy = base.describe("Help");
    const before = z.globalRegistry.get(copy);
    attached({ copy });
    expect(z.globalRegistry.get(copy)).toEqual(before);
    expect(attachedSchema(copy)).toMatchObject({ title: "Title", description: "Help" });
    expect(z.globalRegistry.get(copy)).toEqual(before);
    expect(before).toEqual({ title: "Title", description: "Help" });
    expect(copy.description).toBe("Help");
    expect(copy.safeParse(1).success).toBe(false);
    z.globalRegistry.remove(base);
});

test("an argument with its own id can be prepared", () => {
    const argument = z.string().describe("Help").meta({ id: "argument-json-schemas-own" });
    attached({ argument });
    expect(z.globalRegistry.get(argument)).toEqual({
        description: "Help",
        id: "argument-json-schemas-own",
    });
    z.globalRegistry.remove(argument);
});
