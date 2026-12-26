import {
	type FreeTierNotice,
	registerFreeTierNoticeSink,
} from "@magic-context/core/shared/free-tier-notice";

interface PiNoticeContext {
	hasUI?: boolean;
	ui?: { notify?: (message: string, level: "warning") => unknown };
}

/**
 * Show notices about a refused or skipped background model through Pi's own
 * notify, the channel the stale-build warning already uses. Without an
 * interactive UI (print mode, RPC) the sink declines, so only the log records it.
 */
export function bindFreeTierNotice(ctx: PiNoticeContext): () => void {
	return registerFreeTierNoticeSink("pi", (notice: FreeTierNotice) => {
		const notify = ctx.hasUI ? ctx.ui?.notify : undefined;
		if (!notify) return false;
		void Promise.resolve(
			notify.call(ctx.ui, `${notice.title}. ${notice.message}`, "warning"),
		).catch(() => {});
		return true;
	});
}
