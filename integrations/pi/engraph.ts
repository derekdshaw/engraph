/**
 * engraph bridge for Pi: feeds Pi's tool and session events to the same
 * `engraph hook …` commands that Claude Code uses.
 *
 * scripts/install.sh and scripts/install.ps1 copy this file to
 * ~/.pi/agent/extensions/engraph.ts and overwrite it on upgrade: edit it in the
 * engraph repo (integrations/pi/engraph.ts), not in place.
 *
 *   tool_call   bash  -> hook pre-bash       redirect or rewrite the command
 *   tool_result read  -> hook post-read      append the file's indexed symbols
 *   tool_result bash  -> hook post-bash      count output tokens (detached)
 *   before_agent_start -> hook session-start inject the project brief once
 *   session_shutdown   -> hook session-end   ingest the conversation
 *
 * Every hook fails open: if `engraph` is missing, slow or broken, Pi behaves as
 * if this extension were not installed.
 *
 * With pi-claude-bridge, Claude Code runs the session hooks of
 * ~/.claude/settings.json itself, so the two session hooks stand down. The tool
 * hooks do not: Pi executes the tools, and Claude Code only sees them as
 * `mcp__custom-tools__bash`, which its `Bash` / `Read` matchers never match.
 */

import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
	type ExtensionAPI,
	type ExtensionContext,
	getAgentDir,
	isBashToolResult,
	isReadToolResult,
	isToolCallEventType,
	type SessionEntry,
	type ToolResultEvent,
} from "@earendil-works/pi-coding-agent";

// Looked up on PATH on purpose: pre-bash rewrites to a bare `engraph run …`, so
// if this lookup fails the rewritten command would fail too. Windows finds
// engraph.exe by this name as well.
const ENGRAPH = "engraph";
const BRIEF_TYPE = "engraph-brief";
const BRIDGE_PROVIDER = "claude-bridge";

const TOOL_HOOK_TIMEOUT_MS = 3_000;
// session-start also catches up on missed Claude Code transcripts.
const SESSION_START_TIMEOUT_MS = 10_000;
// Below the 5 s that Pi allows for shutdown once its terminal is gone.
const SESSION_END_TIMEOUT_MS = 4_000;

type ReadToolResultEvent = Extract<ToolResultEvent, { toolName: "read" }>;
type HookName = "pre-bash" | "post-read" | "post-bash" | "session-start" | "session-end";

/** Everything the hooks print is nested under `hookSpecificOutput`. */
interface HookOutput {
	permissionDecision?: "allow" | "deny";
	permissionDecisionReason?: string;
	updatedInput?: { command?: string };
	additionalContext?: string;
}

// --- Running hooks ---

/** engraph prefers CLAUDE_SESSION_ID over the payload's id; drop one inherited from a parent. */
function hookEnv(): NodeJS.ProcessEnv {
	const env = { ...process.env };
	delete env.CLAUDE_SESSION_ID;
	return env;
}

/**
 * Options for every spawn. `cwd` is the home directory because Windows searches
 * the working directory before PATH, and a repo must not supply its own
 * engraph.exe; the hooks take the session's directory from the payload.
 * `windowsHide` keeps console windows from flashing up.
 */
function spawnOptions() {
	return { cwd: homedir(), env: hookEnv(), windowsHide: true };
}

function parseHookOutput(stdout: string): HookOutput | undefined {
	if (!stdout.trim()) return undefined;
	try {
		const parsed = JSON.parse(stdout) as { hookSpecificOutput?: HookOutput } | null;
		return parsed?.hookSpecificOutput;
	} catch {
		return undefined;
	}
}

function runHookSync(name: HookName, payload: object, timeout: number): HookOutput | undefined {
	const result = spawnSync(ENGRAPH, ["hook", name], {
		input: JSON.stringify(payload),
		...spawnOptions(),
		encoding: "utf8",
		stdio: ["pipe", "pipe", "ignore"],
		timeout,
	});
	return !result.error && result.status === 0 ? parseHookOutput(result.stdout) : undefined;
}

function runHook(name: HookName, payload: object, timeout: number): Promise<HookOutput | undefined> {
	return new Promise((done) => {
		const child = spawn(ENGRAPH, ["hook", name], {
			...spawnOptions(),
			stdio: ["pipe", "pipe", "ignore"],
			timeout,
		});
		let stdout = "";
		child.stdout.setEncoding("utf8").on("data", (chunk: string) => {
			stdout += chunk;
		});
		child.on("error", () => done(undefined));
		child.on("close", (code) => done(code === 0 ? parseHookOutput(stdout) : undefined));
		child.stdin.on("error", () => {}); // EPIPE when the child dies early
		child.stdin.end(JSON.stringify(payload));
	});
}

function runHookDetached(name: HookName, payload: object): void {
	const child = spawn(ENGRAPH, ["hook", name], {
		...spawnOptions(),
		detached: true,
		stdio: ["pipe", "ignore", "ignore"],
	});
	child.on("error", () => {});
	child.stdin.on("error", () => {});
	child.stdin.end(JSON.stringify(payload));
	child.unref();
}

