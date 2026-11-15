//! `showrunner mcp`: an MCP server on stdio that lets a coding agent see and
//! drive the tmux sessions showrunner manages. Register it in the agent
//! (`claude mcp add showrunner -- showrunner mcp`); the agent's own pane
//! (`$TMUX_PANE`) is protected from its actions. The tools are thin async
//! wrappers over [`crate::control`], run on blocking threads.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::Config;
use crate::control::{self, Inventory};
use crate::inventory::PaneState;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpConfig {
    /// Only the reading tools: the action tools refuse.
    #[serde(default)]
    pub read_only: bool,
}

const INSTRUCTIONS: &str = "\
Sees and drives the tmux sessions on this machine, including other coding \
agents (Claude Code, Codex, OpenCode, Pi) running in them. Targets: \
`session` (its active window), `session:window` (index, name or @id) or \
`%pane`; a window resolves to its agent pane. Statuses: idle, working, done \
(finished, unread), error, question, permission. Tools are grouped by prefix: \
sessions_/windows_ (layout), agent_ (one agent's status, output and input), \
workers_ (forks and workers), cards_ (kanban). Typical flow: sessions_list or \
sessions_search, agent_status/agent_output, agent_send, agent_wait, agent_output. \
Closed windows can be reopened with sessions_closed + sessions_reopen.";

