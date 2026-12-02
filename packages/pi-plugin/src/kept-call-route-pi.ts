// Where a dropped call kept in place keeps the `{"dropped": …}` marker even
// though a removal of its pair is recorded.
//
// Elsewhere such a call is sent with the arguments the model wrote (see
// createPiTranscript's keptCallKeepsRealArguments), because Pi refuses a
// marker in place of a string input before the request is sent. Anthropic's
// own API accepts the marker, and on its Claude models that sign their
// thinking over every byte before it, changing an old call's arguments
// invalidates the signatures that follow and costs one rejected request.
// For recorded removals, retain the provider-name match used by older requests.
// A new flush uses the separate provider-and-API check below.
// The answer depends only on the pass's model: a model change, which may
// rebuild the cached prefix, is the only pass where it changes. A router
// that resolves to Claude is not Anthropic's own API here; its target is not
// visible to the pass.

/** Whether kept dropped calls keep the marker for requests to `provider`. */
export function keptCallsKeepMarkerFor(provider: string | undefined): boolean {
	return provider === "anthropic";
}

export function isPiAnthropicMessagesRoute(
	provider: string | undefined,
	api: string | undefined,
): boolean {
	return provider === "anthropic" && api === "anthropic-messages";
}
