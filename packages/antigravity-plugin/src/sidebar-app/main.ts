/// <reference lib="dom" />
import {
	App,
	applyDocumentTheme,
	applyHostStyleVariables,
	type McpUiStyles,
} from "@modelcontextprotocol/ext-apps";
import type { PanelSearchHit, PanelSnapshot } from "../panel-data";

interface SidebarArgs {
	directory?: string;
	session_id?: string;
	transcript_path?: string;
}

interface ActionResponse {
	ok?: boolean;
	action?: string;
	message?: string;
	results?: PanelSearchHit[];
	snapshot?: PanelSnapshot;
}

interface SearchState {
	status: "idle" | "loading" | "done" | "error";
	query: string;
	results: PanelSearchHit[];
	message: string | null;
}

interface ActionStatus {
	text: string;
	kind: "info" | "ok" | "error";
}

interface ElProps {
	class?: string;
	title?: string;
	text?: string;
	type?: string;
	value?: string;
	placeholder?: string;
	disabled?: boolean;
	selected?: boolean;
	id?: string;
	"aria-label"?: string;
	onClick?: (ev: MouseEvent) => void;
	onSubmit?: (ev: SubmitEvent) => void;
	onChange?: (ev: Event) => void;
	style?: Record<string, string | number | undefined>;
}

type Child = Node | string | number | null | undefined | false;

function h<K extends keyof HTMLElementTagNameMap>(
	tag: K,
	props?: ElProps | null,
	...children: Child[]
): HTMLElementTagNameMap[K] {
	const el = document.createElement(tag);
	if (props) {
		if (props.class) el.className = props.class;
		if (props.title) el.title = props.title;
		if (props.id) el.id = props.id;
		if (props.type !== undefined) (el as HTMLInputElement).type = props.type;
		if (props.value !== undefined) (el as HTMLInputElement).value = props.value;
		if (props.placeholder !== undefined) {
			(el as HTMLInputElement).placeholder = props.placeholder;
		}
		if (props.disabled !== undefined) (el as HTMLButtonElement).disabled = props.disabled;
		if (props.selected !== undefined) (el as HTMLOptionElement).selected = props.selected;
		if (props.style) {
			for (const [k, v] of Object.entries(props.style)) {
				if (v !== undefined) (el.style as unknown as Record<string, string>)[k] = String(v);
			}
		}
		if (props["aria-label"]) el.setAttribute("aria-label", props["aria-label"]);
		if (props.onClick) el.addEventListener("click", props.onClick as EventListener);
		if (props.onSubmit) el.addEventListener("submit", props.onSubmit as EventListener);
		if (props.onChange) el.addEventListener("change", props.onChange);
	}
	if (props?.text !== undefined) {
		el.textContent = props.text;
	}
	for (const child of children) {
		if (child === null || child === undefined || child === false) continue;
		if (typeof child === "string" || typeof child === "number") {
			el.appendChild(document.createTextNode(String(child)));
		} else {
			el.appendChild(child);
		}
	}
	return el;
}

function compactTokens(value: number): string {
	if (!Number.isFinite(value) || value <= 0) return "0";
	if (value >= 1_000_000) {
		const m = value / 1_000_000;
		return `${m >= 10 ? m.toFixed(0) : m.toFixed(1).replace(/\.0$/, "")}M`;
	}
	if (value >= 10_000) return `${Math.round(value / 1_000)}K`;
	if (value >= 1_000) return `${(value / 1_000).toFixed(1).replace(/\.0$/, "")}K`;
	return String(Math.round(value));
}

