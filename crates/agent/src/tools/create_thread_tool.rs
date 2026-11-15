use std::sync::Arc;

use acp_thread::{
    CREATE_THREAD, CREATE_WORKTREE, CreateZedThread, CreateZedWorktree, DELETE_WORKTREE,
    DeleteZedWorktree, GET_THREAD_STATUS, GetZedThreadStatus, LIST_PROJECTS, LIST_THREADS,
    LIST_WORKTREES, ListZedProjects, ListZedThreads, ListZedWorktrees, READ_THREAD, ReadZedThread,
    SEARCH_THREADS, SEND_THREAD_MESSAGE, STOP_THREAD, SearchZedThreads, SendZedThreadMessage,
    StopZedThread, ZedWorkspaceToolCall,
};
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{AgentTool, ToolCallEventStream, ToolInput};

pub struct CreateThreadTool;

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub struct WorkspaceToolOutput(Value);

impl From<WorkspaceToolOutput> for LanguageModelToolResultContent {
    fn from(output: WorkspaceToolOutput) -> Self {
        output.0.to_string().into()
    }
}

impl AgentTool for CreateThreadTool {
    type Input = CreateZedThread;
    type Output = WorkspaceToolOutput;

    const NAME: &'static str = CREATE_THREAD;

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(&self, input: Result<Self::Input, Value>, _: &mut App) -> SharedString {
        input
            .map(|input| format!("Create thread: {}", input.title).into())
            .unwrap_or_else(|_| "Create thread".into())
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        events: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        run_workspace_tool(input, events, ZedWorkspaceToolCall::CreateThread, cx)
    }
}

pub struct CreateWorktreeTool;

impl AgentTool for CreateWorktreeTool {
    type Input = CreateZedWorktree;
    type Output = WorkspaceToolOutput;

    const NAME: &'static str = CREATE_WORKTREE;

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(&self, _: Result<Self::Input, Value>, _: &mut App) -> SharedString {
        "Create Git worktree".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        events: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        run_workspace_tool(input, events, ZedWorkspaceToolCall::CreateWorktree, cx)
    }
}

pub struct ListProjectsTool;

impl AgentTool for ListProjectsTool {
    type Input = ListZedProjects;
    type Output = WorkspaceToolOutput;

    const NAME: &'static str = LIST_PROJECTS;

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(&self, _: Result<Self::Input, Value>, _: &mut App) -> SharedString {
        "List Zed projects".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        events: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        run_workspace_tool(input, events, ZedWorkspaceToolCall::ListProjects, cx)
    }
}

macro_rules! workspace_tool {
    ($tool:ident, $input:ty, $name:ident, $call:ident, $title:literal) => {
        pub struct $tool;

        impl AgentTool for $tool {
            type Input = $input;
            type Output = WorkspaceToolOutput;

            const NAME: &'static str = $name;

            fn kind() -> acp::ToolKind {
                acp::ToolKind::Other
            }

            fn initial_title(&self, _: Result<Self::Input, Value>, _: &mut App) -> SharedString {
                $title.into()
            }

            fn run(
                self: Arc<Self>,
                input: ToolInput<Self::Input>,
                events: ToolCallEventStream,
                cx: &mut App,
            ) -> Task<Result<Self::Output, Self::Output>> {
                run_workspace_tool(input, events, ZedWorkspaceToolCall::$call, cx)
            }
        }
    };
}

workspace_tool!(
    ListThreadsTool,
    ListZedThreads,
    LIST_THREADS,
    ListThreads,
    "List Zed threads"
);
workspace_tool!(
    ListWorktreesTool,
    ListZedWorktrees,
    LIST_WORKTREES,
    ListWorktrees,
    "List Git worktrees"
);
workspace_tool!(
    SendThreadMessageTool,
    SendZedThreadMessage,
    SEND_THREAD_MESSAGE,
    SendThreadMessage,
    "Send Zed thread message"
);
workspace_tool!(
    ReadThreadTool,
    ReadZedThread,
    READ_THREAD,
    ReadThread,
    "Read Zed thread"
);
workspace_tool!(
    SearchThreadsTool,
    SearchZedThreads,
    SEARCH_THREADS,
    SearchThreads,
    "Search Zed threads"
);
workspace_tool!(
    StopThreadTool,
    StopZedThread,
    STOP_THREAD,
    StopThread,
    "Stop Zed thread"
);
workspace_tool!(
    DeleteWorktreeTool,
    DeleteZedWorktree,
    DELETE_WORKTREE,
    DeleteWorktree,
    "Delete Git worktree"
);
workspace_tool!(
    GetThreadStatusTool,
    GetZedThreadStatus,
    GET_THREAD_STATUS,
    GetThreadStatus,
    "Get Zed thread status"
);

fn run_workspace_tool<T: serde::de::DeserializeOwned + 'static>(
    input: ToolInput<T>,
    events: ToolCallEventStream,
    into_call: impl FnOnce(T) -> ZedWorkspaceToolCall + 'static,
    cx: &mut App,
) -> Task<Result<WorkspaceToolOutput, WorkspaceToolOutput>> {
    let tools = events.zed_workspace_tools(cx);
    cx.spawn(async move |_| {
        let call = async {
            let tools = tools.ok_or_else(|| anyhow::anyhow!("Zed workspace is unavailable"))?;
            let input = input.recv().await?;
            tools.call(into_call(input)).await
        };
        let result = futures::select_biased! {
            _ = events.cancelled_by_user().fuse() => Err(anyhow::anyhow!("Request cancelled")),
            result = call.fuse() => result,
        };
        match result {
            Ok(value) if value.get("error").is_some() => Err(WorkspaceToolOutput(value)),
            Ok(value) => Ok(WorkspaceToolOutput(value)),
            Err(error) => Err(WorkspaceToolOutput(json!({"error": format!("{error:#}")}))),
        }
    })
}
