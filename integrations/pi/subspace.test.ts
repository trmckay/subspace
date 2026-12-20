import assert from "node:assert/strict";
import test from "node:test";
import { readFile, rm } from "node:fs/promises";
import { dirname } from "node:path";
import { validateToolArguments, type JsonObject } from "@earendil-works/pi-ai";
import type { ExtensionAPI, Theme, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { visibleWidth } from "@earendil-works/pi-tui";
import type { Component } from "@earendil-works/pi-tui";
import { Type } from "typebox";

import { ACTIONS, ACTION_NAMES, type ActionCall, type RunOptions as BindingOptions } from "../../lib/ts/index.js";
import register, { type Dependencies } from "./subspace.js";

type BindingRun = Awaited<ReturnType<NonNullable<Dependencies["subspaceToolBinding"]>["runAction"]>>;
type BindingCall = { call: ActionCall; options: BindingOptions };

function harness(respond: (call: ActionCall, options: BindingOptions) => Promise<BindingRun>) {
	const calls: BindingCall[] = [];
	const executions: Array<{ command: string; args: string[]; options: unknown }> = [];
	const tools = new Map<string, ToolDefinition>();
	register(
		{
			registerTool: (definition: ToolDefinition) => {
				assert.ok(!tools.has(definition.name), `Duplicate tool: ${definition.name}`);
				tools.set(definition.name, definition);
			},
			exec: async (command: string, args: string[], options: unknown) => {
				executions.push({ command, args, options });
				return { stdout: "", stderr: "", code: 0, killed: false };
			},
		} as unknown as ExtensionAPI,
		{
			subspaceToolBinding: {
				ACTION_NAMES,
				runAction: (async (call: ActionCall, options: BindingOptions) => {
					calls.push({ call, options });
					return respond(call, options);
				}) as NonNullable<Dependencies["subspaceToolBinding"]>["runAction"],
			},
		},
	);
	function tool(name: string): ToolDefinition {
		const definition = tools.get(name);
		assert.ok(definition, `Missing tool: ${name}`);
		return definition;
	}
	return { tools, tool, calls, executions };
}

function validate(tool: ToolDefinition, params: JsonObject) {
	return validateToolArguments(tool, { type: "toolCall", id: "call", name: tool.name, arguments: params });
}

function run(tool: ToolDefinition, params: JsonObject = {}, signal?: AbortSignal) {
	return tool.execute("call", validate(tool, params), signal, undefined, {
		cwd: "/session",
	} as Parameters<ToolDefinition["execute"]>[4]);
}

function envelope(result: Awaited<ReturnType<ToolDefinition["execute"]>>) {
	const part = result.content[0];
	assert.equal(part?.type, "text");
	return JSON.parse((part as { text: string }).text);
}

function success(call: ActionCall, result: unknown = { name: "work" }): BindingRun {
	return { action: call.action, result, stderr: "", args: [call.action], code: 0 };
}

test("registers one sequential Pi tool with strict parameters per binding action", () => {
	const { tools, tool } = harness(async (call) => success(call));
	assert.equal(tools.size, ACTION_NAMES.length);
	for (const action of ACTION_NAMES) {
		const name = `subspace_${action
			.split(/(?=[A-Z])/)
			.join("_")
			.toLowerCase()}`;
		const { parameters, executionMode } = tool(name);
		assert.equal(executionMode, "sequential", name);
		assert.ok(Type.IsObject(parameters), name);
		assert.ok("additionalProperties" in parameters && parameters.additionalProperties === false, name);
		const fields = ACTIONS[action].fields.filter((field) => field !== "message");
		assert.deepEqual(
			Object.keys(parameters.properties).sort(),
			["project", "projectScope", "workspace", ...fields].sort(),
			name,
		);
		assert.deepEqual([...(parameters.required ?? [])].sort(), [...ACTIONS[action].required].sort(), name);
	}
});

test("rejects missing and unrelated fields before dispatch", () => {
	const { tool } = harness(async (call) => success(call));
	const diff = tool("subspace_diff");
	const range = { from: "main", to: "topic" };
	assert.deepEqual(validate(diff, range), range);
	assert.throws(() => validate(diff, { from: "main" }));
	assert.throws(() => validate(diff, { ...range, action: "rebase" }));
	assert.throws(() => validate(diff, { ...range, mergeSource: "topic" }));
});

test("exposes autosquash on typed rebase tools", async () => {
	const { tool, calls } = harness(async (call) => success(call));
	for (const [name, action] of [
		["subspace_rebase", "rebase"],
		["subspace_rebase_preview", "rebasePreview"],
	] as const) {
		const rebase = tool(name);
		const params = { autoSquash: true };
		await run(rebase, params);
		assert.deepEqual(calls.at(-1)?.call, { action, ...params });
	}
});

test("forwards Git arguments on mapped read tools", async () => {
	const { tool, calls } = harness(async (call) => success(call));
	const log = tool("subspace_log");
	const params = { from: "main", to: "topic", gitArgs: ["--format=%s"] };
	await run(log, params);
	assert.deepEqual(calls[0]?.call, { action: "log", ...params });
});

test("selects a project path before dispatch and sends its cwd to Pi exec", async () => {
	const signal = new AbortController().signal;
	const { tool, calls, executions } = harness(async (call, options) => {
		if (call.action === "path") return success(call, { path: "/selected" });
		await options.exec("subspace", ["current"], { cwd: options.cwd, signal });
		return success(call, { project: "demo", name: "work" });
	});
	const result = await run(tool("subspace_current"), { project: "demo", workspace: "work" }, signal);
	assert.deepEqual(
		calls.map(({ call, options }) => ({ call, cwd: options.cwd, signal: options.signal })),
		[
			{ call: { action: "path", project: "demo", workspace: "work" }, cwd: "/session", signal },
			{ call: { action: "current", project: "demo", workspace: "work" }, cwd: "/selected", signal },
		],
	);
	assert.deepEqual(executions, [{ command: "subspace", args: ["current"], options: { cwd: "/selected", signal } }]);
	assert.deepEqual(envelope(result), { action: "current", ok: true, result: { project: "demo", name: "work" } });
});

test("selects a project without a workspace, but does not preselect local or path calls", async () => {
	const { tool, calls } = harness(async (call) =>
		success(call, call.action === "path" ? { path: "/selected" } : { project: "demo", name: "work" }),
	);
	await run(tool("subspace_current"), { project: "demo" });
	await run(tool("subspace_current"));
	await run(tool("subspace_path"), { project: "demo", workspace: "work" });
	assert.deepEqual(
		calls.map(({ call, options }) => ({ call, cwd: options.cwd })),
		[
			{ call: { action: "path", project: "demo" }, cwd: "/session" },
			{ call: { action: "current", project: "demo" }, cwd: "/selected" },
			{ call: { action: "current" }, cwd: "/session" },
			{ call: { action: "path", project: "demo", workspace: "work" }, cwd: "/session" },
		],
	);
});

test("stops on selection errors and reports missing paths and binding failures", async () => {
	const { tool, calls } = harness(async (call) => {
		if (call.action === "path")
			return {
				action: "path",
				error: { code: "missing", message: "No project" },
				stderr: "hint",
				args: ["path"],
				code: 1,
			};
		throw new Error("unexpected dispatch");
	});
	const failed = await run(tool("subspace_current"), { project: "demo" });
	assert.deepEqual(envelope(failed), {
		action: "current",
		ok: false,
		error: { code: "missing", message: "No project" },
		diagnostics: "hint",
	});
	assert.deepEqual(failed.details, { action: "current", args: ["path"], stderr: "hint" });
	assert.equal(calls.length, 1);

	const missing = harness(async (call) => success(call, {}));
	assert.match(envelope(await run(missing.tool("subspace_current"), { project: "demo" })).error.message, /no path/);
	assert.equal(missing.calls.length, 1);
	const thrown = harness(async () => {
		throw Object.assign(new Error("binding failed"), { code: "bad-binding", details: { reason: "test" } });
	});
	assert.deepEqual(envelope(await run(thrown.tool("subspace_current"))).error, {
		code: "bad-binding",
		message: "binding failed",
		details: { reason: "test" },
	});
	assert.equal(thrown.calls.length, 1);
});

test("translates squash text and disables the editor for continue calls", async () => {
	const { tool, calls, executions } = harness(async (call, options) => {
		await options.exec("subspace", [call.action], { cwd: options.cwd });
		return success(call);
	});
	for (const name of ["subspace_merge", "subspace_merge_preview"]) {
		await run(tool(name), { mergeSource: "work", squash: "combined" });
	}
	await run(tool("subspace_merge_continue"));
	await run(tool("subspace_rebase_continue"));
	assert.deepEqual(
		calls.map(({ call }) => call),
		[
			{ action: "merge", mergeSource: "work", squash: true, message: "combined" },
			{ action: "mergePreview", mergeSource: "work", squash: true, message: "combined" },
			{ action: "mergeContinue" },
			{ action: "rebaseContinue" },
		],
	);
	assert.deepEqual(
		executions.map(({ command, args }) => ({ command, args })),
		[
			{ command: "subspace", args: ["merge"] },
			{ command: "subspace", args: ["mergePreview"] },
			{ command: "env", args: ["GIT_EDITOR=true", "subspace", "mergeContinue"] },
			{ command: "env", args: ["GIT_EDITOR=true", "subspace", "rebaseContinue"] },
		],
	);
});

const theme = { bold: (value: string) => value, fg: (_color: string, value: string) => value } as Theme;

function rendered(component: Component, width = 120) {
	return component
		.render(width)
		.map((line) => line.trimEnd())
		.join("\n");
}

function displayResult(
	definition: ToolDefinition,
	result: Awaited<ReturnType<ToolDefinition["execute"]>>,
	expanded = false,
) {
	return rendered(definition.renderResult!(result, { expanded, isPartial: false }, theme, {} as never));
}

test("uses the CLI command and workspace range for the compact header", () => {
	const { tool } = harness(async (call) => success(call));
	const diff = tool("subspace_diff");
	const args = { from: "main", to: "topic", output: "stat" };
	const display = (input: typeof args, expanded: boolean) => diff.renderCall!(input, theme, { expanded } as never);
	assert.match(rendered(display(args, false)), /subspace diff\s+main -> topic/);
	assert.match(rendered(display(args, false)), /output=stat/);
	const expanded = rendered(display(args, true));
	assert.deepEqual(JSON.parse(expanded.slice(expanded.indexOf("\n") + 1)), args);

	const lines = display({ ...args, to: "\u754c".repeat(25) }, false).render(24);
	assert.equal(lines.length, 1);
	assert.ok(visibleWidth(lines[0]!) <= 24);
});

test("summarizes workspace status and shows the JSON when expanded", async () => {
	const { tool } = harness(async (call) =>
		success(call, {
			project: "demo",
			name: "work",
			status: { files: { unmerged: 2 }, operation: { kind: "cherry_pick" } },
		}),
	);
	const inspect = tool("subspace_inspect_workspace");
	const result = await run(inspect);
	const summary = displayResult(inspect, result);
	assert.match(summary, /demo\/work/);
	assert.match(summary, /cherry pick in progress/);
	assert.match(summary, /2 unmerged/);
	assert.deepEqual(JSON.parse(displayResult(inspect, result, true)), envelope(result));
});

test("names the removed workspace in the compact result", async () => {
	const { tool } = harness(async (call) =>
		success(call, { project: "demo", removed: { workspace: "work" }, reparented: [] }),
	);
	const remove = tool("subspace_remove");
	const result = await run(remove, { target: "work" });
	assert.match(displayResult(remove, result), /work removed/);
});

test("shows Git stdout on expansion without changing the JSON sent to the model", async () => {
	const patch = "diff --git a/file b/file\n@@ -1 +1 @@\n\x1b[31m-old\x1b[0m\n+new\n";
	const { tool } = harness(async (call) => ({
		...success(call, { stdout: call.action === "log" ? "commit abc\n\n    subject\n" : patch }),
		stderr: call.action === "diff" ? "Git diagnostic\n" : "",
	}));
	const endpoints = { from: "main", to: "topic" };
	const diff = tool("subspace_diff");
	const result = await run(diff, endpoints);
	const summary = displayResult(diff, result);
	assert.match(summary, /4 output lines/);
	assert.match(summary, /diagnostics available/);
	assert.doesNotMatch(summary, /@@/);
	const expanded = displayResult(diff, result, true);
	assert.match(expanded, /@@ -1 \+1 @@\n-old\n\+new/);
	assert.match(expanded, /Diagnostics\nGit diagnostic/);
	assert.doesNotMatch(expanded, /"stdout"|\x1b/);
	assert.equal(envelope(result).result.stdout, patch);

	const log = tool("subspace_log");
	assert.match(displayResult(log, await run(log, endpoints), true), /commit abc\n\n    subject/);
	const commits = tool("subspace_commits");
	assert.match(displayResult(commits, await run(commits, { diff: true }), true), /diff --git/);
});

test("keeps errors visible in both views", async () => {
	const { tool } = harness(async (call) => ({
		action: call.action,
		error: { code: "missing", message: "No project" },
		stderr: "Look up the registered project name",
		args: [],
		code: 1,
	}));
	const current = tool("subspace_project_current");
	const result = await run(current);
	assert.match(displayResult(current, result), /No project/);
	assert.deepEqual(JSON.parse(displayResult(current, result, true)), envelope(result));
});

test("spills large Pi results and reports the full document path", async () => {
	const { tool } = harness(async (call) => success(call, { output: "x".repeat(60_000) }));
	const current = tool("subspace_current");
	const result = await run(current);
	const output = envelope(result);
	try {
		assert.equal(output.ok, true);
		assert.equal(output.result, undefined);
		for (const expanded of [false, true]) {
			const display = displayResult(current, result, expanded);
			assert.ok(display.includes(output.truncated.path));
			assert.doesNotMatch(display, /x{80}/);
		}
		assert.equal(output.truncated.by, "bytes");
		assert.equal((result.details as { truncated: { path: string } }).truncated.path, output.truncated.path);
		assert.deepEqual(JSON.parse(await readFile(output.truncated.path, "utf8")).result, { output: "x".repeat(60_000) });
	} finally {
		if (output.truncated?.path) await rm(dirname(output.truncated.path), { recursive: true });
	}
});
