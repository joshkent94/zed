use std::{
    cell::{OnceCell, RefCell},
    path::{Component, Path},
    rc::Rc,
    time::Duration,
};

use acp_thread::{CreateZedThread, CreateZedWorktree, ZedWorkspaceToolCall, ZedWorkspaceTools};
use agent::AvailableAgent;
use agent_client_protocol::v2::schema as acp;
use agent_servers::{AgentServer, AgentServerDelegate, CustomAgentServer};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use futures::{
    FutureExt as _, StreamExt as _, TryStreamExt as _, channel::oneshot, future, stream,
};
use gpui::{
    AnyWindowHandle, App, AsyncApp, Entity, FutureExt as _, Task, WeakEntity, WindowHandle,
};
use language_model::{LanguageModel, LanguageModelRegistry};
use project::Project;
use serde_json::{Value, json};
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{MultiWorkspace, OpenMode, PathList, ProjectGroupKey, Workspace};
use zed_actions::{CreateWorktree, NewWorktreeBranchTarget};

use super::{ConversationView, InitialModelSelection, PreparedThreadSettings};
use crate::{Agent, AgentPanel, AgentThreadSource, agent_panel::parse_provider_slash_model};

pub(crate) mod threads;
mod worktrees;

#[derive(Clone)]
pub(crate) struct WorkspaceToolSession {
    view: WeakEntity<ConversationView>,
    window: AnyWindowHandle,
    thread: Rc<OnceCell<WeakEntity<acp_thread::AcpThread>>>,
    projects: Rc<RefCell<HashMap<ProjectGroupKey, String>>>,
    checkouts: Rc<RefCell<HashMap<String, Checkout>>>,
    turns: threads::WorkspaceTurns,
    thread_projects: Rc<RefCell<HashMap<crate::ThreadId, ProjectGroupKey>>>,
}

#[derive(Clone)]
struct Checkout {
    created_at: Option<std::time::SystemTime>,
    workspace: Option<(WindowHandle<MultiWorkspace>, WeakEntity<Workspace>)>,
    group: ProjectGroupKey,
    handle: String,
    paths: PathList,
    checkout_paths: PathList,
    consolidated: bool,
}

impl Checkout {
    fn result(&self) -> Value {
        let mut value = json!({
            "worktree": self.handle,
            "paths": display_paths(&self.checkout_paths),
        });
        if self.consolidated {
            value["warning"] = json!(
                "Multiple worktrees of the same repository were consolidated into one checkout."
            );
        }
        value
    }
}

impl WorkspaceToolSession {
    pub(super) fn new(
        view: WeakEntity<ConversationView>,
        window: AnyWindowHandle,
        cx: &mut App,
    ) -> (Self, ZedWorkspaceTools) {
        let session = Self {
            view,
            window,
            thread: Rc::default(),
            projects: Rc::default(),
            checkouts: Rc::default(),
            turns: Default::default(),
            thread_projects: Rc::default(),
        };
        let tools = ZedWorkspaceTools::new(
            {
                let session = session.clone();
                move |call, cx| {
                    let session = session.clone();
                    cx.spawn(async move |cx| session.run(call, cx).await)
                }
            },
            cx,
        );
        (session, tools)
    }

    pub(super) fn bind(&self, thread: &Entity<acp_thread::AcpThread>) {
        self.thread.get_or_init(|| thread.downgrade());
    }