function relativeTime(ms?: number | null): string {
	if (!ms || !Number.isFinite(ms)) return "Never";
	const diff = Math.max(0, Date.now() - ms);
	if (diff < 60_000) return "just now";
	if (diff < 3_600_000) return `${Math.floor(diff / 60_000)}m ago`;
	if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)}h ago`;
	return `${Math.floor(diff / 86_400_000)}d ago`;
}

function clockTime(ms?: number | null): string {
	if (!ms || !Number.isFinite(ms)) return "";
	try {
		return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
	} catch {
		return "";
	}
}

function basenameOf(dir: string): string {
	const parts = dir.split(/[\\/]/).filter(Boolean);
	return parts[parts.length - 1] ?? dir;
}

function describeActionRunning(action: string): string {
	switch (action) {
		case "historian_wrapup":
			return "Running historian wrap-up…";
		case "historian_recomp":
			return "Running historian recomp…";
		case "dream_verify":
			return "Running dreamer verify…";
		case "dream_curate":
			return "Running dreamer curate…";
		case "dismiss_note":
			return "Dismissing note…";
		case "search":
			return "Searching…";
		default:
			return `Running ${action}…`;
	}
}

function extractTextContent(content: unknown): string {
	if (!Array.isArray(content)) return "";
	return content
		.map((item) => {
			if (item && typeof item === "object" && "text" in item) {
				const text = (item as { text?: unknown }).text;
				return typeof text === "string" ? text : "";
			}
			return "";
		})
		.filter(Boolean)
		.join("\n");
}

const app = new App({ name: "Magic Context Sidebar", version: "0.49.169" }, {});

let snapshot: PanelSnapshot | null = null;
let currentArgs: SidebarArgs = {};
let hasToolResult = false;
let connectError: string | null = null;
let refreshing = false;
let pendingAction: string | null = null;
let actionStatus: ActionStatus | null = null;
let lastRefreshedAt: number | null = null;
let autoRefresh = false;
let autoRefreshTimer: ReturnType<typeof setInterval> | null = null;
let searchState: SearchState = {
	status: "idle",
	query: "",
	results: [],
	message: null,
};

function applyHostContext(
	ctx: { theme?: string | null; styles?: { variables?: McpUiStyles } } | undefined,
) {
	if (!ctx) return;
	if (ctx.theme === "light" || ctx.theme === "dark") {
		applyDocumentTheme(ctx.theme);
	}
	if (ctx.styles?.variables && typeof ctx.styles.variables === "object") {
		applyHostStyleVariables(ctx.styles.variables);
	}
}

function buildToolArgs(): Record<string, unknown> {
	const args: Record<string, unknown> = {};
	if (currentArgs.directory) args.directory = currentArgs.directory;
	if (currentArgs.session_id) args.session_id = currentArgs.session_id;
	if (currentArgs.transcript_path) args.transcript_path = currentArgs.transcript_path;
	return args;
}

async function refreshData(options: { silent?: boolean } = {}): Promise<void> {
	if (refreshing) return;
	refreshing = true;
	render();
	try {
		const result = await app.callServerTool({
			name: "ctx_panel_data",
			arguments: buildToolArgs(),
		});
		if (result.isError) {
			const msg = extractTextContent(result.content) || "Failed to load panel data.";
			if (!options.silent) actionStatus = { text: msg, kind: "error" };
		} else {
			const data = result.structuredContent as PanelSnapshot | undefined;
			if (data?.meta && data.usage) {
				snapshot = data;
				connectError = null;
				lastRefreshedAt = Date.now();
			}
		}
	} catch (error) {
		if (!options.silent) {
			actionStatus = {
				text: error instanceof Error ? error.message : String(error),
				kind: "error",
			};
		}
	} finally {
		refreshing = false;
		render();
	}
}

async function runAction(action: string, extra: Record<string, unknown> = {}): Promise<void> {
	if (pendingAction) return;
	pendingAction = action;
	if (action !== "search") {
		actionStatus = { text: describeActionRunning(action), kind: "info" };
	}
	render();
	try {
		const result = await app.callServerTool({
			name: "ctx_panel_action",
			arguments: { ...buildToolArgs(), action, ...extra },
		});
		if (result.isError) {
			const msg = extractTextContent(result.content) || `Action ${action} failed.`;
			if (action === "search") {
				searchState = {
					status: "error",
					query: typeof extra.query === "string" ? extra.query : "",
					results: [],
					message: msg,
				};
			} else {
				actionStatus = { text: msg, kind: "error" };
			}
		} else {
			const data = result.structuredContent as ActionResponse | undefined;
			if (data?.snapshot?.meta) {
				snapshot = data.snapshot;
				lastRefreshedAt = Date.now();
			}
			if (action === "search") {
				searchState = {
					status: "done",
					query: typeof extra.query === "string" ? extra.query : "",
					results: Array.isArray(data?.results) ? data.results : [],
					message: typeof data?.message === "string" ? data.message : null,
				};
			} else {
				const message = data?.message || extractTextContent(result.content) || "Done.";
				actionStatus = {
					text: message,
					kind: data?.ok === false ? "error" : "ok",
				};
			}
		}
	} catch (error) {
		const msg = error instanceof Error ? error.message : String(error);
		if (action === "search") {
			searchState = {
				status: "error",
				query: typeof extra.query === "string" ? extra.query : "",
				results: [],
				message: msg,
			};
		} else {
			actionStatus = { text: msg, kind: "error" };
		}
	} finally {
		pendingAction = null;
		render();
	}
}

function usageTone(percent: number | null): "ok" | "warn" | "danger" {
	if (percent === null) return "ok";
	if (percent >= 85) return "danger";
	if (percent >= 65) return "warn";
	return "ok";
}

function buildHeader(): HTMLElement {
	const version = snapshot?.meta.version ?? "0.49.169";
	const refreshBtn = h(
		"button",
		{
			class: `mc-icon-btn${refreshing ? " mc-spinning" : ""}`,
			type: "button",
			title: "Refresh snapshot",
			disabled: refreshing || pendingAction !== null,
			onClick: () => {
				void refreshData();
			},
		},
		h("span", { text: "↻", "aria-label": "Refresh" }),
	);

	const sessions = snapshot?.sessions ? [...snapshot.sessions] : [];
	if (snapshot && !sessions.some((s) => s.id === snapshot?.meta.sessionId)) {
		sessions.unshift({
			id: snapshot.meta.sessionId,
			title: "Current session",
			updatedAt: snapshot.meta.updatedAt,
			messageCount: snapshot.indexing.totalMessages,
			projectMatch: true,
		});
	}
	const selectedId = snapshot?.meta.sessionId ?? currentArgs.session_id ?? "";
	const select = h("select", {
		class: "mc-session-select",
		title: "Switch Antigravity session",
		"aria-label": "Session",
		onChange: (ev) => {
			const nextId = (ev.target as HTMLSelectElement).value;
			if (!nextId || nextId === snapshot?.meta.sessionId) return;
			currentArgs = { ...currentArgs, session_id: nextId };
			delete currentArgs.transcript_path;
			searchState = { status: "idle", query: "", results: [], message: null };
			actionStatus = null;
			void refreshData();
		},
	});
	if (sessions.length === 0) {
		const opt = h("option", { value: selectedId || "__none__", text: "No sessions found" });
		select.appendChild(opt);
		select.disabled = true;
	} else {
		for (const session of sessions) {
			const labelTitle =
				session.title.length > 44 ? `${session.title.slice(0, 43)}…` : session.title;
			const label = `${session.projectMatch ? "● " : ""}${labelTitle} · ${relativeTime(session.updatedAt)}`;
			const opt = h("option", {
				value: session.id,
				text: label,
				selected: session.id === selectedId,
			});
			opt.title = session.title;
			select.appendChild(opt);
		}
	}

	const projectBase = snapshot ? basenameOf(snapshot.meta.projectDir) : "";
	return h(
		"header",
		{ class: "mc-header" },
		h(
			"div",
			{ class: "mc-header-row" },
			h(
				"div",
				{ class: "mc-brand" },
				h("span", { class: "mc-badge", text: "Magic Context" }),
				h("span", { class: "mc-version", text: `v${version}` }),
				h("span", { class: "mc-chip-agy", text: "AGY" }),
				projectBase
					? h("span", {
							class: "mc-project-pill",
							text: projectBase,
							title: snapshot?.meta.projectDir ?? projectBase,
						})
					: null,
			),
			h("div", { class: "mc-header-actions" }, refreshBtn),
		),
		select,
	);
}

function buildUsageCard(snap: PanelSnapshot): HTMLElement {
	const { usage, tokenBreakdown, tokenBreakdownTotal } = snap;
	const tone = usageTone(usage.usagePercent);
	const percentText =
		usage.usagePercent !== null
			? `${usage.usagePercent > 0 && usage.usagePercent < 1 ? usage.usagePercent.toFixed(2) : usage.usagePercent.toFixed(1)}%`
			: "—";
	const cachePct = Math.round(usage.cacheHitRate * 100);
	const tokensLabel =
		usage.contextLimit && usage.contextLimit > 0
			? `${compactTokens(usage.inputTokens)} / ${compactTokens(usage.contextLimit)}`
			: `${compactTokens(usage.inputTokens)} tokens`;
	const subParts: string[] = [basenameOf(snap.meta.projectDir)];
	if (usage.model) subParts.push(usage.model);
	if (usage.totalInputTokens > 0) {
		subParts.push(`${compactTokens(usage.totalInputTokens)} cumulative`);
	}

	const positiveSegs = tokenBreakdown.filter((s) => s.tokens > 0);
	const barSum = positiveSegs.reduce((sum, s) => sum + s.tokens, 0) || 1;
	const bar = h("div", { class: "mc-bar" });
	if (positiveSegs.length === 0) {
		const empty = h("div", {
			class: "mc-bar-seg",
			style: { flexGrow: "1", backgroundColor: "var(--mc-bg-tertiary)" },
		});
		bar.appendChild(empty);
	} else {
		for (const seg of positiveSegs) {
			const segEl = h("div", {
				class: "mc-bar-seg",
				title: `${seg.label}: ${compactTokens(seg.tokens)} tokens`,
				style: {
					flexGrow: String(Math.max(1, seg.tokens / barSum)),
					backgroundColor: seg.color,
				},
			});
			bar.appendChild(segEl);
		}
	}

	const legend = h("div", { class: "mc-legend" });
	const legendDenom = tokenBreakdownTotal > 0 ? tokenBreakdownTotal : barSum;
	for (const seg of tokenBreakdown) {
		const pct = Math.round((seg.tokens / legendDenom) * 100);
		legend.appendChild(
			h(
				"div",
				{ class: "mc-legend-item", title: `${seg.label}: ${seg.tokens} tokens` },
				h(
					"span",
					{ class: "mc-legend-left" },
					h("span", { class: "mc-dot", style: { backgroundColor: seg.color } }),
					h("span", { class: "mc-legend-label", text: seg.label }),
				),
				h("span", {
					class: "mc-legend-val",
					text: `${compactTokens(seg.tokens)} (${pct}%)`,
				}),
			),
		);
	}

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h(
				"div",
				{ class: "mc-card-head-left" },
				h("span", { class: "mc-card-title", text: "Context Usage" }),
			),
			h(
				"div",
				{ class: "mc-card-head-right" },
				h("span", {
					class: `mc-chip mc-chip--${tone === "ok" ? "ok" : tone === "warn" ? "warn" : "danger"}`,
					text: percentText,
				}),
				h("span", {
					class: `mc-chip${cachePct >= 50 ? " mc-chip--accent" : ""}`,
					text: `${cachePct}% cached`,
				}),
			),
		),
		h(
			"div",
			{ class: "mc-usage-main" },
			h("span", { class: "mc-usage-tokens", text: tokensLabel }),
			h("span", {
				class: "mc-usage-sub",
				text: subParts.join(" · ") || "No planner usage yet",
				title: `${snap.meta.projectDir}${usage.model ? ` · ${usage.model}` : ""}`,
			}),
		),
		bar,
		legend,
	);
}

function historianBadge(snap: PanelSnapshot): { text: string; cls: string } {
	const run = snap.historian.lastRun;
	if (!run) return { text: "Idle", cls: "" };
	if (run.status === "success") return { text: "Success", cls: "mc-chip--ok" };
	if (run.status === "failed") return { text: "Failed", cls: "mc-chip--danger" };
	return { text: "Idle", cls: "" };
}

function buildHistorianCard(snap: PanelSnapshot): HTMLElement {
	const hist = snap.historian;
	const badge = historianBadge(snap);
	const rangeText = hist.coveredRange
		? ` (${hist.coveredRange.firstStart}–${hist.coveredRange.lastEnd})`
		: "";
	const busy = pendingAction !== null;
	const lastRunText = hist.lastRun
		? `${relativeTime(hist.lastRun.createdAt)} · ${hist.lastRun.runKind}`
		: "Never";

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h("span", { class: "mc-card-title", text: "Historian" }),
			h("span", { class: `mc-chip ${badge.cls}`, text: badge.text }),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Compartments" }),
			h("span", {
				class: "mc-stat-value",
				text: `${hist.compartmentCount}${rangeText}`,
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Last run" }),
			h("span", {
				class: "mc-stat-value",
				text: lastRunText,
				title: hist.lastRun?.failureReason ?? lastRunText,
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Model" }),
			h("span", {
				class: "mc-stat-value mc-stat-value--mono mc-stat-value--wrap",
				text: hist.model ?? "Not configured",
				title: hist.model ?? "Not configured",
			}),
		),
		h(
			"div",
			{ class: "mc-actions" },
			h("button", {
				class: "mc-btn mc-btn--primary",
				type: "button",
				text: pendingAction === "historian_wrapup" ? "Wrapping…" : "Wrap Up",
				disabled: busy,
				onClick: () => {
					void runAction("historian_wrapup");
				},
			}),
			h("button", {
				class: "mc-btn mc-btn--subtle",
				type: "button",
				text: pendingAction === "historian_recomp" ? "Recomping…" : "Recomp",
				title: "Extraction-free structural rebuild from raw transcript",
				disabled: busy,
				onClick: () => {
					void runAction("historian_recomp");
				},
			}),
		),
	);
}

function buildMemoryCard(snap: PanelSnapshot): HTMLElement {
	const mem = snap.memories;
	const embedText = `${snap.indexing.embeddingProvider} · ${snap.indexing.embeddingModel}`;

	const catChips =
		mem.categories.length > 0
			? h(
					"div",
					{ class: "mc-cats" },
					...mem.categories.map((cat) =>
						h(
							"span",
							{ class: "mc-cat-chip", title: `${cat.category}: ${cat.count}` },
							h("span", { text: cat.category }),
							h("span", { class: "mc-cat-count", text: String(cat.count) }),
						),
					),
				)
			: h("div", { class: "mc-empty", text: "No active project memories" });

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h("span", { class: "mc-card-title", text: "Memory" }),
			h("span", {
				class: "mc-chip mc-chip--accent",
				text: `${mem.injectedCount} / ${mem.projectActiveCount} injected`,
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Project active" }),
			h("span", {
				class: "mc-stat-value",
				text: `${mem.projectActiveCount} (${mem.injectedCount} injected)`,
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Shared (OC / Pi / AGY)" }),
			h("span", { class: "mc-stat-value", text: String(mem.sharedActiveCount) }),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Primers" }),
			h("span", { class: "mc-stat-value", text: String(mem.primersCount) }),
		),
		catChips,
		h(
			"div",
			{ class: "mc-embed-row" },
			h("span", { class: "mc-stat-label", text: "Embeddings" }),
			h("span", {
				class: "mc-chip",
				text: embedText,
				title: embedText,
			}),
		),
	);
}

function buildNotesCard(snap: PanelSnapshot): HTMLElement {
	const notes = snap.notes;
	const idx = snap.indexing;
	const busy = pendingAction !== null;
	const list =
		notes.items.length > 0
			? h(
					"div",
					{ class: "mc-note-list" },
					...notes.items.map((note) =>
						h(
							"div",
							{ class: `mc-note-item${note.status === "ready" ? " mc-note-item--ready" : ""}` },
							h("span", {
								class: `mc-chip${note.type === "smart" ? " mc-chip--accent" : ""}`,
								text: note.type === "smart" ? "smart" : "session",
							}),
							note.status === "ready"
								? h("span", { class: "mc-chip mc-chip--warn", text: "ready" })
								: null,
							h("span", {
								class: "mc-note-title",
								text: `#${note.id} ${note.title}`,
								title: note.title,
							}),
							h("button", {
								class: "mc-note-dismiss",
								type: "button",
								text: "×",
								title: `Dismiss note #${note.id}`,
								"aria-label": `Dismiss note #${note.id}`,
								disabled: busy,
								onClick: () => {
									void runAction("dismiss_note", { note_id: note.id });
								},
							}),
						),
					),
				)
			: h("div", { class: "mc-empty", text: "No active or ready notes" });

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h("span", { class: "mc-card-title", text: "Notes & History" }),
			h("span", {
				class: `mc-chip${notes.readySmartCount > 0 ? " mc-chip--warn" : ""}`,
				text: `${notes.sessionCount} session · ${notes.readySmartCount} ready · ${notes.pendingSmartCount} pending`,
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Indexed messages" }),
			h("span", {
				class: "mc-stat-value",
				text: `${idx.indexedMessages} / ${idx.totalMessages}`,
			}),
		),
		list,
	);
}

