import { tmpdir } from "node:os";
import { StringEnum } from "@earendil-works/pi-ai";
import { DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES } from "@earendil-works/pi-coding-agent";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { TruncatedText } from "@earendil-works/pi-tui";
import { Type } from "typebox";
import type { TSchema } from "typebox";

import { ACTION_NAMES, ACTIONS, runAction } from "../../lib/ts/index.js";
import type { ActionCall, ActionName } from "../../lib/ts/index.js";
import { limitJson, renderText, renderToolCall, renderToolResult } from "./helpers.js";
import type { ResultTruncation } from "./helpers.js";

// The scope flags that each action shares. They select the project and the
// workspace that the command runs against.
const SCOPE = {
	project: Type.Optional(Type.String({ description: "Project name. It selects the project." })),
	projectScope: Type.Optional(
		Type.Boolean({
			description: "Use the project of the CWD without selecting a workspace. Do not combine it with workspace.",
		}),
	),
	workspace: Type.Optional(Type.String({ description: "Workspace name or @sigil." })),
};

const GIT_ARGS = Type.Optional(Type.Array(Type.String(), { description: "Extra Git arguments forwarded after --." }));

// The typed range fields of `diff` and `log`.
const RANGE_FIELDS = {
	from: Type.String({ description: "Start workspace name or @sigil." }),
	to: Type.String({ description: "End workspace name or @sigil." }),
	output: Type.Optional(StringEnum(["patch", "stat", "nameOnly"] as const, { description: "Git output mode." })),
	paths: Type.Optional(Type.Array(Type.String(), { description: "Repository-relative paths to include." })),
	gitArgs: GIT_ARGS,
};

type SubspaceToolRun = {
	action: ActionName;
	result?: unknown;
	error?: CliError;
	stderr: string;
	args: string[];
	code: number;
};

type SubspaceToolBinding = {
	ACTION_NAMES: readonly ActionName[];
	runAction: typeof runAction;
};

export type Dependencies = {
	subspaceToolBinding?: SubspaceToolBinding;
};

function preview(value: unknown): string {
	const text = JSON.stringify(value) ?? String(value);
	return text.length > 80 ? `${text.slice(0, 77)}...` : text;
}