    fn origin(&self, cx: &App) -> Result<(Entity<Workspace>, Entity<acp_thread::AcpThread>)> {
        let view = self
            .view
            .upgrade()
            .context("The calling Zed thread was closed")?;
        let view = view.read(cx);
        let thread = self
            .thread
            .get()
            .and_then(WeakEntity::upgrade)
            .filter(|thread| {
                !view.is_unlisted()
                    && view
                        .thread_view(thread.read(cx).session_id())
                        .is_some_and(|view| view.read(cx).thread == *thread)
            })
            .context("The calling Zed session is no longer active")?;
        ensure!(
            !crate::thread_metadata_store::ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(view.thread_id))
                .is_some_and(|entry| entry.archived),
            "The calling Zed thread was archived"
        );
        let workspace = view
            .workspace
            .upgrade()
            .context("The calling workspace was closed")?;
        ensure!(
            workspace.read(cx).project() == view.project(),
            "The calling project is no longer open"
        );
        self.check_workspace(self.sidebar_window()?, &workspace, cx)?;
        Ok((workspace, thread))
    }

    fn sidebar_window(&self) -> Result<WindowHandle<MultiWorkspace>> {
        self.window
            .downcast()
            .context("The calling thread does not have a Zed sidebar")
    }

    fn check_workspace(
        &self,
        window: WindowHandle<MultiWorkspace>,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Result<()> {
        ensure!(
            window.read(cx)?.workspaces().any(|item| item == workspace),
            "The selected workspace is no longer open in Zed"
        );
        Ok(())
    }

    fn list_projects(&self, cx: &App) -> Result<Value> {
        self.origin(cx)?;
        let owner = self.sidebar_window()?.read(cx)?;
        let keys = self.project_keys(owner, cx);
        let details = ProjectGroupKey::path_detail_map(&keys);
        let mut project_ids = self.projects.borrow_mut();
        project_ids.retain(|key, _| keys.contains(key));
        let projects = keys
            .into_iter()
            .map(|key| {
                let name = if key.path_list().is_empty() {
                    "No Project".into()
                } else {
                    owner
                        .group_state_by_key(&key, cx)
                        .and_then(|state| state.custom_name.clone())
                        .unwrap_or_else(|| key.display_name(&details))
                };
                let id = project_ids
                    .entry(key.clone())
                    .or_insert_with(|| Uuid::new_v4().to_string());
                json!({
                    "id": id,
                    "name": name,
                    "paths": display_paths(key.path_list()),
                    "host": key.host().map(|host| host.display_name()),
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({ "projects": projects }))
    }

    fn project_keys(&self, owner: &MultiWorkspace, cx: &App) -> Vec<ProjectGroupKey> {
        let mut keys = owner.project_group_keys(cx);
        let active = owner.project_group_key_for_workspace(owner.workspace(), cx);
        if !active.path_list().is_empty() && !keys.contains(&active) {
            keys.push(active);
        }
        keys.push(ProjectGroupKey::new(None, PathList::default()));
        keys
    }

    async fn project_workspace(
        &self,
        project_id: Option<&str>,
        cx: &mut AsyncApp,
    ) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        let origin_window = self.sidebar_window()?;
        let (origin, _) = cx.update(|cx| self.origin(cx))?;
        let Some(project_id) = project_id else {
            return Ok((origin_window, origin));
        };
        let key = cx.update(|cx| self.project_key(Some(project_id), cx))?;
        let existing = cx.update(|cx| {
            self.windows(cx).find_map(|window| {
                // Folderless workspaces in other windows are unrelated to this one.
                if key.path_list().is_empty() && window != origin_window {
                    return None;
                }
                let owner = window.read(cx).ok()?;
                let workspace = owner
                    .last_active_workspace_for_group(&key, cx)
                    .or_else(|| owner.workspace_for_paths(key.path_list(), key.host(), cx))
                    .or_else(|| owner.workspaces_for_project_group(&key, cx).next().cloned())?;
                Some((window, workspace))
            })
        });
        if let Some(existing) = existing {
            return Ok(existing);
        }

        self.open_workspace(&key, key.path_list(), cx).await
    }

    fn project_key(&self, project_id: Option<&str>, cx: &App) -> Result<ProjectGroupKey> {
        let (origin, _) = self.origin(cx)?;
        let owner = self.sidebar_window()?.read(cx)?;
        let Some(project_id) = project_id else {
            return Ok(owner.project_group_key_for_workspace(&origin, cx));
        };
        let key = self
            .projects
            .borrow()
            .iter()
            .find_map(|(key, id)| (id == project_id).then(|| key.clone()))
            .context("Unknown project ID. Call list_projects for the current sidebar projects")?;
        ensure!(
            self.project_keys(owner, cx)
                .iter()
                .any(|group| group.matches_identity(&key)),
            "The selected project is no longer in the sidebar"
        );
        Ok(key)
    }

    fn windows(&self, cx: &App) -> impl Iterator<Item = WindowHandle<MultiWorkspace>> {
        let origin = self.sidebar_window().ok();
        origin.into_iter().chain(
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .filter(move |window| Some(*window) != origin),
        )
    }

    fn workspace_for_paths(
        &self,
        key: &ProjectGroupKey,
        paths: &PathList,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        let host = key.host().map(|host| host.identity());
        self.windows(cx).find_map(|window| {
            let workspace = window.read(cx).ok()?.workspaces().find(|workspace| {
                workspace_roots(workspace, cx) == *paths
                    && workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .remote_connection_options(cx)
                        .map(|host| host.identity())
                        == host
            })?;
            Some((window, workspace.clone()))
        })
    }

    async fn open_workspace(
        &self,
        key: &ProjectGroupKey,
        paths: &PathList,
        cx: &mut AsyncApp,
    ) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        let origin_window = self.sidebar_window()?;
        if !paths.is_empty()
            && let Some(existing) = cx.update(|cx| self.workspace_for_paths(key, paths, cx))
        {
            return Ok(existing);
        }
        let task = origin_window.update(cx, |owner, window, cx| {
            owner.find_or_create_workspace(
                paths.clone(),
                key.host().cloned(),
                Some(key.clone()),
                |options, _, cx| remote_connection::connect_reusing_pool(options, cx),
                None,
                OpenMode::Add,
                None,
                window,
                cx,
            )
        })?;
        let workspace = task.await?;
        cx.update(|cx| {
            self.origin(cx)?;
            ensure!(
                workspace_roots(&workspace, cx) == *paths,
                "The selected project folders are no longer available"
            );
            Ok::<_, anyhow::Error>(())
        })?;
        Ok((origin_window, workspace))
    }

    async fn run(&self, call: ZedWorkspaceToolCall, cx: &mut AsyncApp) -> Result<Value> {
        match call {
            ZedWorkspaceToolCall::ListAgentsAndModels(_) => self.list_agents_and_models(cx).await,
            ZedWorkspaceToolCall::ListProjects(_) => cx.update(|cx| self.list_projects(cx)),
            ZedWorkspaceToolCall::CreateWorktree(request) => {
                let action = worktree_action(&request)?;
                let (window, workspace) = self
                    .project_workspace(request.project_id.as_deref(), cx)
                    .await?;
                Ok(self
                    .create_worktree(window, &workspace, action, cx)
                    .await?
                    .result())
            }
            ZedWorkspaceToolCall::CreateThread(mut request) => {
                let id = self.view.read_with(cx, |view, _| view.thread_id)?;
                let reservation = cx.update(|cx| crate::coordinators::reserve(id, cx))?;
                if reservation.is_some() {
                    ensure!(
                        request.worktree.is_none(),
                        "New workers require a fresh worktree"
                    );
                    request.use_new_worktree = true;
                }
                let result = self.create_thread(request, reservation.as_ref(), cx).await;
                if reservation.is_some() {
                    cx.update(|cx| {
                        crate::coordinators::launch_result(
                            id,
                            result
                                .as_ref()
                                .is_ok_and(|value| value.get("error").is_none()),
                            cx,
                        )
                    });
                }
                result
            }
            ZedWorkspaceToolCall::ListThreads(request) => self.list_threads(request, cx).await,
            ZedWorkspaceToolCall::ReadThread(request) => self.read_thread(request, cx).await,
            ZedWorkspaceToolCall::SearchThreads(request) => self.search_threads(request, cx).await,
            ZedWorkspaceToolCall::StopThread(request) => {
                cx.update(|cx| self.stop_thread(request, cx))
            }
            ZedWorkspaceToolCall::DeleteWorktree(request) => {
                self.delete_worktree(request, cx).await
            }
            ZedWorkspaceToolCall::ListWorktrees(request) => self.list_worktrees(request, cx).await,
            ZedWorkspaceToolCall::SendThreadMessage(request) => {
                self.send_thread_message(request, cx).await
            }
            ZedWorkspaceToolCall::GetThreadStatus(request) => {
                self.get_thread_status(request, cx).await
            }
        }
    }

    async fn list_agents_and_models(&self, cx: &mut AsyncApp) -> Result<Value> {
        let (project, work_dirs, agents) = self.view.read_with(cx, |view, cx| {
            let project = view.project();
            let work_dirs = self
                .thread
                .get()
                .and_then(WeakEntity::upgrade)
                .and_then(|thread| thread.read(cx).work_dirs().cloned())
                .unwrap_or_else(|| project.read(cx).default_path_list(cx));
            (
                project.clone(),
                work_dirs,
                agent::available_agents(project, cx),
            )
        })?;
        let agents = stream::iter(agents.agents)
            .map(|entry| {
                let project = project.clone();
                let work_dirs = work_dirs.clone();
                let mut cx = cx.clone();
                async move {
                    if entry.is_native {
                        return Ok(entry);
                    }
                    let server = Rc::new(CustomAgentServer::new(project::AgentId::new(
                        entry.id.clone(),
                    )));
                    probe_agent_models(entry, server, project, work_dirs, &mut cx).await
                }
            })
            .buffered(3)
            .try_collect()
            .await?;
        Ok(json!(agent::AvailableAgents { agents }))
    }

    async fn create_worktree(
        &self,
        target_window: WindowHandle<MultiWorkspace>,
        workspace: &Entity<Workspace>,
        action: CreateWorktree,
        cx: &mut AsyncApp,
    ) -> Result<Checkout> {
        let (roots, group, scans) = workspace.read_with(cx, |workspace, cx| {
            (
                PathList::new(&workspace.root_paths(cx)),
                workspace.project_group_key(cx),
                workspace.worktree_scans_complete(cx),
            )
        });
        scans.await;
        let window_handle: AnyWindowHandle = target_window.into();
        cx.update(|cx| {
            self.origin(cx)?;
            self.check_workspace(target_window, workspace, cx)?;
            ensure!(
                workspace_roots(workspace, cx) == roots,
                "The project roots changed while opening the workspace"
            );
            window_handle.update(cx, |_, window, cx| {
                let task = workspace.update(cx, |workspace, cx| {
                    git_ui_core::worktree_service::create_worktree_workspace(
                        workspace, &action, window, None, cx,
                    )
                });
                let checkouts = self.checkouts.clone();
                let (sender, receiver) = oneshot::channel();
                // Once Git starts creating the worktree, let Zed finish registering
                // it even if the originating agent stops waiting for the result.
                cx.spawn(async move |cx| {
                    let result = async {
                        let created = task.await?;
                        let mut checkout_paths = created
                            .path_remapping
                            .into_iter()
                            .map(|(_, path)| path)
                            .collect::<Vec<_>>();
                        checkout_paths.sort();
                        checkout_paths.dedup();
                        let created_at = match checkout_paths.as_slice() {
                            [path] if group.host().is_none() => cx.update(|cx| {
                                git_ui_core::created_worktrees::recorded_created_at(path, None, cx)
                            }),
                            _ => None,
                        };
                        let checkout = Checkout {
                            created_at,
                            paths: created.workspace.read_with(cx, |workspace, cx| {
                                PathList::new(&workspace.root_paths(cx))
                            }),
                            checkout_paths: PathList::new(&checkout_paths),
                            workspace: Some((target_window, created.workspace.downgrade())),
                            group,
                            handle: Uuid::new_v4().to_string(),
                            consolidated: created.consolidated_worktrees,
                        };
                        checkouts
                            .borrow_mut()
                            .insert(checkout.handle.clone(), checkout.clone());
                        Ok(checkout)
                    }
                    .await;
                    if sender.send(result).is_err() {
                        log::debug!(
                            "Git worktree creation finished after its caller stopped waiting"
                        );
                    }
                })
                .detach();
                receiver
            })
        })?
        .await?
    }

    async fn create_thread(
        &self,
        request: CreateZedThread,
        reservation: Option<&crate::coordinators::Reservation>,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        ensure!(
            !request.title.trim().is_empty(),
            "A thread title is required"
        );
        ensure!(
            !request.prompt.trim().is_empty(),
            "An initial prompt is required"
        );
        ensure!(
            !request.use_new_worktree || request.worktree.is_none(),
            "Choose either an existing worktree handle or use_new_worktree"
        );
        ensure!(
            request.use_new_worktree
                || (request.worktree_name.is_none() && request.base_ref.is_none()),
            "worktree_name and base_ref require use_new_worktree"
        );
        ensure!(
            request.worktree.is_none() || request.project_id.is_none(),
            "A worktree handle already identifies the project"
        );
        let action = request
            .use_new_worktree
            .then(|| {
                worktree_action(&CreateZedWorktree {
                    project_id: None,
                    worktree_name: request.worktree_name.clone(),
                    base_ref: request.base_ref.clone(),
                })
            })
            .transpose()?;
        let mut checkout = request
            .worktree
            .as_deref()
            .map(|handle| self.checkout(handle))
            .transpose()?;
        let (mut window, mut workspace) = match &checkout {
            Some(checkout) => self.resolve_checkout(checkout, cx).await?,
            None => {
                self.project_workspace(request.project_id.as_deref(), cx)
                    .await?
            }
        };
        let (agent, settings, target_roots, paths) = cx.update(|cx| {
            let (_, thread) = self.origin(cx)?;
            self.check_workspace(window, &workspace, cx)?;
            let roots = workspace_roots(&workspace, cx);
            let project = workspace.read(cx).project();
            let agent_id = request
                .agent
                .as_ref()
                .map(|id| project::AgentId::new(id.clone()))
                .unwrap_or_else(|| thread.read(cx).connection().agent_id());
            let project = project.read(cx);
            ensure!(
                agent_id == *agent::ZED_AGENT_ID
                    || project.agent_server_store().read(cx).external_agents().any(|id| id == &agent_id),
                "Unknown agent {agent_id:?} for this project. Call list_agents_and_models for agent IDs."
            );
            ensure!(
                agent_id == *agent::ZED_AGENT_ID || !project.is_via_collab(),
                "External agents are unavailable in shared projects"
            );
            let agent = Agent::from(agent_id);
            let settings = thread_settings(&agent, &request, cx)?;
            let paths = if let Some(checkout) = &checkout {
                ensure!(checkout.paths == roots, "The worktree roots changed");
                checkout.paths.clone()
            } else if request.project_id.is_none() && action.is_none() {
                thread
                    .read(cx)
                    .work_dirs()
                    // Folderless sessions run in the default directory, which is not a workspace root.
                    .filter(|paths| {
                        !paths.is_empty()
                            && !(roots.is_empty() && **paths == project.default_path_list(cx))
                    })
                    .cloned()
                    .unwrap_or_else(|| roots.clone())
            } else {
                roots.clone()
            };
            Ok::<_, anyhow::Error>((agent, settings, roots, paths))
        })?;
        let (target_roots, paths) = if let Some(action) = action {
            let created = self.create_worktree(window, &workspace, action, cx).await?;
            (window, workspace) = cx
                .update(|cx| self.loaded_checkout(&created, cx))
                .context("The new worktree was closed")?;
            let paths = created.paths.clone();
            checkout = Some(created);
            (paths.clone(), paths)
        } else {
            (target_roots, paths)
        };
        let mut result = checkout
            .as_ref()
            .map(Checkout::result)
            .unwrap_or_else(|| json!({}));
        if let Err(error) = self
            .start_thread(
                request,
                agent,
                settings,
                window,
                workspace,
                (target_roots, paths),
                reservation,
                checkout.as_ref().and_then(|checkout| checkout.created_at),
                &mut result,
                cx,
            )
            .await
        {
            result["error"] = json!(format!("{error:#}"));
            if reservation.is_some()
                && result.get("thread_id").is_none()
                && let Some(checkout) = checkout
                && let [path] = checkout.checkout_paths.paths()
                && cx.update(|cx| {
                    !crate::thread_metadata_store::ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entries()
                        .any(|entry| {
                            entry.matches_remote_connection(checkout.group.host())
                                && entry.references_folder_path(path)
                        })
                })
            {
                let cleanup = acp_thread::DeleteZedWorktree {
                    worktree: checkout.handle,
                };
                match self.delete_worktree(cleanup, cx).await {
                    Ok(_) => {
                        result = json!({"error":format!("{error:#}"),"checkout_removed":true});
                    }
                    Err(cleanup_error) => {
                        result["cleanup_error"] =
                            json!(format!("Checkout retained: {cleanup_error:#}"));
                    }
                }
            }
        }
        Ok(result)
    }

    async fn start_thread(
        &self,
        request: CreateZedThread,
        agent: Agent,
        settings: PreparedThreadSettings,
        target_window: WindowHandle<MultiWorkspace>,
        workspace: Entity<Workspace>,
        (target_roots, paths): (PathList, PathList),
        reservation: Option<&crate::coordinators::Reservation>,
        created: Option<std::time::SystemTime>,
        result: &mut Value,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let window_handle: AnyWindowHandle = target_window.into();
        let panel = Self::load_panel(target_window, &workspace, cx).await?;
        let view = cx.update(|cx| {
            self.origin(cx)?;
            self.check_workspace(target_window, &workspace, cx)?;
            ensure!(
                workspace_roots(&workspace, cx) == target_roots
                    && paths.paths().iter().all(|path| target_roots
                        .paths()
                        .iter()
                        .any(|root| path.starts_with(root))),
                "The selected workspace no longer contains the requested directories"
            );
            window_handle.update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.prepare_thread(
                        agent.clone(),
                        paths,
                        settings,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    )
                })
            })?
        })?;
        wait_for_session(&view, cx).await?;
        if !request.files.is_empty() {
            workspace
                .read_with(cx, |workspace, cx| {
                    workspace.project().read(cx).wait_for_initial_scan(cx)
                })
                .await;
        }
        let (thread_id, thread, content) = cx.update(|cx| {
            self.origin(cx)?;
            self.check_workspace(target_window, &workspace, cx)?;
            ensure!(
                workspace_roots(&workspace, cx) == target_roots,
                "The project roots changed while starting the agent"
            );
            let mut prompt = request.prompt;
            if let Some(context) = request.context {
                prompt.push_str(&format!("\n\nHandoff context\n{context}"));
            }
            let (thread_id, thread) = view.update(cx, |view, _| -> Result<_> {
                if let Some(error) = view.take_model_selection_warning() {
                    anyhow::bail!("{error}");
                }
                ensure!(!view.needs_authentication(), "The agent requires sign-in");
                Ok((
                    view.thread_id,
                    view.root_thread_view()
                        .context("The agent failed to start")?,
                ))
            })?;
            let content = threads::prompt_content(
                thread.read(cx).thread.read(cx),
                prompt,
                request.files,
                cx,
            )?;
            Ok::<_, anyhow::Error>((thread_id, thread, content))
        })?;
        let parent = self.view.read_with(cx, |view, _| view.thread_id)?;
        if let Some(reservation) = reservation {
            let path = target_roots
                .paths()
                .first()
                .context("No checkout for worker")?
                .clone();
            let write = cx.update(|cx| reservation.attach(thread_id, path, created, cx))?;
            let (started, cancellation) = oneshot::channel();
            cx.spawn(async move |cx| {
                if cancellation.await.is_err() {
                    cx.update(|cx| crate::coordinators::forget(thread_id, cx));
                }
            })
            .detach();
            write.await?;
            started
                .send(())
                .map_err(|_| anyhow::anyhow!("Launch cancelled"))?;
        }
        let submission = cx.update(|cx| {
            self.origin(cx)?;
            self.check_workspace(target_window, &workspace, cx)?;
            ensure!(
                workspace_roots(&workspace, cx) == target_roots,
                "Worker checkout changed"
            );
            ensure!(
                crate::coordinators::is_coordinator(parent, cx) == reservation.is_some()
                    && reservation
                        .is_none_or(|_| crate::coordinators::owner(thread_id, cx) == Some(parent)),
                "Coordination changed during launch"
            );
            window_handle.update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.retain_prepared_thread(view, thread_id, request.title.clone().into(), cx);
                });
                let group = workspace.read(cx).project_group_key(cx);
                self.thread_projects.borrow_mut().insert(thread_id, group);
                let (turn_id, receipt) = self.submit_workspace_prompt(
                    thread_id, &thread, content, false, None, window, cx,
                )?;
                Ok::<_, anyhow::Error>((thread_id, turn_id, receipt))
            })?
        });
        if submission.is_err() && reservation.is_some() {
            cx.update(|cx| crate::coordinators::forget(thread_id, cx));
        }
        let (thread_id, turn_id, receipt) = submission?;
        let parent_id = parent.to_key_string();
        result["thread_id"] = json!(thread_id.to_key_string());
        let store = cx.update(|cx| db::kvp::KeyValueStore::global(cx));
        if let Err(error) = store
            .scoped("agent_thread_parents")
            .write(thread_id.to_key_string(), parent_id)
            .await
        {
            result["parent_error"] = json!(error.to_string());
        }
        result["turn_id"] = json!(turn_id);
        result["title"] = json!(request.title);
        result["agent_id"] = json!(agent.id().to_string());
        if let Some(model) = request.model {
            result["model"] = json!(model);
        }
        if let Some(reasoning_effort) = request.reasoning_effort {
            result["reasoning_effort"] = json!(reasoning_effort);
        }
        result["status"] = json!(Self::prompt_status(receipt, cx).await?);
        Ok(())
    }

    pub(crate) async fn load_panel(
        target_window: WindowHandle<MultiWorkspace>,
        workspace: &Entity<Workspace>,
        cx: &mut AsyncApp,
    ) -> Result<Entity<AgentPanel>> {
        if let Some(task) = workspace.update(cx, |workspace, _| workspace.take_panels_task()) {
            // Detached so that cancelling the tool call cannot cancel panel loading.
            let (finished, panels_loaded) = oneshot::channel();
            cx.spawn(async move |_| {
                if let Err(result) = finished.send(task.await) {
                    result.log_err();
                }
            })
            .detach();
            panels_loaded.await??;
        }
        if let Some(panel) =
            workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))
        {
            return Ok(panel);
        }
        let window_handle: AnyWindowHandle = target_window.into();
        let window_cx = window_handle.update(cx, |_, window, cx| window.to_async(cx))?;
        let panel = AgentPanel::load(workspace.downgrade(), window_cx).await?;
        window_handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel
                })
            })
        })
    }
}

