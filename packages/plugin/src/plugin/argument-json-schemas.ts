import { type ToolDefinition, tool } from "@opencode-ai/plugin";

type ArgumentSchema = ToolDefinition["args"][string];

/**
 * Give every argument of a tool its own complete JSON Schema, help text included.
 *
 * zod keeps help texts in a registry that belongs to one copy of the library.
 * The host may convert our arguments with its own copy, which cannot see that
 * registry and would show the model bare types. zod asks `_zod.toJSONSchema`
 * first in every copy, so an answer attached there reaches the model whichever
 * copy converts the tool.
 *
 * Call it after the last change to an argument: `.describe()` and similar calls
 * return a new schema that doesn't have the attached function.
 */
export function attachArgumentJsonSchemas(definition: ToolDefinition): ToolDefinition {
    for (const argument of Object.values(definition.args)) {
        if (!argument._zod.toJSONSchema) attachJsonSchema(argument);
    }
    return definition;
}

function attachJsonSchema(argument: ArgumentSchema): void {
    const internals = argument._zod;
    const origin = internals.parent;

    const describeArgument = () => {
        // The conversion below looks for an attached function first. Step aside
        // while it runs, or it would call this function again without end.
        internals.toJSONSchema = undefined;
        internals.parent = origin;
        try {
            const { $schema: _dialect, ...fragment } = tool.schema.toJSONSchema(argument);
            return fragment;
        } finally {
            internals.toJSONSchema = describeArgument;
            internals.parent = undefined;
        }
    };

    if (origin) hideOrigin(argument);
    internals.toJSONSchema = describeArgument;
}

/**
 * `.describe()` returns a copy that points back at the schema it was made from.
 * zod 4.6 follows this link when it finishes a conversion, but it never visited
 * the linked schema if the copy brought its own JSON Schema, and then it throws.
 * So the link is present only while our own zod copy converts the argument,
 * where it decides the order of the keys the model sees.
 *
 * Help texts and other metadata are inherited through the link as well, so they
 * are first written onto the argument itself.
 */
function hideOrigin(argument: ArgumentSchema): void {
    const registry = tool.schema.globalRegistry;
    const metadata = registry.get(argument);
    // Removing first releases the argument's id, which the registry accepts only once.
    if (metadata) registry.remove(argument).add(argument, metadata);
    argument._zod.parent = undefined;
}
