use std::collections::VecDeque;

use acp_thread::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, AssistantMessageChunk, ForegroundActivity,
    GetZedThreadStatus, ListZedThreads, MessageIdentity, SendZedThreadMessage, SubmissionId,
    SubmissionState,
};
use chrono::{DateTime, Utc};
use collections::HashSet;
use gpui::{AppContext, Context as EntityContext, Global, Subscription, Window};

use super::super::thread_view::{ThreadView, WorkspacePrompt};
use super::*;
use crate::thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore};

mod history;

const MAX_TRACKED_TURNS: usize = 32;
const MAX_RESPONSE_BYTES: usize = 16 * 1024;

#[derive(Clone, Default)]
pub(super) struct WorkspaceTurns(Rc<RefCell<VecDeque<TrackedTurn>>>);

#[derive(Clone)]
struct TrackedTurn {
    id: String,
    thread_id: ThreadId,
    observation: Entity<TurnObservation>,
}

#[derive(Default)]
struct WorkspaceSendClaims(Rc<RefCell<HashSet<ThreadId>>>);

impl Global for WorkspaceSendClaims {}

pub(crate) struct SendClaim {
    thread_id: ThreadId,
    claims: Rc<RefCell<HashSet<ThreadId>>>,
}

impl SendClaim {
    pub(crate) fn acquire(thread_id: ThreadId, cx: &mut App) -> Result<Self> {
        let claims = cx.default_global::<WorkspaceSendClaims>().0.clone();
        ensure!(
            claims.borrow_mut().insert(thread_id),
            "The target Zed thread is busy receiving another message"
        );
        Ok(Self { thread_id, claims })
    }
}

impl Drop for SendClaim {
    fn drop(&mut self) {
        self.claims.borrow_mut().remove(&self.thread_id);
    }
}

impl WorkspaceToolSession {
    async fn thread_store(&self, cx: &mut AsyncApp) -> Result<Entity<ThreadMetadataStore>> {
        let store = cx.update(|cx| {
            self.origin(cx)?;
            ThreadMetadataStore::try_global(cx).context("Zed thread metadata is unavailable")
        })?;
        store.read_with(cx, |store, _| store.reload_task()).await;
        ensure!(
            store.read_with(cx, |store, _| store.is_loaded()),
            "Zed thread metadata could not be loaded"
        );
        Ok(store)
    }

    pub(super) async fn list_threads(
        &self,
        request: ListZedThreads,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let store = self.thread_store(cx).await?;
        let (rows, next_cursor) = cx.update(|cx| {
            let worktree = request
                .worktree
                .as_deref()
                .map(|handle| self.checkout(handle))
                .transpose()?;
            let group = match &worktree {
                Some(worktree) if request.project_id.is_none() => {
                    ensure!(
                        self.group_is_visible(&worktree.group, cx)?,
                        "The worktree's project is no longer in the sidebar"
                    );
                    worktree.group.clone()
                }
                _ => self.project_key(request.project_id.as_deref(), cx)?,
            };
            if let Some(worktree) = &worktree {
                ensure!(
                    group.matches_identity(&worktree.group),
                    "The worktree belongs to a different sidebar project"
                );
            }
            let limit = request.limit.unwrap_or(25);
            ensure!(
                (1..=100).contains(&limit),
                "limit must be between 1 and 100"
            );
            let query = request.query.as_ref().map(|query| query.to_lowercase());
            let paths = worktree.as_ref().map(|worktree| &worktree.paths);
            let (threads, next_cursor) = thread_page(
                store.read(cx).entries().filter(|entry| {
                    entry.archived == request.archived
                        && matches_project(entry, &group, paths)
                        && query.as_ref().is_none_or(|query| {
                            entry.display_title().to_lowercase().contains(query)
                        })
                }),
                request.cursor.as_deref(),
                limit,
            )?;
            let mut authorized = self.thread_projects.borrow_mut();
            let threads = threads
                .into_iter()
                .map(|entry| {
                    let id = entry.thread_id.to_key_string();
                    let thread_group = if worktree.is_some() {
                        ProjectGroupKey::from_worktree_paths(
                            &entry.worktree_paths,
                            group.host().cloned(),
                        )
                    } else {
                        group.clone()
                    };
                    let view = self
                        .live_thread(entry.thread_id, &thread_group, cx)
                        .map(|(_, view)| view);
                    let thread = view.as_ref().and_then(|view| view.read(cx).root_thread(cx));
                    let model = view.as_ref().and_then(|view| {
                        match view.read(cx).prepared_model_settings(cx).selection? {
                            InitialModelSelection::Native {
                                provider, model, ..
                            } => Some(format!("{}/{}", provider.0, model.0)),
                            InitialModelSelection::Legacy(model) => Some(model.to_string()),
                            InitialModelSelection::Requested { model, .. } => model,
                            InitialModelSelection::Config(_) => view
                                .read(cx)
                                .root_thread_view()?
                                .read(cx)
                                .config_options_view
                                .as_ref()?
                                .read(cx)
                                .current_model_id(),
                        }
                    });
                    authorized.insert(entry.thread_id, thread_group);
                    let parent = db::kvp::KeyValueStore::global(cx)
                        .scoped("agent_thread_parents")
                        .read(&id)
                        .log_err()
                        .flatten();
                    let saved = if model.is_none() && entry.agent_id == *agent::ZED_AGENT_ID {
                        entry.session_id.clone()
                    } else {
                        None
                    };
                    (
                        entry.thread_id,
                        saved,
                        json!({
                            "thread_id": id,
                            "title": entry.display_title(),
                            "agent_id": entry.agent_id.to_string(),
                            "paths": display_paths(entry.folder_paths()),
                            "last_activity": last_activity(entry),
                            "loaded": thread.is_some(),
                            "archived": entry.archived,
                            "status": activity(thread.as_ref().map(|thread| thread.read(cx))),
                            "model": model,
                            "parent_thread_id": parent,
                        }),
                    )
                })
                .collect::<Vec<_>>();
            anyhow::Ok((threads, next_cursor))
        })?;
        let mut threads = Vec::with_capacity(rows.len());
        for (id, session, mut row) in rows {
            if let Some(session) = session {
                let saved = cx
                    .update(|cx| {
                        agent::ThreadStore::global(cx)
                            .update(cx, |store, cx| store.load_thread(session.clone(), cx))
                    })
                    .await;
                if let Some(model) = saved.log_err().flatten().and_then(|thread| thread.model) {
                    let (current, _) = cx.update(|cx| self.readable_thread(id, cx))?;
                    ensure!(
                        current.session_id.as_ref() == Some(&session),
                        "Thread changed while listing"
                    );
                    row["model"] = json!(format!("{}/{}", model.provider, model.model));
                }
            }
            threads.push(row);
        }
        Ok(json!({"threads": threads, "next_cursor": next_cursor}))
    }