async fn probe_agent_models(
    mut entry: AvailableAgent,
    server: Rc<dyn AgentServer>,
    project: Entity<Project>,
    work_dirs: PathList,
    cx: &mut AsyncApp,
) -> Result<AvailableAgent> {
    let (mut reply, receiver) = oneshot::channel();
    // Dropping the tool call cancels discovery without interrupting session cleanup.
    cx.spawn(async move |cx| {
        let mut connection = None;
        let mut thread = None;
        let executor = cx.background_executor().clone();
        let result = {
            let discover = async {
                let agent_connection = cx
                    .update(|cx| {
                        let delegate = AgentServerDelegate::new(
                            project.read(cx).agent_server_store().clone(),
                            None,
                            None,
                        );
                        server.connect(delegate, project.clone(), cx)
                    })
                    .await
                    .context("Could not connect to the agent")?;
                connection = Some(agent_connection.clone());
                ensure!(
                    !agent_connection.auth_status().is_some_and(|mut status| {
                        status
                            .borrow()
                            .as_ref()
                            .is_some_and(|status| status.state == acp::AuthState::Unauthenticated)
                    }),
                    "The agent requires sign-in"
                );
                let session = cx
                    .update(|cx| agent_connection.clone().new_session(project, work_dirs, cx))
                    .await
                    .context("Could not start a temporary session")?;
                let session_id = session.read_with(cx, |thread, _| thread.session_id().clone());
                thread = Some(session);
                let options = cx
                    .update(|cx| agent_connection.session_config_options(&session_id, cx))
                    .context("The agent did not advertise session configuration options")?;
                crate::config_options::populate_model_options(&mut entry, options, cx).await
            };
            futures::select_biased! {
                _ = reply.cancellation().fuse() => Err(anyhow::anyhow!("Discovery cancelled")),
                result = discover.with_timeout(Duration::from_secs(60), &executor).fuse() => {
                    result.context("Timed out discovering agent models").and_then(|result| result)
                }
            }
        };
        entry.models_error = result.err().map(|error| format!("{error:#}"));
        if let Some(connection) = connection {
            if let Some(thread) = thread {
                let closing =
                    cx.update(|cx| connection.clone().close_temporary_session(thread, cx));
                entry.cleanup_error = closing
                    .with_timeout(Duration::from_secs(5), &executor)
                    .await
                    .context("Timed out closing the temporary session")
                    .and_then(|result| result)
                    .err()
                    .map(|error| format!("{error:#}"));
            }
            connection.shutdown();
        }
        if let Err(entry) = reply.send(entry)
            && let Some(error) = entry.cleanup_error
        {
            log::warn!(
                "Failed to close the temporary {} session: {error}",
                entry.id
            );
        }
    })
    .detach();
    receiver.await.context("Agent model discovery task closed")
}

