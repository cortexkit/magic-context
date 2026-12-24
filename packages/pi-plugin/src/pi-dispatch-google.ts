import { PI_OMP_IMAGE_NOTE } from "./pi-dispatch-kiro";
import { ompVersionBefore } from "./pi-harness-kind";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/** Native Gemini/Vertex plans and Cloud Code Assist's request envelope. */
export function piGoogleConversation(
	payload: unknown,
): Record<string, unknown> | undefined {
	if (!payload || typeof payload !== "object") return undefined;
	const body = payload as Record<string, unknown>;
	if (body.messages !== undefined || body.input !== undefined) return undefined;
	if (Array.isArray(body.contents)) return body;
	const request = body.request;
	if (!request || typeof request !== "object") return undefined;
	const conversation = request as Record<string, unknown>;
	return Array.isArray(conversation.contents) ? conversation : undefined;
}

/** The images of one tool result, and the call it answers. */
export interface PiGoogleToolImages {
	parts: unknown[];
	/** The call's place among all calls sent so far. */
	call: number | undefined;
}

/**
 * The parts Oh My Pi writes for the images of one tool result when the model
 * cannot take them inside the function response
 * (`compat.multimodalFunctionResponse` is not set, as for Gemini 1.5 and 2.x);
 * none for a result without images (pi-ai google-shared.ts convertMessages and
 * convertGoogleImagePart, the same for the Generative AI, Vertex and Gemini CLI
 * APIs from 18.12.0 to 19.8.12).
 */
export function piGoogleToolImageParts(message: unknown): unknown[] {
	const content = object(message)?.content;
	const images = (Array.isArray(content) ? content : []).flatMap((value) => {
		const image = object(value);
		return image?.type === "image" ? [image] : [];
	});
	if (!images.length) return [];
	return [
		{ text: "Tool result image:" },
		...images.map(({ mimeType, data, url, providerFile }) => {
			const file = object(providerFile);
			const fileUri = (file?.provider === "google" && file.uri) || url;
			return fileUri
				? { fileData: { fileUri, mimeType } }
				: { inlineData: { mimeType, data } };
		}),
	];
}

/**
 * The one user message behind a run of tool results, with the images of all of
 * them. From 18.12.3 they stand in the order of the calls; a result whose call
 * is not known keeps its place (sortKnownInPlace).
 */
export function piGoogleToolImageRow(
	run: readonly PiGoogleToolImages[],
	ompHostVersion?: string,
): unknown[] {
	const ordered = [...run];
	if (!ompVersionBefore(ompHostVersion, [18, 12, 3])) {
		const known = run.filter(({ call }) => call !== undefined);
		known.sort((a, b) => Number(a.call) - Number(b.call));
		for (const [index, { call }] of run.entries())
			if (call !== undefined)
				ordered[index] = known.shift() as PiGoogleToolImages;
	}
	return ordered.flatMap(({ parts }) => parts);
}

/** Whether a function response holds the note the host leaves for a dropped image. */
export function piGoogleNotesDroppedImage(response: unknown): boolean {
	return Object.values(object(response) ?? {}).some(
		(text) => typeof text === "string" && PI_OMP_IMAGE_NOTE.test(text),
	);
}