#[derive(Debug, Deserialize, JsonSchema)]
struct ListSessions {
    #[schemars(description = "Only sessions in this category")]
    category: Option<String>,
    #[schemars(
        description = "Only sessions with a window in this status: idle, working, done, error, question, permission"
    )]
    status: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListWindows {
    #[schemars(description = "Only this session's windows")]
    session: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TargetArg {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadOutput {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(description = "Lines from the bottom, up to 500 (default 80)")]
    lines: Option<usize>,
    #[schemars(description = "Return the full screen, TUI chrome included (default false)")]
    raw: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitForStatus {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(
        description = "Return when the status is one of these (default: idle, done, error, question, permission)"
    )]
    statuses: Option<Vec<String>>,
    #[schemars(description = "Seconds to wait, up to 600 (default 300)")]
    timeout: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchSessions {
    #[schemars(
        description = "Words to look for in names, agent titles, category, branch, cwd, recent output and agent transcripts"
    )]
    query: String,
    #[schemars(description = "Results, up to 50 (default 10)")]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendMessage {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    text: String,
    #[schemars(description = "Press Enter after pasting (default true)")]
    submit: Option<bool>,
    #[schemars(description = "Send even while the agent is working")]
    force: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendKeys {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(
        description = "tmux key names, e.g. [\"Escape\"], [\"C-c\"], [\"Down\", \"Enter\"]"
    )]
    keys: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Approve {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(description = "yes (once), always (don't ask again) or no")]
    decision: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Answer {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(description = "The option's number, label, or a unique part of it")]
    choice: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateSession {
    #[schemars(description = "Session name (no ':' or '.')")]
    name: String,
    #[schemars(description = "Claude Code session name; defaults to the tmux session name")]
    agent_name: Option<String>,
    #[schemars(description = "Working directory (~ allowed)")]
    cwd: String,
    #[schemars(
        description = "Start this agent: claude, codex, pi, opencode, or an agents.toml id (gemini, copilot, cursor, amp, ...)"
    )]
    agent: Option<String>,
    #[schemars(description = "First prompt for the agent")]
    prompt: Option<String>,
    category: Option<String>,
    #[schemars(
        description = "OpenCode only: launch with --auto, which allows every permission without asking. Default false: OpenCode stops at permission and question dialogs, and the session shows them as permission/question status"
    )]
    auto: Option<bool>,
    #[schemars(
        description = "Claude or OpenCode only: absolute path of a settings file the agent starts with. Claude Code gets `--settings <file>` and follows its permission rules instead of skipping them; OpenCode gets it as OPENCODE_CONFIG on a private server, without --auto"
    )]
    settings: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateWindow {
    session: String,
    #[schemars(description = "Working directory (default: the session's active window's)")]
    cwd: Option<String>,
    #[schemars(
        description = "Start this agent: claude, codex, pi, opencode, or an agents.toml id (gemini, copilot, cursor, amp, ...)"
    )]
    agent: Option<String>,
    #[schemars(description = "First prompt for the agent")]
    prompt: Option<String>,
    #[schemars(description = "Window name (default: named automatically)")]
    name: Option<String>,
    #[schemars(
        description = "Claude or OpenCode only: absolute path of a settings file the agent starts with. Claude Code gets `--settings <file>` and follows its permission rules instead of skipping them; OpenCode gets it as OPENCODE_CONFIG on a private server, without --auto"
    )]
    settings: Option<String>,
    #[schemars(
        description = "Create the window in a fresh git worktree of its own branch (a worker window): cwd is the project root, the window opens in base_dir()/worktrees/<project>/<name> on a branch forked off main"
    )]
    worktree: Option<bool>,
    #[schemars(description = "For a worktree window: the branch to fork off the base (default: derived from the window name)")]
    branch: Option<String>,
    #[schemars(description = "For a worktree window: the base branch the worker branch forks off (default: main)")]
    base: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Rename {
    #[schemars(
        description = "A bare session renames the session; session:window or %pane its window"
    )]
    target: String,
    name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SetCategory {
    #[schemars(description = "Any target in the session")]
    target: String,
    #[schemars(description = "The category; empty or absent clears it")]
    category: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Close {
    #[schemars(
        description = "A bare session closes the session; session:window or %pane its window"
    )]
    target: String,
    #[schemars(description = "Must be true")]
    confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Reopen {
    #[schemars(description = "Closed-history id from list_closed")]
    id: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Suspend {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(description = "Stop it even while working or waiting")]
    force: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RestartAgent {
    #[schemars(description = "session, session:window or %pane")]
    target: String,
    #[schemars(description = "Restart even while working or waiting")]
    force: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Fork {
    #[schemars(description = "tmux session name of the session to fork")]
    session: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SpawnWorker {
    #[schemars(description = "The parent task session (tmux name, e.g. from whoami)")]
    parent: String,
    #[schemars(description = "First prompt for the worker's agent")]
    prompt: String,
    #[schemars(
        description = "Agent id: claude, codex, pi, opencode or an agents.toml id (default: the parent's agent)"
    )]
    agent: Option<String>,
    #[schemars(
        description = "Claude or OpenCode only: absolute path of a settings file the agent starts with. Claude Code gets `--settings <file>` and follows its permission rules instead of skipping them; OpenCode gets it as OPENCODE_CONFIG on a private server, without --auto"
    )]
    settings: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SessionArg {
    #[schemars(description = "tmux session name")]
    session: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Collect {
    #[schemars(description = "The worker's tmux session name")]
    session: String,
    #[schemars(description = "Output lines from the bottom, up to 500 (default 40)")]
    lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListCards {
    #[schemars(description = "Only this board's cards (default: all boards)")]
    board: Option<String>,
    #[schemars(
        description = "Only cards in this column: backlog, ready, running, needs_you, review or done (default: all)"
    )]
    column: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveCard {
    #[schemars(description = "Board name")]
    board: String,
    #[schemars(description = "Card id")]
    id: String,
    #[schemars(
        description = "Column to move to: backlog, ready, running, needs_you, review or done"
    )]
    column: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DispatchCards {
    #[schemars(
        description = "Card id or key; when given, dispatch only that Ready card (default: one full pass)"
    )]
    card: Option<String>,
    #[serde(default)]
    #[schemars(description = "Report what would be dispatched without doing it (default false)")]
    dry_run: bool,
}