fn workspace_roots(workspace: &Entity<Workspace>, cx: &App) -> PathList {
    PathList::new(&workspace.read(cx).root_paths(cx))
}

fn display_paths(paths: &PathList) -> Vec<String> {
    paths
        .ordered_paths()
        .map(|path| path.display().to_string())
        .collect()
}

fn worktree_action(request: &CreateZedWorktree) -> Result<CreateWorktree> {
    if let Some(name) = request.worktree_name.as_deref() {
        let mut components = Path::new(name).components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(component)) if component == name)
                && components.next().is_none()
                && !name.contains(['/', '\\', '\0']),
            "The worktree name must be a single directory name"
        );
    }
    let branch_target = match &request.base_ref {
        Some(name) => {
            ensure!(
                !name.trim().is_empty() && !name.starts_with('-') && !name.contains('\0'),
                "Invalid Git base ref"
            );
            NewWorktreeBranchTarget::ExistingBranch { name: name.clone() }
        }
        None => NewWorktreeBranchTarget::CurrentBranch,
    };
    Ok(CreateWorktree {
        worktree_name: request.worktree_name.clone(),
        branch_target,
    })
}

fn thread_settings(
    agent: &Agent,
    request: &CreateZedThread,
    cx: &App,
) -> Result<PreparedThreadSettings> {
    if agent.is_native()
        && let Some(model) = &request.model
    {
        native_model(model, cx)?;
    }
    Ok(PreparedThreadSettings {
        selection: (request.model.is_some() || request.reasoning_effort.is_some()).then(|| {
            InitialModelSelection::Requested {
                model: request.model.clone(),
                reasoning_effort: request.reasoning_effort.clone(),
            }
        }),
        ..Default::default()
    })
}