    fn authorized_thread(
        &self,
        id: ThreadId,
        cx: &App,
    ) -> Result<(ThreadMetadata, ProjectGroupKey)> {
        let target = self.readable_thread(id, cx)?;
        ensure!(!target.0.archived, "Archived threads are read-only");
        Ok(target)
    }

    fn readable_thread(&self, id: ThreadId, cx: &App) -> Result<(ThreadMetadata, ProjectGroupKey)> {
        let group = self.project_key(None, cx)?;
        let entry = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(id))
            .filter(|entry| !entry.is_draft())
            .context("Zed thread is unavailable. Call list_threads for current thread IDs")?;
        if matches_group(entry, &group) {
            return Ok((entry.clone(), group));
        }
        let associated_group = self.thread_projects.borrow().get(&id).cloned();
        if let Some(group) = associated_group
            && self.group_is_visible(&group, cx)?
            && matches_group(entry, &group)
        {
            return Ok((entry.clone(), group));
        }
        anyhow::bail!(
            "Zed thread is outside the selected project. Call list_threads with its project ID"
        )
    }

    fn live_thread(
        &self,
        id: ThreadId,
        group: &ProjectGroupKey,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<ConversationView>)> {
        self.windows(cx).find_map(|window| {
            window.read(cx).ok()?.workspaces().find_map(|workspace| {
                let workspace = workspace.read(cx);
                if !workspace.project_group_key(cx).matches_identity(group) {
                    return None;
                }
                let view = workspace
                    .panel::<AgentPanel>(cx)?
                    .read(cx)
                    .conversation_view_for_id(&id, cx)?
                    .clone();
                Some((window, view))
            })
        })
    }

    pub(super) fn stop_thread(
        &self,
        request: acp_thread::StopZedThread,
        cx: &mut App,
    ) -> Result<Value> {
        let id = request
            .thread_id
            .parse::<ThreadId>()
            .context("Invalid Zed thread ID")?;
        ensure!(
            self.view.read_with(cx, |view, _| view.thread_id)? != id,
            "Cannot stop the calling thread"
        );
        let (_, group) = self.authorized_thread(id, cx)?;
        let (_, view) = self
            .live_thread(id, &group, cx)
            .context("The target thread is not loaded")?;
        let view = view
            .read(cx)
            .root_thread_view()
            .context("The target thread is not connected")?;
        ensure!(
            matches!(
                activity(Some(view.read(cx).thread.read(cx))),
                "running" | "waiting_for_input" | "submitted"
            ),
            "The target thread is not running"
        );
        view.update(cx, |view, cx| view.cancel_generation(cx));
        Ok(json!({"thread_id": request.thread_id, "status":"cancellation_requested"}))
    }

    pub(super) async fn send_thread_message(
        &self,
        request: SendZedThreadMessage,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        ensure!(
            !request.message.trim().is_empty(),
            "A follow-up message is required"
        );
        let id = request
            .thread_id
            .parse::<ThreadId>()
            .context("Invalid Zed thread ID")?;
        let (metadata, group, live, _claim, reservation) = cx.update(|cx| {
            ensure!(
                self.view.read_with(cx, |view, _| view.thread_id)? != id,
                "Send follow-ups to another Zed thread"
            );
            let (metadata, group) = self.authorized_thread(id, cx)?;
            let live = self.live_thread(id, &group, cx);
            let reservation = crate::coordinators::reserve_follow_up(id, cx)?;
            let claim = SendClaim::acquire(id, cx)?;
            Ok::<_, anyhow::Error>((metadata, group, live, claim, reservation))
        })?;
        let (window, view) = if let Some(live) = live {
            live
        } else {
            let (window, workspace) = self
                .open_workspace(&group, metadata.folder_paths(), cx)
                .await?;
            let panel = Self::load_panel(window, &workspace, cx).await?;
            let view = cx.update(|cx| {
                self.authorized_thread(id, cx)?;
                self.check_workspace(window, &workspace, cx)?;
                let window_handle: AnyWindowHandle = window.into();
                window_handle.update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.resume_workspace_tool_thread(&metadata, window, cx)
                    })
                })?
            })?;
            (window, view)
        };
        cx.update(|cx| {
            let window_handle: AnyWindowHandle = window.into();
            window_handle.update(cx, |_, window, cx| {
                view.update(cx, |view, cx| {
                    if view.has_load_error() {
                        view.reset(window, cx);
                    }
                })
            })
        })?;
        wait_for_session(&view, cx).await?;
        if !request.files.is_empty() {
            view.read_with(cx, |view, cx| {
                view.project().read(cx).wait_for_initial_scan(cx)
            })
            .await;
        }
        let submission = cx.update(|cx| {
            let (current, current_group) = self.authorized_thread(id, cx)?;
            let current_live = self.live_thread(id, &group, cx);
            ensure!(
                current_group.matches_identity(&group)
                    && current.folder_paths() == metadata.folder_paths()
                    && current.agent_id == metadata.agent_id
                    && current.session_id == metadata.session_id
                    && current_live.as_ref().is_some_and(|(current_window, current_view)| {
                        *current_window == window && *current_view == view
                    }),
                "The target Zed thread changed while opening"
            );
            let view = view.read(cx);
            ensure!(!view.needs_authentication(), "The target agent requires sign-in");
            let thread = view.root_thread_view().context(
                "The target agent could not resume this thread. Open it in Zed to see the load error",
            )?;
            let content = prompt_content(thread.read(cx).thread.read(cx), request.message, request.files, cx)?;
            let window_handle: AnyWindowHandle = window.into();
            window_handle.update(cx, |_, window, cx| {
                if request.queue && thread.read(cx).can_queue_workspace_message(cx) {
                    thread.update(cx, |view, cx| {
                        view.add_to_queue(content, Vec::new(), window, cx);
                        if let Some(id) = view.message_queue.last_id()
                            && let Some(entry) = view.message_queue.entry_by_id_mut(id)
                        {
                            entry.from_workspace_tool = true;
                        }
                    });
                    return Ok(None);
                }
                ensure!(thread.read(cx).can_receive_workspace_message(cx),
                    "The target Zed thread is busy, waiting for input, or disconnected");
                self.submit_workspace_prompt(id, &thread, content, true, reservation, window, cx)
                    .map(Some)
            })?
        })?;
        let Some((turn_id, receipt)) = submission else {
            return Ok(json!({"thread_id": request.thread_id, "status": "queued"}));
        };
        let mut result = json!({"thread_id": request.thread_id, "turn_id": turn_id});
        match Self::prompt_status(receipt, cx).await {
            Ok(status) => result["status"] = json!(status),
            Err(error) => result["error"] = json!(format!("{error:#}")),
        }
        Ok(result)
    }

    pub(super) fn submit_workspace_prompt(
        &self,
        thread_id: ThreadId,
        view: &Entity<ThreadView>,
        content: Vec<acp::ContentBlock>,
        follow_up: bool,
        reservation: Option<crate::coordinators::Reservation>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(String, oneshot::Receiver<Result<bool>>)> {
        let turn = self.turns.track(thread_id, cx)?;
        let (receipt, receiver) = oneshot::channel();
        let submission = WorkspacePrompt {
            batch: None,
            reservation,
            receipt,
            observe: Box::new({
                let observation = turn.observation.clone();
                move |thread, id, entry_start, cx| {
                    observation.update(cx, |observation, cx| {
                        observation.subscribe(thread, id, entry_start, cx);
                    });
                }
            }),
            follow_up,
        };
        let sending = view.update(cx, |view, cx| {
            view.send_content_with_submission(
                Task::ready(Ok(Some((content, Vec::new())))),
                false,
                Some(submission),
                None,
                window,
                cx,
            )
        });
        let observation = turn.observation;
        cx.spawn(async move |cx| {
            if let Err(error) = sending.await {
                observation.update(cx, |observation, cx| {
                    if !observation.outcome.is_final() {
                        observation.finish(TurnOutcome::Failed(format!("{error:#}")), cx);
                    }
                });
            }
        })
        .detach();
        Ok((turn.id, receiver))
    }

    pub(super) async fn prompt_status(
        receipt: oneshot::Receiver<Result<bool>>,
        cx: &AsyncApp,
    ) -> Result<&'static str> {
        let timeout = cx.background_executor().timer(Duration::from_secs(5));
        match future::select(receipt, timeout).await {
            future::Either::Left((receipt, _)) => Ok(
                if receipt.context("The prompt submission was interrupted")?? {
                    "accepted"
                } else {
                    "submitted"
                },
            ),
            future::Either::Right(_) => Ok("submitted"),
        }
    }

    pub(super) async fn get_thread_status(
        &self,
        request: GetZedThreadStatus,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let id = request
            .thread_id
            .parse::<ThreadId>()
            .context("Invalid Zed thread ID")?;
        let wait_ms = request.wait_ms.unwrap_or(0);
        ensure!(wait_ms <= 20_000, "wait_ms must be between 0 and 20000");
        let (changed, changes) = async_channel::bounded(1);
        let (turn, _observers) = cx.update(|cx| {
            let (_, group) = self.authorized_thread(id, cx)?;
            ensure!(
                wait_ms == 0 || self.view.read_with(cx, |view, _| view.thread_id)? != id,
                "A Zed thread cannot wait on its own turn"
            );
            let live = self.live_thread(id, &group, cx);
            let turn = self
                .turns
                .get(id, request.turn_id.as_deref())?
                .filter(|turn| {
                    request.turn_id.is_some()
                        || !turn.observation.read(cx).outcome.is_final()
                        || live.is_none()
                });
            let mut observers = Vec::new();
            if wait_ms > 0 {
                if let Some(turn) = &turn {
                    let changed = changed.clone();
                    observers.push(cx.observe(&turn.observation, move |_, _| {
                        signal_status_change(&changed);
                    }));
                }
                if let Some((_, view)) = live {
                    if let Some(thread) = view.read(cx).root_thread(cx) {
                        let activity_changed = changed.clone();
                        observers.push(cx.observe(&thread, move |_, _| {
                            signal_status_change(&activity_changed);
                        }));
                    }
                    observers.push(cx.observe_release(&view, move |_, _| {
                        signal_status_change(&changed);
                    }));
                }
            }
            Ok::<_, anyhow::Error>((turn, observers))
        })?;
        let mut timeout = cx
            .background_executor()
            .timer(Duration::from_millis(wait_ms));
        loop {
            let (mut result, ready) = cx.update(|cx| self.status(id, turn.as_ref(), cx))?;
            if wait_ms == 0 || ready {
                return Ok(result);
            }
            match future::select(Box::pin(changes.recv()), &mut timeout).await {
                future::Either::Left((event, _)) => event?,
                future::Either::Right(_) => {
                    // An event and the deadline can become ready in the same scheduler tick.
                    let (latest, ready) = cx.update(|cx| self.status(id, turn.as_ref(), cx))?;
                    result = latest;
                    result["timed_out"] = json!(!ready);
                    return Ok(result);
                }
            }
        }
    }

    fn status(
        &self,
        id: ThreadId,
        turn: Option<&TrackedTurn>,
        cx: &mut App,
    ) -> Result<(Value, bool)> {
        let (entry, group) = self.authorized_thread(id, cx)?;
        let thread = self
            .live_thread(id, &group, cx)
            .and_then(|(_, view)| view.read(cx).root_thread(cx));
        let thread = thread.as_ref().map(|thread| thread.read(cx));
        let status = activity(thread);
        let mut result = json!({
            "thread_id": id.to_key_string(),
            "title": entry.display_title(),
            "status": status,
        });
        let ready = if let Some(turn) = turn {
            let observation = turn.observation.read(cx);
            result["turn_id"] = json!(turn.id);
            let state = match &observation.outcome {
                TurnOutcome::Pending if status == "waiting_for_input" => "waiting_for_input",
                TurnOutcome::Pending if status == "running" => "running",
                TurnOutcome::Pending => "submitted",
                TurnOutcome::Completed(reply) => {
                    set_reply(&mut result, reply);
                    "completed"
                }
                TurnOutcome::Failed(error) => {
                    result["turn_error"] = json!(error);
                    "failed"
                }
                TurnOutcome::Cancelled => "cancelled",
                TurnOutcome::Disconnected => "disconnected",
                TurnOutcome::Unconfirmed => "unknown",
            };
            result["turn_status"] = json!(state);
            observation.outcome.is_final() || state == "waiting_for_input"
        } else {
            if let Some(thread) = thread.filter(|_| status == "idle") {
                let entries = thread.entries();
                let start = entries
                    .iter()
                    .rposition(|entry| entry.user_message().is_some())
                    .map_or(0, |index| index + 1);
                set_reply(&mut result, &visible_reply(&entries[start..], cx));
            }
            !matches!(status, "running" | "submitted" | "unknown")
        };
        if ready
            && turn.is_none()
            && status == "idle"
            && let Some(reply) = result.get("reply").and_then(Value::as_str)
            && let Some(parent) = crate::coordinators::owner(id, cx)
            && self.view.read_with(cx, |view, _| view.thread_id)? == parent
            && let Some(event) = crate::coordinators::pending_result(parent, id, cx)
        {
            crate::coordinators::read_result(parent, event, reply, cx);
        }
        Ok((result, ready))
    }
}

