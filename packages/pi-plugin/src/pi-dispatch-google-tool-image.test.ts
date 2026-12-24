import { afterAll, expect, test } from "bun:test";
import {
	customHostModel,
	customHosts,
	loadHostBeforeCallOrder,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_IMAGE,
	type FoldMessage,
	foldAssistant,
	foldCall,
	foldResult,
	foldText,
	foldUser,
	stampFolds,
	toolImageHistories,
} from "./__tests__/omp-fold-shapes";
import {
	piDispatchMismatchDiagnostic,
	piDispatchRowCount,
	piPreparedDispatchRowLimit,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Gemini 1.5 and 2.x take no image inside a function response. Oh My Pi sends
// the images a tool returned to them in a user message of its own, "Tool result
// image:", behind the last result in a row.

afterAll(restoreOmpCustomHostEnvironment);

test("the images stand in the order of the calls from 18.12.3, before in the order of the results", async () => {
	for (const [host, version, order] of [
		[older, "18.12.2", ["VFdP", "T05F"]],
		[customHosts[0], "18.12.3", ["T05F", "VFdP"]],
	] as const) {
		const model = customHostModel("google-generative-ai");
		Object.assign(model.compat, { multimodalFunctionResponse: false });
		const messages = new Map(toolImageHistories(model)).get(
			"in results out of the calls' order",
		) as FoldMessage[];
		const body = await host.send(messages, model);
		const images = contentsOf(body)
			.flatMap((row) => row.parts)
			.flatMap((part) => part.inlineData?.data ?? []);
		expect(images).toEqual([...order]);
		const on = (version: string) =>
			piPreparedStructureMismatch(
				body,
				preparePiDispatch(messages, model as never, true, undefined, version)
					.structure,
			);
		expect(on(version)).toBeUndefined();
		expect(on(version === "18.12.2" ? "18.12.3" : "18.12.2")).toContain(
			"comparison=content",
		);
	}
});

const APIS = [
	"google-generative-ai",
	"google-vertex",
	"google-gemini-cli",
] as const;
type Body = Awaited<ReturnType<(typeof customHosts)[number]["send"]>>;
const contentsOf = (body: Body): Body[] =>
	body.contents ?? body.request.contents;
const withContents = (body: Body, change: (rows: Body[]) => Body[]): Body => {
	const copy = structuredClone(body);
	(copy.request ?? copy).contents = change(contentsOf(copy));
	return copy;
};

const older = await loadHostBeforeCallOrder();

for (const host of [older, ...customHosts])
	for (const api of APIS) {
		if (!host.supports(api)) continue;
		const modelWith = (multimodalFunctionResponse: boolean) => {
			const model = customHostModel(api);
			Object.assign(model.compat, { multimodalFunctionResponse });
			return model;
		};
		const difference = (
			body: Body,
			messages: FoldMessage[],
			model: ReturnType<typeof modelWith>,
		) =>
			piPreparedStructureMismatch(
				body,
				preparePiDispatch(
					messages,
					model as never,
					true,
					undefined,
					host.version,
				).structure,
			);
		const label = `${host.version} ${api}`;

		test(`${label}: images of a tool are expected where the host puts them`, async () => {
			for (const inside of [false, true]) {
				const model = modelWith(inside);
				const refused: string[] = [];
				for (const [name, messages] of toolImageHistories(model)) {
					const body = await host.send(messages, model);
					expect(
						JSON.stringify(body).includes('"text":"Tool result image:"'),
					).toBe(!inside);
					const mismatch = difference(body, messages, model);
					if (mismatch) refused.push(`${name}: ${mismatch}`);
				}
				expect(refused).toEqual([]);
			}
		});

		test(`${label}: a missing, changed, moved or added image row is refused`, async () => {
			const model = modelWith(false);
			const accepted: string[] = [];
			for (const [name, messages] of toolImageHistories(model)) {
				const body = await host.send(messages, model);
				const at = contentsOf(body).findIndex(
					(row) => row.parts[0].text === "Tool result image:",
				);
				const change = (row: Body, parts: Body[]) => ({ ...row, parts });
				const changes: Record<string, (rows: Body[]) => Body[]> = {
					missing: (rows) => rows.toSpliced(at, 1),
					twice: (rows) => rows.toSpliced(at, 0, rows[at]),
					"in front of its result": (rows) =>
						rows.toSpliced(at - 1, 2, rows[at], rows[at - 1]),
					"in another role": (rows) =>
						rows.with(at, { ...rows[at], role: "model" }),
					"without its caption": (rows) =>
						rows.with(at, change(rows[at], rows[at].parts.slice(1))),
					"with another image": (rows) =>
						rows.with(
							at,
							change(rows[at], [
								...rows[at].parts.slice(0, -1),
								{ inlineData: { mimeType: "image/png", data: "T1RIRVI=" } },
							]),
						),
				};
				if (at + 1 < contentsOf(body).length)
					changes["behind the next row"] = (rows) =>
						rows.toSpliced(at, 2, rows[at + 1], rows[at]);
				// An 18.x host says nothing when it drops an image and keeps the text,
				// so there this request may be one it trimmed for a provider's limit.
				if (host.version.startsWith("18.")) delete changes.missing;
				for (const [what, apply] of Object.entries(changes))
					if (!difference(withContents(body, apply), messages, model))
						accepted.push(`${name}: ${what}`);
				// The same request belongs to no model that takes the image inside.
				if (!difference(body, messages, modelWith(true)))
					accepted.push(`${name}: on a model that takes images inside`);
				if (
					!difference(
						await host.send(messages, modelWith(true)),
						messages,
						model,
					)
				)
					accepted.push(`${name}: sent inside the result`);
			}
			expect(accepted).toEqual([]);
		});

		test(`${label}: the row counts, and leaves when its images are dropped`, async () => {
			const model = modelWith(false);
			const image = (data: string) => ({ ...FOLD_IMAGE, data });
			const history = (...content: unknown[]) =>
				stampFolds([
					foldUser([foldText("prompt")]),
					foldAssistant(model, [foldCall("call_1")]),
					foldResult("call_1", content),
					foldUser([foldText("next"), image("TkVYVA==")]),
				]);
			const messages = history(foldText("a picture"), image("T05F"));
			const { structure } = preparePiDispatch(
				messages,
				model as never,
				true,
				undefined,
				host.version,
			);
			const body = await host.send(messages, model);
			expect(piDispatchRowCount(body, structure)).toBe(5);
			expect(piPreparedDispatchRowLimit(structure)).toBe(5);
			// What the host sends after it dropped the oldest image for a limit.
			const note = foldText("[1 image omitted: provider image limit]");
			const trimmed = [
				foldText("a picture"),
				...(host.version.startsWith("18.") ? [] : [note]),
			];
			expect(
				difference(
					await host.send(history(...trimmed), model),
					messages,
					model,
				),
			).toBeUndefined();
			// The refusal's log compares the rows that were really expected.
			const changed = JSON.parse(
				JSON.stringify(body).replace("T05F", "T1RIRVI="),
			);
			const mismatch = difference(changed, messages, model) ?? "";
			expect(mismatch).toContain("comparison=content");
			const log = piDispatchMismatchDiagnostic(changed, structure, mismatch);
			expect(log.expected).toHaveLength(log.actual.length);
			expect(log.expected.map(({ role }) => role)).toEqual(
				log.actual.map(({ role }) => role),
			);
		});
	}
