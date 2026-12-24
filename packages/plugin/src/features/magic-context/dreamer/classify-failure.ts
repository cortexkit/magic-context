import { describeError } from "../../../shared/error-message";

/**
 * Sorts a dreamer failure by whether a later run of the same work could succeed:
 * `transient: true` covers temporary conditions (provider/network/rate-limit/timeout/
 * abort/lease/busy, or an error explicitly marked transient) that a retry can get past;
 * `transient: false` covers lasting conditions (sign-in refused, model not found,
 * quota exhausted, validation/parse failures) that repeat unchanged on the next attempt.
 */
export function classifyFailure(error: unknown): { transient: boolean; brief: string } {
    const described = describeError(error);
    const brief = described.brief;
    const name = error instanceof Error ? error.name : "";
    const explicitTransient =
        error !== null &&
        typeof error === "object" &&
        (error as { transient?: unknown }).transient === true;
    const combined = `${name} ${brief}`.toLowerCase();
    const transient =
        explicitTransient ||
        name === "AbortError" ||
        /abort|lease|timeout|timed out|econn|socket|network|rate.?limit|429|503|overloaded|sqlite_busy|database is locked/.test(
            combined,
        );
    return { transient, brief };
}