function dreamerBadge(snap: PanelSnapshot): { text: string; cls: string } {
	if (snap.dreamer.disabled) return { text: "Disabled", cls: "" };
	const run = snap.dreamer.lastRun;
	if (!run) return { text: "Idle", cls: "" };
	if (run.tasksFailed > 0) return { text: "Failed", cls: "mc-chip--danger" };
	if (run.tasksSucceeded > 0) return { text: "Success", cls: "mc-chip--ok" };
	return { text: "Idle", cls: "" };
}

function buildDreamerCard(snap: PanelSnapshot): HTMLElement {
	const dreamer = snap.dreamer;
	const badge = dreamerBadge(snap);
	const busy = pendingAction !== null;
	const lastRunText = dreamer.lastRun
		? `${relativeTime(dreamer.lastRun.finishedAt)} (${dreamer.lastRun.tasksSucceeded} ok, ${dreamer.lastRun.tasksFailed} failed)`
		: "Never";

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h("span", { class: "mc-card-title", text: "Dreamer" }),
			h("span", { class: `mc-chip ${badge.cls}`, text: badge.text }),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Model" }),
			h("span", {
				class: "mc-stat-value mc-stat-value--mono mc-stat-value--wrap",
				text: dreamer.model ?? "Not configured",
				title: dreamer.model ?? "Not configured",
			}),
		),
		h(
			"div",
			{ class: "mc-stat-row" },
			h("span", { class: "mc-stat-label", text: "Last run" }),
			h("span", { class: "mc-stat-value", text: lastRunText, title: lastRunText }),
		),
		h(
			"div",
			{ class: "mc-actions" },
			h("button", {
				class: "mc-btn mc-btn--primary",
				type: "button",
				text: pendingAction === "dream_verify" ? "Verifying…" : "Verify",
				disabled: busy || dreamer.disabled,
				onClick: () => {
					void runAction("dream_verify");
				},
			}),
			h("button", {
				class: "mc-btn",
				type: "button",
				text: pendingAction === "dream_curate" ? "Curating…" : "Curate",
				disabled: busy || dreamer.disabled,
				onClick: () => {
					void runAction("dream_curate");
				},
			}),
		),
	);
}

