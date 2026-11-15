use anyhow::{Context as _, Result};
use futures::{FutureExt as _, StreamExt as _, channel::oneshot, future};
use gpui::{App, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const LIST_AGENTS_AND_MODELS: &str = "list_agents_and_models";
pub const LIST_AGENTS_AND_MODELS_DESCRIPTION: &str = "List agent, model, and reasoning IDs for create_thread. Zed starts and closes a temporary session for each configured ACP agent to discover its options.";
pub const LIST_PROJECTS: &str = "list_projects";
pub const CREATE_WORKTREE: &str = "create_worktree";
pub const CREATE_THREAD: &str = "create_thread";
pub const LIST_THREADS: &str = "list_threads";
pub const LIST_WORKTREES: &str = "list_worktrees";
pub const SEND_THREAD_MESSAGE: &str = "send_thread_message";
pub const GET_THREAD_STATUS: &str = "get_thread_status";

pub const READ_THREAD: &str = "read_thread";
pub const SEARCH_THREADS: &str = "search_threads";
pub const STOP_THREAD: &str = "stop_thread";
pub const DELETE_WORKTREE: &str = "delete_worktree";

/// Read visible messages in chronological order. Use list_threads for IDs, including archived threads.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadZedThread {
    pub thread_id: String,
    #[serde(default)]
    pub include_tool_calls: bool,
    /// Maximum entries (1–100, default 25).
    pub limit: Option<usize>,
    /// Next cursor returned with the same thread and filters.
    pub cursor: Option<usize>,
}

/// Search visible user and assistant messages in active and archived threads. Dates filter thread activity.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchZedThreads {
    /// Case-insensitive substring.
    pub query: String,
    /// Defaults to the caller's project.
    pub project_id: Option<String>,
    /// Inclusive RFC 3339 timestamp.
    pub since: Option<String>,
    /// Exclusive RFC 3339 timestamp.
    pub before: Option<String>,
    /// Continue scanning with the same filters, even if the previous page had no matches.
    pub cursor: Option<String>,
}

/// Request cancellation of another running Zed thread. Does not archive it.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopZedThread {
    pub thread_id: String,
}

/// Delete a clean, merged, inactive local linked Git worktree.
/// A worktree on a tip of the main checkout's branch that was later amended or rebased counts as merged.
/// Permanently deletes its Git-ignored files, such as .env, and closes its idle terminals.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteZedWorktree {
    /// Handle from list_worktrees, create_worktree or create_thread.
    pub worktree: String,
}

/// Create a linked Git worktree in a Zed sidebar project in the background.
/// Returns the worktree handle and checkout paths.
#[derive(Clone, Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateZedWorktree {
    /// Project ID from list_projects. Defaults to the calling thread's project.
    pub project_id: Option<String>,
    /// Optional name for the worktree directory. Defaults to a generated name.
    pub worktree_name: Option<String>,
    /// Branch, tag, or commit to check out. Defaults to HEAD.
    pub base_ref: Option<String>,
}

/// Start an independent Zed thread in the background and submit its first prompt.
/// The result includes the sidebar thread ID
/// and indicates whether the agent confirmed acceptance of the prompt.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateZedThread {
    /// Short title shown in the Zed sidebar.
    pub title: String,
    /// Initial prompt. Include the context the new thread needs.
    pub prompt: String,
    /// Optional handoff notes supplied by the caller.
    pub context: Option<String>,
    /// Paths relative to a target project root. Sends file links without embedding file contents.
    #[serde(default)]
    pub files: Vec<String>,
    /// Project ID from list_projects. Defaults to the calling thread's project, including No Project.
    /// Omit when supplying a worktree handle.
    pub project_id: Option<String>,
    /// Agent ID from list_agents_and_models. Defaults to the calling agent.
    pub agent: Option<String>,
    /// Model ID. Use provider/model for Zed Agent or the model ID advertised by the ACP agent.
    /// Defaults to the agent's configured model.
    pub model: Option<String>,
    /// Reasoning level ID advertised for the selected model. Zed Agent also accepts
    /// "on" or "off" when the model supports that setting. Omit to use the agent's defaults.
    pub reasoning_effort: Option<String>,
    /// Handle returned by create_worktree or list_worktrees in this session.
    pub worktree: Option<String>,
    /// Create a fresh git worktree before starting the thread.
    #[serde(default)]
    pub use_new_worktree: bool,
    /// Optional directory name when use_new_worktree is true.
    pub worktree_name: Option<String>,
    /// Optional branch, tag, or commit when use_new_worktree is true.
    pub base_ref: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListZedAgents {}

