use acp_thread::{ReadZedThread, SearchZedThreads};
use agent::{AgentMessageContent, Message, ThreadStore, UserMessageContent, ZED_AGENT_ID};

use super::*;

#[derive(serde::Serialize)]
struct Entry {
    role: &'static str,
    text: String,
}

fn live_history(thread: &AcpThread, tools: bool, cx: &App) -> Vec<Entry> {
    thread
        .entries()
        .iter()
        .filter_map(|entry| {
            let (role, text) = match entry {
                AgentThreadEntry::UserMessage(message) if !message.indented => (
                    "user",
                    message
                        .content
                        .blocks()
                        .filter(|block| block.embedded_resource().is_none())
                        .map(|block| block.to_markdown(cx))
                        .collect::<String>(),
                ),
                AgentThreadEntry::AssistantMessage(message)
                    if !message.indented && !message.is_subagent_output =>
                {
                    let mut text = String::new();
                    for chunk in &message.chunks {
                        if let AssistantMessageChunk::Message { block, .. } = chunk {
                            text.extend(block.blocks().filter_map(|block| block.text_content(cx)));
                        }
                    }
                    ("assistant", text)
                }
                AgentThreadEntry::ToolCall(call) if tools => {
                    ("tool", call.label.read(cx).source().to_string())
                }
                _ => return None,
            };
            (!text.is_empty()).then_some(Entry { role, text })
        })
        .collect()
}

impl WorkspaceToolSession {
    async fn history(&self, id: ThreadId, tools: bool, cx: &mut AsyncApp) -> Result<Vec<Entry>> {
        let (metadata, group) = cx.update(|cx| self.readable_thread(id, cx))?;
        if let Some(entries) = cx.update(|cx| {
            let (_, view) = self.live_thread(id, &group, cx)?;
            let thread = view.read(cx).root_thread(cx)?;
            Some(live_history(thread.read(cx), tools, cx))
        }) {
            return Ok(entries);
        }
        let session = metadata
            .session_id
            .clone()
            .context("Missing thread session")?;
        if metadata.agent_id != *ZED_AGENT_ID {
            let load = cx.update(|cx| {
                let (_, workspace) = self
                    .workspace_for_paths(&group, metadata.folder_paths(), cx)
                    .context("Open this external thread's workspace to read its history")?;
                let workspace = workspace.read(cx);
                let panel = workspace
                    .panel::<AgentPanel>(cx)
                    .context("Agent panel unavailable")?;
                let connections = panel.read(cx).connection_store().read(cx);
                let agent = Agent::from(metadata.agent_id.clone());
                let entry = connections
                    .entry(&agent)
                    .context("Agent is not connected in this workspace")?;
                let crate::agent_connection_store::AgentConnectionEntry::Connected(state) =
                    entry.read(cx)
                else {
                    anyhow::bail!("Agent is not connected in this workspace");
                };
                let connection = state.connection.clone();
                ensure!(
                    connection.supports_load_session(),
                    "Agent cannot load historical messages"
                );
                anyhow::Ok(connection.load_session(
                    session.clone(),
                    workspace.project().clone(),
                    metadata.folder_paths().clone(),
                    metadata.title.clone(),
                    cx,
                ))
            })?;
            let thread = load
                .with_timeout(Duration::from_secs(10), cx.background_executor())
                .await
                .context("Agent history timed out")??;
            return cx.update(|cx| {
                let (current, _) = self.readable_thread(id, cx)?;
                ensure!(
                    current.session_id.as_ref() == Some(&session)
                        && current.agent_id == metadata.agent_id
                        && current.folder_paths() == metadata.folder_paths(),
                    "Thread changed while reading"
                );
                Ok(live_history(thread.read(cx), tools, cx))
            });
        }
        let saved = cx
            .update(|cx| {
                ThreadStore::global(cx)
                    .update(cx, |store, cx| store.load_thread(session.clone(), cx))
            })
            .await?
            .context("No saved thread history")?;
        let (current, _) = cx.update(|cx| self.readable_thread(id, cx))?;
        ensure!(
            current.session_id.as_ref() == Some(&session) && current.agent_id == metadata.agent_id,
            "Thread changed while reading"
        );
        Ok(saved_history(&saved.messages, tools))
    }

    pub(in super::super) async fn read_thread(
        &self,
        request: ReadZedThread,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let id = request
            .thread_id
            .parse::<ThreadId>()
            .context("Invalid Zed thread ID")?;
        let limit = request.limit.unwrap_or(25);
        ensure!(
            (1..=100).contains(&limit),
            "limit must be between 1 and 100"
        );
        self.thread_store(cx).await?;
        let parent = self.view.read_with(cx, |view, _| view.thread_id)?;
        let pending = cx.update(|cx| crate::coordinators::pending_result(parent, id, cx));
        let entries = self.history(id, request.include_tool_calls, cx).await?;
        let start = request.cursor.unwrap_or_default();
        ensure!(start <= entries.len(), "Invalid read_thread cursor");
        let end = (start + limit).min(entries.len());
        if let Some(event) = pending
            && end == entries.len()
        {
            let messages = &entries[start..end];
            let reply = messages
                .rsplit(|entry| entry.role == "user")
                .next()
                .unwrap_or_default()
                .iter()
                .filter(|entry| entry.role == "assistant")
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            cx.update(|cx| crate::coordinators::read_result(parent, event, &reply, cx));
        }
        Ok(
            json!({"thread_id": request.thread_id, "messages": &entries[start..end], "next_cursor": (end < entries.len()).then_some(end)}),
        )
    }