function buildSearchCard(): HTMLElement {
	const input = h("input", {
		class: "mc-search-input",
		id: "mc-search-input",
		type: "search",
		placeholder: "Search memories, history, notes…",
		value: searchState.query,
		disabled: pendingAction === "search",
	});
	const submitBtn = h("button", {
		class: "mc-btn mc-btn--primary",
		type: "submit",
		text: pendingAction === "search" ? "Searching…" : "Search",
		disabled: pendingAction === "search",
	});
	const form = h(
		"form",
		{
			class: "mc-search-form",
			onSubmit: (ev) => {
				ev.preventDefault();
				const query = input.value.trim();
				if (!query) return;
				searchState = { status: "loading", query, results: [], message: null };
				void runAction("search", { query });
			},
		},
		input,
		submitBtn,
	);

	let resultsEl: HTMLElement | null = null;
	if (searchState.status === "loading") {
		resultsEl = h("div", { class: "mc-empty", text: "Searching…" });
	} else if (searchState.status === "error") {
		resultsEl = h("div", {
			class: "mc-banner mc-banner--error",
			text: searchState.message ?? "Search failed.",
		});
	} else if (searchState.status === "done") {
		if (searchState.results.length === 0) {
			resultsEl = h("div", {
				class: "mc-empty",
				text: searchState.message ?? `No results for "${searchState.query}"`,
			});
		} else {
			const list = h("div", { class: "mc-search-results" });
			for (const hit of searchState.results) {
				list.appendChild(
					h(
						"div",
						{ class: "mc-hit" },
						h(
							"div",
							{ class: "mc-hit-head" },
							h("span", { class: "mc-chip mc-chip--accent", text: hit.source }),
							h("span", { class: "mc-hit-title", text: hit.title, title: hit.title }),
						),
						h("span", { class: "mc-hit-snippet", text: hit.snippet }),
					),
				);
			}
			resultsEl = list;
		}
	}

	return h(
		"section",
		{ class: "mc-card mc-section" },
		h(
			"div",
			{ class: "mc-card-head" },
			h("span", { class: "mc-card-title", text: "Quick Search" }),
		),
		form,
		resultsEl,
	);
}

