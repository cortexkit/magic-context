import { activeAnthropicTurnStart } from "./active-anthropic-turn";

export type SystemDateRequestIdentity = object | string;
export interface SystemDateRequest {
    readonly sessionId: string;
    readonly identity: SystemDateRequestIdentity;
}
interface RequestState extends SystemDateRequest {
    turnId: string | undefined;
    explicit: boolean;
    systemSeen: boolean;
    systemDone: boolean;
    messagesSeen: boolean;
    /** The messages pass exited. Without `permitted`, it exited undecided. */
    messagesEnded: boolean;
    permitted: boolean | undefined;
    /** The messages pass left signed thinking on the wire. */
    signedThinkingKept: boolean | undefined;
    ambiguous: boolean;
    waiting?: (permitted: boolean, signedThinkingKept: boolean | undefined) => void;
}
interface SessionRequests {
    paired: Map<SystemDateRequestIdentity, RequestState>;
    drafts: WeakMap<object, RequestState>;
    draftCount: number;
}
type Channel = Map<string, SessionRequests>;
const channels = new WeakMap<Set<string>, Channel>();
const outputUpdates = new WeakMap<string[], () => void>();
const outputIdentities = new WeakMap<object, SystemDateRequestIdentity>();
const outputRequests = new WeakMap<object, SystemDateRequest>();
/** Requests whose messages pass gave the host an error instead of messages. */
const refusedRequests = new WeakSet<SystemDateRequest>();

/** Use the last real-user message ID that anchors thinking recovery, including
 * its exclusions for synthetic messages and tool-result carriers. */
export function systemDateTurnId(messages: readonly unknown[]): string | undefined {
    const start = activeAnthropicTurnStart(messages, true);
    if (start === undefined) return;
    const message = messages[start - 1] as { info?: { id?: unknown }; id?: unknown };
    const id = message.info?.id ?? message.id;
    return typeof id === "string" && id.length > 0 ? id : undefined;
}

/** Keep OpenCode 2's per-request draft identity on the adapted messages output
 * so both hook stages address the same request. */
export function bindSystemDateRequestIdentity(
    output: object,
    identity: SystemDateRequestIdentity,
): void {
    outputIdentities.set(output, identity);
}
export function systemDateRequestIdentity(output: object): SystemDateRequestIdentity | undefined {
    return outputIdentities.get(output);
}
export function bindSystemDateRequest(
    output: object,
    request: SystemDateRequest | undefined,
): void {
    if (request) outputRequests.set(output, request);
}
export function systemDateRequestForOutput(
    history: Set<string>,
    output: object,
): SystemDateRequest | undefined {
    const request = outputRequests.get(output);
    return state(history, request);
}

/** Reapply deferred host dates after the host copied the system prompt strings. */
export function bindSystemDateOutput(system: string[], update: () => void): void {
    outputUpdates.set(system, update);
}
export function publishSystemDateOutput(system: string[]): void {
    outputUpdates.get(system)?.();
    outputUpdates.delete(system);
}
export function registerSystemDateRefresh(history: Set<string>): void {
    if (!channels.has(history)) channels.set(history, new Map());
}
export function hasSystemDateRefresh(history: Set<string>): boolean {
    return channels.has(history);
}

/** Each pass owns a unique handle. Without a host request identity, opposite
 * stages may pair only on an unambiguous real-user turn. Overlapping unidentified
 * requests in that turn stay frozen rather than borrowing another pass's grant. */
export function beginSystemDateRequest(
    history: Set<string>,
    sessionId: string,
    stage: "system" | "system-after-messages" | "messages",
    turnId: string | undefined,
    identity?: SystemDateRequestIdentity,
): SystemDateRequest | undefined {
    const channel = channels.get(history);
    if (!channel) return;
    let requests = channel.get(sessionId);
    if (!requests) {
        requests = { paired: new Map(), drafts: new WeakMap(), draftCount: 0 };
        channel.set(sessionId, requests);
    }
    // A refused request never reaches its system stage. Left here, it would make the
    // pairing of every later request in the session ambiguous and freeze the date.
    for (const candidate of requests.paired.values())
        if (refusedRequests.has(candidate)) requests.paired.delete(candidate.identity);
    let request = identity === undefined ? undefined : lookup(requests, identity);
    if (identity === undefined) {
        const candidates = [...requests.paired.values()].filter(
            (candidate) =>
                !candidate.explicit &&
                !(candidate.systemSeen && candidate.messagesSeen) &&
                (stage === "system-after-messages" || candidate.turnId === turnId),
        );
        const matching = candidates.filter(
            (candidate) =>
                !candidate.ambiguous &&
                (stage === "messages"
                    ? candidate.systemSeen && !candidate.messagesSeen
                    : candidate.messagesSeen && !candidate.systemSeen),
        );
        if (turnId !== undefined && candidates.length === 1 && matching.length === 1) {
            request = matching[0];
        } else if (candidates.length > 0) {
            for (const candidate of candidates) candidate.ambiguous = true;
        }
    }
    if (!request) {
        const sameTurn = [...requests.paired.values()].some(
            (candidate) =>
                !candidate.explicit &&
                !(candidate.systemSeen && candidate.messagesSeen) &&
                (stage === "system-after-messages" || candidate.turnId === turnId),
        );
        request = {
            sessionId,
            identity: identity ?? {},
            turnId,
            explicit: identity !== undefined,
            systemSeen: false,
            systemDone: false,
            messagesSeen: false,
            messagesEnded: false,
            permitted: undefined,
            signedThinkingKept: undefined,
            ambiguous: identity === undefined && (turnId === undefined || sameTurn),
        };
        const blocked = [...requests.paired.values()].filter(
            (candidate) =>
                !candidate.explicit &&
                candidate.ambiguous &&
                !(candidate.systemSeen && candidate.messagesSeen) &&
                candidate.turnId === turnId,
        ).length;
        if (typeof identity === "object") {
            requests.drafts.set(identity, request);
            requests.draftCount++;
        } else if (request.explicit || !request.ambiguous || blocked < 2) {
            requests.paired.set(request.identity, request);
        }
    }
    if (stage === "messages") request.messagesSeen = true;
    else request.systemSeen = true;
    return request;
}
function lookup(
    requests: SessionRequests | undefined,
    identity: SystemDateRequestIdentity,
): RequestState | undefined {
    if (typeof identity === "object") {
        const draft = requests?.drafts.get(identity);
        if (draft) return draft;
    }
    return requests?.paired.get(identity);
}
function state(
    history: Set<string>,
    request: SystemDateRequest | undefined,
): RequestState | undefined {
    if (!request) return;
    const current = lookup(channels.get(history)?.get(request.sessionId), request.identity);
    return current === request ? current : undefined;
}
export function systemDateRefreshPermission(
    history: Set<string>,
    request: SystemDateRequest | undefined,
): boolean | undefined {
    const current = state(history, request);
    return current?.ambiguous ? undefined : current?.permitted;
}
/**
 * Whether the paired messages pass reported that it left signed thinking on
 * the wire; undefined until that pass has finished, when the pairing is
 * ambiguous, or when the pass could not report it.
 */
