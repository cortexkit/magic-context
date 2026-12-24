import type { PiChatHistoryModel } from "./pi-dispatch-chat-history";
import { piReadsVideo } from "./pi-dispatch-tool-media";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

/**
 * The videos the hidden notices right in front of a prompt announce, by the
 * position of their preview among the prompt's images, counted from one. The
 * nearest notice comes first in the walk, so the farthest one wins a position
 * two notices claim.
 */
function announcedVideos(
	messages: readonly unknown[],
	prompt: number,
): Map<number, Record<string, unknown>> {
	const videos = new Map<number, Record<string, unknown>>();
	for (let index = prompt - 1; index >= 0; index--) {
		const notice = object(messages[index]);
		if (notice?.role !== "custom" || notice.display !== false) break;
		const details = object(notice.details);
		if (
			notice.customType !== "video-attachment" ||
			typeof details?.index !== "number" ||
			typeof details.path !== "string" ||
			!details.path
		)
			continue;
		const ref = typeof details.ref === "number" ? details.ref : details.index;
		videos.set(details.index, {
			type: "video",
			videoId:
				typeof details.videoId === "string" && details.videoId
					? details.videoId
					: `vid_${ref}`,
		});
	}
	return videos;
}

/**
 * The prepared messages with a video in place of its preview image, as Oh My Pi
 * sends a typed prompt to a model that reads videos. An attached video is saved
 * as an image in the prompt and a hidden "video-attachment" notice in front of
 * it (pi-coding-agent session/messages.ts precedingVideoAttachments and
 * projectUserVideoReferences, the same from 19.6.0 to 19.8.12). Used only to
 * predict the request; returns `messages` itself when nothing changes.
 */
export function piOmpVideoReferences(
	messages: readonly unknown[],
	model: PiChatHistoryModel | undefined,
): readonly unknown[] {
	// No version check is needed: hosts before 19.6.0 drop `supportsVideoRead`
	// when they build the model, even if the user set it.
	if (!piReadsVideo(model)) return messages;
	let output = messages;
	for (const [index, value] of messages.entries()) {
		const message = object(value);
		if (message?.role !== "user" || !Array.isArray(message.content)) continue;
		const videos = announcedVideos(messages, index);
		if (!videos.size) continue;
		let images = 0;
		const content = message.content.map((block) => {
			if (object(block)?.type !== "image") return block;
			const video = videos.get(++images);
			return video ? { ...video, preview: block } : block;
		});
		if (output === messages) output = messages.slice();
		(output as unknown[])[index] = { ...message, content };
	}
	return output;
}