function buildFooter(snap: PanelSnapshot): HTMLElement {
	const refreshed = lastRefreshedAt ? clockTime(lastRefreshedAt) : clockTime(snap.meta.updatedAt);
	const autoBtn = h("button", {
		class: `mc-auto-btn${autoRefresh ? " mc-auto-btn--on" : ""}`,
		type: "button",
		text: autoRefresh ? "Auto 15s ●" : "Auto 15s",
		title: "Toggle 15s auto-refresh (paused while hidden)",
		onClick: () => {
			autoRefresh = !autoRefresh;
			render();
		},
	});

	return h(
		"footer",
		{ class: "mc-footer" },
		h(
			"div",
			{ class: "mc-footer-left" },
			h("span", {
				class: "mc-footer-project",
				text: snap.meta.projectIdentity,
				title: `${snap.meta.projectIdentity} (${snap.meta.projectDir})`,
			}),
			h("span", { text: `· schema v${snap.meta.schemaVersion}` }),
		),
		h(
			"div",
			{ class: "mc-footer-right" },
			refreshed ? h("span", { text: `Refreshed ${refreshed}` }) : null,
			autoBtn,
		),
	);
}

function render(): void {
	const root = document.getElementById("app");
	if (!root) return;

	const activeEl = document.activeElement as HTMLElement | null;
	const searchWasFocused = activeEl?.id === "mc-search-input";
	const selectionStart = activeEl instanceof HTMLInputElement ? activeEl.selectionStart : null;

	root.textContent = "";

	const shell = h("div", { class: "mc-shell" });
	shell.appendChild(buildHeader());

	if (connectError) {
		shell.appendChild(h("div", { class: "mc-banner mc-banner--error", text: connectError }));
	}
	if (actionStatus) {
		const cls =
			actionStatus.kind === "error"
				? "mc-banner mc-banner--error"
				: actionStatus.kind === "ok"
					? "mc-banner mc-banner--ok"
					: "mc-banner mc-banner--info";
		shell.appendChild(h("div", { class: cls, text: actionStatus.text }));
	}

	if (!snapshot) {
		shell.appendChild(
			h("div", {
				class: "mc-card mc-empty",
				text: refreshing ? "Loading Magic Context snapshot…" : "Waiting for Magic Context data…",
			}),
		);
		root.appendChild(shell);
		return;
	}

	shell.appendChild(buildUsageCard(snapshot));
	shell.appendChild(buildHistorianCard(snapshot));
	shell.appendChild(buildMemoryCard(snapshot));
	shell.appendChild(buildNotesCard(snapshot));
	shell.appendChild(buildDreamerCard(snapshot));
	shell.appendChild(buildSearchCard());
	shell.appendChild(buildFooter(snapshot));
	root.appendChild(shell);

	if (searchWasFocused) {
		const input = document.getElementById("mc-search-input") as HTMLInputElement | null;
		if (input) {
			input.focus();
			if (selectionStart !== null) {
				input.setSelectionRange(selectionStart, selectionStart);
			}
		}
	}
}

