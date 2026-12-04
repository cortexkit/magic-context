import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { PiTestHarness } from "../src/pi-harness";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";

// A native Oh My Pi subagent on the Codex Responses API: its agent definition
// autoloads skills and its assignment mentions a file. Oh My Pi sends each
// skill prompt and the file text as a developer item. From 19.4 the child has
// none of the user rows Magic Context puts at the start of a main session (its
// history summary and memories), so those items lead the request; before the
// leading rows were modeled, the request check dropped them as instructions and
// refused the child's first request (expectedRows=8 actualRows=2).

const PARENT = "gpt-fixture-parent";
const CHILD = "gpt-fixture-child";
// Six skill prompts with the lengths, in characters, of a session that was
// refused this way.
const SKILL_LENGTHS = [2253, 1575, 4605, 3956, 43122, 872];

const hostVersion = JSON.parse(readFileSync(resolvePiPackageJson("omp"), "utf8")).version as string;
const headless = Number(hostVersion.split(".")[0]) >= 19;

function assertIsolatedStores(host: PiTestHarness): void {
	const paths = [
		...new Set(
			execFileSync("lsof", ["-Fn", "-p", String(host.hostPid)], { encoding: "utf8" })
				.split("\n")
				.filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/u.test(line))
				.map((line) => line.slice(1)),
		),
	];
	expect(paths).toContain(host.contextDbPath());
	expect(paths.every((path) => path.startsWith(`${host.env.baseDir}/`))).toBe(true);
	console.info(`lsof -p ${host.hostPid}: ${JSON.stringify(paths)}`);
}

const fill = (marker: string, chars: number) =>
	(marker + "cedar moss rust amber ocean rain pine spruce ash elm rowan maple.\n".repeat(Math.ceil(chars / 60))).slice(
		0,
		chars,
	);

type Item = { role?: string; type?: string; content?: unknown };
const textOf = (item: Item) =>
	typeof item.content === "string"
		? item.content
		: Array.isArray(item.content)
			? item.content.map((part: { text?: string }) => part.text ?? "").join("")
			: "";

/** Role and content kind of each request item, for the shape assertions. */
function shape(input: Item[]): string[] {
	return input.map((item) => {
		const text = textOf(item);
		const kind = text.includes("SKILL1069-")
			? "skill"
			: text.includes("CHILD1069")
				? "assignment"
				: text.includes('<file path="')
					? "file"
					: "text";
		return `${item.role ?? item.type}:${kind}`;
	});
}

