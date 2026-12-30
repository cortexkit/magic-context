/**
 * Rebuilding attachments in the host's `Media.Asset` class. A second copy of
 * `@opencode/ai` has a different constructor and fails the host's instanceof check.
 *
 * Prefer a constructor learned from any live media part, even in a plain message.
 * Otherwise look for a media member in a message class's content schema. System and
 * tool classes may lack that member; plain messages have no schema. The Effect
 * decode getter has changed shape across releases, so check it before calling it.
 *
 * If neither route works, OpenCode 2.3.0 and later can make the asset itself from a
 * data URL. The hook adapter only uses that route at handoff: the message needs
 * metadata to go through the host's `Message.make` step.
 */

import { compareVersions } from "../../shared/semver";

type Part = Record<string, unknown>;
type AssetConstructor = new (input: Part & { source: Part }) => object;

const isRecord = (value: unknown): value is Part =>
    typeof value === "object" && value !== null && !Array.isArray(value);

function isClassInstance(value: unknown): value is object {
    if (!isRecord(value)) return false;
    const prototype = Object.getPrototypeOf(value);
    return prototype !== Object.prototype && prototype !== null;
}

let rememberedAssetClass: AssetConstructor | undefined;
/** The schema tree for the `media` field (`Media.AssetSchema.ast`). */
let rememberedAssetAST: Part | undefined;
/** Per message class: its asset schema AST, or null when its content has no media member. */
const assetASTByClass = new WeakMap<object, Part | null>();

/** Test hook: forget what earlier drafts taught this process. */
export function resetHostMediaForTests(): void {
    rememberedAssetClass = undefined;
    rememberedAssetAST = undefined;
}

function mediaAssetAST(member: unknown): Part | undefined {
    const schema = member as Part | undefined;
    const fields = (schema?.fields ?? (schema?.to as Part | undefined)?.fields) as Part | undefined;
    const typeAST = (fields?.type as Part | undefined)?.ast as Part | undefined;
    if (typeAST?.literal === "media") {
        const ast = (fields?.media as Part | undefined)?.ast;
        if (isRecord(ast)) return ast;
    }

    // The codec that accepts legacy provider metadata in OpenCode 2.4.6 does not
    // expose .fields. Its decoded schema tree still describes the media part and its asset.
    const properties = (schema?.ast as Part | undefined)?.propertySignatures;
    if (!Array.isArray(properties)) return undefined;
    const discriminator = properties.find((field) => field?.name === "type")?.type;
    if (discriminator?.literal !== "media") return undefined;
    const asset = properties.find((field) => field?.name === "media")?.type;
    return isRecord(asset) ? asset : undefined;
}

/** Find the asset schema in a host message class's content union. */
function assetASTOf(messageClass: object): Part | undefined {
    const known = assetASTByClass.get(messageClass);
    if (known !== undefined) return known ?? undefined;
    const fields = (messageClass as Part).fields as Part | undefined;
    const union = (fields?.content as Part | undefined)?.value as Part | undefined;
    const members = union?.members;
    if (Array.isArray(members)) {
        for (const member of members) {
            const ast = mediaAssetAST(member);
            if (!ast) continue;
            assetASTByClass.set(messageClass, ast);
            return ast;
        }
    }
    assetASTByClass.set(messageClass, null);
    return undefined;
}

/** Learn the host's media schema and, when present, its `Media.Asset` class from a draft. */
export function rememberHostMedia(messages: ReadonlyArray<unknown>): void {
    for (const message of messages) {
        if (rememberedAssetClass && rememberedAssetAST) return;
        if (!isRecord(message)) continue;
        if (isClassInstance(message))
            rememberedAssetAST ??= assetASTOf(Object.getPrototypeOf(message).constructor);
        if (rememberedAssetClass) continue;
        const content = message.content;
        if (!Array.isArray(content)) continue;
        for (const part of content) {
            if (!isRecord(part) || part.type !== "media") continue;
            const media = part.media;
            if (isClassInstance(media) && isRecord((media as Part).source)) {
                rememberedAssetClass = Object.getPrototypeOf(media).constructor as AssetConstructor;
                break;
            }
        }
    }
}

export function hostMakesMediaAfterContext(version: string | undefined): boolean {
    return version !== undefined && (compareVersions(version, "2.3.0") ?? -1) >= 0;
}

function decodeThroughHostSchema(encoded: Part & { source: Part }): object | string {
    const source = encoded.source;
    if (!rememberedAssetAST) return "no host message schema with a media member seen";
    const encoding = rememberedAssetAST.encoding;
    const decode = Array.isArray(encoding)
        ? ((encoding[0] as Part | undefined)?.transformation as Part | undefined)?.decode
        : undefined;
    const getter = decode as Part | undefined;
    let asset: unknown;
    if (getter?._tag === "Transform") {
        if (typeof getter.transform !== "function")
            return "host media schema has no decode transformation";
        asset = getter.transform(encoded);
    } else {
        if (getter?._tag !== undefined)
            return `host media schema has unsupported decode transformation: ${String(getter._tag)}`;
        const run = getter?.run;
        if (typeof run !== "function") return "host media schema has no decode transformation";
        const result = run.call(decode, { _tag: "Some", value: encoded }, {}) as Part | undefined;
        const option = result?._tag === "Success" ? (result.value as Part | undefined) : undefined;
        asset = option?._tag === "Some" ? option.value : undefined;
    }
    if (!isClassInstance(asset) || (asset as Part).source !== source)
        return "host media schema decode did not return an asset";
    return asset;
}

/**
 * The host's own `Media.Asset` for a base64 payload, or the reason neither zero-loss way
 * produced one.
 */
export function hostMediaAsset(data: string, mediaType: string): object | string {
    return hostMediaFromEncoded({ source: { type: "base64", data, mediaType } });
}

/** Decode the complete host codec record, including caller-owned bindings/info. */
export function hostMediaFromEncoded(value: Part): object | string {
    if (!isRecord(value.source)) return "missing Media.Asset source";
    const encoded = structuredClone(value) as Part & { source: Part };
    if (encoded.source.type === "bytes") {
        if (typeof encoded.source.data !== "string") return "bytes media has no JSON codec payload";
        encoded.source.data = new Uint8Array(Buffer.from(encoded.source.data, "base64"));
    }
    // An asset without its bytes fails the host's request preparation on every later
    // turn ("undefined is not an object (evaluating 'e.source.data.length')"). A saved
    // request or replay record written by an earlier build can hold one, from a restored
    // OpenCode 2.3+ attachment whose bytes were in the host's blob table.
    if (encoded.source.type === "base64" && typeof encoded.source.data !== "string")
        return "base64 media has no payload";
    if (!["bytes", "base64", "url", "ref"].includes(String(encoded.source.type)))
        return "unknown Media.Asset source";
    let first = "no Media.Asset seen in this process";
    if (rememberedAssetClass) {
        try {
            return new rememberedAssetClass(encoded);
        } catch (error) {
            first = `remembered asset class threw: ${String(error)}`;
        }
    }
    let second: string;
    try {
        const decoded = decodeThroughHostSchema(encoded);
        if (typeof decoded !== "string") return decoded;
        second = decoded;
    } catch (error) {
        second = `host media schema decode threw: ${String(error)}`;
    }
    return `${first}; ${second}`;
}
