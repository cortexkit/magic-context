import { afterEach, expect, it } from "bun:test";
import { queuePendingOp } from "@magic-context/core/features/magic-context/storage";
import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import {
	arc,
	argsOf,
	CALL,
	callForm,
	fixture,
	type Message,
	nativeItem,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { userMessage } from "./test-utils.test";

const model = {
	...router,
	id: "ordinary-responses",
	provider: "mock-azure",
	api: "azure-openai-responses",
};
const realInput = "write real input";
const savedInput = "previous native input";
const savedRecord = JSON.stringify({ input: savedInput });
const otherCall = "call-b|fc-b";

afterEach(runCleanups);

it("keeps canonical and native arguments in sync after a fresh decision with an old native input", async () => {
	const sid = "flush-native-durable";
	const history = [
		userMessage("run", 1) as Message,
		...arc({ model, withNative: true, custom: true, input: realInput }),
		userMessage("next", 4) as Message,
	];
	const f = fixture(sid, history, model, {}, true);
	await f.pass(10);
	saveNativeToolInputs(f.db, sid, new Map([[CALL, savedRecord]]));
	const old = await f.pass(10);
	expect(nativeItem(old)?.input).toBe(savedInput);
	expect(f.tag().status).toBe("active");
	queuePendingOp(f.db, sid, f.tag().tagNumber, "drop");
	await f.flush();
	const decision = await f.pass(10);
	const replay = await f.pass(10);
	expect(f.tag().dropMode).toBe("skeleton_real");
	expect(argsOf(decision)).toEqual({ input: realInput });
	expect(nativeItem(decision)?.input).toBe(realInput);
	expect(nativeItem(replay)?.input).toBe(realInput);
	expect(callForm(replay)).toEqual(callForm(decision));
	expect(f.records()).toEqual([]);
});

it("preserves a saved native input for an existing skeleton_real row during a fresh flush decision", async () => {
	const sid = "flush-native-existing-skeleton";
	const history = [
		userMessage("run", 1) as Message,
		...arc({ model, withNative: true, custom: true, input: realInput }),
		...arc({ model, withNative: true, custom: true, id: otherCall, time: 4 }),
		userMessage("next", 6) as Message,
	];
	const f = fixture(sid, history, model, {}, true);
	await f.pass(10);
	f.setDropped(CALL, "skeleton_real");
	saveNativeToolInputs(f.db, sid, new Map([[CALL, savedRecord]]));
	const prior = await f.pass(10);
	expect(argsOf(prior)).toEqual({ input: realInput });
	expect(nativeItem(prior)?.input).toBe(savedInput);
	queuePendingOp(f.db, sid, f.tag(otherCall).tagNumber, "drop");
	await f.flush();
	const decision = await f.pass(10);
	const replay = await f.pass(10);
	expect(f.tag(otherCall).status).toBe("dropped");
	expect(callForm(decision)).toEqual(callForm(prior));
	expect(callForm(replay)).toEqual(callForm(prior));
	expect(f.records()).toEqual([[CALL, savedRecord]]);
});