async function runChild(scenario: { skills: boolean; mention: boolean }) {
	const tmp = process.env.TMPDIR!;
	const root = join(realpathSync(tmp), "magic-context", "omp-codex-leading-skills");
	mkdirSync(root, { recursive: true });
	const log = join(root, `magic-context-${process.pid}-${Date.now()}.log`);
	const previousLog = process.env.MAGIC_CONTEXT_LOG_PATH;
	process.env.TMPDIR = root;
	process.env.MAGIC_CONTEXT_LOG_PATH = log;
	const skills = scenario.skills
		? SKILL_LENGTHS.map((chars, index) => ({
				name: `leading-skill-${index + 1}`,
				body: fill(`SKILL1069-${index + 1}\n`, chars),
			}))
		: [];
	let host: PiTestHarness | undefined;
	try {
		host = await PiTestHarness.create({
			host: "omp",
			ompMockApi: "openai-codex-responses",
			ompMockModels: [
				{ id: PARENT, name: "Fixture parent" },
				{ id: CHILD, name: "Fixture child" },
			],
			piSettingsExtra: { task: { batch: false } },
			ompAgentFiles: {
				"agents/oracle.md": `---\nname: oracle\ndescription: Read the delegated context\nmodel: mock/${CHILD}\nblocking: true\nautoloadSkills: ${JSON.stringify(skills.map((skill) => skill.name))}\n---\nRead the delegated context and report briefly.\n`,
				...Object.fromEntries(
					skills.map((skill) => [
						`skills/${skill.name}/SKILL.md`,
						`---\nname: ${skill.name}\ndescription: Disposable skill ${skill.name}\n---\n${skill.body}\n`,
					]),
				),
			},
			magicContextConfig: {
				execute_threshold_percentage: 95,
				dreamer: { disable: true },
				compressor: { enabled: false },
			},
		});
		const harness = host;
		writeFileSync(join(harness.workdir, "payload.txt"), fill("PAYLOAD1069\n", 20_000));
		const session = await harness.createSession();
		assertIsolatedStores(harness);
		const usage = { input_tokens: 100, output_tokens: 4 };
		const call = (id: string, name: string, value: unknown) => ({
			usage,
			openaiOutput: [
				{ type: "function_call", id: `fc_${id}`, call_id: `call_${id}`, name, arguments: JSON.stringify(value) },
			],
		});
		const hasTool = (body: Record<string, unknown>, name: string) =>
			Array.isArray(body.tools) &&
			body.tools.some((tool: { name?: string; function?: { name?: string } }) =>
				(tool.name ?? tool.function?.name) === name,
			);
		let delegated = false;
		let yielded = false;
		harness.mock.addMatcher((body: Record<string, unknown>) => {
			const input = (Array.isArray(body.input) ? body.input : []) as Item[];
			const users = input.filter((item) => item.role === "user").map(textOf);
			if (body.model === PARENT && !delegated && users.some((text) => text.includes("DELEGATE1069")) && hasTool(body, "task")) {
				delegated = true;
				return call("leading_task", "task", {
					name: "leading-skills-child",
					agent: "oracle",
					task: `CHILD1069 Review the fixture.${scenario.mention ? "\n@payload.txt" : ""}\nReport briefly.`,
					solutionSpace: "Report briefly.",
				});
			}
			// The 18.x executor asks its child to finish through the yield tool.
			if (body.model === CHILD && !yielded && hasTool(body, "yield")) {
				yielded = true;
				return call("leading_yield", "yield", { result: "completed" });
			}
			return null;
		});
		await harness.sendPrompt(session, "DELEGATE1069 Run oracle.");
		const child = harness
			.requests()
			.filter((request) => request.body.model === CHILD)
			.map((request) => request.body.input as Item[]);
		if (!child.length) {
			const refusals = existsSync(log)
				? readFileSync(log, "utf8")
						.split("\n")
						.filter((line) => /dispatch structure refused|dispatch leading rows|expectedRows=/u.test(line))
				: [];
			throw new Error(
				`child request did not reach the mock (delegated=${delegated}); ${refusals.join(" | ") || "no refusal logged"}`,
			);
		}
		assertIsolatedStores(harness);
		const messages = await harness.getMessages();
		const result = messages.find(
			(message) => message.role === "toolResult" && (message as { toolName?: string }).toolName === "task",
		) as { isError?: boolean } | undefined;
		expect(result).toBeDefined();
		expect(result?.isError).not.toBe(true);
		return { first: shape(child[0]), skills: skills.length };
	} finally {
		try {
			await host?.dispose();
		} finally {
			process.env.TMPDIR = tmp;
			if (previousLog === undefined) delete process.env.MAGIC_CONTEXT_LOG_PATH;
			else process.env.MAGIC_CONTEXT_LOG_PATH = previousLog;
		}
	}
}

/** The child's first request: on 19.x its session rows lead; on 18.x our head comes first. */
function expectChildShape(first: string[], skills: number, mention: boolean) {
	const session = [
		...Array(skills).fill("developer:skill"),
		"user:assignment",
		...(mention ? ["developer:file"] : []),
	];
	expect(first.slice(-session.length)).toEqual(session);
	const before = first.slice(0, -session.length);
	if (headless) expect(before.every((item) => item.startsWith("developer:"))).toBe(true);
	else expect(before.some((item) => item.startsWith("user:"))).toBe(true);
}

test(`OMP ${hostVersion} Codex child with autoloaded skills and a file mention completes`, async () => {
	const { first, skills } = await runChild({ skills: true, mention: true });
	expectChildShape(first, skills, true);
}, 180_000);

test(`OMP ${hostVersion} Codex child with autoloaded skills and no mention completes`, async () => {
	const { first, skills } = await runChild({ skills: true, mention: false });
	expectChildShape(first, skills, false);
}, 180_000);

test(`OMP ${hostVersion} Codex child with a file mention and no skills completes`, async () => {
	const { first } = await runChild({ skills: false, mention: true });
	expectChildShape(first, 0, true);
}, 180_000);