// --- Payloads ---

function basePayload(ctx: ExtensionContext, event: string) {
	return { session_id: ctx.sessionManager.getSessionId(), cwd: ctx.cwd, hook_event_name: event };
}

function textOf(content: readonly { type: string; text?: string }[]): string {
	return content.flatMap((block) => (block.type === "text" && block.text ? [block.text] : [])).join("\n");
}

/**
 * engraph looks files up by absolute path. Pi also accepts relative, `~` and file:
 * paths and, on Windows, the drive paths of Git Bash (`/c/x`), Cygwin and WSL.
 */
function absolutePath(path: string, cwd: string): string {
	if (path.startsWith("file://")) return fileURLToPath(path);
	if (path === "~" || /^~[/\\]/.test(path)) return join(homedir(), path.slice(1));
	if (process.platform === "win32") {
		const drive = /^\/(?:mnt\/|cygdrive\/)?([a-z])(?:\/(.*))?$/i.exec(path);
		if (drive) return resolve(`${drive[1]}:/`, drive[2] ?? "");
	}
	return resolve(cwd, path);
}

/** Pi's own "continue with offset=N" footer, which is not part of the file. */
const READ_FOOTER = /\n\n\[(?:Showing lines \d+-\d+ of \d+|\d+ more lines in file\.)[^\n]*\]$/;

function readPayload(event: ReadToolResultEvent, ctx: ExtensionContext) {
	const { path, offset } = event.input as { path: string; offset?: number };
	const filePath = absolutePath(path, ctx.cwd);
	const base = { ...basePayload(ctx, "PostToolUse"), tool_name: "Read", tool_input: { file_path: filePath } };
	if (event.content.some((block) => block.type === "image")) {
		return { ...base, tool_response: { type: "image" } };
	}
	const content = textOf(event.content).replace(READ_FOOTER, "");
	const numLines = event.details?.truncation?.outputLines ?? content.split("\n").length;
	return {
		...base,
		tool_response: { type: "text", file: { filePath, content, startLine: Math.max(1, offset ?? 1), numLines } },
	};
}

// --- Is Claude Code already running the session hooks? ---

function readJson(path: string): any {
	try {
		// Windows PowerShell writes UTF-8 with a byte order mark, which JSON.parse rejects.
		return JSON.parse(readFileSync(path, "utf8").replace(/^\uFEFF/, ""));
	} catch {
		return undefined;
	}
}

/** Whether Claude Code runs `engraph hook <name>` itself inside bridge turns. */
function claudeRunsHook(event: "SessionStart" | "SessionEnd", name: HookName): boolean {
	const bridge = readJson(join(getAgentDir(), "claude-bridge.json"))?.provider;
	if (bridge?.userSettings === false || bridge?.disableAllHooks === true) return false;
	const settings = readJson(join(process.env.CLAUDE_CONFIG_DIR || join(homedir(), ".claude"), "settings.json"));
	if (!settings || settings.disableAllHooks === true) return false;
	const commands = JSON.stringify(settings.hooks?.[event] ?? []);
	return commands.includes("engraph") && commands.includes(`hook ${name}`);
}

function isBridge(provider: string | undefined): boolean {
	return provider?.startsWith(BRIDGE_PROVIDER) ?? false;
}

// --- Session transcript ---

/**
 * `session-end` ingests Claude Code or Codex transcripts and skips every line of
 * Pi's own format, so write the conversation as Claude Code lines.
 */
function claudeTranscriptLine(entry: SessionEntry, sessionId: string, cwd: string): string | undefined {
	const line = (role: "user" | "assistant", content: unknown, extra: object = {}) =>
		JSON.stringify({
			type: role,
			sessionId,
			uuid: `${sessionId}:${entry.id}`, // entry ids are unique only within a session
			timestamp: entry.timestamp,
			cwd,
			message: { role, content },
			...extra,
		});

	if (entry.type === "compaction") return line("user", entry.summary, { isCompactSummary: true });
	if (entry.type !== "message") return undefined;
	const { message } = entry;
	if (message.role === "user") {
		const text = typeof message.content === "string" ? message.content : textOf(message.content);
		return text ? line("user", text) : undefined;
	}
	if (message.role === "assistant") {
		const blocks = message.content.flatMap((block): object[] => {
			if (block.type === "text" && block.text) return [{ type: "text", text: block.text }];
			if (block.type === "thinking" && block.thinking) return [{ type: "thinking", thinking: block.thinking }];
			return [];
		});
		return blocks.length > 0 ? line("assistant", blocks) : undefined;
	}
	return undefined;
}