    pub(in super::super) async fn search_threads(
        &self,
        request: SearchZedThreads,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        const PAGE_SIZE: usize = 25;
        let query = request.query.trim().to_lowercase();
        ensure!(!query.is_empty(), "A search query is required");
        let since = request
            .since
            .as_deref()
            .map(str::parse::<DateTime<Utc>>)
            .transpose()?;
        let before = request
            .before
            .as_deref()
            .map(str::parse::<DateTime<Utc>>)
            .transpose()?;
        ensure!(
            since.zip(before).is_none_or(|(start, end)| start < end),
            "since must precede before"
        );
        let store = self.thread_store(cx).await?;
        let (group, candidates, next_cursor) = cx.update(|cx| {
            let group = self.project_key(request.project_id.as_deref(), cx)?;
            let (entries, next_cursor) = thread_page(
                store.read(cx).entries().filter(|entry| {
                    let activity = last_activity(entry);
                    matches_group(entry, &group)
                        && since.is_none_or(|start| activity >= start)
                        && before.is_none_or(|end| activity < end)
                }),
                request.cursor.as_deref(),
                PAGE_SIZE,
            )?;
            let ids = entries
                .into_iter()
                .map(|entry| entry.thread_id)
                .collect::<Vec<_>>();
            anyhow::Ok((group, ids, next_cursor))
        })?;
        let mut matches = Vec::new();
        let mut unavailable = Vec::new();
        for id in candidates {
            self.thread_projects.borrow_mut().insert(id, group.clone());
            match self.history(id, false, cx).await {
                Ok(entries) => {
                    if let Some((index, entry)) = entries
                        .iter()
                        .enumerate()
                        .find(|(_, entry)| entry.text.to_lowercase().contains(&query))
                    {
                        let (metadata, _) = cx.update(|cx| self.readable_thread(id, cx))?;
                        matches.push(json!({
                            "thread_id": id.to_key_string(),
                            "title": metadata.display_title(),
                            "archived": metadata.archived,
                            "last_activity": last_activity(&metadata),
                            "cursor": index,
                            "role": entry.role,
                            "preview": entry.text.chars().take(300).collect::<String>(),
                        }));
                    }
                }
                Err(error) => unavailable
                    .push(json!({"thread_id": id.to_key_string(), "error":error.to_string()})),
            }
        }
        ensure!(
            cx.update(|cx| self.group_is_visible(&group, cx))?,
            "The selected project is no longer visible"
        );
        Ok(json!({"matches": matches, "unavailable": unavailable, "next_cursor": next_cursor}))
    }
}

fn saved_history(messages: &[std::sync::Arc<Message>], tools: bool) -> Vec<Entry> {
    let mut entries = Vec::new();
    for message in messages {
        match message.as_ref() {
            Message::User(message) => {
                let mut text = String::new();
                for chunk in &*message.content {
                    match chunk {
                        UserMessageContent::Text(value) => text.push_str(value),
                        UserMessageContent::Mention { uri, .. } => {
                            text.push_str(&uri.as_link().to_string())
                        }
                        UserMessageContent::Image(_) => text.push_str("`Image`"),
                    }
                }
                if !text.is_empty() {
                    entries.push(Entry { role: "user", text });
                }
            }
            Message::Agent(message) => {
                for chunk in message.content() {
                    match chunk {
                        AgentMessageContent::Text(text) => entries.push(Entry {
                            role: "assistant",
                            text: text.clone(),
                        }),
                        AgentMessageContent::ToolUse(call) if tools => entries.push(Entry {
                            role: "tool",
                            text: call.name.to_string(),
                        }),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    entries
}

#[test]
fn saved_history_excludes_attachment_contents_and_empty_markers() {
    let prompt = |content: Vec<UserMessageContent>| {
        std::sync::Arc::new(Message::User(agent::UserMessage {
            id: acp_thread::ClientUserMessageId::new(),
            content: content.into(),
        }))
    };
    let messages = [
        prompt(Vec::new()),
        prompt(vec![UserMessageContent::Mention {
            uri: acp_thread::MentionUri::File {
                abs_path: "/project/notes.txt".into(),
            },
            content: "private file contents".into(),
        }]),
    ];
    let entries = saved_history(&messages, false);
    assert_eq!(entries.len(), 1);
    assert!(entries[0].text.contains("notes.txt"));
    assert!(!entries[0].text.contains("private"));
}
