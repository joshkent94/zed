use acp_thread::{ListZedAgents, ZedWorkspaceToolCall};
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::Arc;

use crate::{AgentTool, AvailableAgents, ThreadEnvironment, ToolCallEventStream, ToolInput};

/// List the agents and models available for use with the `create_thread` and
/// `spawn_agent` tools.
///
/// The result may include external agents. The `spawn_agent` tool creates a
/// native Zed subagent, so its `model` must be an exact `models[].id` from the
/// agent entry where `is_native` is `true`.
///
/// Call this before either tool if you need to pick a specific agent or a
/// non-default model (for example, to use a cheaper model for bulk work). If
/// you're happy with the user's current defaults, you don't need to call this.
/// Zed starts a temporary session for each ACP agent and closes it after
/// reading its model and reasoning options.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct ListAgentsAndModelsToolInput {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ListAgentsAndModelsToolOutput {
    Success(AvailableAgents),
    Error { error: String },
}

impl From<ListAgentsAndModelsToolOutput> for LanguageModelToolResultContent {
    fn from(output: ListAgentsAndModelsToolOutput) -> Self {
        serde_json::to_string(&output)
            .unwrap_or_else(|e| format!("Failed to serialize list_agents_and_models output: {e}"))
            .into()
    }
}

pub struct ListAgentsAndModelsTool {
    environment: Rc<dyn ThreadEnvironment>,
}

impl ListAgentsAndModelsTool {
    pub fn new(environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self { environment }
    }
}

impl AgentTool for ListAgentsAndModelsTool {
    type Input = ListAgentsAndModelsToolInput;
    type Output = ListAgentsAndModelsToolOutput;

    const NAME: &'static str = acp_thread::LIST_AGENTS_AND_MODELS;

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "List agents and models".into()
    }

    fn run(
        self: Arc<Self>,
        _input: ToolInput<Self::Input>,
        events: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let tools = events.zed_workspace_tools(cx);
        let environment = self.environment.clone();
        cx.spawn(async move |cx| {
            let result = if let Some(tools) = tools {
                let call = async {
                    let value = tools
                        .call(ZedWorkspaceToolCall::ListAgentsAndModels(ListZedAgents {}))
                        .await?;
                    Ok(serde_json::from_value(value)?)
                };
                futures::select_biased! {
                    _ = events.cancelled_by_user().fuse() => Err(anyhow::anyhow!("Request cancelled")),
                    result = call.fuse() => result,
                }
            } else {
                cx.update(|cx| environment.list_available_agents(cx))
            };
            match result {
                Ok(agents) => Ok(ListAgentsAndModelsToolOutput::Success(agents)),
                Err(error) => Err(ListAgentsAndModelsToolOutput::Error {
                    error: format!("{error:#}"),
                }),
            }
        })
    }
}
