import { type Node, type ParseError, parseTree } from "jsonc-parser/lib/esm/main.js";
import type { OpenCodeSide } from "../shared/opencode-config-files";
import { PACKAGE_NAME } from "./plugin-package";

// ^ The deep ESM import is on purpose: the bare "jsonc-parser" name resolves to a
// UMD build whose relative requires break inside our bundle.

/** One member of a config file's `plugin` list. */
export interface PluginListEntry {
    /** The entry's text, for example `@cortexkit/opencode-magic-context@0.49.1`. */
    spec: string;
    /** Where that text stands in the file, with its quotation marks. */
    start: number;
    end: number;
}

function propertyValue(object: Node | undefined, key: string): Node | undefined {
    if (object?.type !== "object") return undefined;
    // JSON gives the last of several equal keys the say.
    return object.children?.filter((property) => property.children?.[0]?.value === key).at(-1)
        ?.children?.[1];
}

function specNode(member: Node): Node | undefined {
    if (member.type === "string") return member;
    if (member.type !== "array" || member.children?.length !== 2) return undefined;
    const [spec, options] = member.children;
    return spec?.type === "string" && options?.type === "object" ? spec : undefined;
}

/**
 * Read the `plugin` list of a config file's text. Comments, trailing commas and
 * a byte order mark are accepted. A member that is neither a text nor a pair of
 * text and options is skipped. Throws when the text is broken.
 *
 * For the terminal interface OpenCode 1 also accepts the settings inside a
 * `"tui": {...}` object. A `plugin` key beside that object wins.
 */
export function parsePluginList(text: string, side: OpenCodeSide): PluginListEntry[] {
    // OpenCode skips an empty file.
    if (text === "") return [];
    const bom = text.startsWith("\uFEFF") ? 1 : 0;
    const errors: ParseError[] = [];
    const root = parseTree(text.slice(bom), errors, { allowTrailingComma: true });
    if (!root || errors.length > 0) throw new Error("the file is not valid JSONC");
    const list =
        propertyValue(root, "plugin") ??
        (side === "tui" ? propertyValue(propertyValue(root, "tui"), "plugin") : undefined);
    if (list?.type !== "array") return [];
    return (list.children ?? []).flatMap((member) => {
        const node = specNode(member);
        if (!node) return [];
        const start = node.offset + bom;
        return [{ spec: node.value as string, start, end: start + node.length }];
    });
}

/** Whether an entry installs our package from the registry. */
export function isOwnSpec(spec: string): boolean {
    return spec === PACKAGE_NAME || spec.startsWith(`${PACKAGE_NAME}@`);
}

/** Whether an entry installs our package under npm's alias form, `npm:<package>`. */
export function isAliasOfOwnPackage(spec: string): boolean {
    const [, target] = /(?:^|@)npm:(.*)$/.exec(spec) ?? [];
    return target !== undefined && isOwnSpec(target);
}

/** The entry of ours that OpenCode uses from this list: the last one. */
export function ownEntry(entries: PluginListEntry[]): PluginListEntry | undefined {
    return entries.filter((entry) => isOwnSpec(entry.spec)).at(-1);
}

/**
 * Put another spec in the place of one entry. Everything outside the quotation
 * marks stays as it is. Throws when the entry contains JSON escape sequences.
 */
export function replaceEntry(text: string, entry: PluginListEntry, spec: string): string {
    if (text.slice(entry.start, entry.end) !== JSON.stringify(entry.spec)) {
        throw new Error("the plugin entry is not written as plain text");
    }
    return text.slice(0, entry.start) + JSON.stringify(spec) + text.slice(entry.end);
}
