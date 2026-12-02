/**
 * Thin Pi host adapter for Agent Perch (pure Node built-ins + Pi host APIs; zero Bun, zero business logic).
 * Spawns `perch ext-bridge` (Rust stdio NDJSON) which owns boss (11 tools), worker (2 tools),
 * dormant adoption, prompts, widgets, and delivery receipts.
 */
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const ROLE_KEY = Symbol.for("perch.role");
const SIGNAL_KEY = Symbol.for("perch.signal");
const NAME_RE = /^[a-z0-9][a-z0-9-]{0,39}$/;

type RememberedRole = { role: "boss" | "worker"; name: string };
type SignalBox = { got?: string; now?: (sig: string) => void };
type ToolDef = { name: string; label: string; description: string; promptSnippet: string; parameters: Record<string, unknown> };

function listenForSignals(): SignalBox {
	const g = globalThis as Record<symbol, unknown>;
	if (g[SIGNAL_KEY]) return g[SIGNAL_KEY] as SignalBox;
	const box: SignalBox = {};
	g[SIGNAL_KEY] = box;
	const note = (sig: string) => {
		if (box.got) return;
		box.got = sig;
		try { box.now?.(sig); } catch {}
	};
	process.prependListener("SIGTERM", () => note("SIGTERM"));
	process.prependListener("SIGHUP", () => note("SIGHUP"));
	process.on("exit", (code) => { if (code === 129) note("SIGHUP"); });
	return box;
}

function resolvePerchBin(): string {
	if (process.env.PERCH_BIN) return process.env.PERCH_BIN;
	const root = dirname(dirname(fileURLToPath(import.meta.url)));
	for (const p of [join(root, "perch"), join(root, "bin", "perch")]) if (existsSync(p)) return p;
	return "perch";
}

function ownTmuxSession(): string | undefined {
	if (process.env.PERCH_SESSION) return process.env.PERCH_SESSION;
	if (!process.env.TMUX || !process.env.TMUX_PANE) return undefined;
	const r = spawnSync("tmux", ["display-message", "-p", "-t", process.env.TMUX_PANE, "#S"], { encoding: "utf8" });
	return r.status === 0 ? r.stdout.trim() || undefined : undefined;
}

const textOf = (m: any): string =>
	typeof m?.content === "string"
		? m.content
		: Array.isArray(m?.content)
			? m.content.filter((c: any) => c?.type === "text" && typeof c.text === "string").map((c: any) => c.text).join("\n")
			: "";

const imagesOf = (m: any) =>
	Array.isArray(m?.content)
		? m.content.filter((c: any) => c?.type === "image" && typeof c.data === "string" && typeof c.mimeType === "string").map((c: any) => ({ data: c.data, mimeType: c.mimeType }))
		: [];

const summarize = (entries: any[]) =>
	entries.map((e: any) => {
		const m = e?.type === "message" ? e.message : undefined;
		return {
			type: String(e?.type ?? ""),
			timestamp: typeof m?.timestamp === "number" ? m.timestamp : Date.parse(e?.timestamp ?? "") || undefined,
			role: m?.role,
			text: m?.role === "user" ? textOf(m) : undefined,
			costTotal: m?.usage?.cost?.total,
			totalTokens: m?.usage?.totalTokens,
			hasUsage: Boolean(m?.usage),
			stopReason: m?.stopReason,
		};
	});

async function refreshedModelList(ctx: ExtensionContext) {
	try {
		await ctx.modelRegistry.refresh?.({ allowNetwork: false });
		// Provider registration also starts an offline refresh. If it supersedes ours,
		// getAvailable() may still be the old auth snapshot. Read availability directly.
		return modelList(ctx, await ctx.modelRegistry.getAvailableOfType?.("chat"));
	} catch {
		return modelList(ctx);
	}
}