#[derive(Clone)]
pub struct Server {
    read_only: bool,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

type Out = Result<String, String>;

fn render(r: Result<Value>) -> Out {
    match r {
        Ok(v) => Ok(serde_json::to_string_pretty(&v).unwrap_or_default()),
        Err(e) => Err(format!("{e:#}")),
    }
}

fn port() -> u16 {
    std::env::var("SESSIONIZER_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(7878)
}

/// Agent states from the daemon; `None` when it isn't running.
pub(crate) async fn daemon_states() -> Option<HashMap<String, PaneState>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let resp = client
        .get(format!("http://127.0.0.1:{}/api/v2/pane-states", port()))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    serde_json::from_str(&resp.text().await.ok()?).ok()
}

/// Run `f` on a blocking thread with a fresh inventory and config.
async fn with_inventory<F>(f: F) -> Out
where
    F: FnOnce(&Inventory, &Config) -> Result<Value> + Send + 'static,
{
    let states = daemon_states().await;
    let joined = tokio::task::spawn_blocking(move || {
        let cfg = Config::load()?;
        f(&Inventory::load(states), &cfg)
    })
    .await;
    match joined {
        Ok(r) => render(r),
        Err(e) => Err(format!("internal error: {e}")),
    }
}

/// Run `f` on a blocking thread with a fresh config (board tools; no
/// inventory needed). Provider HTTP calls and config I/O run off the async
/// runtime, like the other tools.
async fn with_config<F>(f: F) -> Out
where
    F: FnOnce(&mut Config) -> Result<Value> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        let mut cfg = Config::load()?;
        f(&mut cfg)
    })
    .await;
    match joined {
        Ok(r) => render(r),
        Err(e) => Err(format!("internal error: {e}")),
    }
}

/// Shape boards' cards for `list_cards`, honoring optional board/column
/// filters. Pure, so it is unit-tested in isolation.
fn cards_json(
    boards: Vec<crate::tasks::dispatch::BoardCards>,
    board: Option<&str>,
    column: Option<&str>,
) -> Result<Value> {
    let wanted = column.map(crate::tasks::parse_column).transpose()?;
    let mut out = Vec::new();
    for b in boards {
        if board.is_some_and(|name| b.name != name) {
            continue;
        }
        let cards: Vec<Value> = b
            .cards
            .iter()
            .filter(|c| wanted.is_none_or(|w| c.column == w))
            .map(|c| {
                json!({
                    "id": c.id.0,
                    "key": c.key,
                    "title": c.title,
                    "column": c.column,
                    "priority": c.priority,
                    "labels": c.labels,
                    "url": c.url,
                })
            })
            .collect();
        out.push(json!({ "board": b.name, "cards": cards }));
    }
    Ok(Value::Array(out))
}

impl Server {
    pub(crate) fn new(read_only: bool) -> Self {
        Self {
            read_only,
            tool_router: Self::tool_router(),
        }
    }

    /// [`with_inventory`] for tools that change something.
    async fn act<F>(&self, f: F) -> Out
    where
        F: FnOnce(&Inventory, &Config) -> Result<Value> + Send + 'static,
    {
        if self.read_only {
            return Err("showrunner MCP is read-only ([mcp] read_only = true)".into());
        }
        with_inventory(f).await
    }
}

/// How long `wait_for_status` waits for a target to show any status.
const NO_STATUS_GRACE: Duration = Duration::from_secs(10);

const DONE_STATUSES: &[&str] = &["idle", "done", "error", "question", "permission"];

