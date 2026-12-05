import { ompVersionBefore } from "./pi-harness-kind";

// Oh My Pi's prompts/steering/user-interjection.md, byte-identical in 18.10.4,
// 18.12.3, 18.12.6, 19.4.2 and 19.4.3. The host applies it after the context
// hook to every steering user message, to a collaboration guest's prompt and,
// from 19.4.2, to a skill prompt sent while the agent works.
export const PI_OMP_STEERING_TEMPLATE =
	"<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n{{message}}\n";

function object(value: unknown): Record<string, unknown> | undefined {
	return value && typeof value === "object" && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

// Oh My Pi renders its prompt templates with @oh-my-pi/pi-utils prompt.render.
// Up to 19.3.0 that runs prompt.format over the interpolated text, user text
// included (formatAfterInterpolation). From 19.4.0 a new template engine lays
// out the template itself and passes the value through verbatim
// (interpolateVerbatim). Read from pi-utils 18.12.6 and 19.3.0 (format after
// render) and 19.4.0, 19.4.2 and 19.4.3 (src/template.ts).
export function piOmpRenderNotice(
	template: string,
	placeholder: string,
	text: string,
	ompHostVersion?: string,
): string {
	return ompVersionBefore(ompHostVersion, [19, 4, 0])
		? formatAfterInterpolation(template, placeholder, text)
		: interpolateVerbatim(template, placeholder, text);
}

// The 19.4.0 engine (pi-utils 19.4.3 src/template.ts, Writer.block and
// Writer.finish): a placeholder alone on its line is laid out as a block, so
// whitespace-only lines at the value's edges are dropped and every other line
// is kept byte for byte; the template's own final newline after it is
// dropped. A value with no non-whitespace leaves only the template's lines.
// Only the notice templates pinned here are passed in: each holds the
// placeholder alone on its last line, with literal lines the engine keeps as
// they are.
function interpolateVerbatim(
	template: string,
	placeholder: string,
	text: string,
): string {
	const head = template.slice(0, template.indexOf(placeholder));
	const lines = text.split("\n");
	let first = 0;
	let last = lines.length - 1;
	while (first <= last && !/\S/.test(lines[first])) first++;
	while (last >= first && !/\S/.test(lines[last])) last--;
	return first > last
		? head.slice(0, -1)
		: head + lines.slice(first, last + 1).join("\n");
}

// OMP's prompt.render up to 19.3.0 runs prompt.format after interpolation, even
// on user text. Model its default formatting only: trailing whitespace, blank
// runs, XML closing lines and Markdown tables. Code fences disable the latter
// three operations.
function formatAfterInterpolation(
	template: string,
	placeholder: string,
	text: string,
): string {
	const lines = template.replace(placeholder, () => text).split("\n");
	const result: string[] = [];
	let code = false;
	for (let index = 0; index < lines.length; index++) {
		let line = lines[index].trimEnd();
		// OMP scans spaces/tabs before choosing its Unicode trimming path. A
		// blanket trimStart would strip a leading CR and invent a code fence.
		let indent = 0;
		while (line.charCodeAt(indent) === 32 || line.charCodeAt(indent) === 9)
			indent++;
		if (line.charCodeAt(indent) >= 128)
			indent = line.length - line.trimStart().length;
		const start = line.slice(indent);
		if (start.startsWith("```") || start.startsWith("~~~")) {
			code = !code;
			result.push(line);
			continue;
		}
		if (code) {
			result.push(line);
			continue;
		}
		if (/^\|[-:\s|]+\|$/.test(start)) {
			const cells = start.split("|").filter((cell) => cell.trim());
			line =
				line.slice(0, line.length - start.length) +
				"|" +
				cells
					.map((cell) => {
						const value = cell.trim();
						return `${value.startsWith(":") ? ":" : ""}---${value.endsWith(":") ? ":" : ""}`;
					})
					.join("|") +
				"|";
		} else if (/^\|.*\|$/.test(start)) {
			line =
				line.slice(0, line.length - start.length) +
				start
					.split("|")
					.map((cell) => cell.trim())
					.join("|");
		}
		if (!line.trim()) {
			const next = lines[index + 1];
			if (next === undefined || !next.trim()) {
				while (result.at(-1) === "") result.pop();
				while (index + 1 < lines.length && !lines[index + 1].trim()) index++;
				continue;
			}
			if (!result.length || result.at(-1) === "") continue;
		}
		if (/^<\/[a-z_-]+>$/.test(start)) {
			while (result.at(-1) === "") result.pop();
		}
		result.push(line);
	}
	while (result.at(-1) === "") result.pop();
	return result.join("\n");
}

/**
 * The user row Oh My Pi sends for a user-attributed custom message, for the
 * kinds whose exact bytes are modelled; undefined for any other kind or shape.
 * pi-coding-agent session/messages.ts, convertToLlm case "custom" (19.4.3
 * :1266-1298; 18.18.6 :1185-1205):
 * - "collab-prompt" is a steering user message on every host that can chain
 *   (the interjection notice since 15.9.1);
 * - "skill-prompt" is a user row with the message's own content. From 19.4.2
 *   a skill prompt queued while the agent works carries details.steering
 *   (agent-session.ts #queueCustomMessage) and gets the interjection notice.
 *   With details.argsRichText or bodyRichText the host renders rich text the
 *   plugin cannot reproduce.
 * Image-bearing content is not modelled: the host moves images behind the
 * joined text.
 */
export function piOmpUserCustomRow(
	message: Record<string, unknown>,
	ompHostVersion?: string,
): Record<string, unknown> | undefined {
	const content = message.content;
	if (
		typeof content !== "string" &&
		!(
			Array.isArray(content) &&
			content.every(
				(part) =>
					object(part)?.type === "text" &&
					typeof object(part)?.text === "string",
			)
		)
	)
		return undefined;
	let steering: boolean;
	if (message.customType === "collab-prompt") steering = true;
	else if (message.customType === "skill-prompt") {
		const details =
			message.details === undefined ? {} : object(message.details);
		if (
			!details ||
			details.argsRichText !== undefined ||
			details.bodyRichText !== undefined
		)
			return undefined;
		// The host tests the flag for truth; only the values it is given are planned.
		if (
			details.steering !== undefined &&
			details.steering !== true &&
			details.steering !== false
		)
			return undefined;
		steering =
			details.steering === true &&
			!ompVersionBefore(ompHostVersion, [19, 4, 2]);
	} else return undefined;
	const row = { role: "user", content, timestamp: message.timestamp };
	return steering
		? piOmpUserHistory({ ...row, steering: true }, ompHostVersion)
		: row;
}

/** Model OMP's user wrapper for dispatch checks only; never rewrite served history. */
export function piOmpUserHistory(
	message: Record<string, unknown>,
	ompHostVersion?: string,
): Record<string, unknown> {
	if (message.role !== "user" || message.steering !== true) return message;
	const content = message.content;
	const text =
		typeof content === "string"
			? content
			: Array.isArray(content)
				? content
						.filter((part) => object(part)?.type === "text")
						.map((part) => object(part)?.text)
						.join("\n")
				: "";
	if (!text.length) return message;
	const { steering: _steering, ...rest } = message;
	const wrapped = piOmpRenderNotice(
		PI_OMP_STEERING_TEMPLATE,
		"{{message}}",
		text,
		ompHostVersion,
	);
	return {
		...rest,
		content:
			typeof content === "string"
				? wrapped
				: [
						{ type: "text", text: wrapped },
						...(Array.isArray(content)
							? content.filter((part) => object(part)?.type === "image")
							: []),
					],
	};
}