export function systemDateSignedThinkingKept(
    history: Set<string>,
    request: SystemDateRequest | undefined,
): boolean | undefined {
    const current = state(history, request);
    return current?.ambiguous ? undefined : current?.signedThinkingKept;
}
export function waitForSystemDateRefresh(
    history: Set<string>,
    request: SystemDateRequest | undefined,
    apply: (permitted: boolean, signedThinkingKept: boolean | undefined) => void,
): boolean {
    const current = state(history, request);
    if (!current) return false;
    current.waiting = apply;
    return true;
}
function retire(history: Set<string>, current: RequestState): void {
    const unpairable = !current.explicit && current.turnId === undefined;
    const messagesDone = current.permitted !== undefined || current.messagesEnded;
    if (!unpairable && !(current.systemDone && messagesDone)) return;
    if (unpairable) {
        const apply = current.waiting;
        current.waiting = undefined;
        apply?.(false, undefined);
    }
    endSystemDateRequest(history, current.sessionId, current.identity);
}
/**
 * Records the messages pass's decision. `permitted` lets a queued date refresh
 * ride this pass's rebuild. `signedThinkingKept` says the pass served signed
 * thinking, so nothing in front of it, the system
 * date included, may change on this request; omit it when the pass cannot tell.
 */
export function finishSystemDateRefresh(
    history: Set<string>,
    request: SystemDateRequest | undefined,
    permitted: boolean,
    signedThinkingKept?: boolean,
): void {
    const current = state(history, request);
    if (!current) return;
    current.permitted = current.ambiguous ? false : permitted;
    current.signedThinkingKept = current.ambiguous ? undefined : signedThinkingKept;
    const apply = current.waiting;
    current.waiting = undefined;
    apply?.(current.permitted, current.signedThinkingKept);
    retire(history, current);
}
export function finishSystemDateHook(
    history: Set<string>,
    request: SystemDateRequest | undefined,
): void {
    const current = state(history, request);
    if (!current) return;
    current.systemDone = true;
    retire(history, current);
}
export function clearSystemDateRefresh(history: Set<string>, sessionId: string): void {
    channels.get(history)?.delete(sessionId);
}

/**
 * Forgets one request. A date update still waiting for it is dropped without an
 * answer: the prompt already carries the frozen date, and the refresh that asked
 * for the new one stays queued until an update is applied.
 */
export function endSystemDateRequest(
    history: Set<string>,
    sessionId: string,
    identity: SystemDateRequestIdentity,
): void {
    const channel = channels.get(history);
    const requests = channel?.get(sessionId);
    if (!requests) return;
    if (typeof identity === "object" && requests.drafts.delete(identity)) requests.draftCount--;
    requests.paired.delete(identity);
    if (requests.draftCount === 0 && requests.paired.size === 0) channel?.delete(sessionId);
}

/**
 * The messages pass exited. If it exited without a decision, for example because the
 * last good request is sent again, its request has to go. A host that prepares the
 * messages first still asks for this request's system prompt, though, so the request
 * then stays until that stage has run. Dropped earlier, that stage would open a new
 * request, take the next messages pass for its own, and leave the system prompt of
 * every later request in the turn without the permission of its own messages pass.
 */
export function abandonUnfinishedSystemDateMessages(history: Set<string>, output: object): void {
    const request = state(history, outputRequests.get(output));
    if (!request || request.permitted !== undefined) return;
    request.messagesEnded = true;
    if (request.systemSeen) endSystemDateRequest(history, request.sessionId, request.identity);
}

/** The host got an error in place of these messages, so this request goes no further. */
export function refuseSystemDateMessages(output: object): void {
    const request = outputRequests.get(output);
    if (request) refusedRequests.add(request);
}
