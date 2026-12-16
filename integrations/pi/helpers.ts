import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { formatSize } from "@earendil-works/pi-coding-agent";
import type { Theme, ThemeColor } from "@earendil-works/pi-coding-agent";
import { replaceControlCharacters, stripTerminalSequences, Text, truncateToWidth } from "@earendil-works/pi-tui";
import type { Component } from "@earendil-works/pi-tui";

type Content = { type: string; text?: string };

type ToolResult = { content: readonly Content[] };

export type ResultTruncation = {
	by: "lines" | "bytes";
	totalLines: number;
	totalBytes: number;
	maxLines: number;
	maxBytes: number;
	path: string;
};

function record(value: unknown): Record<string, unknown> | undefined {
	return typeof value === "object" && value !== null && !Array.isArray(value)
		? (value as Record<string, unknown>)
		: undefined;
}

function json(value: unknown): string {
	return JSON.stringify(value) ?? "null";
}

function logicalLines(value: unknown): number {
	if (typeof value === "string")
		return value.length === 0 ? 0 : value.split("\n").length - Number(value.endsWith("\n"));
	if (Array.isArray(value)) return value.reduce<number>((total, item) => total + logicalLines(item), 0);
	const fields = record(value);
	if (fields) return Object.values(fields).reduce<number>((total, item) => total + logicalLines(item), 0);
	return 0;
}

/** Saves a complete tool result when it exceeds Pi's context limits. */
export function limitJson(
	value: unknown,
	options: { directory?: string; prefix?: string; fileName?: string; maxLines: number; maxBytes: number },
): { text: string; truncated?: ResultTruncation } {
	const text = json(value);
	const totalLines = logicalLines(value);
	const totalBytes = Buffer.byteLength(text, "utf8");
	if (totalLines <= options.maxLines && totalBytes <= options.maxBytes) return { text };
	const directory = mkdtempSync(join(options.directory ?? tmpdir(), options.prefix ?? "subspace-result-"));
	const path = join(directory, options.fileName ?? "result.json");
	writeFileSync(path, text, { encoding: "utf8", mode: 0o600 });
	return {
		text,
		truncated: {
			by: totalBytes > options.maxBytes ? "bytes" : "lines",
			totalLines,
			totalBytes,
			maxLines: options.maxLines,
			maxBytes: options.maxBytes,
			path,
		},
	};
}

export function renderText(text: string, previous: Component | undefined): Text {
	const component = previous instanceof Text ? previous : new Text("", 0, 0);
	component.setText(text);
	return component;
}

function displayLines(text: string): string[] {
	return stripTerminalSequences(text)
		.split(/\r?\n/)
		.map((line) => replaceControlCharacters(line.replaceAll("\t", "   ")));
}

function styledLines(text: string, theme: Theme, color: ThemeColor): string {
	return displayLines(text)
		.map((line) => theme.fg(color, line))
		.join("\n");
}

function inlineValue(value: unknown): string {
	const text = typeof value === "string" && /^[\w./@:+-]+$/.test(value) ? value : json(value);
	return truncateToWidth(replaceControlCharacters(stripTerminalSequences(text)), 40);
}

/** Renders a compact command header or the full input when expanded. */
export function renderToolCall(
	command: string,
	call: Record<string, unknown>,
	theme: Theme,
	expanded: boolean,
): string {
	const title = theme.fg("toolTitle", theme.bold(command));
	if (expanded) {
		return Object.keys(call).length === 0
			? title
			: `${title}\n${styledLines(JSON.stringify(call, null, 2), theme, "toolOutput")}`;
	}
	const { from, to } = call;
	const range = typeof from === "string" && typeof to === "string";
	const fields = range
		? [`${theme.fg("accent", inlineValue(from))} ${theme.fg("muted", "->")} ${theme.fg("accent", inlineValue(to))}`]
		: [];
	for (const [key, value] of Object.entries(call)) {
		if (value === undefined || value === false || (range && (key === "from" || key === "to"))) continue;
		const label = inlineValue(key);
		fields.push(
			value === true
				? theme.fg("muted", label)
				: `${theme.fg("muted", `${label}=`)}${theme.fg("accent", inlineValue(value))}`,
		);
	}
	return fields.length === 0 ? title : `${title}  ${fields.join("  ")}`;
}

function gitOutput(stdout: string, theme: Theme): string {
	let patch = false;
	let hunk = false;
	return displayLines(stdout.replace(/\r?\n$/, ""))
		.map((line) => {
			if (line.startsWith("diff --git ")) {
				patch = true;
				hunk = false;
				return theme.fg("accent", line);
			}
			if (patch && line.startsWith("@@ ")) {
				hunk = true;
				return theme.fg("muted", line);
			}
			if (hunk && line.startsWith("+")) return theme.fg("success", line);
			if (hunk && line.startsWith("-")) return theme.fg("error", line);
			if (line.startsWith("commit ")) patch = false;
			if (!line.startsWith(" ") && !line.startsWith("\\")) hunk = false;
			return theme.fg("toolOutput", line);
		})
		.join("\n");
}

/** Renders the human view without changing the tool's JSON result. */
export function renderToolResult(
	result: ToolResult,
	theme: Theme,
	options: { expanded: boolean; isError: boolean; git: boolean; summary: (value: unknown) => string },
): string {
	const text = result.content
		.filter((part) => part.type === "text")
		.map((part) => part.text ?? "")
		.join("\n");
	let value: unknown;
	try {
		value = JSON.parse(text);
	} catch {
		value = text;
	}
	const envelope = record(value);
	const failed = options.isError || envelope?.ok === false;
	const truncated = record(envelope?.truncated);
	if (typeof truncated?.path === "string" && typeof truncated.totalBytes === "number") {
		const heading = failed ? "Subspace failed. Full result saved" : "Full result saved";
		return [
			theme.fg(
				failed ? "error" : "warning",
				`${heading} (${truncated.totalLines} lines, ${formatSize(truncated.totalBytes)})`,
			),
			styledLines(truncated.path, theme, "accent"),
		].join("\n");
	}
	const payload = envelope && "result" in envelope ? envelope.result : value;
	const diagnostics = typeof envelope?.diagnostics === "string" ? envelope.diagnostics.trimEnd() : "";
	if (options.expanded) {
		const stdout = options.git && !failed ? record(payload)?.stdout : undefined;
		if (typeof stdout === "string") {
			const output = stdout.trim().length === 0 ? theme.fg("muted", "No Git output") : gitOutput(stdout, theme);
			return diagnostics
				? `${output}\n\n${theme.fg("warning", "Diagnostics")}\n${styledLines(diagnostics, theme, "toolOutput")}`
				: output;
		}
		const formatted = typeof value === "string" ? value : JSON.stringify(value, null, 2);
		return styledLines(formatted, theme, failed ? "error" : "toolOutput");
	}
	const error = record(envelope?.error);
	const summary = failed
		? typeof error?.message === "string"
			? error.message
			: typeof value === "string"
				? value
				: "Subspace failed"
		: options.summary(payload);
	const line = displayLines(summary).join(" ");
	return (
		theme.fg(failed ? "error" : "toolOutput", line) +
		(diagnostics ? theme.fg("muted", "  (diagnostics available)") : "")
	);
}