fn native_model(id: &str, cx: &App) -> Result<LanguageModel> {
    let selected = parse_provider_slash_model(id).context("Expected a provider/model ID")?;
    LanguageModelRegistry::read_global(cx)
        .provider(&selected.provider)
        .filter(|provider| provider.is_authenticated(cx))
        .and_then(|provider| {
            provider
                .provided_models(cx)
                .into_iter()
                .find(|model| model.id() == selected.model && model.is_disabled().is_none())
        })
        .with_context(|| format!("Model {id:?} is unavailable"))
}

pub(super) fn apply_model_overrides(
    connection: Rc<dyn acp_thread::AgentConnection>,
    session_id: &acp::SessionId,
    model: Option<String>,
    reasoning_effort: Option<String>,
    cx: &mut App,
) -> Task<Result<()>> {
    if let Some(native) = connection
        .clone()
        .downcast::<agent::NativeAgentConnection>()
        .and_then(|connection| connection.thread(session_id, cx))
    {
        let selector = connection.model_selector(session_id);
        return cx.spawn(async move |cx| {
            native.update(cx, |thread, cx| thread.mark_thread_only(cx));
            if let Some(model) = model {
                let selector = selector.context("Native model selector is unavailable")?;
                cx.update(|cx| {
                    native_model(&model, cx)?;
                    Ok::<_, anyhow::Error>(selector.select_model(model.into(), cx))
                })?
                .await?;
            }
            if let Some(effort) = reasoning_effort {
                native.update(cx, |thread, cx| {
                    let model = thread.model().context("The thread has no default model")?;
                    let levels = model.supported_effort_levels();
                    if model.supports_thinking()
                        && levels.iter().any(|level| level.value.as_ref() == effort)
                    {
                        thread.set_thinking_effort(Some(effort), cx);
                        thread.set_thinking_enabled(true, cx);
                        return Ok(());
                    }
                    match effort.as_str() {
                        "on" if model.supports_thinking() => thread.set_thinking_enabled(true, cx),
                        "off"
                            if model.supports_thinking()
                                && model.supports_disabling_thinking_at_effort(
                                    thread.thinking_effort().map(String::as_str),
                                ) =>
                        {
                            thread.set_thinking_enabled(false, cx)
                        }
                        _ => anyhow::bail!(
                            "Reasoning effort {effort:?} is unavailable for {}",
                            model.name().0
                        ),
                    }
                    Ok(())
                })?;
            }
            Ok(())
        });
    }

    crate::config_options::apply_requested_model_config(
        model,
        reasoning_effort,
        connection.session_config_options(session_id, cx),
        cx,
    )
}

