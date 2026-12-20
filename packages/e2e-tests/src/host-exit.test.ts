import { expect, test } from "bun:test";
import { bunReportLink, type HostExit, isHostRuntimeCrash } from "./host-exit";

const RECORDED_BUN_REPORT = `============================================================
Bun v1.3.14 (0d9b296a) Linux x64 (baseline)
Linux Kernel v6.18.58 | glibc v2.41

panic(main thread): Segmentation fault at address 0x0
oh no: Bun has crashed. This indicates a bug in Bun, not your code.

To send a redacted crash report to Bun's team,
please file a GitHub issue using the link below:

 https://bun.report/1.3.14/Ba10d9b296k3GugooC4664tE+2+P______23nxrC_23nxrC23nxrC23nxrC23nxrC23nxrCmsvprCwpthhF0umj9Dw2s92Cyho92CA2AA
`;

const crash: HostExit = {
	kind: "OpenCode 1",
	version: "1.18.31",
	code: null,
	signal: "SIGILL",
	teardownStarted: false,
	signalledByHarness: false,
	stderr: RECORDED_BUN_REPORT,
};

test("recognizes the recorded Bun panic and extracts its report link", () => {
	expect(isHostRuntimeCrash(crash)).toBe(true);
	expect(bunReportLink(crash)).toStartWith("https://bun.report/1.3.14/");
});

test("recognizes Bun's unlabelled segmentation fault only with the native signal and report", () => {
	const exit: HostExit = {
		...crash,
		version: "1.19.6",
		signal: "SIGSEGV",
		stderr: RECORDED_BUN_REPORT.replaceAll("1.3.14", "1.4.4").replace(
			"panic(main thread): Segmentation fault at address 0x0",
			"panic: Segmentation fault at address 0x20",
		),
	};
	expect(isHostRuntimeCrash(exit)).toBe(true);
	expect(isHostRuntimeCrash({ ...exit, signal: null, code: 1 })).toBe(false);
	expect(isHostRuntimeCrash({ ...exit, signalledByHarness: true })).toBe(false);
	expect(isHostRuntimeCrash({ ...exit, teardownStarted: true })).toBe(false);
	for (const missing of ["panic:", "Segmentation fault", "oh no:", "https://bun.report/"]) {
		expect(isHostRuntimeCrash({ ...exit, stderr: exit.stderr.replace(missing, "") })).toBe(false);
	}
});

test("recognizes a crash report with a different Bun version and nonzero exit code", () => {
	expect(isHostRuntimeCrash({ ...crash, code: 126, signal: null, stderr: crash.stderr.replaceAll("1.3.14", "2.0.0") })).toBe(true);
});

test("rejects SIGILL alone and a JavaScript exception from the plugin", () => {
	expect(isHostRuntimeCrash({ ...crash, stderr: "SIGILL: Segmentation fault" })).toBe(false);
	expect(isHostRuntimeCrash({ ...crash, signal: null, code: 1, stderr: "TypeError: crash\n  at plugin/transform.ts:1" })).toBe(false);
});

test("requires both complete Bun panic markers and an abnormal exit", () => {
	expect(isHostRuntimeCrash({ ...crash, stderr: crash.stderr.replace("panic(", "error(") })).toBe(false);
	expect(isHostRuntimeCrash({ ...crash, stderr: crash.stderr.replace("oh no:", "not oh no:") })).toBe(false);
	expect(isHostRuntimeCrash({ ...crash, signal: null, code: 0 })).toBe(false);
});

test("rejects an otherwise exact Bun report if the harness was already stopping the host", () => {
	expect(isHostRuntimeCrash({ ...crash, teardownStarted: true })).toBe(false);
	expect(isHostRuntimeCrash({ ...crash, signalledByHarness: true })).toBe(false);
});