function modelList(ctx?: ExtensionContext, models?: ReturnType<ExtensionContext["modelRegistry"]["getAvailable"]>) {
	try {
		return (models ?? ctx?.modelRegistry.getAvailable() ?? []).map((m: any) => ({
			id: `${m.provider}/${m.id}`,
			provider: m.provider,
			name: m.name ?? m.id,
			reasoning: Boolean(m.reasoning),
			thinking: m.reasoning ? ["off", "minimal", "low", "medium", "high", "xhigh", "max"].filter((l) => l === "off" || m.thinkingLevelMap?.[l] !== null) : ["off"],
			contextWindow: m.contextWindow,
		}));
	} catch {
		return [];
	}
}

const entryTs = (e: any): number => (typeof e?.message?.timestamp === "number" ? e.message.timestamp : Date.parse(e?.timestamp ?? "") || 0);
const sessionUserTexts = (ctx?: ExtensionContext, since = 0): { ts: number; text: string }[] =>
	((ctx?.sessionManager.getEntries() ?? []) as any[])
		.filter((e) => e?.type === "message" && e.message?.role === "user" && entryTs(e) >= since)
		.map((e) => ({ ts: entryTs(e), text: textOf(e.message) }));

const ctxUsage = (c: ExtensionContext) => {
	const u = c.getContextUsage?.();
	return u ? { tokens: u.tokens ?? null, contextWindow: u.contextWindow } : undefined;
};

