import { randomUUID } from "node:crypto";
import { watch, type FSWatcher } from "node:fs";
import { access, mkdir, readFile, readdir, realpath, rename, unlink, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Box, Text } from "@earendil-works/pi-tui";
import { Type } from "typebox";

const REPORT_TYPE = "shirei-command-report";

interface ShireiReportData {
	title: string;
	lines: string[];
	success: boolean;
}

interface ShireiHandoff {
	target: string;
	repository: string;
	branch: string;
	prompt: string;
	createdAt: number;
}

interface PendingStackRebase {
	repository: string;
	branch: string;
	attempts: number;
	maxAttempts: number;
	previousModel?: unknown;
	modelLabel?: string;
	currentWorktree?: string;
	currentBranch?: string;
	currentBase?: string;
	currentFiles?: string[];
}

const HANDOFF_POLL_INTERVAL_MS = 100;
const EXISTING_PI_WAIT_MS = 1_000;
const NEW_PI_WAIT_MS = 5_000;
const SYNC_INSTALL_TIMEOUT_MS = 1_200_000;

async function waitForRemoval(path: string, timeoutMs: number, signal?: AbortSignal) {
	const deadline = Date.now() + timeoutMs;
	while (Date.now() < deadline) {
		signal?.throwIfAborted();
		try {
			await access(path);
		} catch (error) {
			if (typeof error === "object" && error !== null && "code" in error && error.code === "ENOENT") {
				return true;
			}
			throw error;
		}
		await new Promise((done) => setTimeout(done, HANDOFF_POLL_INTERVAL_MS));
	}
	return false;
}

const DEFAULT_REBASE_MODEL_ORDER = (process.env.SHIREI_REBASE_MODEL_ORDER ?? "")
	.split(",")
	.map((value) => value.trim())
	.filter(Boolean);

function parseConflictHeader(output: string) {
	const line = output.split("\n").find((value) => value.startsWith("status=conflict "));
	if (!line) return undefined;
	const values = new Map<string, string>();
	for (const part of line.split(/\s+/).slice(1)) {
		const separator = part.indexOf("=");
		if (separator > 0) values.set(part.slice(0, separator), part.slice(separator + 1));
	}
	const branch = values.get("branch");
	const base = values.get("base");
	const worktree = values.get("worktree");
	return branch && base && worktree ? { branch, base, worktree } : undefined;
}

async function conflictSummary(pi: ExtensionAPI, worktree: string) {
	const diff = await pi.exec("git", ["diff", "--name-only", "--diff-filter=U"], { cwd: worktree, timeout: 10_000 });
	const files = diff.stdout
		.split("\n")
		.map((line) => line.trim())
		.filter(Boolean);
	const lines: string[] = [];
	for (const file of files) {
		let text = "";
		try {
			text = await readFile(join(worktree, file), "utf8");
		} catch {
			lines.push(`- ${file}: conflict markers unavailable`);
			continue;
		}
		let start: number | undefined;
		let separator: number | undefined;
		const blocks: string[] = [];
		text.split("\n").forEach((line, index) => {
			const lineNumber = index + 1;
			if (line.startsWith("<<<<<<<")) {
				start = lineNumber;
				separator = undefined;
			} else if (line.startsWith("=======")) {
				separator = lineNumber;
			} else if (line.startsWith(">>>>>>>") && start !== undefined) {
				blocks.push(separator ? `${start}-${lineNumber} (ours ${start + 1}-${separator - 1}, theirs ${separator + 1}-${lineNumber - 1})` : `${start}-${lineNumber}`);
				start = undefined;
				separator = undefined;
			}
		});
		lines.push(`- ${file}${blocks.length ? `: ${blocks.join(", ")}` : ""}`);
	}
	return { files, text: lines.join("\n") || "- conflict files unavailable" };
}

function formatRebasePrompt(branch: string, base: string, worktree: string, conflicts: string) {
	return `Shirei is cascade rebasing branch ${branch} onto ${base} in ${worktree}.
Git stopped with conflicts.

Conflicts:
${conflicts}

Resolve the conflicts by editing files in this worktree only.
Requirements:
1. Preserve intended changes from both sides when possible.
2. Remove all conflict markers.
3. Run focused checks if practical.
4. Stage only the resolved conflict files.
5. Do not continue or abort the rebase; Shirei will run \`shirei stack rebase --continue\` after verification.`;
}

function repositoryInput(value: string | undefined, cwd: string): string {
	if (!value) {
		return cwd;
	}
	if (value === "~") {
		return homedir();
	}
	if (value.startsWith("~/")) {
		return join(homedir(), value.slice(2));
	}
	return isAbsolute(value) ? value : resolve(cwd, value);
}

