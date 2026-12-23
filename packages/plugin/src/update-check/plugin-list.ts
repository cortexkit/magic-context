import { getNodeValue, type Node, type ParseError, parseTree } from "jsonc-parser/lib/esm/main.js";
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

export interface PluginList {
    entries: PluginListEntry[];
    /** How often our package name appears anywhere in the list. */
    ownMentions: number;
}

function propertyValue(object: Node, key: string): Node | undefined {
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
 */
export function parsePluginList(text: string): PluginList {
    const bom = text.startsWith("\uFEFF") ? 1 : 0;
    const errors: ParseError[] = [];
    const root = parseTree(text.slice(bom), errors, { allowTrailingComma: true });
    if (!root || errors.length > 0) throw new Error("the file is not valid JSONC");
    const list = root.type === "object" ? propertyValue(root, "plugin") : undefined;
    if (list?.type !== "array") return { entries: [], ownMentions: 0 };
    const entries = (list.children ?? []).flatMap((member) => {
        const node = specNode(member);
        if (!node) return [];
        const start = node.offset + bom;
        return [{ spec: node.value as string, start, end: start + node.length }];
    });
    const values = JSON.stringify(getNodeValue(list));
    return { entries, ownMentions: values.split(PACKAGE_NAME).length - 1 };
}

/** Whether an entry installs our package from the registry. */
export function isOwnSpec(spec: string): boolean {
    return spec === PACKAGE_NAME || spec.startsWith(`${PACKAGE_NAME}@`);
}

/** The entry of ours that OpenCode uses from this list: the last one. */
export function ownEntry(list: PluginList): PluginListEntry | undefined {
    return list.entries.filter((entry) => isOwnSpec(entry.spec)).at(-1);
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
