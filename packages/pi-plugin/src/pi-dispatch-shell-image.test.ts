import { afterAll, expect, test } from "bun:test";
import {
	CUSTOM_HOST_APIS,
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	FOLD_IMAGE,
	type FoldMessage,
	foldAssistant,
	foldText,
	foldUser,
	shellImageHistories,
	stampFolds,
} from "./__tests__/omp-fold-shapes";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// A shell command the user runs can return images. Oh My Pi sends them behind
// the command's text, so the image count of the request holds them too.

afterAll(restoreOmpCustomHostEnvironment);

const shell = (...images: string[]): FoldMessage => ({
	role: "bashExecution",
	command: "make",
	output: "built",
	exitCode: 0,
	cancelled: false,
	images: images.map((data) => ({ ...FOLD_IMAGE, data })),
});

for (const host of customHosts)
	for (const api of CUSTOM_HOST_APIS) {
		if (!host.supports(api)) continue;
		const model = customHostModel(api);
		if (api.startsWith("google"))
			Object.assign(model.compat, { multimodalFunctionResponse: true });
		const plan = (messages: FoldMessage[]) =>
			preparePiDispatch(messages, model as never, true, undefined, host.version)
				.structure;

		test(`${host.version} ${api}: images of a shell command are counted beside any others`, async () => {
			const refused: string[] = [];
			for (const [name, messages] of shellImageHistories(model)) {
				const mismatch = piPreparedStructureMismatch(
					await host.send(messages, model),
					plan(messages),
				);
				if (mismatch) refused.push(`${name}: ${mismatch}`);
			}
			expect(refused).toEqual([]);
		});

		test(`${host.version} ${api}: a missing or added image of a shell command is refused`, async () => {
			const history = (...last: string[]) =>
				stampFolds([
					foldUser([foldText("look here"), FOLD_IMAGE]),
					foldAssistant(model, [foldText("done")]),
					shell(...last),
					foldUser([foldText("next")]),
				]);
			const prepared = plan(history("U0hFTEw="));
			const sent = async (...last: string[]) =>
				piPreparedStructureMismatch(
					await host.send(history(...last), model),
					prepared,
				);
			expect(await sent("U0hFTEw=")).toBeUndefined();
			// The host drops the oldest images first, so without the newest one the
			// request is not one it would trim.
			expect(await sent()).toContain("comparison=images");
			expect(await sent("U0hFTEw=", "VFdP")).toContain("comparison=image");
		});
	}

test("a Python run has no images of its own", async () => {
	const host = customHosts[2];
	const model = customHostModel("openai-completions");
	const messages = stampFolds([
		foldUser([foldText("look here"), FOLD_IMAGE]),
		{
			role: "pythonExecution",
			code: "print(1)",
			output: "1",
			exitCode: 0,
			cancelled: false,
			images: [FOLD_IMAGE],
		},
	]);
	expect(
		piPreparedStructureMismatch(
			await host.send(messages, model),
			preparePiDispatch(messages, model as never, true, undefined, host.version)
				.structure,
		),
	).toBeUndefined();
});