export default function (pi: ExtensionAPI) {
	let handoffWatcher: FSWatcher | undefined;
	let pendingStackRebase: PendingStackRebase | undefined;

	pi.registerEntryRenderer<ShireiReportData>(REPORT_TYPE, (entry, _options, theme) => {
		const data = entry.data;
		if (!data) {
			return new Text(theme.fg("error", "Shirei report is unavailable"), 0, 0);
		}

		const box = new Box(1, 1, (text) => theme.bg("customMessageBg", text));
		const color = data.success ? "accent" : "error";
		box.addChild(new Text(theme.bold(theme.fg(color, data.title)), 0, 0));
		box.addChild(new Text(data.lines.join("\n"), 0, 0));
		return box;
	});

	pi.on("session_start", async (_event, ctx) => {
		handoffWatcher?.close();
		handoffWatcher = undefined;

		const rootResult = await pi.exec("git", ["-C", ctx.cwd, "rev-parse", "--show-toplevel"], { timeout: 10_000 });
		if (rootResult.code !== 0) return;
		const target = await realpath(rootResult.stdout.trim()).catch(() => resolve(rootResult.stdout.trim()));

		const stateRoot = process.env.SHIREI_STATE_DIR
			? process.env.SHIREI_STATE_DIR
			: process.env.XDG_DATA_HOME
				? join(process.env.XDG_DATA_HOME, "shirei")
				: join(homedir(), ".local", "share", "shirei");
		const directory = join(stateRoot, "handoffs");
		await mkdir(directory, { recursive: true, mode: 0o700 });
		let consuming = false;
		const consume = async () => {
			if (consuming) return;
			consuming = true;
			try {
				const files = (await readdir(directory)).filter((file) => file.endsWith(".json")).sort();
				for (const file of files) {
					const path = join(directory, file);
					let handoff: ShireiHandoff;
					try {
						handoff = JSON.parse(await readFile(path, "utf8")) as ShireiHandoff;
					} catch {
						continue;
					}
					if (
						typeof handoff.target !== "string" ||
						typeof handoff.prompt !== "string" ||
						handoff.prompt.trim().length === 0
					) {
						continue;
					}
					const handoffTarget = await realpath(handoff.target).catch(() => resolve(handoff.target));
					if (handoffTarget !== target) continue;

					const claimed = `${path}.claimed-${process.pid}`;
					try {
						await rename(path, claimed);
					} catch {
						continue;
					}

					try {
						if (ctx.isIdle()) {
							pi.sendUserMessage(handoff.prompt);
						} else {
							pi.sendUserMessage(handoff.prompt, { deliverAs: "followUp" });
						}
						await unlink(claimed);
						ctx.ui.notify(`Received handoff for ${handoff.branch}`, "info");
					} catch (error) {
						await rename(claimed, path).catch(() => undefined);
						console.error("Unable to deliver Shirei handoff:", error);
					}
				}
			} finally {
				consuming = false;
			}
		};

		handoffWatcher = watch(directory, () => void consume());
		await consume();
	});

	pi.on("session_shutdown", async (_event, ctx) => {
		handoffWatcher?.close();
		handoffWatcher = undefined;
		if (pendingStackRebase?.previousModel) {
			try {
				await pi.setModel(pendingStackRebase.previousModel as never);
			} catch {}
		}
		pendingStackRebase = undefined;
		ctx.ui.setStatus("shirei-stack-rebase", undefined);
	});

	const selectRebaseModel = async (ctx: any, order: string[]) => {
		if (order.length === 0 && ctx.model) {
			return {
				model: ctx.model,
				label: `${ctx.model.provider}/${ctx.model.id}`,
			};
		}

		for (const value of order) {
			const [provider, ...rest] = value.split("/");
			const id = rest.join("/");
			if (!provider || !id) continue;
			const model = ctx.modelRegistry.find(provider, id);
			if (!model) continue;
			if (await pi.setModel(model)) return { model, label: value };
		}
		return undefined;
	};

	const finishPendingStackRebase = async (ctx: any, message: string, level: "info" | "warning" | "error") => {
		if (pendingStackRebase?.previousModel) {
			try {
				await pi.setModel(pendingStackRebase.previousModel as never);
			} catch {}
		}
		pendingStackRebase = undefined;
		ctx.ui.setStatus("shirei-stack-rebase", undefined);
		ctx.ui.notify(message, level);
	};

	const handleStackRebaseOutput = async (output: string, ctx: any) => {
		const pending = pendingStackRebase;
		if (!pending) return;
		const conflict = parseConflictHeader(output);
		if (!conflict) {
			await finishPendingStackRebase(ctx, `Completed Shirei stack rebase for ${pending.branch}`, "info");
			return;
		}
		pending.attempts += 1;
		if (pending.attempts > pending.maxAttempts) {
			await finishPendingStackRebase(ctx, `Shirei stack rebase stopped after ${pending.maxAttempts} conflict attempt(s)`, "warning");
			return;
		}
		pending.currentWorktree = conflict.worktree;
		pending.currentBranch = conflict.branch;
		pending.currentBase = conflict.base;
		const summary = await conflictSummary(pi, conflict.worktree);
		pending.currentFiles = summary.files;
		ctx.ui.setStatus("shirei-stack-rebase", `Conflict on ${conflict.branch}; waiting for ${pending.modelLabel ?? "LLM"}`);
		const prompt = formatRebasePrompt(conflict.branch, conflict.base, conflict.worktree, summary.text);
		if (ctx.isIdle()) {
			pi.sendUserMessage(prompt);
		} else {
			pi.sendUserMessage(prompt, { deliverAs: "followUp" });
		}
	};

	const continuePendingStackRebase = async (ctx: any) => {
		const pending = pendingStackRebase;
		if (!pending || !ctx.isIdle()) return;
		const worktree = pending.currentWorktree ?? pending.repository;
		const status = await pi.exec("git", ["diff", "--name-only", "--diff-filter=U"], {
			cwd: worktree,
			timeout: 10_000,
		});
		if (status.stdout.trim().length > 0) {
			await handleStackRebaseOutput(`status=conflict branch=${pending.branch} base=unknown worktree=${worktree}`, ctx);
			return;
		}
		const markerFiles: string[] = [];
		for (const file of pending.currentFiles ?? []) {
			try {
				const text = await readFile(join(worktree, file), "utf8");
				if (text.includes("<<<<<<<") || text.includes("=======") || text.includes(">>>>>>>")) markerFiles.push(file);
			} catch {}
		}
		if (markerFiles.length > 0) {
			pending.attempts += 1;
			if (pending.attempts > pending.maxAttempts) {
				await finishPendingStackRebase(ctx, `Shirei stack rebase stopped after ${pending.maxAttempts} conflict attempt(s)`, "warning");
				return;
			}
			const prompt = formatRebasePrompt(
				pending.currentBranch ?? pending.branch,
				pending.currentBase ?? "unknown",
				worktree,
				markerFiles.map((file) => `- ${file}: conflict markers still present`).join("\n"),
			);
			pi.sendUserMessage(prompt);
			return;
		}
		if (pending.currentFiles?.length) {
			const added = await pi.exec("git", ["add", "--", ...pending.currentFiles], { cwd: worktree, timeout: 10_000 });
			if (added.code !== 0) {
				await finishPendingStackRebase(ctx, added.stderr.trim() || "git add failed for resolved conflict files", "error");
				return;
			}
		}
		ctx.ui.setStatus("shirei-stack-rebase", `Continuing stack rebase for ${pending.branch}…`);
		const result = await pi.exec("shirei", ["stack", "rebase", "--continue"], {
			cwd: pending.repository,
			timeout: 180_000,
		});
		if (result.code !== 0 || result.killed) {
			await finishPendingStackRebase(ctx, result.stderr.trim() || `shirei stack rebase --continue failed with ${result.code}`, "error");
			return;
		}
		await handleStackRebaseOutput(`${result.stdout}\n${result.stderr}`, ctx);
	};

	pi.on("agent_settled", async (_event, ctx) => {
		await continuePendingStackRebase(ctx);
	});

	pi.registerTool({
		name: "shirei_stack_rebase_assist",
		label: "Shirei Stack Rebase Assist",
		// Each call opens a confirmation dialog; parallel calls would show two at once.
		executionMode: "sequential",
		description:
			"Cascade rebase a Shirei stack and use Pi with the first available preferred model to fix conflicts. Requires interactive confirmation.",
		promptSnippet: "Cascade rebase a Shirei stack with LLM conflict repair",
		promptGuidelines: [
			"Use shirei_stack_rebase_assist only when the user explicitly asks for an LLM-assisted cascade rebase.",
			"The tool may trigger model calls and source edits; keep conflict fixes focused and do not continue or abort the rebase manually.",
		],
		parameters: Type.Object({
			repository: Type.Optional(Type.String({ description: "Target repository path; defaults to the current repository" })),
			branch: Type.String({ description: "Leaf branch to cascade rebase through" }),
			onto: Type.Optional(Type.String({ description: "Override the root rebase target" })),
			modelOrder: Type.Optional(
				Type.Array(Type.String(), {
					description:
						"Optional preferred model IDs; defaults to SHIREI_REBASE_MODEL_ORDER or the current model",
				}),
			),
			maxConflictAttempts: Type.Optional(Type.Number({ description: "Retry limit per conflict stop; default 2" })),
		}),
		async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
			if (ctx.mode !== "tui") {
				throw new Error("shirei_stack_rebase_assist requires Pi interactive mode");
			}
			if (pendingStackRebase) {
				throw new Error("A Shirei stack rebase assist is already in progress");
			}
			const requestedRepository = repositoryInput(params.repository, ctx.cwd);
			const rootResult = await pi.exec("git", ["-C", requestedRepository, "rev-parse", "--show-toplevel"], {
				timeout: 10_000,
			});
			if (rootResult.code !== 0) {
				throw new Error(rootResult.stderr.trim() || `${requestedRepository} is not inside a Git repository`);
			}
			const repository = await realpath(rootResult.stdout.trim()).catch(() => resolve(rootResult.stdout.trim()));
			const branch = params.branch.trim();
			if (!branch) throw new Error("A leaf branch is required");
			const branchCheck = await pi.exec("git", ["check-ref-format", "--branch", branch], {
				cwd: repository,
				timeout: 10_000,
			});
			if (branchCheck.code !== 0) {
				throw new Error(branchCheck.stderr.trim() || `Invalid branch name: ${branch}`);
			}
			const args = ["stack", "rebase", "--branch", branch, "--dry-run"];
			if (params.onto?.trim()) args.push("--onto", params.onto.trim());
			const dryRun = await pi.exec("shirei", args, { cwd: repository, timeout: 60_000 });
			if (dryRun.code !== 0 || dryRun.killed) {
				throw new Error(dryRun.stderr.trim() || `shirei stack rebase --dry-run exited with ${dryRun.code}`);
			}
			const confirmed = await ctx.ui.confirm(
				"Run LLM-assisted Shirei stack rebase?",
				`${repository}\nbranch: ${branch}\n\nPlan:\n${dryRun.stdout.trim()}\n\nConflicts will be sent to Pi for repair.`,
			);
			if (!confirmed) {
				return { content: [{ type: "text" as const, text: "Shirei stack rebase assist cancelled." }], details: { cancelled: true } };
			}
			const previousModel = ctx.model;
			const selected = await selectRebaseModel(
				ctx,
				params.modelOrder?.length ? params.modelOrder : DEFAULT_REBASE_MODEL_ORDER,
			);
			if (!selected) {
				throw new Error("No configured or authenticated rebase model is available");
			}
			pendingStackRebase = {
				repository,
				branch,
				attempts: 0,
				maxAttempts: Math.max(1, Math.floor(params.maxConflictAttempts ?? 2)),
				previousModel,
				modelLabel: selected.label,
			};
			ctx.ui.setStatus("shirei-stack-rebase", `Rebasing ${branch} with ${selected.label}…`);
			const runArgs = ["stack", "rebase", "--branch", branch];
			if (params.onto?.trim()) runArgs.push("--onto", params.onto.trim());
			const result = await pi.exec("shirei", runArgs, { cwd: repository, timeout: 180_000 });
			if (result.code !== 0 || result.killed) {
				await finishPendingStackRebase(ctx, result.stderr.trim() || `shirei stack rebase exited with ${result.code}`, "error");
				throw new Error(result.stderr.trim() || `shirei stack rebase exited with ${result.code}`);
			}
			await handleStackRebaseOutput(`${result.stdout}\n${result.stderr}`, ctx);
			return {
				content: [{ type: "text" as const, text: "Started Shirei stack rebase assist." }],
				details: { repository, branch, model: selected.label, pending: Boolean(pendingStackRebase) },
			};
		},
	});

	pi.registerTool({
		name: "shirei_pr_create",
		label: "Shirei PR Create",
		executionMode: "sequential",
		description:
			"Create or reuse a standalone GitHub pull request or GitLab merge request with an agent-authored title and description, preview, and confirmation.",
		promptSnippet: "Author, preview, and confirm a standalone pull request or merge request",
		promptGuidelines: [
			"Before using shirei_pr_create, inspect the branch diff and commits against its review base.",
			"Use shirei_pr_create instead of calling gh pr create or glab mr create directly for standalone reviews.",
			"Follow the pr-description skill: title in the repo's convention (such as `ABC-123: Imperative` with the real ticket); body with a short Why, an API changes section with a usage example in a code block for every changed API surface (internal or external; omit when none), and 1-3 lines of Validation, within 80/200/350 words for small/medium/large changes; no headings on small changes, no transcripts, file tables, commit narration, stack sections, or internal names in public repos. Preview medium and larger bodies in chat first.",
			"Use Shirei stack submission instead when the branch belongs to a tracked Shirei stack.",
			"Without an interactive session (for example in a subagent), shirei_pr_create validates the review and returns it instead of creating it; return that prepared review to your parent and never create it with gh, glab, or git push.",
		],
		parameters: Type.Object({
			repository: Type.Optional(
				Type.String({ description: "Target repository path; defaults to the current repository" }),
			),
			base: Type.Optional(Type.String({ description: "Target branch; defaults to the remote's HEAD branch" })),
			title: Type.String({ description: "Title in the repository's convention (see recent merged titles), at most 72 characters, imperative" }),
			body: Type.String({
				description:
					"Reviewer-facing description: why, a usage example for every changed API surface, and how it was validated. Shirei adds the stack links; never include your own.",
			}),
			draft: Type.Optional(Type.Boolean({ description: "Create as a draft only when the user asks, or for red-test PRs, experiments, or work blocked on an unmerged dependency" })),
		}),
		async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
			const requestedRepository = repositoryInput(params.repository, ctx.cwd);
			const rootResult = await pi.exec("git", ["-C", requestedRepository, "rev-parse", "--show-toplevel"], {
				timeout: 10_000,
			});
			if (rootResult.code !== 0) {
				throw new Error(rootResult.stderr.trim() || `${requestedRepository} is not inside a Git repository`);
			}
			const repository = await realpath(rootResult.stdout.trim()).catch(() => resolve(rootResult.stdout.trim()));
			const title = params.title.trim();
			const body = params.body.trim();
			if (!title || !body) {
				throw new Error("shirei_pr_create requires a non-empty agent-authored title and body");
			}
			const args = ["pr", "create", "--title", title, "--body", body];
			if (params.base !== undefined) {
				args.push("--base", params.base);
			}
			const draftArgs = params.draft === true ? ["--draft"] : [];

			const preview = await pi.exec("shirei", [...args, ...draftArgs, "--dry-run"], {
				cwd: repository,
				timeout: 60_000,
			});
			if (preview.code !== 0 || preview.killed) {
				throw new Error(preview.stderr.trim() || `shirei pr create --dry-run exited with ${preview.code}`);
			}
			const previewText = preview.stdout.trim();
			const plan = new Map<string, string>();
			for (const line of previewText.split("\n")) {
				const separator = line.indexOf("=");
				if (separator > 0) {
					plan.set(line.slice(0, separator), line.slice(separator + 1));
				}
			}
			const branch = plan.get("branch");
			const head = plan.get("head");
			const base = plan.get("base");
			const remote = plan.get("remote");
			const remoteTarget = plan.get("remote_target");
			if (!branch || !head || !base || !remote || !remoteTarget) {
				throw new Error("shirei pr create --dry-run returned an incomplete review plan");
			}

			// Subagents have no dialog to confirm with. Hand the validated review
			// back instead of creating it, so nobody falls back to gh or glab.
			if (ctx.mode !== "tui") {
				const preparedReview = {
					repository,
					base: params.base ?? base,
					title,
					body,
					draft: params.draft === true,
				};
				return {
					content: [
						{
							type: "text" as const,
							text: [
								"Review not created: shirei_pr_create needs an interactive Pi session so the user can confirm it.",
								"Do not create it with gh, glab, or git push. Return this prepared review to your parent agent or the user, who can pass it to shirei_pr_create:",
								JSON.stringify(preparedReview, null, 2),
								"",
								"Validated plan:",
								previewText,
							].join("\n"),
						},
					],
					details: {
						status: "needs-confirmation",
						preparedReview,
						preview: previewText,
					},
					isError: true,
				};
			}

			const createReady = params.draft === true ? "Create ready for review" : "Create";
			const createDraft = "Create as draft";
			const cancelWithNote = "Cancel with a note";
			const options =
				params.draft === true ? [createDraft, createReady, cancelWithNote] : [createReady, createDraft, cancelWithNote];
			const choice = await ctx.ui.select(`Create pull request or merge request?\n${previewText}`, options);
			if (choice === undefined || choice === cancelWithNote) {
				const note =
					choice === cancelWithNote
						? (await ctx.ui.input("Note for the agent", "What should change in the review?"))?.trim()
						: undefined;
				const text = note
					? `The user cancelled review creation with this note:\n${note}\n\nRevise the review accordingly and call shirei_pr_create again.`
					: "Shirei review creation cancelled.";
				return {
					content: [{ type: "text" as const, text }],
					details: {
						repository,
						preview: previewText,
						cancelled: true,
						note,
					},
				};
			}

			const confirmedArgs = [
				...args,
				...(choice === createDraft ? ["--draft"] : []),
				...(params.base === undefined ? ["--base", base] : []),
				"--remote",
				remote,
				"--expected-branch",
				branch,
				"--expected-head",
				head,
				"--expected-remote",
				remoteTarget,
			];
			const result = await pi.exec("shirei", confirmedArgs, {
				cwd: repository,
				timeout: 180_000,
			});
			if (result.code !== 0 || result.killed) {
				throw new Error(result.stderr.trim() || `shirei pr create exited with ${result.code}`);
			}
			return {
				content: [
					{
						type: "text" as const,
						text: result.stdout.trim() || "Shirei created the review.",
					},
				],
				details: {
					repository,
					preview: previewText,
					cancelled: false,
					draft: choice === createDraft,
				},
			};
		},
	});

	pi.registerTool({
		name: "shirei_handoff",
		label: "Shirei Handoff",
		executionMode: "sequential",
		description:
			"Create or reuse a Shirei branch worktree and send an editable, agent-authored first prompt to Pi there. A Pi already running in the worktree receives it as a follow-up; otherwise Pi starts in a new, unfocused tab of the current tmux, Herdr, or Rex session. The repository must be an existing path. Uncommitted changes are not transferred.",
		promptSnippet: "Hand work to Pi in another Shirei branch worktree",
		promptGuidelines: [
			"Use shirei_handoff only when the user explicitly asks to delegate work to another Shirei/Pi session.",
			"Before calling shirei_handoff, resolve the target repository path and provide a self-contained first prompt for the destination agent.",
			"Give shirei_handoff a short label (for example a ticket key and a few words) when the branch name alone does not say what the work is; it names the new tab and the Pi session.",
			"Pass sparse directories to shirei_handoff for large monorepos, and install: \"sync\" when the destination needs dependencies installed before it starts.",
		],
		parameters: Type.Object({
			repository: Type.String({ description: "Absolute or current-directory-relative path to the target repository" }),
			branch: Type.String({ description: "Destination branch to create or reuse" }),
			base: Type.String({ description: "Commit or branch from which to create a new destination branch" }),
			prompt: Type.String({ description: "Self-contained first prompt authored for the destination Pi agent" }),
			label: Type.Optional(
				Type.String({
					description: "Tab label and Pi session name; defaults to the branch name after its last slash",
				}),
			),
			sparse: Type.Optional(
				Type.Array(Type.String(), {
					description: "Directories to check out (cone-mode sparse checkout) when creating a new worktree",
				}),
			),
			install: Type.Optional(
				Type.Union([Type.Literal("sync"), Type.Literal("none")], {
					description: "Run the detected setup command before Pi starts (sync) or skip it (none, the default)",
				}),
			),
		}),
		async execute(_toolCallId, params, signal, _onUpdate, ctx) {
			if (ctx.mode !== "tui") {
				throw new Error("shirei_handoff requires Pi interactive mode so the prompt can be reviewed");
			}
			if (
				!process.env.TMUX &&
				!process.env.HERDR_WORKSPACE_ID &&
				!process.env.REX_SESSION &&
				!process.env.REX_BLOCK
			) {
				throw new Error("shirei_handoff requires Pi to be running inside tmux, Herdr, or Rex");
			}

			const requestedRepository = repositoryInput(params.repository, ctx.cwd);
			const rootResult = await pi.exec("git", ["-C", requestedRepository, "rev-parse", "--show-toplevel"], {
				timeout: 10_000,
			});
			if (rootResult.code !== 0) {
				throw new Error(rootResult.stderr.trim() || `${requestedRepository} is not inside a Git repository`);
			}
			const repository = await realpath(rootResult.stdout.trim()).catch(() => resolve(rootResult.stdout.trim()));
			const branch = params.branch.trim();
			const base = params.base.trim();
			if (!branch || !base) {
				throw new Error("A destination branch and base ref are required");
			}
			const label = params.label?.trim() || branch.slice(branch.lastIndexOf("/") + 1);
			const sparse = (params.sparse ?? []).map((directory) => directory.trim()).filter(Boolean);
			const install = params.install ?? "none";

			const branchCheck = await pi.exec("git", ["check-ref-format", "--branch", branch], {
				cwd: repository,
				timeout: 10_000,
			});
			if (branchCheck.code !== 0) {
				throw new Error(branchCheck.stderr.trim() || `Invalid branch name: ${branch}`);
			}
			const baseCheck = await pi.exec("git", ["rev-parse", "--verify", `${base}^{commit}`], {
				cwd: repository,
				timeout: 10_000,
			});
			if (baseCheck.code !== 0) {
				throw new Error(baseCheck.stderr.trim() || `Unknown base ref: ${base}`);
			}

			const editedPrompt = await ctx.ui.editor("Edit Shirei handoff prompt", params.prompt.trim());
			if (editedPrompt === undefined || editedPrompt.trim().length === 0) {
				return {
					content: [{ type: "text" as const, text: "Shirei handoff cancelled." }],
					details: { cancelled: true },
				};
			}
			const summary = [
				repository,
				`branch: ${branch}`,
				`base: ${base}`,
				`label: ${label}`,
				...(sparse.length > 0 ? [`sparse: ${sparse.join(" ")}`] : []),
				`install: ${install}`,
				"",
				"Pi starts in a new tab of this session unless one is already running in the worktree.",
			];
			const confirmed = await ctx.ui.confirm("Send Shirei handoff?", summary.join("\n"));
			if (!confirmed) {
				return {
					content: [{ type: "text" as const, text: "Shirei handoff cancelled." }],
					details: { cancelled: true },
				};
			}

			const branchArgs = ["branch", branch, "--base", base, "--no-open", "--print-path", `--install=${install}`];
			if (sparse.length > 0) {
				branchArgs.push("--sparse", ...sparse);
			}
			const branchResult = await pi.exec("shirei", branchArgs, {
				cwd: repository,
				timeout: install === "sync" ? SYNC_INSTALL_TIMEOUT_MS : 180_000,
			});
			if (branchResult.code !== 0 || branchResult.killed) {
				throw new Error(branchResult.stderr.trim() || `shirei branch exited with status ${branchResult.code}`);
			}
			const targetPath = branchResult.stdout.trim().split("\n").pop()?.trim();
			if (!targetPath) {
				throw new Error(`shirei branch printed no worktree path for ${branch}`);
			}
			const target = await realpath(targetPath).catch(() => resolve(targetPath));

			const stateRoot = process.env.SHIREI_STATE_DIR
				? process.env.SHIREI_STATE_DIR
				: process.env.XDG_DATA_HOME
					? join(process.env.XDG_DATA_HOME, "shirei")
					: join(homedir(), ".local", "share", "shirei");
			const directory = join(stateRoot, "handoffs");
			await mkdir(directory, { recursive: true, mode: 0o700 });
			const id = `${Date.now()}-${randomUUID()}`;
			const queuePath = join(directory, `${id}.json`);
			const temporaryPath = join(directory, `.${id}.tmp`);
			const handoff: ShireiHandoff = {
				target,
				repository,
				branch,
				prompt: editedPrompt.trim(),
				createdAt: Date.now(),
			};
			await writeFile(temporaryPath, JSON.stringify(handoff), { encoding: "utf8", mode: 0o600 });
			await rename(temporaryPath, queuePath);

			const resultDetails = {
				repository,
				branch,
				base,
				target,
				label,
			};
			const takenByExistingPi = await waitForRemoval(queuePath, EXISTING_PI_WAIT_MS, signal).catch(async (error) => {
				// The file may already be claimed; rethrowing the wait's error matters more than this cleanup.
				await unlink(queuePath).catch(() => undefined);
				throw error;
			});
			if (takenByExistingPi) {
				return {
					content: [
						{
							type: "text" as const,
							text: `Delivered the handoff to the existing Pi session in ${target}.`,
						},
					],
					details: {
						...resultDetails,
						startedPi: false,
						pending: false,
					},
				};
			}

			const launched = await pi.exec("shirei", ["tab", target, "--label", label, "--", "pi", "--name", label], {
				cwd: target,
				timeout: 30_000,
			});
			if (launched.code !== 0 || launched.killed) {
				await unlink(queuePath).catch(() => undefined);
				throw new Error(launched.stderr.trim() || `shirei tab exited with status ${launched.code}`);
			}

			const delivered = await waitForRemoval(queuePath, NEW_PI_WAIT_MS, signal);
			return {
				content: [
					{
						type: "text" as const,
						text: delivered
							? `Started Pi in a new "${label}" tab and delivered the handoff in ${target}.`
							: `Started Pi in a new "${label}" tab in ${target}; the handoff is queued and may be waiting for project trust or extension startup.`,
					},
				],
				details: {
					...resultDetails,
					startedPi: true,
					pending: !delivered,
				},
			};
		},
	});

	pi.registerCommand("shirei", {
		description: "Run non-interactive Shirei commands",
		getArgumentCompletions: (prefix) => {
			const values = [
				"branch",
				"recent",
				"sessions",
				"worktrees",
				"worktrees unfinished",
				"worktrees scan",
				"stack list",
				"stack branch",
				"stack track",
				"stack rebase --dry-run",
				"stack submit --dry-run",
			];
			const matches = values.filter((value) => value.startsWith(prefix.trimStart()));
			return matches.length > 0 ? matches.map((value) => ({ value, label: value })) : null;
		},
		handler: async (args, ctx) => {
			const parts = args.trim().split(/\s+/).filter(Boolean);
			const insideTerminalBackend = Boolean(
				process.env.TMUX ||
				process.env.HERDR_ENV ||
				process.env.REX_SESSION ||
				process.env.REX_BLOCK,
			);
			let commandArgs: string[];

			if (parts[0] === "branch") {
				if (!insideTerminalBackend) {
					ctx.ui.notify("/shirei branch requires Pi to be running inside tmux, Herdr, or Rex", "warning");
					return;
				}
				if (parts.length !== 2 && !(parts.length === 4 && (parts[2] === "--base" || parts[2] === "-b"))) {
					ctx.ui.notify("Usage: /shirei branch <name> [--base <ref>]", "warning");
					return;
				}

				const branch = parts[1];
				const branchCheck = await pi.exec("git", ["check-ref-format", "--branch", branch], { cwd: ctx.cwd });
				if (branchCheck.code !== 0) {
					ctx.ui.notify(branchCheck.stderr.trim() || `Invalid branch name: ${branch}`, "error");
					return;
				}

				const base = parts.length === 4 ? parts[3] : "HEAD";
				const baseCheck = await pi.exec("git", ["rev-parse", "--verify", `${base}^{commit}`], { cwd: ctx.cwd });
				if (baseCheck.code !== 0) {
					ctx.ui.notify(baseCheck.stderr.trim() || `Unknown base ref: ${base}`, "error");
					return;
				}
				commandArgs = ["branch", branch, "--base", base, "--open"];
			} else if (parts[0] === "stack") {
				if (parts[1] === "branch") {
					if (!insideTerminalBackend) {
						ctx.ui.notify("/shirei stack branch requires Pi to be running inside tmux, Herdr, or Rex", "warning");
						return;
					}
					if (parts.length !== 5 || !(parts[3] === "--base" || parts[3] === "-b")) {
						ctx.ui.notify("Usage: /shirei stack branch <name> --base <branch>", "warning");
						return;
					}
					commandArgs = ["stack", "branch", parts[2], "--base", parts[4], "--open"];
				} else if (parts[1] === "track") {
					if (parts.length !== 5 || !(parts[3] === "--base" || parts[3] === "-b")) {
						ctx.ui.notify("Usage: /shirei stack track <branch> --base <branch>", "warning");
						return;
					}
					commandArgs = ["stack", "track", parts[2], "--base", parts[4]];
				} else if (parts[1] === "untrack" && parts.length === 3) {
					commandArgs = ["stack", "untrack", parts[2]];
				} else if (parts[1] === "list" && parts.slice(2).every((part) => ["--all", "--porcelain"].includes(part))) {
					commandArgs = parts;
				} else if (parts[1] === "rebase") {
					if (!parts.includes("--dry-run")) {
						ctx.ui.notify("Use shirei_stack_rebase_assist for LLM-assisted stack rebases, or add --dry-run", "warning");
						return;
					}
					commandArgs = parts;
				} else if (parts[1] === "submit") {
					if (!parts.includes("--dry-run")) {
						ctx.ui.notify("/shirei stack submit is high-impact; run it in a terminal for now", "warning");
						return;
					}
					commandArgs = parts;
				} else {
					ctx.ui.notify("Usage: /shirei stack branch|track|untrack|list|rebase --dry-run|submit --dry-run", "warning");
					return;
				}
			} else if (parts.length === 1 && ["recent", "sessions"].includes(parts[0])) {
				commandArgs = parts;
			} else if (parts[0] === "worktrees" && parts[1] === "prune") {
				ctx.ui.notify("shirei worktrees prune is interactive; run it in a terminal", "warning");
				return;
			} else if (
				parts[0] === "worktrees" &&
				(parts.length === 1 || (parts.length === 2 && ["unfinished", "scan"].includes(parts[1])))
			) {
				commandArgs = parts;
			} else {
				ctx.ui.notify(
					"Usage: /shirei branch <name> [--base <ref>] | recent | sessions | worktrees [unfinished|scan]",
					"warning",
				);
				return;
			}

			ctx.ui.setStatus("shirei-command", `Running shirei ${commandArgs.join(" ")}…`);
			try {
				const result = await pi.exec("shirei", commandArgs, { cwd: ctx.cwd, timeout: 180_000 });
				const lines = [
					...result.stdout.trim().split("\n").filter(Boolean),
					...result.stderr.trim().split("\n").filter(Boolean).map((line) => `stderr: ${line}`),
				];
				if (result.killed) {
					lines.push("Command timed out or was terminated.");
				}
				const success = result.code === 0 && !result.killed;
				pi.appendEntry<ShireiReportData>(REPORT_TYPE, {
					title: `shirei ${commandArgs.join(" ")}`,
					lines: lines.length > 0 ? lines : [success ? "Completed." : `Exited with status ${result.code}.`],
					success,
				});
			} catch (error) {
				ctx.ui.notify(`Unable to run shirei: ${error instanceof Error ? error.message : String(error)}`, "error");
			} finally {
				ctx.ui.setStatus("shirei-command", undefined);
			}
		},
	});
}