pub(super) fn prompt_content(
    thread: &AcpThread,
    prompt: String,
    files: Vec<String>,
    cx: &App,
) -> Result<Vec<acp::ContentBlock>> {
    let project = thread.project().read(cx);
    let mut content = vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))];
    for file in files {
        ensure!(
            Path::new(&file)
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
            "Expected a project-relative path: {file}"
        );
        let path = project
            .find_project_path(&file, cx)
            .filter(|path| {
                project
                    .entry_for_path(path, cx)
                    .is_some_and(|entry| entry.is_file())
            })
            .and_then(|path| project.absolute_path(&path, cx))
            .with_context(|| format!("File not found in target project: {file}"))?;
        // Native resource links are otherwise presented to the model as complete, empty files.
        if thread.connection().agent_id() == *agent::ZED_AGENT_ID {
            let mention = acp_thread::MentionUri::File { abs_path: path };
            content.push(acp::ContentBlock::Text(acp::TextContent::new(format!(
                "\n{}",
                mention.as_link()
            ))));
            continue;
        }
        let uri = url::Url::from_file_path(path)
            .map_err(|_| anyhow::anyhow!("Invalid file path: {file}"))?;
        content.push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
            file,
            uri.to_string(),
        )));
    }
    Ok(content)
}

pub(crate) fn activity(thread: Option<&AcpThread>) -> &'static str {
    match thread {
        Some(thread) if thread.is_observation_closed() => "disconnected",
        Some(thread) if thread.is_waiting_for_confirmation() => "waiting_for_input",
        Some(thread) if thread.has_unsettled_submissions() => "submitted",
        Some(thread) => match thread.foreground_activity() {
            ForegroundActivity::Idle => "idle",
            ForegroundActivity::Running => "running",
            ForegroundActivity::RequiresAction => "waiting_for_input",
            ForegroundActivity::Unknown | ForegroundActivity::Unconfirmed => "unknown",
        },
        None => "unloaded",
    }
}