/// List Zed sidebar projects and their IDs for create_thread and create_worktree.
/// Use the No Project entry to create a thread without a project folder.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListZedProjects {}

/// List submitted Zed threads in a sidebar project. Returns thread IDs for get_thread_status and send_thread_message.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListZedThreads {
    /// True lists archived threads only. Defaults to active threads.
    #[serde(default)]
    pub archived: bool,
    /// ID from list_projects. Defaults to the caller's project, including No Project.
    pub project_id: Option<String>,
    /// Case-insensitive title substring.
    pub query: Option<String>,
    /// Worktree handle returned by list_worktrees or create_worktree.
    pub worktree: Option<String>,
    /// Maximum number of results (1–100, defaults to 25).
    pub limit: Option<usize>,
    /// Opaque next_cursor from the previous page with the same filters.
    pub cursor: Option<String>,
}

/// List main and linked Git checkouts in a sidebar project. Pass a returned worktree handle to create_thread to reuse a checkout.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListZedWorktrees {
    /// ID from list_projects. Defaults to the caller's project.
    pub project_id: Option<String>,
}

/// Send a follow-up to another Zed thread. Immediate delivery returns a turn ID for get_thread_status.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendZedThreadMessage {
    /// Sidebar thread ID from create_thread or list_threads.
    pub thread_id: String,
    pub message: String,
    /// Queue behind an active turn instead of failing. Queued messages have no turn ID.
    #[serde(default)]
    pub queue: bool,
    /// Paths relative to a target project root. Sends file links without embedding file contents.
    #[serde(default)]
    pub files: Vec<String>,
}

/// Read a Zed thread's activity or a specific turn's outcome and reply.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetZedThreadStatus {
    /// Sidebar thread ID from create_thread or list_threads.
    pub thread_id: String,
    /// Turn ID from create_thread or send_thread_message.
    pub turn_id: Option<String>,
    /// Maximum time to wait for completion, an error, or a request for user input (0–20000 ms).
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
pub enum ZedWorkspaceToolCall {
    ListAgentsAndModels(ListZedAgents),
    ListProjects(ListZedProjects),
    CreateWorktree(CreateZedWorktree),
    CreateThread(CreateZedThread),
    ListThreads(ListZedThreads),
    ListWorktrees(ListZedWorktrees),
    SendThreadMessage(SendZedThreadMessage),
    GetThreadStatus(GetZedThreadStatus),
    ReadThread(ReadZedThread),
    SearchThreads(SearchZedThreads),
    StopThread(StopZedThread),
    DeleteWorktree(DeleteZedWorktree),
}

type WorkspaceToolReply = oneshot::Sender<Result<Value>>;

#[derive(Clone)]
pub struct ZedWorkspaceTools {
    requests: async_channel::Sender<(ZedWorkspaceToolCall, WorkspaceToolReply)>,
}

impl ZedWorkspaceTools {
    pub fn new(
        run: impl Fn(ZedWorkspaceToolCall, &mut App) -> Task<Result<Value>> + 'static,
        cx: &mut App,
    ) -> Self {
        let (requests, receiver) =
            async_channel::bounded::<(ZedWorkspaceToolCall, WorkspaceToolReply)>(16);
        cx.spawn(async move |cx| {
            receiver
                .for_each_concurrent(16, |(call, mut reply)| {
                    let cx = cx.clone();
                    let run = &run;
                    async move {
                        if reply.is_canceled() {
                            return;
                        }
                        let task = cx.update(|cx| run(call, cx));
                        if let future::Either::Left((result, _)) =
                            future::select(task, reply.cancellation()).await
                        {
                            if reply.send(result).is_err() {
                                log::debug!("Zed workspace tool request was cancelled");
                            }
                        }
                    }
                    .boxed_local()
                })
                .await;
        })
        .detach();
        Self { requests }
    }

    pub async fn call(&self, call: ZedWorkspaceToolCall) -> Result<Value> {
        let (reply, result) = oneshot::channel();
        self.requests
            .try_send((call, reply))
            .map_err(|_| anyhow::anyhow!("Zed workspace tools are unavailable or busy"))?;
        result.await.context("Zed workspace tool request closed")?
    }
}