export default function perch(pi: ExtensionAPI): Promise<void> {
	const g = globalThis as Record<symbol, unknown>;
	const envRole = process.env.PERCH_ROLE;
	const envName = process.env.PERCH_NAME;
	const envDormant = process.env.PERCH_DORMANT;
	delete process.env.PERCH_ROLE;
	delete process.env.PERCH_NAME;

	const recalled = g[ROLE_KEY] as RememberedRole | undefined;
	const signals = listenForSignals();
	let ctx: ExtensionContext | undefined;
	let child: ChildProcess | undefined;
	let bridgeAlive = false;
	let doneFlag = false;
	let warmingHooked = false;
	let seq = 0;
	const pending = new Map<string, { resolve: (v: any) => void; reject: (e: Error) => void; timer: ReturnType<typeof setTimeout> }>();
	const registered = new Set<string>();

	const rememberRole = (r: RememberedRole) => { g[ROLE_KEY] = r; };
	const send = (msg: Record<string, unknown>) => {
		if (!child?.stdin || child.stdin.destroyed || !bridgeAlive) return false;
		try { child.stdin.write(`${JSON.stringify(msg)}\n`); return true; } catch { return false; }
	};
	const rpc = <T = any>(msg: Record<string, unknown>, timeoutMs = 30_000): Promise<T> => {
		const id = `r${++seq}`;
		return new Promise<T>((resolve, reject) => {
			if (!send({ ...msg, id })) return reject(new Error("perch bridge is not running"));
			const timer = setTimeout(() => { pending.delete(id); reject(new Error("perch bridge RPC timed out")); }, timeoutMs);
			timer.unref?.();
			pending.set(id, { resolve, reject, timer });
		});
	};

	const hookWorkerWarming = () => {
		if (warmingHooked) return;
		warmingHooked = true;
		pi.on("cache_warming_decision", async () => {
			if (bridgeAlive) {
				try {
					const reply = await rpc<{ done?: boolean }>({ type: "cache_warming_query" }, 1000);
					if (typeof reply?.done === "boolean") doneFlag = reply.done;
				} catch {}
			}
			return doneFlag ? { action: "stop" as const } : undefined;
		});
	};

	const registerTools = (tools: ToolDef[]) => {
		for (const def of tools) {
			if (registered.has(def.name)) continue;
			registered.add(def.name);
			pi.registerTool({
				name: def.name,
				label: def.label,
				description: def.description,
				promptSnippet: def.promptSnippet,
				parameters: def.parameters as any,
				async execute(_id, params, _sig, _upd, toolCtx) {
					ctx = toolCtx ?? ctx;
					const avail = def.name === "spawn" ? modelList(ctx) : undefined;
					const res = await rpc<{ ok: boolean; text?: string; error?: string }>({ type: "tool_call", name: def.name, params, availableModels: avail }, 120_000);
					if (!res.ok) throw new Error(res.error || `${def.name} failed`);
					return { content: [{ type: "text" as const, text: res.text ?? "" }], details: undefined };
				},
			});
		}
	};

	const immediate: RememberedRole | undefined =
		envRole === "boss" ? { role: "boss", name: "boss" }
		: envRole === "worker" && envName && NAME_RE.test(envName) && envName !== "boss" ? { role: "worker", name: envName }
		: !envRole ? recalled : undefined;
	let role: "boss" | "worker" | undefined = immediate?.role;
	if (immediate?.role === "boss") {
		process.env.PI_CACHE_RETENTION = "long";
		rememberRole(immediate);
	} else if (immediate?.role === "worker") {
		rememberRole(immediate);
		hookWorkerWarming();
	}

	let resolveReady: () => void = () => {};
	const readyPromise = new Promise<void>((res) => { resolveReady = res; });
	const readyTimeout = setTimeout(() => resolveReady(), 3000);
	readyTimeout.unref?.();

	// Delivery order (25 Nov). pi starts a run only after a prompt's async preflight, so two prompts
	// sent to an idle pi both start one: the second throws "Agent is already processing a prompt"
	// (lost), and its failed start emits agent_settled mid-run and leaves pi reading idle while busy.
	// So while idle one message starts a run and the rest wait for agent_start, then steer; while pi
	// reads idle but the low-level agent still runs, messages wait for the real settle, and that
	// stray settle (no agent_end since agent_start) is not passed on.
	let agentRunning = false;
	let starting: ReturnType<typeof setTimeout> | undefined;
	const waiting: any[] = [];
	const deliver = (cmd: any) => {
		const idle = ctx?.isIdle() ?? true;
		if (starting || (idle && agentRunning)) return void waiting.push(cmd);
		const imgs = Array.isArray(cmd.images) ? cmd.images : [];
		const content = imgs.length
			? [{ type: "text" as const, text: String(cmd.text ?? "") }, ...imgs.map((i: any) => ({ type: "image" as const, data: i.data, mimeType: i.mimeType }))]
			: String(cmd.text ?? "");
		if (idle) starting = setTimeout(flush, 15_000); // an input handler may take it without a run
		pi.sendUserMessage(content, { deliverAs: "steer" });
	};
	const flush = () => {
		clearTimeout(starting);
		starting = undefined;
		for (const cmd of waiting.splice(0)) deliver(cmd);
	};

	const handleCommand = async (cmd: any) => {
		switch (cmd?.type) {
			case "ready":
				if (cmd.mode === "boss" || cmd.mode === "worker") role = cmd.mode;
				if (cmd.cacheRetention) process.env.PI_CACHE_RETENTION = cmd.cacheRetention;
				if (cmd.rememberRole) rememberRole(cmd.rememberRole);
				if (typeof cmd.doneFlag === "boolean") doneFlag = cmd.doneFlag;
				if (cmd.mode === "worker") hookWorkerWarming();
				if (Array.isArray(cmd.tools)) registerTools(cmd.tools);
				clearTimeout(readyTimeout);
				resolveReady();
				break;
			case "beforeAgentStartReply":
			case "toolResult":
			case "cacheWarmingReply": {
				const entry = pending.get(cmd.id);
				if (entry) { clearTimeout(entry.timer); pending.delete(cmd.id); entry.resolve(cmd); }
				break;
			}
			case "doneFlag":
				if (typeof cmd.done === "boolean") doneFlag = cmd.done;
				break;
			case "deliver":
				deliver(cmd);
				break;
			case "abort": ctx?.abort(); break;
			case "shutdown": ctx?.shutdown(); break;
			case "setModel": {
				const model = ctx?.modelRegistry.find(cmd.provider, cmd.id);
				if (model && (ctx?.model?.provider !== model.provider || ctx?.model?.id !== model.id)) {
					if (!(await pi.setModel(model))) ctx?.ui.notify(`perch: no credentials for ${cmd.provider}/${cmd.id}`, "warning");
				}
				break;
			}
			case "setThinking":
				if (cmd.level && pi.getThinkingLevel() !== cmd.level) pi.setThinkingLevel(cmd.level);
				break;
			case "setStatus":
				try { ctx?.ui.setStatus(cmd.key, cmd.text ?? undefined); } catch {}
				break;
			case "setWidget":
				if (ctx?.hasUI) {
					const th = ctx.ui.theme;
					const lines = (cmd.lines ?? []).map((l: any) => (l.segments ?? []).map((s: any) => th.fg(s.fg, s.text)).join(""));
					try { ctx.ui.setWidget(cmd.key, lines); } catch {}
				}
				break;
			case "notify":
				try { ctx?.ui.notify(cmd.text, cmd.level || "info"); } catch {}
				break;
			case "unrestoreEditor":
				if (ctx?.hasUI && cmd.text) {
					try {
						const ed = ctx.ui.getEditorText();
						if (ed.includes(cmd.text)) ctx.ui.setEditorText(ed.replace(cmd.text, "").replace(/\n{3,}/g, "\n\n").trim());
					} catch {}
				}
				break;
			case "adoptAsWorker":
				role = "worker";
				rememberRole({ role: "worker", name: cmd.name });
				doneFlag = Boolean(cmd.doneFlag);
				hookWorkerWarming();
				if (Array.isArray(cmd.tools)) registerTools(cmd.tools);
				break;
			case "refreshModels":
				if (ctx) send({ type: "models_update", availableModels: await refreshedModelList(ctx) });
				break;
			case "queryState":
				send({
					type: "state_report",
					isIdle: ctx ? ctx.isIdle() : true,
					hasPending: ctx ? ctx.hasPendingMessages() : false,
					cwd: ctx?.cwd,
					model: ctx?.model ? `${ctx.model.provider}/${ctx.model.id}` : undefined,
					thinking: pi.getThinkingLevel?.(),
					sessionFile: ctx?.sessionManager.getSessionFile(),
					sessionName: pi.getSessionName?.(),
					columns: process.stdout.columns || 100,
					sessionTexts: typeof cmd.since === "number" ? sessionUserTexts(ctx, cmd.since) : undefined,
				});
				break;
		}
	};

	try {
		child = spawn(resolvePerchBin(), ["ext-bridge"], { stdio: ["pipe", "pipe", "ignore"] });
		bridgeAlive = true;
		child.unref?.();
		createInterface({ input: child.stdout! }).on("line", (line) => {
			if (!line.trim()) return;
			try { void handleCommand(JSON.parse(line)); } catch {}
		});
		const onEnd = () => {
			bridgeAlive = false;
			clearTimeout(readyTimeout);
			resolveReady();
			for (const [id, entry] of pending) { clearTimeout(entry.timer); entry.reject(new Error("perch bridge exited")); pending.delete(id); }
		};
		child.on("error", onEnd);
		child.on("exit", onEnd);
	} catch {
		bridgeAlive = false;
		clearTimeout(readyTimeout);
		resolveReady();
	}

	signals.now = (sig) => { send({ type: "signal", signal: sig }); };
	send({
		type: "init", pid: process.pid, ppid: process.ppid, uptimeMs: Math.round(process.uptime() * 1000),
		envRole, envName, envDormant, recalledRole: recalled, tmuxSession: ownTmuxSession(), columns: process.stdout.columns || 100,
	});

	pi.on("session_start", async (_e, c) => {
		ctx = c;
		const availableModels = role === "boss" ? await refreshedModelList(c) : modelList(c);
		send({
			type: "session_start", cwd: c.cwd, sessionFile: c.sessionManager.getSessionFile(), sessionName: pi.getSessionName?.(),
			model: c.model ? `${c.model.provider}/${c.model.id}` : undefined, thinking: pi.getThinkingLevel?.(),
			hasUi: c.hasUI, mode: (c as any).mode, contextUsage: ctxUsage(c),
			entries: summarize(c.sessionManager.getEntries() as any[]), branch: summarize(c.sessionManager.getBranch() as any[]),
			availableModels, columns: process.stdout.columns || 100,
		});
	});
	pi.on("session_shutdown", async (e) => {
		ctx = undefined;
		await new Promise((r) => setImmediate(r));
		send({ type: "session_shutdown", reason: (e as any)?.reason, signal: signals.got });
		try { child?.stdin?.end(); } catch {}
	});
	pi.on("before_agent_start", async (e, c) => {
		ctx = c;
		if (!bridgeAlive) return;
		try {
			const reply = await rpc<{ systemPromptSection?: string; workersSection?: string }>({
				type: "before_agent_start", cwd: c.cwd, model: c.model ? `${c.model.provider}/${c.model.id}` : undefined,
				thinking: pi.getThinkingLevel?.(), isIdle: c.isIdle(), hasPending: c.hasPendingMessages(),
			}, 5000);
			const sections = (e as any).systemPromptOptions?.sections;
			// Two sections: pi re-sends a section whole whenever its text changes, so the live worker
			// list (perch_workers) is kept apart from the static instructions (perch).
			if (reply?.systemPromptSection && sections) sections.perch = reply.systemPromptSection;
			if (reply?.workersSection && sections) sections.perch_workers = reply.workersSection;
		} catch {}
	});
	pi.on("agent_start", (_e, c) => {
		ctx = c;
		agentRunning = true;
		flush();
		send({ type: "agent_start", cwd: c.cwd, isIdle: c.isIdle(), hasPending: c.hasPendingMessages() });
	});
	pi.on("agent_end", () => { agentRunning = false; });
	pi.on("agent_settled", (e, c) => {
		ctx = c;
		if (agentRunning) return; // the stray settle of a refused prompt: the run goes on
		flush();
		send({ type: "agent_settled", aborted: Boolean(e.aborted), isIdle: c.isIdle(), hasPending: c.hasPendingMessages(), sessionTexts: sessionUserTexts(c) });
	});
	pi.on("tool_execution_start", (e) => {
		let command: string | undefined;
		if (typeof e.args?.command === "string") command = e.args.command;
		else if (e.args && typeof e.args === "object") {
			try { command = JSON.stringify(e.args).slice(0, 200); } catch {}
		}
		send({ type: "tool_execution_start", toolCallId: e.toolCallId, toolName: e.toolName, command, parentToolCallId: e.parentToolCallId });
	});
	pi.on("tool_execution_end", (e) => { send({ type: "tool_execution_end", toolCallId: e.toolCallId }); });
	pi.on("message_end", (e, c) => {
		ctx = c;
		const m: any = e.message;
		if (!m) return;
		send({
			type: "message_end", role: String(m.role ?? ""), text: textOf(m), images: imagesOf(m),
			stopReason: m.stopReason, errorMessage: m.errorMessage,
			costTotal: m.usage?.cost?.total ?? 0, totalTokens: m.usage?.totalTokens ?? 0,
			contextUsage: ctxUsage(c), branch: summarize(c.sessionManager.getBranch() as any[]),
		});
	});
	pi.on("session_compact", (_e, c) => { ctx = c; send({ type: "session_compact", contextUsage: ctxUsage(c), branch: summarize(c.sessionManager.getBranch() as any[]) }); });
	pi.on("model_select", (e) => { send({ type: "model_select", model: `${e.model.provider}/${e.model.id}` }); });
	pi.on("thinking_level_select", (e) => { send({ type: "thinking_level_select", level: e.level }); });

	return readyPromise;
}