fn matches_group(entry: &ThreadMetadata, group: &ProjectGroupKey) -> bool {
    matches_project(entry, group, None)
}

fn matches_project(
    entry: &ThreadMetadata,
    group: &ProjectGroupKey,
    paths: Option<&PathList>,
) -> bool {
    !entry.is_draft()
        && entry.matches_remote_connection(group.host())
        && match paths {
            Some(paths) => entry.folder_paths() == paths,
            None => {
                entry.main_worktree_paths() == group.path_list()
                    || entry.folder_paths() == group.path_list()
            }
        }
}

fn last_activity(entry: &ThreadMetadata) -> DateTime<Utc> {
    entry
        .updated_at
        .max(entry.interacted_at.unwrap_or(entry.updated_at))
}

fn thread_page<'a>(
    entries: impl Iterator<Item = &'a ThreadMetadata>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<(Vec<&'a ThreadMetadata>, Option<String>)> {
    let cursor = cursor.map(parse_thread_cursor).transpose()?;
    let mut rows = entries
        .map(|entry| {
            (
                (last_activity(entry), entry.thread_id.to_key_string()),
                entry,
            )
        })
        .filter(|(key, _)| cursor.as_ref().is_none_or(|cursor| key < cursor))
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows
        .last()
        .filter(|_| more)
        .map(|((timestamp, id), _)| format!("{}|{id}", timestamp.to_rfc3339()));
    Ok((rows.into_iter().map(|(_, entry)| entry).collect(), next))
}