#[tool_router]
impl Server {
    #[tool(
        description = "The caller's own tmux session, window and pane (from $TMUX_PANE)",
        annotations(read_only_hint = true)
    )]
    async fn whoami(&self) -> Out {
        with_inventory(|inv, _| Ok(inv.whoami(control::now()))).await
    }

    #[tool(
        description = "Sessions with their category and windows (agent, status, idle seconds)",
        annotations(read_only_hint = true)
    )]
    async fn sessions_list(&self, Parameters(p): Parameters<ListSessions>) -> Out {
        with_inventory(move |inv, _| {
            Ok(inv.list_sessions(p.category.as_deref(), p.status.as_deref(), control::now()))
        })
        .await
    }

    #[tool(
        description = "Windows (all, or one session's) with target, cwd, agent, status, agent session id and title",
        annotations(read_only_hint = true)
    )]
    async fn windows_list(&self, Parameters(p): Parameters<ListWindows>) -> Out {
        with_inventory(move |inv, _| inv.list_windows(p.session.as_deref(), control::now())).await
    }

    #[tool(
        description = "One window's details: agent, status, branch, last hook event, last assistant text message, and the options of a pending question or permission",
        annotations(read_only_hint = true)
    )]
    async fn agent_status(&self, Parameters(p): Parameters<TargetArg>) -> Out {
        with_inventory(move |inv, cfg| inv.get_status(&p.target, control::now(), cfg)).await
    }

    #[tool(
        description = "Current model and status of the carcara-fallback agent (OpenCode window whose name contains 'fallback'). Parses the 'Model routing: ... · fallback <model> · ...' lines so callers can tell which model is really being used when chatgpt/Claude hit quota and the fallback pauses.",
        annotations(read_only_hint = true)
    )]
    async fn carcara_fallback_model(&self) -> Out {
        with_inventory(|inv, _| inv.carcara_fallback_model()).await
    }

    #[tool(
        description = "The last lines of a pane's conversation as plain text, without the TUI chrome (input box, status bar, borders). Pass raw=true for the full screen",
        annotations(read_only_hint = true)
    )]
    async fn agent_output(&self, Parameters(p): Parameters<ReadOutput>) -> Out {
        with_inventory(move |inv, _| {
            inv.read_output(&p.target, p.lines.unwrap_or(80), p.raw.unwrap_or(false))
        })
        .await
    }

    #[tool(
        description = "Wait until a window's agent reaches one of the given statuses (default: anything but working), then return its status",
        annotations(read_only_hint = true)
    )]
    async fn agent_wait(&self, Parameters(p): Parameters<WaitForStatus>) -> Out {
        let wanted: Vec<String> = p
            .statuses
            .unwrap_or_else(|| DONE_STATUSES.iter().map(|s| s.to_string()).collect());
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(p.timeout.unwrap_or(300).min(600));
        loop {
            let target = p.target.clone();
            let status =
                with_inventory(move |inv, cfg| inv.get_status(&target, control::now(), cfg))
                    .await?;
            let v: Value = serde_json::from_str(&status).unwrap_or_default();
            let reached = v["status"]
                .as_str()
                .is_some_and(|s| wanted.iter().any(|w| w == s));
            if reached {
                return Ok(status);
            }
            // A just-started agent needs a tick to be detected.
            if v["status"].is_null() && start.elapsed() >= NO_STATUS_GRACE {
                return Err(format!(
                    "{} shows no agent status (not an agent, or the daemon isn't running):\n{status}",
                    p.target
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("timed out; last status:\n{status}"));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    #[tool(
        description = "Recently closed sessions and windows (kept 7 days), with the ids reopen takes",
        annotations(read_only_hint = true)
    )]
    async fn sessions_closed(&self) -> Out {
        with_inventory(|_, _| Ok(control::list_closed(control::now()))).await
    }

    #[tool(
        description = "Uncommitted changes (git diff HEAD plus untracked files) in a window's working directory",
        annotations(read_only_hint = true)
    )]
    async fn windows_diff(&self, Parameters(p): Parameters<TargetArg>) -> Out {
        with_inventory(move |inv, _| inv.read_diff(&p.target)).await
    }

    #[tool(
        description = "Find windows by topic: ranks every window by the query's words in its names, agent title, category, branch, cwd, recent output and agent transcript (Claude, Codex). Try several phrasings or synonyms for semantic search",
        annotations(read_only_hint = true)
    )]
    async fn sessions_search(&self, Parameters(p): Parameters<SearchSessions>) -> Out {
        with_inventory(move |inv, _| {
            Ok(crate::search::search(
                inv,
                &p.query,
                p.limit.unwrap_or(10),
                control::now(),
            ))
        })
        .await
    }

    #[tool(
        description = "Paste text into a pane and press Enter (e.g. a prompt for its agent). Refuses the caller's own pane; a working agent is queued (delivered when it next becomes idle or done) unless force"
    )]
    async fn agent_send(&self, Parameters(p): Parameters<SendMessage>) -> Out {
        self.act(move |inv, _| {
            inv.send_message(
                &p.target,
                &p.text,
                p.submit.unwrap_or(true),
                p.force.unwrap_or(false),
            )
        })
        .await
    }

    #[tool(description = "Send tmux keys to a pane (Escape, C-c, Up, Enter, ...)")]
    async fn agent_keys(&self, Parameters(p): Parameters<SendKeys>) -> Out {
        self.act(move |inv, _| inv.send_keys(&p.target, &p.keys))
            .await
    }

    #[tool(
        description = "Answer an agent's permission prompt: yes, always or no. Returns the screen after"
    )]
    async fn agent_approve(&self, Parameters(p): Parameters<Approve>) -> Out {
        self.act(move |inv, _| inv.approve(&p.target, &p.decision))
            .await
    }

    #[tool(
        description = "Pick an option of an agent's question (by number or label; see get_status). Returns the screen after"
    )]
    async fn agent_answer(&self, Parameters(p): Parameters<Answer>) -> Out {
        self.act(move |inv, _| inv.answer(&p.target, &p.choice))
            .await
    }

    #[tool(description = "Create a tmux session, optionally starting an agent with a first prompt")]
    async fn sessions_create(&self, Parameters(p): Parameters<CreateSession>) -> Out {
        self.act(move |inv, _| {
            inv.create_session(
                &p.name,
                p.agent_name.as_deref(),
                &p.cwd,
                p.agent.as_deref(),
                p.prompt.as_deref(),
                p.category.as_deref(),
                p.auto.unwrap_or(false),
                p.settings.as_deref(),
            )
        })
        .await
    }

    #[tool(
        description = "Add a window to a session, optionally starting an agent with a first prompt"
    )]
    async fn windows_create(&self, Parameters(p): Parameters<CreateWindow>) -> Out {
        self.act(move |inv, cfg| {
            inv.create_window(
                &p.session,
                p.cwd.as_deref(),
                p.agent.as_deref(),
                p.prompt.as_deref(),
                p.name.as_deref(),
                p.settings.as_deref(),
                cfg,
                p.worktree.unwrap_or(false),
                p.branch.as_deref(),
                p.base.as_deref(),
            )
        })
        .await
    }

    #[tool(
        description = "Rename a session (bare session target) or a window (auto-naming then leaves it)"
    )]
    async fn sessions_rename(&self, Parameters(p): Parameters<Rename>) -> Out {
        self.act(move |inv, _| inv.rename(&p.target, &p.name)).await
    }

    #[tool(description = "Set or clear a session's category")]
    async fn sessions_set_category(&self, Parameters(p): Parameters<SetCategory>) -> Out {
        self.act(move |inv, _| inv.set_category(&p.target, p.category.as_deref()))
            .await
    }

    #[tool(
        description = "Close a session or window. It is archived first: reopen brings it back with its agent's resume command. Refuses the caller's own window",
        annotations(destructive_hint = true)
    )]
    async fn sessions_close(&self, Parameters(p): Parameters<Close>) -> Out {
        self.act(move |inv, cfg| inv.close(cfg, &p.target, p.confirm, control::now()))
            .await
    }

    #[tool(description = "Reopen a closed session or window by its list_closed id")]
    async fn sessions_reopen(&self, Parameters(p): Parameters<Reopen>) -> Out {
        self.act(move |_, cfg| control::reopen(cfg, p.id)).await
    }

    #[tool(
        description = "Restart the agent in its existing pane by replacing its process with the exact-session resume command; preserves cwd and tmux identity, does not send keys. Refuses busy agents unless force",
        annotations(destructive_hint = true)
    )]
    async fn agent_restart(&self, Parameters(p): Parameters<RestartAgent>) -> Out {
        self.act(move |inv, _| inv.restart_agent(&p.target, p.force.unwrap_or(false)))
            .await
    }

    #[tool(
        description = "Stop a window's agent and paste (not run) the command that resumes its conversation; the window stays. Refuses busy agents unless force",
        annotations(destructive_hint = true)
    )]
    async fn agent_suspend(&self, Parameters(p): Parameters<Suspend>) -> Out {
        self.act(move |inv, cfg| inv.suspend(cfg, &p.target, p.force.unwrap_or(false)))
            .await
    }

    #[tool(
        description = "Fork a session's agent conversation into a new tmux session in the same worktree (Claude, Codex, OpenCode). The new session records the source as its parent"
    )]
    async fn workers_fork(&self, Parameters(p): Parameters<Fork>) -> Out {
        self.act(move |_, _| {
            crate::ops::fork_session(&p.session)
                .map(|n| json!({ "forked": n, "parent": p.session }))
        })
        .await
    }

    #[tool(
        description = "Spawn a worker under a task session: a new session of the same task in its own worktree (branch off the task branch), started with a prompt. Track it with children and collect"
    )]
    async fn workers_spawn(&self, Parameters(p): Parameters<SpawnWorker>) -> Out {
        self.act(move |_, cfg| {
            let worker =
                crate::ops::spawn_worker(cfg, &p.parent, &p.prompt, p.agent.as_deref(), p.settings.as_deref())?;
            Ok(json!({ "worker": worker, "parent": p.parent }))
        })
        .await
    }

    #[tool(
        description = "The live sessions forked or spawned from a session, with agent, branch and status",
        annotations(read_only_hint = true)
    )]
    async fn workers_children(&self, Parameters(p): Parameters<SessionArg>) -> Out {
        with_config(move |_| {
            let sessions = crate::config::load_sessions();
            let rows: Vec<Value> = crate::ops::children_of(&sessions, &p.session)
                .into_iter()
                .map(|(name, r)| {
                    let status = crate::tmux::session_agent_status(&name).map(|s| s.code());
                    json!({
                        "session": name,
                        "agent": r.agent,
                        "task": r.task_name,
                        "branch": r.task_branch,
                        "status": status,
                    })
                })
                .collect();
            Ok(json!(rows))
        })
        .await
    }

    #[tool(
        description = "A worker's result: its status, last output lines, and the commits its worktree has beyond the task branch",
        annotations(read_only_hint = true)
    )]
    async fn workers_collect(&self, Parameters(p): Parameters<Collect>) -> Out {
        with_inventory(move |inv, _| {
            let record = crate::config::load_sessions()
                .remove(&p.session)
                .ok_or_else(|| {
                    anyhow::anyhow!("'{}' is not a showrunner task session", p.session)
                })?;
            let mut v = inv.read_output(&p.session, p.lines.unwrap_or(40), false)?;
            let cwd = inv.resolve(&p.session)?.pane.cwd.clone();
            v["session"] = json!(p.session);
            v["commits"] = json!(crate::ops::commits_since(&cwd, &record.task_branch)?);
            Ok(v)
        })
        .await
    }

    #[tool(description = "Run the resume command suspend (or a restore) pasted in a window")]
    async fn agent_resume(&self, Parameters(p): Parameters<TargetArg>) -> Out {
        self.act(move |inv, _| inv.resume(&p.target)).await
    }

    #[tool(
        description = "Kanban cards across all boards (or one board / column): id, key, title, column, priority, labels and url",
        annotations(read_only_hint = true)
    )]
    async fn cards_list(&self, Parameters(p): Parameters<ListCards>) -> Out {
        with_config(move |cfg| {
            let boards = crate::tasks::dispatch::board_cards(cfg)?;
            cards_json(boards, p.board.as_deref(), p.column.as_deref())
        })
        .await
    }

    #[tool(
        description = "Move a card to another column on a board (backlog, ready, running, needs_you, review or done)"
    )]
    async fn cards_move(&self, Parameters(p): Parameters<MoveCard>) -> Out {
        if self.read_only {
            return Err("showrunner MCP is read-only ([mcp] read_only = true)".into());
        }
        let column = match crate::tasks::parse_column(&p.column) {
            Ok(c) => c,
            Err(e) => return Err(format!("{e:#}")),
        };
        let board_name = p.board;
        let card_id = crate::tasks::CardId(p.id);
        let joined = tokio::task::spawn_blocking(move || -> Result<()> {
            // Load, apply and save under the config lock so a concurrent
            // dispatcher write isn't clobbered.
            let mut result = Ok(());
            Config::modify(|cfg| {
                let Some(board) = cfg.boards.iter().find(|b| b.name == board_name).cloned() else {
                    result = Err(anyhow::anyhow!("board '{board_name}' not found"));
                    return;
                };
                result = crate::tasks::provider_for(cfg, &board)
                    .map_err(|e| anyhow::anyhow!("{e:#}"))
                    .and_then(|mut p| {
                        p.move_to(&card_id, column)
                            .map_err(|_| anyhow::anyhow!("card '{}' not found", card_id.0))
                    });
            })
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
            result
        })
        .await;
        match joined {
            Ok(r) => render(r.map(|_| json!({ "ok": true }))),
            Err(e) => Err(format!("internal error: {e}")),
        }
    }

    #[tool(
        description = "Run one dispatch pass, or dispatch a single Ready card (by id or key). Returns a summary of what was / would be dispatched"
    )]
    async fn cards_dispatch(&self, Parameters(p): Parameters<DispatchCards>) -> Out {
        if self.read_only {
            return Err("showrunner MCP is read-only ([mcp] read_only = true)".into());
        }
        let card = p.card;
        let dry_run = p.dry_run;
        let joined = tokio::task::spawn_blocking(move || -> Result<Value> {
            let summary = match card {
                Some(c) => crate::tasks::dispatch::dispatch_card_once(&c, dry_run)?,
                None => crate::tasks::dispatch::dispatch_once(dry_run)?,
            };
            Ok(crate::tasks::web::dispatch_summary_json(&summary))
        })
        .await;
        match joined {
            Ok(r) => render(r),
            Err(e) => Err(format!("internal error: {e}")),
        }
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }
}

