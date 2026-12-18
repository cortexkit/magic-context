import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import versions from "../../opencode2-versions.json";
import pins from "../../src/opencode2-runner/sha256-pins.json";

test("v1_untouched and captured fixture bytes remain sha256 pinned", () => {
	const root = resolve(import.meta.dir, "../../../..");
	// The server entry's version marker is part of host detection and stays pinned.
	// The v1 entry also registers background-only Zen agents. Native primary-request
	// tests verify that those registrations do not affect ordinary prompts or tools.
	// The entry also samples the default-off Rust background switch for the dreamer;
	// it does not select a different primary-request transform. It also passes
	// the moved-session check to the shared hook gate and the RPC guard, which
	// refuse only sessions moved to mode 3; every other session is unchanged.
	// It registers a separate two-pass historian agent with its own system
	// prompt, because OpenCode 1 sends the prompt registered for the agent a
	// request names; one-pass historian runs keep the prompt they had.
	for (const [path, expected] of Object.entries(pins)) {
		let bytes = readFileSync(resolve(root, path), "utf8");
		if (path === "packages/plugin/src/index.ts") {
			// The v1 entry shares this file with three v2-only additions: a setup
			// import, a setup type on the plugin object, and its setup property.
			// Remove only those additions so the hash protects v1; retain its version
			// registration because host detection depends on it.
			bytes = bytes
				.replace('import { setup } from "./v2/server";\n', "")
				.replace("PluginModule & { setup: typeof setup }", "PluginModule")
				.replace("    server,\n    setup,", "    server,");
		}
		expect(createHash("sha256").update(bytes).digest("hex"), path).toBe(
			expected,
		);
	}
});


test("native session API release pins agree across CI, Docker and packages", () => {
    const root = resolve(import.meta.dir, "../../../..");
    const read = (path: string) => readFileSync(resolve(root, path), "utf8");
    const plugin = JSON.parse(read("packages/plugin/package.json")).devDependencies;
    const e2e = JSON.parse(read("packages/e2e-tests/package.json")).devDependencies;
    for (const name of ["@opencode/cli", "@opencode/plugin", "@opencode/ai", "@opencode/client"]) {
        expect(plugin[name], name).toBe("2.0.22");
    }
    for (const name of ["@opencode/ai", "@opencode/client"]) expect(e2e[name], name).toBe("2.0.22");
    for (const version of ["2.4.4", "2.4.5", "2.4.6", "2.5.0", "2.5.1", "2.6.0", "2.6.3", "2.6.4"])
        expect(versions.compatibility).toContain(version);
    const ci = read(".github/workflows/ci.yml");
    expect(ci).toContain(`version: [${versions.compatibility.join(", ")}]`);
    expect(ci).toContain("installer: oc2\n          version: ${{ matrix.version }}");
    const install = read("scripts/ci/e2e-host-opencode2-install-the-selected-exact-host.sh");
    expect(install).toContain("bash scripts/ci/e2e-host-opencode2-verify-the-ga-host-binary.sh");
    for (const version of [...versions.compatibility, "2.3.0"]) {
        expect(read(`scripts/ci/host-locks/oc2-${version}.lock`)).toContain(`"@opencode/cli": "${version}"`);
    }
    expect(read("scripts/ci/e2e-host-opencode2-verify-the-ga-host-binary.sh")).toContain("if (version !== 'opencode v' + process.env.MC_E2E_OPENCODE2_VERSION)");
    expect(ci).toContain('bash scripts/ci/e2e-host-opencode2-run-host-e2e-suite-opencode-2-tests-from-mode-manifest.sh "${{ matrix.shard }}"');
    const hostRunner = read("scripts/ci/e2e-host-opencode2-run-host-e2e-suite-opencode-2-tests-from-mode-manifest.sh");
    expect(hostRunner).toContain('shard="${1:?missing workflow argument}/3"');
    expect(hostRunner).toContain('select-host-shard.ts opencode2 "$shard"');
    expect(ci).not.toContain("OpenCode 2.0.15");
    const docker = read("tests/docker/opencode2/Dockerfile");
    expect(docker).toContain("ARG OPENCODE2_VERSION=2.0.22");
    for (const name of ["@opencode/cli", "@opencode/cli-linux-x64", "@opencode/client"]) {
        expect(docker).toContain(`${name}@\${OPENCODE2_VERSION}`);
    }
    expect(read("tests/docker/opencode2/run.sh")).toContain("for version in 2.0.22 2.1.0");
    expect(e2e["@opencode/ai-2-1"]).toBe("npm:@opencode/ai@2.1.0");
});