fn parse_thread_cursor(cursor: &str) -> Result<(DateTime<Utc>, String)> {
    let (timestamp, id) = cursor.split_once('|').context("Invalid thread cursor")?;
    let timestamp = timestamp
        .parse()
        .context("Invalid thread cursor timestamp")?;
    let id = id
        .parse::<ThreadId>()
        .context("Invalid thread cursor thread ID")?;
    Ok((timestamp, id.to_key_string()))
}

impl WorkspaceTurns {
    fn track(&self, thread_id: ThreadId, cx: &mut App) -> Result<TrackedTurn> {
        let mut turns = self.0.borrow_mut();
        if turns.len() == MAX_TRACKED_TURNS {
            let oldest_finished = turns
                .iter()
                .position(|turn| turn.observation.read(cx).outcome.is_final())
                .context("Too many Zed turns are already in progress")?;
            turns.remove(oldest_finished);
        }
        let turn = TrackedTurn {
            id: Uuid::new_v4().to_string(),
            thread_id,
            observation: cx.new(|_| TurnObservation::default()),
        };
        turns.push_back(turn.clone());
        Ok(turn)
    }

    fn get(&self, id: ThreadId, turn_id: Option<&str>) -> Result<Option<TrackedTurn>> {
        let turn = self
            .0
            .borrow()
            .iter()
            .rev()
            .find(|turn| turn.thread_id == id && turn_id.is_none_or(|turn_id| turn_id == turn.id))
            .cloned();
        ensure!(
            turn_id.is_none() || turn.is_some(),
            "Unknown or expired turn ID for this Zed thread"
        );
        Ok(turn)
    }
}

#[derive(Default)]
struct TurnObservation {
    managed: Option<(ThreadId, Uuid)>,
    outcome: TurnOutcome,
    subscriptions: Vec<Subscription>,
}

