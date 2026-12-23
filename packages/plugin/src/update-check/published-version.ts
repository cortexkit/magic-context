import { resolveNpmRegistryUrl } from "../shared/npm-registry";
import { isRecord } from "../shared/record-type-guard";
import { isStrictVersion, prereleaseParts } from "../shared/semver";
import { PACKAGE_NAME } from "./plugin-package";

const TIME_LIMIT_MS = 10_000;
const PACKAGE_PATH = PACKAGE_NAME.replace("@", "%40");

/**
 * The npm channel (dist-tag) that a version comes from: `beta` for
 * `0.16.0-beta.1`, and `latest` for a release or an unknown pre-release word.
 */
export function releaseChannel(version: string): string {
    const firstPart = prereleaseParts(version)[0] ?? "";
    return /^(?:alpha|beta|rc|canary|next)/.exec(firstPart)?.[0] ?? "latest";
}

function publishedVersion(body: unknown, channel: string): string | null {
    const tags = isRecord(body) ? body["dist-tags"] : undefined;
    if (!isRecord(tags)) return null;
    if (Object.values(tags).some((version) => typeof version !== "string")) return null;
    const version = tags[Object.hasOwn(tags, channel) ? channel : "latest"];
    // The text ends up in the user's settings, so only a real version may pass.
    return typeof version === "string" && isStrictVersion(version) ? version : null;
}

export interface PublishedVersionOptions {
    /** Ends the request early. */
    signal?: AbortSignal;
    /** For the whole answer, header and body. */
    timeoutMs?: number;
}

/**
 * Ask the npm registry for the newest version in a channel, or in `latest` when
 * the channel does not exist. Null for every failure; never throws.
 *
 * There is one try and one registry, the one the user configured. A failed
 * private registry must not be followed by a request to the public one.
 */
export async function fetchPublishedVersion(
    channel: string,
    options: PublishedVersionOptions = {},
): Promise<string | null> {
    const { signal, timeoutMs = TIME_LIMIT_MS } = options;
    if (signal?.aborted) return null;
    const controller = new AbortController();
    const stop = () => controller.abort();
    const timer = setTimeout(stop, timeoutMs);
    signal?.addEventListener("abort", stop, { once: true });
    try {
        const registry = resolveNpmRegistryUrl(process.env, { packageName: PACKAGE_NAME });
        const response = await fetch(`${registry}/${PACKAGE_PATH}`, {
            headers: { Accept: "application/json" },
            signal: controller.signal,
        });
        if (!response.ok) return null;
        return publishedVersion(await response.json(), channel);
    } catch {
        return null;
    } finally {
        clearTimeout(timer);
        signal?.removeEventListener("abort", stop);
    }
}
