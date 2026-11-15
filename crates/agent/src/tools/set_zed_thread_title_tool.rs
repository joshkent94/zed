use std::sync::Arc;

use acp_thread::ThreadTitleSetter;
use agent_client_protocol::v2::schema as acp;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{AgentTool, ToolCallEventStream, ToolInput};

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetZedThreadTitleInput {
    pub title: String,
}

pub struct SetZedThreadTitleTool(pub ThreadTitleSetter);

impl AgentTool for SetZedThreadTitleTool {
    type Input = SetZedThreadTitleInput;
    type Output = String;
    const NAME: &'static str = ThreadTitleSetter::TOOL_NAME;

    fn description() -> SharedString {
        ThreadTitleSetter::DESCRIPTION.into()
    }

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        _: anyhow::Result<Self::Input, serde_json::Value>,
        _: &mut App,
    ) -> SharedString {
        "Rename Zed thread".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        cx.spawn(async move |_| {
            let input = input.recv().await.map_err(|error| error.to_string())?;
            self.0
                .rename(input.title)
                .await
                .map_err(|error| error.to_string())
        })
    }
}