#[derive(Default)]
enum TurnOutcome {
    #[default]
    Pending,
    Completed(Reply),
    Failed(String),
    Cancelled,
    Disconnected,
    Unconfirmed,
}

impl TurnOutcome {
    fn is_final(&self) -> bool {
        !matches!(self, Self::Pending)
    }
}

impl TurnObservation {
    fn finish(&mut self, outcome: TurnOutcome, cx: &mut EntityContext<Self>) {
        if let Some((id, run)) = self.managed.take() {
            let (kind, detail) = match &outcome {
                TurnOutcome::Completed(reply) => ("finished", reply.text.as_str()),
                TurnOutcome::Failed(error) => ("failed", error.as_str()),
                TurnOutcome::Cancelled => ("stopped", ""),
                TurnOutcome::Disconnected => ("disconnected", ""),
                TurnOutcome::Unconfirmed => ("unconfirmed", "Check the thread before resuming"),
                TurnOutcome::Pending => return,
            };
            crate::coordinators::finish(id, run, kind, detail, cx);
            cx.global_mut::<ManagedObservations>().0.remove(&run);
        }
        self.outcome = outcome;
        self.subscriptions.clear();
        cx.notify();
    }

    fn subscribe(
        &mut self,
        thread: &Entity<AcpThread>,
        id: SubmissionId,
        entry_start: usize,
        cx: &mut EntityContext<Self>,
    ) {
        let legacy_generation = (!thread.read(cx).uses_reported_activity())
            .then(|| thread.read(cx).activity_generation());
        let mut candidate: Option<(acp::MessageId, TurnOutcome)> = None;
        let mut next_entry = entry_start;
        self.subscriptions
            .push(cx.subscribe(thread, move |this, thread, event, cx| {
                if let Some((worker, _)) = this.managed {
                    crate::coordinators::attention(
                        worker,
                        activity(Some(thread.read(cx))) == "waiting_for_input",
                        cx,
                    );
                }
                let thread = thread.read(cx);
                let submission = thread.submission(id).map(|record| &record.state);
                if matches!(event, AcpThreadEvent::ConnectionLost) || thread.is_observation_closed()
                {
                    this.finish(TurnOutcome::Disconnected, cx);
                    return;
                }
                if let Some(SubmissionState::Failed(error)) = submission {
                    this.finish(TurnOutcome::Failed(error.to_string()), cx);
                    return;
                }
                if matches!(submission, Some(SubmissionState::Cancelled)) {
                    this.finish(TurnOutcome::Cancelled, cx);
                    return;
                }
                if let AcpThreadEvent::Stopped {
                    activity_generation,
                    stop_reason,
                    entry_range,
                    ..
                } = event
                {
                    if let Some(generation) = legacy_generation {
                        if generation == *activity_generation {
                            let reply = visible_reply(
                                thread
                                    .entries()
                                    .get(entry_start.max(entry_range.start)..entry_range.end)
                                    .unwrap_or_default(),
                                cx,
                            );
                            this.finish(terminal_outcome(stop_reason.as_ref(), reply), cx);
                            return;
                        }
                    } else {
                        let start = next_entry.max(entry_range.start);
                        let entries = thread
                            .entries()
                            .get(start..entry_range.end)
                            .unwrap_or_default();
                        next_entry = next_entry.max(entry_range.end);
                        let user = entries.iter().enumerate().rev().find_map(|(index, entry)| {
                            let user = entry.user_message()?;
                            Some((index, &user.identity))
                        });
                        if let Some((index, MessageIdentity::Keyed(message_id))) = user {
                            let outcome = terminal_outcome(
                                stop_reason.as_ref(),
                                visible_reply(&entries[index + 1..], cx),
                            );
                            match submission {
                                Some(SubmissionState::Accepted { receipt, .. })
                                    if receipt.message_id == *message_id =>
                                {
                                    this.finish(outcome, cx);
                                    return;
                                }
                                Some(SubmissionState::Pending) if candidate.is_none() => {
                                    candidate = Some((message_id.clone(), outcome));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if let Some(SubmissionState::Accepted { receipt, .. }) = submission
                    && candidate
                        .as_ref()
                        .is_some_and(|(message_id, _)| *message_id == receipt.message_id)
                    && let Some((_, outcome)) = candidate.take()
                {
                    this.finish(outcome, cx);
                } else if thread
                    .latest_submission_id()
                    .filter(|latest| *latest != id)
                    .and_then(|latest| thread.submission(latest))
                    .is_some_and(|latest| {
                        // A newer message that was never accepted leaves this turn running.
                        !matches!(
                            latest.state,
                            SubmissionState::Pending
                                | SubmissionState::Failed(_)
                                | SubmissionState::Cancelled
                        )
                    })
                    && matches!(
                        event,
                        AcpThreadEvent::SubmissionUpdated(_) | AcpThreadEvent::StatusChanged
                    )
                {
                    this.finish(TurnOutcome::Unconfirmed, cx);
                }
            }));
        self.subscriptions
            .push(cx.observe_release(thread, |this, _, cx| {
                if !this.outcome.is_final() {
                    this.finish(TurnOutcome::Disconnected, cx);
                }
            }));
        cx.notify();
    }
}

fn terminal_outcome(reason: Option<&acp::StopReason>, reply: Reply) -> TurnOutcome {
    match reason {
        Some(acp::StopReason::Cancelled) => TurnOutcome::Cancelled,
        Some(acp::StopReason::Error(error)) => TurnOutcome::Failed(
            error
                .error
                .as_ref()
                .map(|error| error.message.clone())
                .unwrap_or_else(|| "The agent reported a turn error".into()),
        ),
        Some(acp::StopReason::MaxTokens) => {
            TurnOutcome::Failed("The agent reached its output limit".into())
        }
        Some(acp::StopReason::Refusal) => {
            TurnOutcome::Failed("The agent refused the request".into())
        }
        Some(acp::StopReason::MaxTurnRequests) => {
            TurnOutcome::Failed("The agent reached its turn request limit".into())
        }
        Some(acp::StopReason::EndTurn) => TurnOutcome::Completed(reply),
        _ => TurnOutcome::Unconfirmed,
    }
}

#[derive(Default)]
struct Reply {
    text: String,
    truncated: bool,
}

fn visible_reply(entries: &[AgentThreadEntry], cx: &App) -> Reply {
    let mut reply = Reply::default();
    for entry in entries {
        let AgentThreadEntry::AssistantMessage(message) = entry else {
            continue;
        };
        if message.indented || message.is_subagent_output {
            continue;
        }
        for chunk in &message.chunks {
            let AssistantMessageChunk::Message { block, .. } = chunk else {
                continue;
            };
            for text in block.blocks().filter_map(|block| block.text_content(cx)) {
                let remaining = MAX_RESPONSE_BYTES - reply.text.len();
                if text.len() > remaining {
                    reply
                        .text
                        .push_str(&text[..text.floor_char_boundary(remaining)]);
                    reply.truncated = true;
                    return reply;
                }
                reply.text.push_str(text);
            }
        }
        if !reply.text.is_empty() && reply.text.len() + 2 <= MAX_RESPONSE_BYTES {
            reply.text.push_str("\n\n");
        }
    }
    reply
}

fn set_reply(result: &mut Value, reply: &Reply) {
    if !reply.text.is_empty() {
        result["reply"] = json!(reply.text.trim_end());
        result["reply_truncated"] = json!(reply.truncated);
    }
}

fn signal_status_change(changed: &async_channel::Sender<()>) {
    match changed.try_send(()) {
        // A full channel already has a wake-up pending. A closed one has no waiter.
        Ok(())
        | Err(async_channel::TrySendError::Full(_) | async_channel::TrySendError::Closed(_)) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::{AgentConnection, StubAgentConnection};
    use agent_client_protocol::v1::schema as legacy;
    use fs::FakeFs;
    use gpui::TestAppContext;

    async fn stub_thread(
        connection: &Rc<StubAgentConnection>,
        cx: &mut TestAppContext,
    ) -> Entity<AcpThread> {
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        cx.update(|cx| {
            connection
                .clone()
                .new_session(project, PathList::default(), cx)
        })
        .await
        .unwrap()
    }

    #[gpui::test]
    async fn workspace_tools_observe_legacy_completion(cx: &mut TestAppContext) {
        crate::test_support::init_test(cx);
        let connection = Rc::new(StubAgentConnection::new());
        let thread = stub_thread(&connection, cx).await;
        let parent = stub_thread(&Rc::new(StubAgentConnection::new()), cx).await;
        parent.update(cx, |parent, cx| {
            parent.register_subagent(thread.clone(), cx)
        });
        let response = connection.defer_next_prompt_response();
        let observation = cx.new(|_| TurnObservation::default());
        let sending = cx.update(|cx| {
            let sending = thread.update(cx, |thread, cx| thread.send(vec!["Review".into()], cx));
            observation.update(cx, |observation, cx| {
                observation.subscribe(&thread, sending.id, 0, cx);
            });
            sending
        });
        cx.run_until_parked();
        assert!(!parent.read_with(cx, worktrees::idle_children));
        thread.update(cx, |thread, cx| {
            thread.push_assistant_content_block("Private thought".into(), true, cx);
            thread.push_assistant_content_block("Visible reply".into(), false, cx);
        });
        response
            .send(Ok(legacy::PromptResponse::new(legacy::StopReason::EndTurn)))
            .unwrap();
        sending.await.unwrap();
        cx.run_until_parked();
        assert!(parent.read_with(cx, worktrees::idle_children));
        drop(parent);
        drop(thread);
        observation.read_with(cx, |observation, _| {
            let TurnOutcome::Completed(reply) = &observation.outcome else {
                panic!("the legacy turn should complete");
            };
            assert_eq!(reply.text.trim(), "Visible reply");
        });
    }

    #[gpui::test]
    async fn workspace_tools_correlate_a_late_receipt_with_the_right_turn(cx: &mut TestAppContext) {
        crate::test_support::init_test(cx);
        let connection = Rc::new(StubAgentConnection::new().with_receipt_submissions(true));
        let thread = stub_thread(&connection, cx).await;
        let response = connection.defer_next_receipt_response();
        let observation = cx.new(|_| TurnObservation::default());
        let submission = cx.update(|cx| {
            let submission = thread.update(cx, |thread, cx| thread.send(vec!["Review".into()], cx));
            observation.update(cx, |observation, cx| {
                observation.subscribe(&thread, submission.id, 0, cx);
            });
            submission
        });

        thread.update(cx, |thread, cx| {
            for (user, assistant, reply) in [
                ("review", "first", "Visible reply"),
                ("later", "second", "A different turn"),
            ] {
                thread
                    .update_session_state(acp::StateUpdate::Running(Default::default()), cx)
                    .unwrap();
                thread
                    .upsert_user_message(
                        acp::UserMessage::new(user).content(vec!["Prompt".into()]),
                        cx,
                    )
                    .unwrap();
                thread
                    .upsert_assistant_message(
                        acp::AgentMessage::new(assistant).content(vec![reply.into()]),
                        cx,
                    )
                    .unwrap();
                thread
                    .update_session_state(
                        acp::StateUpdate::Idle(
                            acp::IdleStateUpdate::new().stop_reason(acp::StopReason::EndTurn),
                        ),
                        cx,
                    )
                    .unwrap();
            }
        });
        response
            .send(Ok(acp::PromptResponse::new("review")))
            .unwrap();
        submission.await.unwrap();
        cx.run_until_parked();
        observation.read_with(cx, |observation, _| {
            let TurnOutcome::Completed(reply) = &observation.outcome else {
                panic!("the receipt should confirm the earlier turn");
            };
            assert_eq!(reply.text.trim(), "Visible reply");
        });
    }
}

#[derive(Default)]
struct ManagedObservations(HashMap<Uuid, Entity<TurnObservation>>);
impl Global for ManagedObservations {}

pub(crate) fn is_observed(run: Uuid, cx: &App) -> bool {
    cx.try_global::<ManagedObservations>()
        .is_some_and(|observations| observations.0.contains_key(&run))
}

pub(crate) fn observe_adopted(id: ThreadId, run: Uuid, thread: &Entity<AcpThread>, cx: &mut App) {
    crate::coordinators::attention(
        id,
        activity(Some(thread.read(cx))) == "waiting_for_input",
        cx,
    );
    if let Some(submission) = thread.read(cx).latest_submission_id() {
        observe_run(id, run, thread, submission, 0, cx);
    } else {
        let observation = cx.new(|cx: &mut EntityContext<TurnObservation>| TurnObservation {
            managed: Some((id, run)),
            outcome: TurnOutcome::Pending,
            subscriptions: vec![
                cx.observe_release(thread, |this, _, cx| {
                    if !this.outcome.is_final() {
                        this.finish(TurnOutcome::Disconnected, cx);
                    }
                }),
                cx.subscribe(thread, move |this, thread, event, cx| {
                    crate::coordinators::attention(
                        id,
                        activity(Some(thread.read(cx))) == "waiting_for_input",
                        cx,
                    );
                    let thread = thread.read(cx);
                    match event {
                        AcpThreadEvent::Stopped {
                            stop_reason,
                            entry_range,
                            ..
                        } => this.finish(
                            terminal_outcome(
                                stop_reason.as_ref(),
                                visible_reply(
                                    thread
                                        .entries()
                                        .get(entry_range.clone())
                                        .unwrap_or_default(),
                                    cx,
                                ),
                            ),
                            cx,
                        ),
                        AcpThreadEvent::ConnectionLost => {
                            this.finish(TurnOutcome::Disconnected, cx)
                        }
                        _ => {}
                    }
                }),
            ],
        });
        cx.default_global::<ManagedObservations>()
            .0
            .insert(run, observation);
    }
}

pub(crate) fn observe_run(
    id: ThreadId,
    run: Uuid,
    thread: &Entity<AcpThread>,
    submission: SubmissionId,
    start: usize,
    cx: &mut App,
) {
    let observation = cx.new(|cx| {
        let mut observation = TurnObservation {
            managed: Some((id, run)),
            ..Default::default()
        };
        observation.subscribe(thread, submission, start, cx);
        observation
    });
    cx.default_global::<ManagedObservations>()
        .0
        .insert(run, observation);
}

pub(crate) fn wake(
    view: &Entity<ThreadView>,
    batch: Uuid,
    message: String,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<bool>> {
    let (receipt, receiver) = oneshot::channel();
    let sending = view.update(cx, |view, cx| {
        view.send_content_with_submission(
            Task::ready(Ok(Some((
                vec![acp::ContentBlock::Text(acp::TextContent::new(message))],
                Vec::new(),
            )))),
            false,
            Some(WorkspacePrompt {
                batch: Some(batch),
                reservation: None,
                receipt,
                observe: Box::new(|_, _, _, _| {}),
                follow_up: true,
            }),
            None,
            window,
            cx,
        )
    });
    cx.spawn(async move |_| {
        let sent = sending.await?;
        receiver.await.context("Wake-up interrupted")??;
        Ok(sent)
    })
}