app.ontoolinput = (params) => {
	const raw = params.arguments ?? {};
	const incoming: SidebarArgs = {};
	if (typeof raw.directory === "string" && raw.directory.trim()) {
		incoming.directory = raw.directory.trim();
	}
	if (typeof raw.session_id === "string" && raw.session_id.trim()) {
		incoming.session_id = raw.session_id.trim();
	}
	if (typeof raw.transcript_path === "string" && raw.transcript_path.trim()) {
		incoming.transcript_path = raw.transcript_path.trim();
	}
	const sessionChanged = incoming.session_id !== currentArgs.session_id;
	currentArgs = incoming;
	if (snapshot && sessionChanged) {
		void refreshData({ silent: true });
	}
};

app.ontoolresult = (result) => {
	hasToolResult = true;
	if (result.isError) {
		connectError = extractTextContent(result.content) || "Magic Context tool call failed.";
		render();
		return;
	}
	const structured = result.structuredContent as PanelSnapshot | undefined;
	if (structured?.meta && structured.usage) {
		snapshot = structured;
		connectError = null;
		lastRefreshedAt = Date.now();
		render();
	} else {
		void refreshData();
	}
};

app.onhostcontextchanged = (ctx) => {
	applyHostContext(ctx);
};

async function boot(): Promise<void> {
	render();
	try {
		await app.connect();
		applyHostContext(app.getHostContext());
		if (!hasToolResult) {
			await refreshData();
		}
	} catch (error) {
		connectError = error instanceof Error ? error.message : String(error);
		render();
	}

	if (!autoRefreshTimer) {
		autoRefreshTimer = setInterval(() => {
			if (autoRefresh && !document.hidden && !refreshing) {
				void refreshData({ silent: true });
			}
		}, 15_000);
	}
	document.addEventListener("visibilitychange", () => {
		if (!document.hidden && autoRefresh && !refreshing) {
			void refreshData({ silent: true });
		}
	});
}

void boot();