function record(value: unknown): Record<string, unknown> | undefined {
	return typeof value === "object" && value !== null && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

function stringField(value: Record<string, unknown>, key: string): string | undefined {
	return typeof value[key] === "string" ? value[key] : undefined;
}

function arrayLength(value: Record<string, unknown>, key: string): number {
	return Array.isArray(value[key]) ? value[key].length : 0;
}

function lines(text: string): number {
	const trimmed = text.trimEnd();
	return trimmed.length === 0 ? 0 : trimmed.split("\n").length;
}

function count(count: number, singular: string): string {
	return `${count} ${singular}${count === 1 ? "" : "s"}`;
}

function previewWarnings(value: Record<string, unknown>): string {
	const warnings = Array.isArray(value["warnings"])
		? value["warnings"].filter((warning): warning is string => typeof warning === "string" && warning.length > 0)
		: [];
	return warnings.length > 0 ? `; Warnings: ${warnings.join("; ")}` : "";
}

function integrationPreviewSummary(action: "merge" | "rebase", value: Record<string, unknown>): string {
	const plan = record(value["plan"]);
	const effects = plan && record(plan["effects"]);
	const commits = count(arrayLength(plan ?? {}, "applied_commits"), "planned commit");
	const scope =
		action === "merge"
			? `${stringField(effects ?? {}, "source") ?? "Source"} -> ${stringField(effects ?? {}, "destination") ?? "workspace"}`
			: (stringField(effects ?? {}, "workspace") ?? "Workspace");
	return `Preview: ${scope}: ${action}, ${commits}${previewWarnings(plan ?? {})}`;
}

function workspaceSummary(name: string, status: Record<string, unknown>): string {
	const files = record(status.files);
	if (!files) return name;
	const changes = ["unmerged", "added", "modified", "renamed", "deleted", "untracked"]
		.map((kind) => [kind, files[kind]] as const)
		.filter((entry): entry is readonly [string, number] => typeof entry[1] === "number" && entry[1] > 0)
		.map(([kind, amount]) => `${amount} ${kind}`);
	const staged = arrayLength(files, "staged");
	if (staged > 0) changes.push(`${staged} staged`);
	const operation = record(status.operation);
	const kind = operation && stringField(operation, "kind");
	if (kind) changes.unshift(`${kind.replaceAll("_", " ")} in progress`);
	return `${name}: ${changes.length > 0 ? changes.join(", ") : "working tree clean"}`;
}

function resultSummary(action: ActionName, value: unknown): string {
	if (Array.isArray(value)) {
		const noun: Partial<Record<ActionName, string>> = {
			children: "workspace",
			siblings: "workspace",
			list: "workspace",
			show: "workspace",
			tree: "workspace",
			snapshotList: "snapshot",
		};
		return count(value.length, noun[action] ?? "result");
	}
	if (typeof value === "string") return value.length > 0 ? preview(value) : "No output";
	const data = record(value);
	if (!data) return preview(value);

	switch (action) {
		case "current":
			return `${stringField(data, "project")}/${stringField(data, "name")}`;
		case "path":
			return stringField(data, "path") ?? "Path returned";
		case "root":
		case "parent":
			return stringField(data, "name") ?? "Workspace returned";
		case "default":
		case "branchPrefix":
		case "workspaceBranch": {
			const setting = stringField(data, "setting") ?? "Setting";
			return data["value"] === null ? `${setting}: unset` : `${setting}: ${String(data["value"])}`;
		}
		case "show":
			return workspaceSummary(stringField(data, "name") ?? "Workspace", data);
		case "inspectWorkspace": {
			const name = `${stringField(data, "project")}/${stringField(data, "name")}`;
			const status = record(data.status);
			return status ? workspaceSummary(name, status) : name;
		}
		case "inspectProject":
			return `${stringField(data, "project")}: project inspection`;
		case "diff":
		case "log":
		case "commits": {
			const outputLines = lines(stringField(data, "stdout") ?? "");
			return outputLines === 0 ? "No Git output" : count(outputLines, "output line");
		}
		case "projectList":
			return count(Object.keys(data).length, "project");
		case "projectCurrent":
			return `${stringField(data, "project") ?? "Project"}: ${stringField(data, "path") ?? "path returned"}`;
		case "projectClone":
		case "projectInit":
		case "add":
		case "branch":
		case "clone":
		case "snapshotRestore":
			return `${stringField(data, "workspace") ?? "Workspace"} created`;
		case "projectRemove":
			return `${stringField(data, "project") ?? "Project"} removed`;
		case "projectRename":
		case "projectMove":
			return `${stringField(data, "project") ?? "Project"} updated`;
		case "remove":
			return count(arrayLength(data, "removed"), "removed workspace");
		case "rename":
			return `${stringField(data, "previous") ?? "Workspace"} -> ${stringField(data, "workspace") ?? "workspace"}`;
		case "repair":
			return `${arrayLength(data, "relinked")} relinked, ${arrayLength(data, "pruned")} pruned, ${arrayLength(data, "unrepairable")} unrepairable`;
		case "merge":
			return `${stringField(data, "source") ?? "Source"} -> ${stringField(data, "workspace") ?? "workspace"}: ${count(arrayLength(data, "commits"), "commit")}`;
		case "mergePreview":
			return integrationPreviewSummary("merge", data);
		case "rebase":
			return `${stringField(data, "workspace") ?? "Workspace"}: ${stringField(data, "outcome") ?? "rebased"}`;
		case "rebasePreview":
			return integrationPreviewSummary("rebase", data);
		case "mergeContinue":
		case "mergeAbort":
		case "rebaseContinue":
		case "rebaseAbort":
			return `${stringField(data, "workspace") ?? "Workspace"}: ${stringField(data, "outcome") ?? "rebased"}`;
		case "snapshotCreate":
			return `${stringField(data, "workspace") ?? "Workspace"}: ${String(data["bytes"])} bytes archived`;
	}

	const fields = Object.entries(data)
		.filter((entry) => entry[1] === null || ["string", "number", "boolean"].includes(typeof entry[1]))
		.slice(0, 3)
		.map(([key, item]) => `${key}=${preview(item)}`);
	return fields.length > 0 ? fields.join(" ") : `${Object.keys(data).length} result fields`;
}

type Spec = {
	description: string;
	fields?: Record<string, TSchema>;
};

const NAME = Type.String({ description: "Name of the project or workspace, or the name to give a new one." });
const NEW_NAME = Type.String({ description: "New name to give it." });
const DIR = Type.String({
	description: "Project directory: the destination to move into, or the location for a new project.",
});
const SET = Type.Optional(Type.String({ minLength: 1, description: "Value to set." }));
const UNSET = Type.Optional(Type.Boolean({ description: "Clear the setting." }));
const STAGED = Type.Optional(Type.Boolean({ description: "Carry staged changes." }));
const UNSTAGED = Type.Optional(Type.Boolean({ description: "Carry unstaged changes." }));
const UNTRACKED = Type.Optional(Type.Boolean({ description: "Carry untracked files." }));
const ABORT_FIELDS = {
	force: Type.Optional(Type.Boolean({ description: "Succeed when Git has no operation in progress." })),
};

const MERGE_FIELDS = {
	mergeSource: Type.String({ description: "Source workspace name or @sigil." }),
	squash: Type.Optional(Type.String({ minLength: 1, description: "Commit message for a squash merge." })),
	all: Type.Optional(Type.Boolean({ description: "Select commits since the Git merge base." })),
	staged: STAGED,
	unstaged: UNSTAGED,
	untracked: UNTRACKED,
	remove: Type.Optional(Type.Boolean({ description: "Remove the source workspace after the merge." })),
	deleteBranch: Type.Optional(
		Type.Boolean({ description: "Delete the source branch with the workspace. Requires remove." }),
	),
};

const REBASE_FIELDS = {
	base: Type.Optional(Type.String({ description: "Base workspace name or @sigil." })),
	all: Type.Optional(Type.Boolean({ description: "Replay every commit ahead of the base." })),
	autoSquash: Type.Optional(Type.Boolean({ description: "Fold fixup and squash commits into their targets." })),
};

const NEW_WORKSPACE_FIELDS = {
	name: NAME,
	ref: Type.Optional(
		Type.String({
			description:
				"Git start point for the new workspace: a ref or @sigil. It does not set the workspace parent. Defaults to the scoped workspace HEAD, except with parentOf.",
		}),
	),
	branch: Type.Optional(
		Type.String({
			description:
				"Git branch to check out or create for the new workspace. It does not set the workspace parent. Without it, Subspace derives a name or uses the local branch named by ref.",
		}),
	),
	detach: Type.Optional(Type.Boolean({ description: "Check out the start point with a detached HEAD." })),
	staged: STAGED,
	unstaged: UNSTAGED,
	untracked: UNTRACKED,
};

const TOOLS: Record<ActionName, Spec> = {
	current: { description: "Get the current Subspace workspace identity." },
	path: { description: "Get the path to a Subspace workspace or project." },
	root: { description: "Find the root workspace of the current Subspace workspace tree." },
	parent: { description: "Find the parent of a Subspace workspace." },
	children: { description: "List the direct children of a Subspace workspace." },
	siblings: { description: "List the siblings of a Subspace workspace." },
	default: { description: "Read or set the default Subspace workspace for a project.", fields: { set: SET } },
	branchPrefix: {
		description: "Read, set, or clear a Subspace project's branch prefix.",
		fields: { set: SET, unset: UNSET },
	},
	workspaceBranch: {
		description: "Read, set, or clear a Subspace workspace's branch setting.",
		fields: { set: SET, unset: UNSET },
	},
	list: {
		description: "List the workspaces in a Subspace project.",
		fields: { parents: Type.Optional(Type.Boolean({ description: "Add the parent of each workspace." })) },
	},
	show: { description: "Summarize the status of Subspace workspaces." },
	inspectWorkspace: { description: "Inspect a Subspace workspace, including Git status." },
	inspectProject: { description: "Inspect a Subspace project, including workspace and repair details." },
	tree: { description: "Show the workspace tree for a Subspace project." },
	diff: { description: "Show a diff from the workspaces' merge base to the end workspace.", fields: RANGE_FIELDS },
	log: { description: "Show commits from the workspaces' merge base to the end workspace.", fields: RANGE_FIELDS },
	commits: {
		description: "Show the selected Subspace workspace's commits since its stored fork point.",
		fields: {
			diff: Type.Optional(Type.Boolean({ description: "Show one diff from the fork point to HEAD." })),
			gitArgs: GIT_ARGS,
		},
	},
	projectCurrent: { description: "Get the current Subspace project's name and path." },
	projectList: { description: "List registered Subspace projects." },
	projectRemove: {
		description: "Remove a project from the Subspace registry.",
		fields: {
			name: NAME,
			removeDirectory: Type.Optional(Type.Boolean({ description: "Also delete the directory from disk." })),
		},
	},
	projectRename: {
		description: "Rename a Subspace project.",
		fields: {
			name: NAME,
			newName: NEW_NAME,
			noMove: Type.Optional(Type.Boolean({ description: "Leave the directory where it is." })),
		},
	},
	projectMove: {
		description: "Move a Subspace project to another directory.",
		fields: {
			name: NAME,
			dir: DIR,
		},
	},
	projectClone: {
		description: "Clone a Git repository as a Subspace project.",
		fields: {
			remote: Type.String({ description: "Remote URL to clone." }),
			dir: Type.Optional(DIR),
			name: Type.Optional(NAME),
		},
	},
	projectInit: {
		description: "Initialize a Subspace project at a local path.",
		fields: {
			path: Type.String({ description: "Path to the new project directory." }),
			name: Type.Optional(NAME),
		},
	},
	add: {
		description: "Add a Subspace workspace. To create a child, pass parent or use subspace_branch.",
		fields: {
			...NEW_WORKSPACE_FIELDS,
			parent: Type.Optional(
				Type.String({
					description:
						"Workspace name or @sigil to make the new workspace a child of. Without parent or parentOf, add creates a root workspace, even when scoped to a workspace.",
				}),
			),
			parentOf: Type.Optional(
				Type.String({
					description:
						"Existing child workspace to insert the new workspace above. The new workspace takes that child's former parent. Do not pass parent or ref with parentOf.",
				}),
			),
		},
	},
	branch: {
		description: "Create a child of the selected Subspace workspace.",
		fields: NEW_WORKSPACE_FIELDS,
	},
	clone: {
		description: "Clone the selected Subspace workspace as a sibling.",
		fields: NEW_WORKSPACE_FIELDS,
	},
	remove: {
		description: "Remove a Subspace workspace.",
		fields: {
			target: Type.String({ description: "Workspace name or @sigil." }),
			keepBranch: Type.Optional(Type.Boolean({ description: "Keep the git branch." })),
			recursive: Type.Optional(Type.Boolean({ description: "Remove the workspace and its descendants." })),
			force: Type.Optional(Type.Boolean({ description: "Remove a dirty or locked worktree." })),
		},
	},
	rename: {
		description: "Rename a Subspace workspace.",
		fields: {
			target: Type.String({ description: "Workspace name or @sigil." }),
			newName: NEW_NAME,
		},
	},
	repair: {
		description: "Repair workspace links and metadata. Use dryRun to preview changes.",
		fields: { dryRun: Type.Optional(Type.Boolean({ description: "Report what changes, and change nothing." })) },
	},
	mergePreview: { description: "Preview a Subspace workspace merge without applying it.", fields: MERGE_FIELDS },
	merge: { description: "Merge a source Subspace workspace into the selected workspace.", fields: MERGE_FIELDS },
	rebasePreview: { description: "Preview a Subspace workspace rebase without applying it.", fields: REBASE_FIELDS },
	rebase: { description: "Rebase a Subspace workspace onto its parent or the given base.", fields: REBASE_FIELDS },
	mergeContinue: { description: "Continue an in-progress Subspace merge." },
	mergeAbort: { description: "Abort an in-progress Subspace merge.", fields: ABORT_FIELDS },
	rebaseContinue: { description: "Continue an in-progress Subspace rebase." },
	rebaseAbort: { description: "Abort an in-progress Subspace rebase.", fields: ABORT_FIELDS },
	snapshotCreate: {
		description: "Archive a Subspace workspace as a snapshot.",
		fields: { archiveRef: Type.Optional(Type.String({ description: "Git ref or @sigil to archive." })) },
	},
	snapshotList: { description: "List available Subspace snapshots." },
	snapshotRestore: {
		description: "Restore a Subspace snapshot as a workspace.",
		fields: {
			snapshotFile: Type.String({ description: "Snapshot path, or a file name in the snapshots directory." }),
			name: Type.Optional(NAME),
		},
	},
};

// The error object of a failed CLI result.
export type CliError = { code: string; message: string; details?: unknown };

// The exec function that the tool runs subspace through. It matches `pi.exec`.
export type Exec = (
	command: string,
	args: string[],
	options?: { signal?: AbortSignal; cwd?: string; timeout?: number },
) => Promise<{ stdout: string; stderr: string; code: number; killed: boolean }>;

// What one run needs beyond the call itself. Every field but `exec` has a default.
export type RunOptions = {
	exec: Exec;
	command?: string;
	cwd?: string;
	signal?: AbortSignal;
	maxLines?: number;
	maxBytes?: number;
	tempDir?: string;
};

// The stable document that every tool result sends to the model.
export type ResultEnvelope = {
	action: string;
	ok: boolean;
	result?: unknown;
	error?: CliError;
	diagnostics?: string;
	truncated?: Truncated;
};

// The outcome of one run: the stable JSON envelope, the parsed document, and run details.
export type Run = {
	text: string;
	result: unknown;
	stderr: string;
	args: string[];
	code: number;
	truncated?: Truncated;
};

// What a truncated result reports in place of the machine result: which limit
// it passed, its size, and the file that holds the complete JSON.
export type Truncated = ResultTruncation;

export function limitEnvelope(
	action: string,
	envelope: ResultEnvelope,
	options: RunOptions,
): { text: string; truncated?: Truncated } {
	const limited = limitJson(envelope, {
		directory: options.tempDir ?? tmpdir(),
		prefix: "subspace-tool-",
		fileName: `${action}.json`,
		maxLines: options.maxLines ?? DEFAULT_MAX_LINES,
		maxBytes: options.maxBytes ?? DEFAULT_MAX_BYTES,
	});
	if (!limited.truncated) return { text: limited.text };
	return {
		text: JSON.stringify({
			action,
			ok: envelope.ok,
			truncated: limited.truncated,
			...(envelope.diagnostics ? { diagnostics: `Full diagnostics: ${limited.truncated.path}` } : {}),
		}),
		truncated: limited.truncated,
	};
}

function outputRun(
	action: ActionName,
	result: unknown,
	stderr: string,
	args: string[],
	code: number,
	options: RunOptions,
	error?: CliError,
): Run {
	const envelope: ResultEnvelope = { action, ok: error === undefined, ...(error ? { error } : { result }) };
	if (stderr.length > 0) envelope.diagnostics = stderr;
	const cut = limitEnvelope(action, envelope, options);
	return { text: cut.text, result, stderr, args, code, ...(cut.truncated ? { truncated: cut.truncated } : {}) };
}

function registerAction(pi: ExtensionAPI, action: ActionName, binding: SubspaceToolBinding): void {
	const suffix = action.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`);
	const name = `subspace_${suffix}`;
	const command = `subspace ${ACTIONS[action].arguments.join(" ")}`;
	const git = action === "diff" || action === "log" || action === "commits";
	const { description, fields } = TOOLS[action];
	pi.registerTool({
		name,
		label: `Subspace ${suffix.replaceAll("_", " ")}`,
		description,
		promptSnippet: description,
		parameters: Type.Object({ ...SCOPE, ...fields }, { additionalProperties: false }),
		executionMode: "sequential",
		async execute(_toolCallId, params, signal, _onUpdate, ctx) {
			const call: ActionCall = { ...params, action };
			const options: RunOptions = {
				exec: (command, args, runOptions) =>
					pi.exec(
						call.action === "mergeContinue" || call.action === "rebaseContinue" ? "env" : command,
						call.action === "mergeContinue" || call.action === "rebaseContinue"
							? ["GIT_EDITOR=true", command, ...args]
							: args,
						{ ...runOptions, signal },
					),
				cwd: ctx.cwd,
				signal,
			};
			let run: SubspaceToolRun;
			try {
				if (!binding.ACTION_NAMES.includes(call.action)) throw new Error(`The binding has no ${call.action} action.`);
				const selected =
					call.action !== "path" && typeof call.project === "string"
						? await binding.runAction(
								{
									action: "path",
									project: call.project,
									...(typeof call.workspace === "string" ? { workspace: call.workspace } : {}),
								},
								{ exec: options.exec, cwd: ctx.cwd, ...(signal ? { signal } : {}) },
							)
						: undefined;
				if (selected?.error) {
					run = { ...selected, action: call.action };
				} else {
					const cwd = selected ? stringField(record(selected.result) ?? {}, "path") : ctx.cwd;
					if (!cwd) throw new Error("The selected workspace has no path.");
					const bindingCall =
						(call.action === "merge" || call.action === "mergePreview") && typeof call.squash === "string"
							? { ...call, squash: true, message: call.squash }
							: call;
					const result = await binding.runAction(bindingCall, {
						exec: options.exec,
						cwd,
						...(signal ? { signal } : {}),
					});
					run = { ...result, action: call.action };
				}
			} catch (error) {
				const value = record(error);
				run = {
					action: call.action,
					error: {
						code: typeof value?.code === "string" ? value.code : "binding",
						message: error instanceof Error ? error.message : String(error),
						...(value?.details === undefined ? {} : { details: value.details }),
					},
					stderr: "",
					args: [],
					code: 1,
				};
			}
			const output = outputRun(call.action, run.result, run.stderr, run.args, run.code, options, run.error);
			return {
				content: [{ type: "text", text: output.text }],
				details: {
					action: call.action,
					args: run.args,
					stderr: output.truncated && run.stderr ? `Full diagnostics: ${output.truncated.path}` : run.stderr,
					...(output.truncated ? { truncated: output.truncated } : {}),
				},
			};
		},
		renderCall(args, theme, { expanded, lastComponent }) {
			const text = renderToolCall(command, args, theme, expanded);
			return expanded ? renderText(text, lastComponent) : new TruncatedText(text);
		},
		renderResult(result, { expanded, isPartial }, theme, { isError, lastComponent }) {
			const text = isPartial
				? ""
				: renderToolResult(result, theme, {
						expanded,
						isError,
						git,
						summary: (value) => resultSummary(action, value),
					});
			return renderText(expanded && text ? `\n${text}` : text, lastComponent);
		},
	});
}

// Registers one Pi tool per action of the local TypeScript binding.
export default function (pi: ExtensionAPI, dependencies: Dependencies = {}): void {
	const binding = dependencies.subspaceToolBinding ?? { ACTION_NAMES, runAction };
	for (const action of ACTION_NAMES) registerAction(pi, action, binding);
}