/// `showrunner mcp`: serve on stdio until the client disconnects.
pub fn run() -> Result<()> {
    let read_only = Config::load().map(|c| c.mcp.read_only).unwrap_or(false);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            Server::new(read_only)
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{Card, CardId, Column};

    fn card(id: &str, col: Column, priority: Option<u8>) -> Card {
        Card {
            id: CardId(id.to_string()),
            key: id.to_string(),
            title: id.to_string(),
            body: String::new(),
            column: col,
            labels: vec!["urgent".into()],
            priority,
            url: Some(format!("https://x/{id}")),
        }
    }

    fn boards() -> Vec<crate::tasks::dispatch::BoardCards> {
        vec![
            crate::tasks::dispatch::BoardCards {
                name: "alpha".into(),
                cards: vec![
                    card("a1", Column::Ready, Some(3)),
                    card("a2", Column::Done, None),
                ],
            },
            crate::tasks::dispatch::BoardCards {
                name: "beta".into(),
                cards: vec![card("b1", Column::Ready, None)],
            },
        ]
    }

    #[test]
    fn cards_json_filters_by_board_and_column() {
        let all = cards_json(boards(), None, None).unwrap();
        assert_eq!(all.as_array().unwrap().len(), 2);
        assert_eq!(all[0]["board"], "alpha");
        assert_eq!(all[0]["cards"][0]["column"], "ready");
        assert_eq!(all[0]["cards"][1]["column"], "done");

        let ready = cards_json(boards(), None, Some("ready")).unwrap();
        assert_eq!(ready[0]["cards"].as_array().unwrap().len(), 1);
        assert_eq!(ready[0]["cards"][0]["id"], "a1");

        let beta = cards_json(boards(), Some("beta"), None).unwrap();
        assert_eq!(beta.as_array().unwrap().len(), 1);
        assert_eq!(beta[0]["board"], "beta");

        let none = cards_json(boards(), Some("nope"), None).unwrap();
        assert_eq!(none.as_array().unwrap().len(), 0);

        assert!(cards_json(boards(), None, Some("bogus")).is_err());
    }
}
