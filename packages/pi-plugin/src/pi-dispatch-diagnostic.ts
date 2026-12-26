import { createHash } from "node:crypto";
import { log as coreLog } from "@magic-context/core/shared/logger";
import type { PiDispatchHarm } from "./pi-dispatch-harm";
import {
	type PiPreparedStructure,
	piDispatchMismatchDiagnostic,
} from "./pi-dispatch-structure";
import type { PiResponsesTextPhase } from "./pi-responses-output-text";

type TextEntry = [text: string, phase: PiResponsesTextPhase | null];

function fingerprints(entries: readonly TextEntry[]): string {
	// An equality witness helps separate text edits from phase changes without
	// putting the text itself in a log that a reporter may share.
	return (
		entries
			.map(
				([text, phase]) =>
					`${text.length}/${phase ?? "none"}/${createHash("sha256").update(text, "utf8").digest("hex").slice(0, 8)}`,
			)
			.join(",") || "none"
	);
}

/** Keep each safe scalar in its own log slot so doctor issue reports retain it. */
export function logPiDispatchMismatch(
	payload: unknown,
	prepared: PiPreparedStructure | undefined,
	mismatch: string,
	log: (message: string) => void = coreLog,
	result?:
		| { sent: { kind: string; sessionId: string } }
		| { harm: PiDispatchHarm },
): void {
	try {
		const foreign =
			/foreign rule=([1-4]) reason=(prepared-row|not-text-user|tool-pair|session-content|unreadable-branch|ambiguous-rewrite|search-limit|limit) count=(\d+) chars=(\d+)(?: gapPrepared=(\d+) gapWire=(\d+) gapChars=(\d+))?/u.exec(
				mismatch,
			);
		const rule = Number(foreign?.[1] ?? 0);
		const reason = foreign?.[2] ?? "none";
		const count = Number(foreign?.[3] ?? 0);
		const chars = Number(foreign?.[4] ?? 0);
		const gapPrepared = Number(foreign?.[5] ?? 0);
		const gapWire = Number(foreign?.[6] ?? 0);
		const gapChars = Number(foreign?.[7] ?? 0);
		const {
			row,
			firstInjectorRow,
			firstInjectorKind,
			expected: [e0, e1, e2],
			actual: [a0, a1, a2],
			assistantText,
			leading,
		} = piDispatchMismatchDiagnostic(payload, prepared, mismatch);
		const comparisonLabel =
			/(?:^| )comparison=(role|call count|result count|call id|result id|name|count|timestamp|content|assistant text|images|image count|alignment|exception)(?:[; ]|$)/u.exec(
				mismatch,
			)?.[1] ?? "unknown";
		// Literal choices let the issue report keep comparison names containing
		// spaces without allowing arbitrary strings in the same log position.
		const comparison =
			comparisonLabel === "role"
				? "role"
				: comparisonLabel === "call count"
					? "call count"
					: comparisonLabel === "result count"
						? "result count"
						: comparisonLabel === "call id"
							? "call id"
							: comparisonLabel === "result id"
								? "result id"
								: comparisonLabel === "name"
									? "name"
									: comparisonLabel === "count"
										? "count"
										: comparisonLabel === "timestamp"
											? "timestamp"
											: comparisonLabel === "content"
												? "content"
												: comparisonLabel === "assistant text"
													? "assistant text"
													: comparisonLabel === "images"
														? "images"
														: comparisonLabel === "image count"
															? "image count"
															: comparisonLabel === "alignment"
																? "alignment"
																: comparisonLabel === "exception"
																	? "exception"
																	: "unknown";
		const rows = `row=${row} firstInjectorRow=${firstInjectorRow} firstInjectorKind=${firstInjectorKind} foreignRule=${rule} foreignReason=${reason} foreignCount=${count} foreignChars=${chars} foreignGapPrepared=${gapPrepared} foreignGapWire=${gapWire} foreignGapChars=${gapChars} kinds[text=1,image=2,call=4,result=8,thinking=16,other=32] expectedPrevious role=${e0.role} parts=${e0.parts} kinds=${e0.kinds} chars=${e0.chars} injector=${e0.injector}; expectedCurrent role=${e1.role} parts=${e1.parts} kinds=${e1.kinds} chars=${e1.chars} injector=${e1.injector}; expectedNext role=${e2.role} parts=${e2.parts} kinds=${e2.kinds} chars=${e2.chars} injector=${e2.injector}; actualPrevious role=${a0.role} parts=${a0.parts} kinds=${a0.kinds} chars=${a0.chars} injector=${a0.injector}; actualCurrent role=${a1.role} parts=${a1.parts} kinds=${a1.kinds} chars=${a1.chars} injector=${a1.injector}; actualNext role=${a2.role} parts=${a2.parts} kinds=${a2.kinds} chars=${a2.chars} injector=${a2.injector}; comparison=${comparison}`;
		if (result && "sent" in result) {
			const expected =
				assistantText?.expected.map((pair): TextEntry => JSON.parse(pair)) ??
				[];
			const actual =
				assistantText?.actual.map((pair): TextEntry => JSON.parse(pair)) ?? [];
			log(
				`[magic-context][pi] OMP request sent with a difference: kind=${result.sent.kind} session=${result.sent.sessionId} ${rows}; expectedEntries[utf16/phase/sha256-8]=${fingerprints(expected)} actualEntries[utf16/phase/sha256-8]=${fingerprints(actual)}`,
			);
			return;
		}
		if (result && "harm" in result)
			log(
				`[magic-context][pi] ERROR dispatch structure refused: harm=${result.harm.kind} size=${result.harm.size} unit=${result.harm.unit}; ${rows}`,
			);
		else log(`[magic-context][pi] ERROR dispatch structure refused: ${rows}`);
		if (assistantText) {
			const expected = assistantText.expected.map(
				(pair): TextEntry => JSON.parse(pair),
			);
			const actual = assistantText.actual.map(
				(pair): TextEntry => JSON.parse(pair),
			);
			const alternates =
				assistantText.alternates?.map((form) =>
					form.map((pair): TextEntry => JSON.parse(pair)),
				) ?? [];
			let first = 0;
			while (
				first < expected.length &&
				first < actual.length &&
				(assistantText.expected[first] === assistantText.actual[first] ||
					assistantText.alternates?.some(
						(form) => form[first] === assistantText.actual[first],
					))
			)
				first++;
			const e = expected[first];
			const a = actual[first];
			const difference =
				!e || !a
					? "count"
					: e[0] === a[0] ||
							alternates.some((form) => form[first]?.[0] === a[0])
						? "phase"
						: e[1] === a[1] ||
								alternates.some((form) => form[first]?.[1] === a[1])
							? "text"
							: "text+phase";
			log(
				`[magic-context][pi] ERROR dispatch assistant text comparison: row=${row} firstEntry=${first} difference=${difference} expectedCount=${expected.length} actualCount=${actual.length} expectedEntries[utf16/phase/sha256-8]=${fingerprints(expected)} actualEntries[utf16/phase/sha256-8]=${fingerprints(actual)} alternateExpectedEntries[utf16/phase/sha256-8]=${fingerprints(alternates[0] ?? [])} secondAlternateExpectedEntries[utf16/phase/sha256-8]=${fingerprints(alternates[1] ?? [])}`,
			);
		}
		if (leading) {
			// The refusal line prints normalized roles, so a developer item compared
			// as a user row reads as role=user there. This line names the real wire
			// roles and how many leading items were instructions or session rows.
			const [w0, w1, w2] = leading.wireRoles;
			log(
				`[magic-context][pi] ERROR dispatch leading rows: row=${row} leadingInstructions=${leading.instructions} leadingSessionRows=${leading.sessionRows} leadingAligned=${leading.aligned} actualPrevious wireRole=${w0} actualCurrent wireRole=${w1} actualNext wireRole=${w2}`,
			);
		}
	} catch {
		// Logging cannot mask the original dispatch refusal.
	}
}
