import assert from "node:assert/strict";
import test from "node:test";
import { readFile, rm } from "node:fs/promises";
import { dirname } from "node:path";
import type { ExtensionAPI, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { ACTION_NAMES, type ActionCall, type RunOptions as BindingOptions } from "../../lib/ts/index.js";
import register, { ACTIONS, Params, type Call, type Dependencies } from "./subspace.js";

type BindingRun = Awaited<ReturnType<NonNullable<Dependencies["subspaceToolBinding"]>["runAction"]>>;
type BindingCall = { call: ActionCall; options: BindingOptions };

function harness(respond: (call: ActionCall, options: BindingOptions) => Promise<BindingRun>) {
	const calls: BindingCall[] = [];
	const executions: Array<{ command: string; args: string[]; options: unknown }> = [];
	let tool: ToolDefinition | undefined;
	register(
		{
			registerTool: (definition: ToolDefinition) => {
				assert.equal(tool, undefined);
				tool = definition;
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
	assert.ok(tool);
	return { tool, calls, executions };
}

function run(call: Call, tool: ToolDefinition, signal?: AbortSignal) {
	return tool.execute("call", call, signal, undefined, { cwd: "/session" } as Parameters<ToolDefinition["execute"]>[4]);
}

function envelope(result: Awaited<ReturnType<ToolDefinition["execute"]>>) {
	const part = result.content[0];
	assert.equal(part?.type, "text");
	return JSON.parse((part as { text: string }).text);
}

function success(call: ActionCall, result: unknown = { name: "work" }): BindingRun {
	return { action: call.action, result, stderr: "", args: [call.action], code: 0 };
}

test("registers one flat, sequential Pi tool with the binding's action names", () => {
	const { tool } = harness(async (call) => success(call));
	assert.equal(tool.name, "subspace");
	assert.equal(tool.executionMode, "sequential");
	assert.deepEqual(Object.keys(ACTIONS).sort(), [...ACTION_NAMES].sort());
	assert.deepEqual(tool.parameters, Params);
	const schema = tool.parameters as typeof Params & {
		required: string[];
		properties: Record<string, { description?: string; enum?: string[] }>;
	};
	assert.deepEqual(schema.required, ["action"]);
	assert.deepEqual(schema.properties.action?.enum, [...ACTION_NAMES]);
	assert.match(schema.properties.mergeSource?.description ?? "", /mergePreview \(required\).*merge \(required\)/);
	assert.match(schema.properties.from?.description ?? "", /diff \(required\).*log \(required\)/);
});

test("exposes autosquash on typed rebase actions", async () => {
	const { tool, calls } = harness(async (call) => success(call));
	const schema = tool.parameters as typeof Params & { properties: Record<string, { description?: string }> };
	assert.match(schema.properties.autoSquash?.description ?? "", /rebasePreview.*rebase/);
	await run({ action: "rebasePreview", autoSquash: true }, tool);
	assert.deepEqual(
		calls.map(({ call }) => call),
		[{ action: "rebasePreview", autoSquash: true }],
	);
});

test("exposes Git arguments on mapped read actions", async () => {
	const { tool, calls } = harness(async (call) => success(call));
	const schema = tool.parameters as typeof Params & { properties: Record<string, { description?: string }> };
	assert.match(schema.properties.gitArgs?.description ?? "", /diff.*log.*commits/);
	await run({ action: "log", from: "main", to: "topic", gitArgs: ["--format=%s"] }, tool);
	assert.deepEqual(
		calls.map(({ call }) => call),
		[{ action: "log", from: "main", to: "topic", gitArgs: ["--format=%s"] }],
	);
});

test("selects a project path before dispatch and sends its cwd to Pi exec", async () => {
	const signal = new AbortController().signal;
	const { tool, calls, executions } = harness(async (call, options) => {
		if (call.action === "path") return success(call, { path: "/selected" });
		await options.exec("subspace", ["current"], { cwd: options.cwd, signal });
		return success(call, { project: "demo", name: "work" });
	});
	const result = await run({ action: "current", project: "demo", workspace: "work" }, tool, signal);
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
	await run({ action: "current", project: "demo" }, tool);
	await run({ action: "current" }, tool);
	await run({ action: "path", project: "demo", workspace: "work" }, tool);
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
	const failed = await run({ action: "current", project: "demo" }, tool);
	assert.deepEqual(envelope(failed), {
		action: "current",
		ok: false,
		error: { code: "missing", message: "No project" },
		diagnostics: "hint",
	});
	assert.deepEqual(failed.details, { action: "current", args: ["path"], stderr: "hint" });
	assert.equal(calls.length, 1);

	const missing = harness(async (call) => success(call, {}));
	assert.match(envelope(await run({ action: "current", project: "demo" }, missing.tool)).error.message, /no path/);
	assert.equal(missing.calls.length, 1);
	const thrown = harness(async () => {
		throw Object.assign(new Error("binding failed"), { code: "bad-binding", details: { reason: "test" } });
	});
	assert.deepEqual(envelope(await run({ action: "current" }, thrown.tool)).error, {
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
	for (const action of ["merge", "mergePreview"] as const) {
		await run({ action, mergeSource: "work", squash: "combined" }, tool);
	}
	await run({ action: "mergeContinue" }, tool);
	await run({ action: "rebaseContinue" }, tool);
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

test("renders Pi calls, results, and failures without running the CLI", async () => {
	const { tool } = harness(async (call) =>
		call.action === "current"
			? success(call, { project: "demo", name: "work" })
			: { action: call.action, error: { code: "missing", message: "No project" }, stderr: "", args: [], code: 1 },
	);
	const theme = { bold: (value: string) => value, fg: (_color: string, value: string) => value };
	const callContext = { expanded: false };
	const displayCall = tool.renderCall!({ action: "current", project: "demo" }, theme as never, callContext as never);
	assert.match(displayCall.render(120).join("").trimEnd(), /subspace current project="demo"/);
	const display = (result: Awaited<ReturnType<ToolDefinition["execute"]>>) =>
		tool.renderResult!(result, { expanded: false, isPartial: false }, theme as never, {} as never)
			.render(120)
			.join("")
			.trimEnd();
	assert.equal(display(await run({ action: "current" }, tool)), "demo/work");
	assert.equal(display(await run({ action: "projectCurrent" }, tool)), "No project");
});

test("spills large Pi results and reports the full document path", async () => {
	const { tool } = harness(async (call) => success(call, { output: "x".repeat(60_000) }));
	const result = await run({ action: "current" }, tool);
	const output = envelope(result);
	try {
		assert.equal(output.ok, true);
		assert.equal(output.result, undefined);
		assert.equal(output.truncated.by, "bytes");
		assert.equal((result.details as { truncated: { path: string } }).truncated.path, output.truncated.path);
		assert.deepEqual(JSON.parse(await readFile(output.truncated.path, "utf8")).result, { output: "x".repeat(60_000) });
	} finally {
		if (output.truncated?.path) await rm(dirname(output.truncated.path), { recursive: true });
	}
});