function ingestSession(ctx: ExtensionContext): void {
	// A session the user chose not to save should not end up in engraph either.
	if (!ctx.sessionManager.getSessionFile()) return;

	let entries = ctx.sessionManager.getEntries();
	if (claudeRunsHook("SessionEnd", "session-end")) {
		// The bridge copies the whole history into its Claude Code transcript, which
		// Claude Code's SessionEnd ingests. Only what came after it is left to do.
		const lastBridged = entries.findLastIndex(
			(entry) => entry.type === "message" && entry.message.role === "assistant" && isBridge(entry.message.provider),
		);
		entries = entries.slice(lastBridged + 1);
	}

	const sessionId = ctx.sessionManager.getSessionId();
	const lines = entries.flatMap((entry) => claudeTranscriptLine(entry, sessionId, ctx.cwd) ?? []);
	const first = entries[0];
	if (!first || lines.length === 0) return;

	// engraph remembers a byte offset per path. Entries are append-only, so naming
	// the file after its first entry keeps those offsets valid when a session resumes.
	const dir = join(getAgentDir(), "engraph");
	const transcript = join(dir, `${sessionId}-${first.id}.jsonl`);
	mkdirSync(dir, { recursive: true, mode: 0o700 });
	try {
		writeFileSync(transcript, `${lines.join("\n")}\n`, { mode: 0o600 });
		runHookSync(
			"session-end",
			{ ...basePayload(ctx, "SessionEnd"), transcript_path: transcript },
			SESSION_END_TIMEOUT_MS,
		);
	} finally {
		rmSync(transcript, { force: true });
	}
}

// --- Extension ---

export default function engraph(pi: ExtensionAPI): void {
	let briefRequested = false;
	let claudeInjectsBrief = false;

	pi.on("session_start", () => {
		briefRequested = false;
		claudeInjectsBrief = claudeRunsHook("SessionStart", "session-start");
	});

	// Compaction can summarize the brief away; the check below re-adds it if so.
	pi.on("session_compact", () => {
		briefRequested = false;
	});

	// Injected here, not in session_start, because the model (and so whether the
	// bridge is in use) can still change until the first prompt.
	pi.on("before_agent_start", async (_event, ctx) => {
		if (briefRequested || (claudeInjectsBrief && isBridge(ctx.model?.provider))) return;
		briefRequested = true;
		try {
			// Already there after /reload or when resuming a session.
			const present = ctx.sessionManager
				.buildContextEntries()
				.some((entry) => entry.type === "custom_message" && entry.customType === BRIEF_TYPE);
			if (present) return;
			// No transcript_path: engraph then catches up on this project's Claude Code sessions.
			const output = await runHook("session-start", basePayload(ctx, "SessionStart"), SESSION_START_TIMEOUT_MS);
			if (!output?.additionalContext) return;
			return { message: { customType: BRIEF_TYPE, content: output.additionalContext, display: false } };
		} catch {
			return;
		}
	});

	// A brief saved under another provider stays in the history. Hide it from the
	// bridge, where Claude Code adds its own.
	pi.on("context", (event, ctx) => {
		if (!claudeInjectsBrief || !isBridge(ctx.model?.provider)) return;
		const messages = event.messages.filter((m) => !(m.role === "custom" && m.customType === BRIEF_TYPE));
		return messages.length < event.messages.length ? { messages } : undefined;
	});

	// Calls with a parentToolCallId come from a script (codemode), not the model. The
	// script parses the raw output, so do not compress, redirect or annotate them.

	pi.on("tool_call", (event, ctx) => {
		if (!isToolCallEventType("bash", event) || event.parentToolCallId) return;
		// Pi blocks a tool whose handler throws, so nothing may escape from here.
		try {
			const output = runHookSync(
				"pre-bash",
				{
					...basePayload(ctx, "PreToolUse"),
					tool_name: "Bash",
					tool_input: { command: event.input.command },
				},
				TOOL_HOOK_TIMEOUT_MS,
			);
			if (output?.permissionDecision === "deny") {
				return { block: true, reason: output.permissionDecisionReason ?? "Blocked by engraph" };
			}
			if (output?.updatedInput?.command) event.input.command = output.updatedInput.command;
		} catch {
			// Fail open: run the command as written.
		}
		return;
	});

	pi.on("tool_result", async (event, ctx) => {
		if (event.parentToolCallId) return;
		try {
			if (isBashToolResult(event)) {
				// Pi merges stdout and stderr, so all of it goes in `stdout`.
				runHookDetached("post-bash", {
					...basePayload(ctx, "PostToolUse"),
					tool_name: "Bash",
					tool_input: { command: event.input.command },
					tool_response: { stdout: textOf(event.content), stderr: "" },
				});
				return;
			}
			if (isReadToolResult(event) && !event.isError) {
				const output = await runHook("post-read", readPayload(event, ctx), TOOL_HOOK_TIMEOUT_MS);
				if (!output?.additionalContext) return;
				return {
					content: [...event.content, { type: "text" as const, text: output.additionalContext }],
					// Pi drops the structured result when only `content` is replaced.
					...(event.structuredContent !== undefined ? { structuredContent: event.structuredContent } : {}),
				};
			}
		} catch {
			// Fail open: leave the result as it is.
		}
		return;
	});

	pi.on("session_shutdown", (event, ctx) => {
		if (event.reason === "reload") return; // the session goes on
		try {
			ingestSession(ctx);
		} catch {
			// Never hold up Pi's exit.
		}
	});
}