pub(crate) async fn wait_for_session(
    view: &Entity<ConversationView>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (sender, receiver) = async_channel::bounded(1);
    let _observation = cx.update(|cx| {
        cx.observe(view, move |_, _| {
            sender.try_send(()).ok();
        })
    });
    let mut timeout = cx.background_executor().timer(Duration::from_secs(120));
    loop {
        if view.read_with(cx, |view, _| {
            view.root_thread_view().is_some()
                || view.has_load_error()
                || view.needs_authentication()
        }) {
            return Ok(());
        }
        match future::select(Box::pin(receiver.recv()), &mut timeout).await {
            future::Either::Left((received, _)) => received?,
            future::Either::Right(_) => anyhow::bail!("Timed out starting the agent"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{StubAgentServer, init_test};
    use acp_thread::{AgentSessionConfigOptions, StubAgentConnection};
    use gpui::TestAppContext;

    #[derive(Default)]
    struct CatalogOptions {
        selected_model: std::cell::Cell<bool>,
        stall_defaults: bool,
    }

    impl AgentSessionConfigOptions for CatalogOptions {
        fn wait_for_startup_defaults(&self, cx: &mut App) -> Task<Result<()>> {
            if self.stall_defaults {
                cx.spawn(async |_| future::pending().await)
            } else {
                Task::ready(Ok(()))
            }
        }

        fn config_options(&self) -> Vec<acp::SessionConfigOption> {
            let (model, effort, effort_name) = if self.selected_model.get() {
                ("review", "extended", "Extended")
            } else {
                ("default", "quick", "Quick")
            };
            vec![
                acp::SessionConfigOption::select(
                    "active_model",
                    "Model",
                    model,
                    vec![
                        acp::SessionConfigSelectOption::new("default", "Default"),
                        acp::SessionConfigSelectOption::new("unavailable", "Unavailable"),
                        acp::SessionConfigSelectOption::new("review", "Review"),
                    ],
                )
                .category(acp::SessionConfigOptionCategory::Model),
                acp::SessionConfigOption::select(
                    "reasoning",
                    "Reasoning",
                    effort,
                    vec![acp::SessionConfigSelectOption::new(effort, effort_name)],
                )
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
            ]
        }

        fn set_config_option(
            &self,
            id: acp::SessionConfigId,
            value: acp::SessionConfigOptionValue,
            _: &mut App,
        ) -> Task<Result<Vec<acp::SessionConfigOption>>> {
            if id.0.as_ref() == "active_model"
                && value == acp::SessionConfigOptionValue::id("review")
            {
                self.selected_model.set(true);
                Task::ready(Ok(self.config_options()))
            } else {
                Task::ready(Err(anyhow::anyhow!("Model unavailable")))
            }
        }
    }

    async fn start_test_probe(
        connection: StubAgentConnection,
        cx: &mut TestAppContext,
    ) -> Task<Result<AvailableAgent>> {
        init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new("/catalog");
        fs.insert_tree(root, json!({})).await;
        let project = Project::test(fs, [root], cx).await;
        cx.update(|cx| {
            cx.spawn(async move |cx| {
                probe_agent_models(
                    AvailableAgent {
                        id: "test".into(),
                        name: "Test".into(),
                        is_native: false,
                        models: Vec::new(),
                        models_error: None,
                        cleanup_error: None,
                        reasoning_efforts: Vec::new(),
                    },
                    Rc::new(StubAgentServer::new(connection)),
                    project,
                    PathList::new(&[root]),
                    cx,
                )
                .await
            })
        })
    }

    #[gpui::test]
    async fn agent_model_discovery_closes_before_returning_model_specific_efforts(
        cx: &mut TestAppContext,
    ) {
        let connection = StubAgentConnection::new()
            .with_supports_close_session(true)
            .with_config_options(|_, _| Rc::new(CatalogOptions::default()));
        let close = connection.defer_next_close_response();
        let mut discovery = start_test_probe(connection.clone(), cx).await;
        cx.run_until_parked();
        assert_eq!(connection.take_close_session_calls().len(), 1);
        assert_eq!(connection.shutdown_calls(), 0);
        assert!((&mut discovery).now_or_never().is_none());
        close.send(Ok(())).unwrap();

        let entry = discovery.await.unwrap();
        assert!(entry.models_error.is_none());
        assert!(entry.cleanup_error.is_none());
        let [default, unavailable, review] = entry.models.as_slice() else {
            panic!("Expected three models, got {:?}", entry.models);
        };
        assert_eq!(default.id, "default");
        assert!(default.is_default);
        assert_eq!(default.reasoning_efforts[0].id, "quick");
        assert_eq!(unavailable.id, "unavailable");
        assert_eq!(
            unavailable.reasoning_error.as_deref(),
            Some("Model unavailable")
        );
        assert_eq!(review.id, "review");
        assert_eq!(review.reasoning_efforts[0].id, "extended");
        assert_eq!(connection.shutdown_calls(), 1);
    }

    #[gpui::test]
    async fn agent_model_discovery_reports_discovery_and_close_failures(cx: &mut TestAppContext) {
        let connection = StubAgentConnection::new().with_supports_close_session(true);
        let close = connection.defer_next_close_response();
        let discovery = start_test_probe(connection.clone(), cx).await;
        cx.run_until_parked();
        close.send(Err(anyhow::anyhow!("Close failed"))).unwrap();

        let entry = discovery.await.unwrap();
        assert!(entry.models.is_empty());
        assert_eq!(
            entry.models_error.as_deref(),
            Some("The agent did not advertise session configuration options")
        );
        assert_eq!(entry.cleanup_error.as_deref(), Some("Close failed"));
        assert_eq!(connection.take_close_session_calls().len(), 1);
        assert_eq!(connection.shutdown_calls(), 1);
    }

    #[gpui::test]
    async fn agent_model_discovery_shuts_down_after_cancellation_and_close_timeout(
        cx: &mut TestAppContext,
    ) {
        let connection = StubAgentConnection::new()
            .with_supports_close_session(true)
            .with_config_options(|_, _| {
                Rc::new(CatalogOptions {
                    stall_defaults: true,
                    ..CatalogOptions::default()
                })
            });
        let _close = connection.defer_next_close_response();
        let discovery = start_test_probe(connection.clone(), cx).await;
        cx.run_until_parked();
        assert!(connection.take_close_session_calls().is_empty());
        drop(discovery);
        cx.run_until_parked();
        assert_eq!(connection.take_close_session_calls().len(), 1);
        assert_eq!(connection.shutdown_calls(), 0);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert_eq!(connection.shutdown_calls(), 1);
    }
}
