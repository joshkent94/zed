use super::{ListEntry, Sidebar, workspace_path_list};
use agent_client_protocol::v2::schema::ContentBlock;
use agent_ui::{
    Agent, AgentPanel, ConversationView, MessageEditor, PreparedThreadSettings, ProjectError,
};
use anyhow::{Context as _, Result, ensure};
use editor::Editor;
use gpui::{
    App, AsyncWindowContext, Context, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    PathPromptOptions, SharedString, Stateful, Subscription, Task, TaskExt as _, WeakEntity,
    Window, prelude::*,
};
use remote_connection::RemoteConnectionPrompt;
use std::{path::Path, time::Duration};
use ui::{
    CommonAnimationExt as _, ContextMenu, DropdownMenu, DropdownStyle, PopoverMenu, Switch,
    Tooltip, prelude::*,
};
use util::{ResultExt as _, path_list::PathList};
use workspace::{ModalView, MultiWorkspace, OpenMode, ProjectGroupKey, RemovalIntent, Workspace};

const MINIMUM_LOAD: Duration = Duration::from_secs(1);

pub(super) struct ProjectChoice {
    pub(super) key: ProjectGroupKey,
    pub(super) label: SharedString,
    pub(super) worktrees: Vec<(PathList, SharedString)>,
}

pub(super) fn projects(sidebar: &Sidebar, owner: &MultiWorkspace, cx: &App) -> Vec<ProjectChoice> {
    let contents = sidebar
        .collect_contents(owner, String::new(), true, Default::default(), cx)
        .contents;
    let mut projects = vec![ProjectChoice {
        key: no_project_key(),
        label: "No Project".into(),
        worktrees: vec![(PathList::default(), "None".into())],
    }];
    for entry in contents.entries {
        match entry {
            ListEntry::ProjectHeader { key, label, .. } => {
                projects.push(ProjectChoice {
                    label: key
                        .host()
                        .map(|host| format!("{label} ({})", host.display_name()).into())
                        .unwrap_or(label),
                    key,
                    worktrees: Vec::new(),
                });
            }
            ListEntry::WorktreeHeader {
                roots,
                label,
                branch,
                extra_worktrees,
                ..
            } => {
                if let Some(project) = projects.last_mut() {
                    let paths = paths_from_header(&roots, &project.key);
                    if project.worktrees.iter().any(|(other, _)| other == &paths) {
                        continue;
                    }
                    let label = std::iter::once((label, branch))
                        .chain(extra_worktrees)
                        .map(|(label, branch)| match branch {
                            Some(branch) if branch != label => format!("{label} ({branch})"),
                            _ => label.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(" / ");
                    project.worktrees.push((paths, label.into()));
                }
            }
            _ => {}
        }
    }
    for workspace in owner.workspaces() {
        let key = owner.project_group_key_for_workspace(workspace, cx);
        let paths = workspace_path_list(workspace, cx);
        if let Some(project) = projects.iter_mut().find(|project| project.key == key)
            && !paths.is_empty()
            && !project.worktrees.iter().any(|(other, _)| other == &paths)
        {
            let label = super::workspace_menu_worktree_labels(workspace, cx)
                .iter()
                .map(|label| label.text())
                .collect::<Vec<_>>()
                .join(" / ");
            project.worktrees.push((paths, label.into()));
        }
    }
    projects
}

/// Changes whenever the project choices may have.
fn projects_fingerprint(sidebar: &Sidebar, owner: &MultiWorkspace, cx: &App) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for entry in &sidebar.contents.entries {
        match entry {
            ListEntry::ProjectHeader { key, label, .. } => (key, label).hash(&mut hasher),
            ListEntry::WorktreeHeader {
                roots,
                label,
                branch,
                extra_worktrees,
                is_collapsed,
                ..
            } => (roots, label, branch, extra_worktrees, is_collapsed).hash(&mut hasher),
            _ => {}
        }
    }
    for workspace in owner.workspaces() {
        workspace.entity_id().hash(&mut hasher);
        workspace_path_list(workspace, cx).paths().hash(&mut hasher);
    }
    // A collapsed project's worktrees are not among the sidebar's entries, so the listings they come from are hashed too.
    let hash_one = |hash: &dyn Fn(&mut std::collections::hash_map::DefaultHasher)| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash(&mut hasher);
        hasher.finish()
    };
    let mut listings = Vec::new();
    for (key, worktrees) in &sidebar.closed_group_worktrees {
        listings.push(hash_one(&|hasher| (key, worktrees).hash(hasher)));
    }
    for (key, paths) in &sidebar.multi_root_worktree_groups {
        listings.push(hash_one(&|hasher| {
            (key, paths.folder_path_list().paths()).hash(hasher)
        }));
    }
    for workspace in sidebar.all_workspaces(cx) {
        let project = workspace.read(cx).project().read(cx);
        for repository in project.repositories(cx).values() {
            let snapshot = repository.read(cx).snapshot();
            listings.push(hash_one(&|hasher| {
                snapshot.work_directory_abs_path.hash(hasher);
                snapshot
                    .branch
                    .as_ref()
                    .map(|branch| branch.name())
                    .hash(hasher);
                snapshot.linked_worktrees().hash(hasher);
            }));
        }
    }
    // The maps iterate in no fixed order.
    listings.sort_unstable();
    listings.hash(&mut hasher);
    hasher.finish()
}

fn paths_from_header(roots: &[SharedString], key: &ProjectGroupKey) -> PathList {
    if roots.iter().all(|root| root.is_empty()) {
        key.path_list().clone()
    } else {
        PathList::new(
            &roots
                .iter()
                .map(|root| Path::new(root.as_ref()))
                .collect::<Vec<_>>(),
        )
    }
}

pub(super) fn no_project_key() -> ProjectGroupKey {
    ProjectGroupKey::new(None, PathList::default())
}

/// Where a form error is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Field {
    Project,
    Worktree,
    Submission,
}

impl Field {
    pub(super) fn of(error: &anyhow::Error) -> Self {
        if error.is::<ProjectError>() {
            Self::Project
        } else {
            Self::Worktree
        }
    }
}

#[derive(Clone)]
pub(super) struct Destination {
    pub(super) project: ProjectGroupKey,
    /// The base worktree, when `new_worktree` is set.
    pub(super) paths: PathList,
    /// Create a worktree for the thread when it is created, so a cancelled form leaves none behind.
    pub(super) new_worktree: bool,
}

fn default_paths(key: &ProjectGroupKey, owner: &MultiWorkspace, cx: &App) -> PathList {
    owner
        .last_active_workspace_for_group(key, cx)
        .map(|workspace| workspace_path_list(&workspace, cx))
        .unwrap_or_else(|| key.path_list().clone())
}

pub(super) fn initial_destination(
    sidebar: &Sidebar,
    owner: &MultiWorkspace,
    use_selection: bool,
    cx: &App,
) -> Destination {
    if use_selection
        && let Some(index) = sidebar.selection
        && let Some(project) = sidebar.selected_group_key()
        && let Some(entry) = sidebar.contents.entries.get(index)
    {
        let paths = match entry {
            ListEntry::Thread(thread) => thread.metadata.folder_paths().clone(),
            ListEntry::Terminal(terminal) => terminal.metadata.folder_paths().clone(),
            ListEntry::WorktreeHeader { roots, .. } => paths_from_header(roots, &project),
            ListEntry::ProjectHeader { .. } => default_paths(&project, owner, cx),
        };
        return Destination {
            project,
            paths,
            new_worktree: false,
        };
    }
    if use_selection && sidebar.projectless_thread_selected() {
        return Destination {
            project: no_project_key(),
            paths: PathList::default(),
            new_worktree: false,
        };
    }
    let workspace = owner.workspace();
    Destination {
        project: owner.project_group_key_for_workspace(workspace, cx),
        paths: workspace_path_list(workspace, cx),
        new_worktree: false,
    }
}

impl Sidebar {
    /// Shows the thread the form created in `workspace`, which may sit in a collapsed group or off screen.
    pub(super) fn reveal_created_thread(
        &mut self,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let key = workspace.read(cx).project_group_key(cx);
        if key.path_list().is_empty() {
            self.set_projectless_collapsed(false, cx);
        } else {
            self.set_group_expanded(&key, true, cx);
        }
        self.expand_worktree_groups_for(workspace, cx);
        let workspace = workspace.clone();
        let this = cx.entity();
        // The thread is only listed once the effects of creating it have run.
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                this.update_entries(cx);
                let created = workspace
                    .read(cx)
                    .panel::<AgentPanel>(cx)
                    .and_then(|panel| panel.read(cx).active_thread_id(cx));
                let index = this.contents.entries.iter().position(|entry| {
                    matches!(entry, ListEntry::Thread(thread) if Some(thread.metadata.thread_id) == created)
                });
                if let Some(index) = index {
                    this.scroll_to_reveal_entry(index);
                }
            });
        });
    }

    pub fn most_recent_workspace_window(cx: &App) -> Option<gpui::WindowHandle<MultiWorkspace>> {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .max_by_key(|window| {
                let sidebar = window
                    .read(cx)
                    .ok()?
                    .sidebar()?
                    .to_any()
                    .downcast::<Sidebar>()
                    .ok()?;
                sidebar.read(cx).window_last_active
            })
    }
}

#[derive(Default)]
pub(super) struct ThreadFormDraft {
    pub(super) agent: Agent,
    pub(super) destination: Option<Destination>,
    pub(super) text: String,
    pub(super) content: Option<Vec<ContentBlock>>,
    pub(super) error: Option<(Field, String)>,
    pub(super) settings: PreparedThreadSettings,
}

impl ThreadFormDraft {
    pub(super) fn new(
        sidebar: &Sidebar,
        owner: &MultiWorkspace,
        use_focused_row: bool,
        window: &Window,
        cx: &App,
    ) -> Self {
        let use_selection = use_focused_row
            && matches!(sidebar.view, super::SidebarView::ThreadList)
            && sidebar.focus_handle.contains_focused(window, cx);
        let agent = owner
            .workspace()
            .read(cx)
            .panel::<AgentPanel>(cx)
            .map(|panel| panel.read(cx).selected_agent(cx))
            .unwrap_or_default();
        Self {
            agent,
            destination: Some(initial_destination(sidebar, owner, use_selection, cx)),
            ..Self::default()
        }
    }
}

pub(super) struct ThreadFormOptions {
    pub(super) sign_in_message: fn(&str) -> String,
    pub(super) allow_offline_prompt: bool,
    pub(super) confirm_model_fallback: bool,
    /// The coordinator switch's initial state, or `None` to leave the switch out.
    pub(super) coordinator: Option<bool>,
}

pub(super) fn show_prompt_modal<M: ModalView>(
    sidebar: Entity<Sidebar>,
    owner: Entity<MultiWorkspace>,
    draft: ThreadFormDraft,
    options: ThreadFormOptions,
    window: &mut Window,
    cx: &mut App,
    build: impl FnOnce(Entity<ThreadForm>, &mut Window, &mut Context<M>) -> M,
) {
    // Listing projects reads the active workspace, which is being updated while the modal is built.
    let choices = projects(sidebar.read(cx), owner.read(cx), cx);
    let fingerprint = projects_fingerprint(sidebar.read(cx), owner.read(cx), cx);
    let workspace = owner.read(cx).workspace().clone();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            let form = cx.new(|cx| {
                ThreadForm::new(sidebar, choices, fingerprint, draft, options, window, cx)
            });
            build(form, window, cx)
        });
    });
}

pub(super) fn modal_frame(id: &'static str, focus: &FocusHandle, cx: &App) -> Stateful<Div> {
    v_flex()
        .id(id)
        // Existing keybindings use this context in both workflows.
        .key_context("NewThreadModal")
        .tab_group()
        .track_focus(focus)
        .w(rems(40.))
        .p_4()
        .gap_3()
        .elevation_3(cx)
}

pub(super) struct ThreadFormSubmit;

impl EventEmitter<ThreadFormSubmit> for ThreadForm {}

pub(super) struct ThreadForm {
    options: ThreadFormOptions,
    /// Kept while the project cannot have a coordinator, so choosing another project restores it.
    coordinator: Option<bool>,
    pub(super) sidebar: Entity<Sidebar>,
    projects: Vec<ProjectChoice>,
    pub(super) projects_fingerprint: u64,
    pub(super) agent: Agent,
    settings: PreparedThreadSettings,
    pub(super) destination: Option<Destination>,
    pub(super) error: Option<(Field, String)>,
    /// The prompt's mentions and images, which the plain prompt cannot hold, and the text they belong to.
    pub(super) restore: Option<(String, Vec<ContentBlock>)>,
    pub(super) prompt: Entity<Editor>,
    pub(super) agent_focus: FocusHandle,
    pub(super) project_focus: FocusHandle,
    pub(super) prompt_focus: FocusHandle,
    pub(super) prepared: Option<Prepared>,
    /// A workspace opened only to prepare a session, closed again unless the thread is created.
    pub(super) opened_workspace: Option<Entity<Workspace>>,
    pub(super) connection_prompt: Option<Entity<RemoteConnectionPrompt>>,
    pub(super) preparing: bool,
    session_settled: bool,
    minimum_load_elapsed: bool,
    minimum_load: Task<()>,
    prepare_task: Task<()>,
    _subscriptions: [Subscription; 2],
}

/// A session started before the thread is created, so the prompt can offer
/// the agent's commands and skills. Dropping it closes the session.
pub(super) struct Prepared {
    pub(super) view: Entity<ConversationView>,
    pub(super) workspace: Entity<Workspace>,
    pub(super) editor: Option<Entity<MessageEditor>>,
    model_selection_error: Option<String>,
    _observation: Subscription,
}

pub(super) fn close_background_workspace(
    owner: &Entity<MultiWorkspace>,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    if owner.read(cx).workspace() == &workspace {
        return;
    }
    owner
        .update(cx, |owner, cx| {
            owner.remove([workspace], RemovalIntent::KeepProject, window, cx)
        })
        .detach_and_log_err(cx);
}

/// Opening a project whose folders are all gone falls back to the project's own folders, activating a workspace that is already open.
pub(super) async fn local_folders_exist(
    owner: &Entity<MultiWorkspace>,
    paths: &PathList,
    cx: &mut AsyncWindowContext,
) -> bool {
    let fs = owner.read_with(cx, |owner, cx| {
        owner.workspace().read(cx).app_state().fs.clone()
    });
    for path in paths.paths() {
        if !fs.is_dir(path).await {
            return false;
        }
    }
    true
}

async fn prepare(
    modal: &WeakEntity<ThreadForm>,
    owner: &Entity<MultiWorkspace>,
    destination: &Destination,
    agent: Agent,
    settings: PreparedThreadSettings,
    cx: &mut AsyncWindowContext,
) -> Result<Option<(Entity<ConversationView>, Entity<Workspace>)>> {
    let key = &destination.project;
    let paths = &destination.paths;
    let existing = owner.read_with(cx, |owner, cx| {
        owner.workspace_for_paths(paths, key.host(), cx)
    });
    let workspace = match existing {
        Some(workspace) => workspace,
        None => {
            if key.host().is_none() && !local_folders_exist(owner, paths, cx).await {
                return Ok(None);
            }
            let form = modal.clone();
            let workspace_owner = modal.clone();
            owner
                .update_in(cx, |owner, window, cx| {
                    owner.find_or_create_workspace(
                        paths.clone(),
                        key.host().cloned(),
                        Some(key.clone()),
                        move |options, window, cx| {
                            if remote::has_active_connection(&options, cx) {
                                return remote_connection::connect_reusing_pool(options, cx);
                            }
                            let prompt = cx.new(|cx| {
                                let mut prompt =
                                    RemoteConnectionPrompt::for_connection(&options, window, cx);
                                prompt.set_status(
                                    Some(format!("Connecting to {}", options.display_name())),
                                    cx,
                                );
                                prompt
                            });
                            if let Err(error) = form.update(cx, |form, cx| {
                                form.connection_prompt = Some(prompt.clone());
                                cx.notify();
                            }) {
                                return Task::ready(Err(error));
                            }
                            remote_connection::connect(
                                remote::ConnectionIdentifier::setup(),
                                options,
                                prompt,
                                window,
                                cx,
                            )
                        },
                        Some(Box::new(move |_, _, cx| {
                            // Record ownership before restoring items, which can outlive the form.
                            let workspace = cx.entity();
                            workspace_owner
                                .update(cx, |modal, _| {
                                    modal.opened_workspace = Some(workspace);
                                })
                                .log_err();
                        })),
                        OpenMode::Add,
                        None,
                        window,
                        cx,
                    )
                })?
                .await?
        }
    };
    if workspace.read_with(cx, |workspace, cx| {
        PathList::new(&workspace.root_paths(cx)) != *paths
    }) {
        return Ok(None);
    }
    if let Some(task) = workspace.update(cx, |workspace, _| workspace.take_panels_task()) {
        task.await?;
    }
    let panel = Sidebar::ensure_agent_panel(&workspace.downgrade(), cx).await?;
    let view = panel.update_in(cx, |panel, window, cx| {
        panel.prepare_thread(
            agent,
            paths.clone(),
            settings,
            agent_ui::AgentThreadSource::ThreadModal,
            window,
            cx,
        )
    })??;
    Ok(Some((view, workspace)))
}

pub(super) async fn ensure_worktree_exists(
    workspace: &Entity<Workspace>,
    paths: &PathList,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let checks = workspace.read_with(cx, |workspace, cx| {
        let project = workspace.project().read(cx);
        paths
            .paths()
            .iter()
            .map(|path| {
                project
                    .host_path_is_dir(path, cx)
                    .context("Cannot verify this worktree on its host")
            })
            .collect::<Result<Vec<_>>>()
    })?;
    for check in checks {
        ensure!(
            check.await? == Some(true),
            "The selected worktree no longer exists"
        );
    }
    Ok(())
}

impl ThreadForm {
    fn new(
        sidebar: Entity<Sidebar>,
        projects: Vec<ProjectChoice>,
        projects_fingerprint: u64,
        draft: ThreadFormDraft,
        options: ThreadFormOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prompt = cx.new(|cx| {
            let mut editor = Editor::auto_height(3, 9, window, cx);
            editor.set_placeholder_text("Something to get you going...", window, cx);
            editor.set_text(draft.text.clone(), window, cx);
            editor
        });
        let prompt_focus = prompt.focus_handle(cx).tab_index(3).tab_stop(true);
        let observation = cx.observe(&sidebar, |this: &mut Self, _, cx| {
            this.refresh_projects(cx);
            cx.notify();
        });
        let window_handle = window.window_handle();
        let release = cx.on_release(move |this: &mut Self, cx| {
            let Some(workspace) = this.opened_workspace.take() else {
                return;
            };
            let Some(owner) = this.sidebar.read(cx).multi_workspace.upgrade() else {
                return;
            };
            cx.defer(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| {
                        close_background_workspace(&owner, workspace, window, cx)
                    })
                    .log_err();
            });
        });
        let mut form = Self {
            coordinator: options.coordinator,
            options,
            sidebar,
            projects,
            projects_fingerprint,
            agent: draft.agent,
            settings: draft.settings,
            destination: draft.destination,
            error: draft.error,
            restore: draft.content.map(|content| (draft.text, content)),
            prompt,
            agent_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            project_focus: cx.focus_handle().tab_index(1).tab_stop(true),
            prompt_focus,
            prepared: None,
            opened_workspace: None,
            connection_prompt: None,
            preparing: false,
            session_settled: false,
            minimum_load_elapsed: false,
            minimum_load: Task::ready(()),
            prepare_task: Task::ready(()),
            _subscriptions: [observation, release],
        };
        form.retarget(window, cx);
        form
    }

    /// The sidebar notifies on every change to any thread, and listing the projects rebuilds all of its entries.
    fn refresh_projects(&mut self, cx: &App) {
        let sidebar = self.sidebar.read(cx);
        let Some(owner) = sidebar.multi_workspace.upgrade() else {
            return;
        };
        let owner = owner.read(cx);
        let fingerprint = projects_fingerprint(sidebar, owner, cx);
        if self.projects_fingerprint != fingerprint {
            self.projects_fingerprint = fingerprint;
            self.projects = projects(sidebar, owner, cx);
        }
    }

    pub(super) fn project(&self) -> Option<&ProjectChoice> {
        let destination = self.destination.as_ref()?;
        self.projects
            .iter()
            .find(|project| project.key == destination.project)
    }

    fn supports_coordinator(&self, cx: &App) -> bool {
        self.prepared.as_ref().is_some_and(|prepared| {
            let project = prepared.workspace.read(cx).project().read(cx);
            !project.repositories(cx).is_empty()
        }) || self
            .project()
            .is_some_and(|project| self.sidebar.read(cx).can_create_worktree(&project.key, cx))
    }

    pub(super) fn is_coordinator(&self, cx: &App) -> bool {
        self.coordinator == Some(true) && self.supports_coordinator(cx)
    }

    pub(super) fn worktree_label(&self) -> Option<SharedString> {
        let destination = self.destination.as_ref()?;
        let project = self.project()?;
        if destination.new_worktree {
            return Some("New Worktree".into());
        }
        project
            .worktrees
            .iter()
            .find(|(paths, _)| *paths == destination.paths)
            .map(|(_, label)| label.clone())
    }

    pub(super) fn prompt_text(&self, cx: &App) -> String {
        match self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.editor.as_ref())
        {
            Some(editor) => editor.read(cx).text(cx),
            None => self.prompt.read(cx).text(cx),
        }
    }

    pub(super) fn insert_dropped_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prepared) = self.prepared.as_ref() else {
            return;
        };
        let Some(editor) = prepared.editor.clone() else {
            return;
        };
        let project = prepared.workspace.read(cx).project().clone();
        let tasks = paths
            .paths()
            .iter()
            .map(|path| Workspace::project_path_for_path(project.clone(), path, false, cx))
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |_this, cx| {
            let mut paths = vec![];
            let mut added_worktrees = vec![];
            for task in tasks {
                if let Some((worktree, project_path)) = task.await.log_err() {
                    added_worktrees.push(worktree);
                    paths.push(project_path);
                }
            }
            editor
                .update_in(cx, |editor, window, cx| {
                    editor.insert_dragged_files(paths, added_worktrees, window, cx);
                    editor.focus_handle(cx).focus(window, cx);
                })
                .log_err();
        })
        .detach();
    }

    pub(super) fn set_agent(&mut self, agent: Agent, window: &mut Window, cx: &mut Context<Self>) {
        self.settings = PreparedThreadSettings::default();
        self.agent = agent;
        self.retarget(window, cx);
    }

    pub(super) fn set_destination(
        &mut self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.changing_model_selection(cx) {
            return;
        }
        let previous = self.destination.replace(destination.clone());
        self.error = None;
        // “New Worktree” can use the session already prepared in its base directory.
        if previous.is_some_and(|previous| {
            previous.project == destination.project && previous.paths == destination.paths
        }) && self
            .prepared
            .as_ref()
            .is_some_and(|session| session.editor.is_some())
        {
            cx.notify();
        } else {
            self.settings = self.current_settings(cx);
            self.retarget(window, cx);
        }
    }

    pub(super) fn current_settings(&self, cx: &App) -> PreparedThreadSettings {
        self.prepared
            .as_ref()
            .filter(|prepared| prepared.model_selection_error.is_none())
            .map(|prepared| prepared.view.read(cx).prepared_model_settings(cx))
            .unwrap_or_else(|| self.settings.clone())
    }

    /// The prompt and thread creation wait for the session, so that the
    /// prompt always offers the agent's commands and skills.
    fn set_preparing(&mut self, preparing: bool, cx: &mut Context<Self>) {
        self.preparing = preparing;
        self.prompt
            .update(cx, |prompt, _| prompt.set_read_only(preparing));
        cx.notify();
    }

    fn finish_preparing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_preparing(false, cx);
        let Some(editor) = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.editor.as_ref())
        else {
            return;
        };
        // The session's editor is only rendered from now on, so it could not hold focus earlier.
        let focus = editor.focus_handle(cx).tab_index(3).tab_stop(true);
        if self.prompt_focus.is_focused(window) {
            focus.focus(window, cx);
        }
        self.prompt_focus = focus;
    }

    fn session_settled(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session_settled = true;
        if self.minimum_load_elapsed {
            self.finish_preparing(window, cx);
        }
    }

    pub(super) fn needs_sign_in(&self, cx: &App) -> bool {
        self.prepared
            .as_ref()
            .is_some_and(|prepared| prepared.view.read(cx).needs_authentication())
    }

    /// Replaces the prepared session with one for the current agent and destination.
    fn retarget(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.prepared.take().and_then(|prepared| prepared.editor) {
            let text = editor.read(cx).text(cx);
            let focused = editor.focus_handle(cx).is_focused(window);
            self.restore = Some((
                text.clone(),
                editor.read(cx).draft_content_blocks_snapshot(cx),
            ));
            self.prompt
                .update(cx, |prompt, cx| prompt.set_text(text, window, cx));
            self.prompt_focus = self.prompt.focus_handle(cx).tab_index(3).tab_stop(true);
            if focused {
                self.prompt_focus.focus(window, cx);
            }
        }
        self.set_preparing(false, cx);
        self.minimum_load = Task::ready(());
        self.prepare_task = Task::ready(());
        self.connection_prompt.take();
        let Some(owner) = self.sidebar.read(cx).multi_workspace.upgrade() else {
            return;
        };
        let destination = self
            .destination
            .clone()
            .filter(|_| self.worktree_label().is_some());
        if let Some(workspace) = self.opened_workspace.take_if(|workspace| {
            destination.as_ref().is_none_or(|destination| {
                workspace_path_list(workspace, cx) != destination.paths
                    || workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .remote_connection_options(cx)
                        != destination.project.host()
            })
        }) {
            close_background_workspace(&owner, workspace, window, cx);
        }
        let Some(destination) = destination else {
            return;
        };
        let agent = self.agent.clone();
        self.set_preparing(true, cx);
        self.session_settled = false;
        self.minimum_load_elapsed = false;
        self.minimum_load = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(MINIMUM_LOAD).await;
            this.update_in(cx, |this, window, cx| {
                this.minimum_load_elapsed = true;
                if this.session_settled {
                    this.finish_preparing(window, cx);
                }
            })
            .log_err();
        });
        let settings = self.settings.clone();
        self.prepare_task = cx.spawn_in(window, async move |this, cx| {
            let prepared = prepare(&this, &owner, &destination, agent, settings, cx).await;
            this.update_in(cx, |this, window, cx| {
                if this.connection_prompt.take().is_some()
                    && this.prompt_focus.contains_focused(window, cx)
                {
                    this.prompt_focus.focus(window, cx);
                }
                match prepared {
                    Ok(Some((view, workspace))) => this.set_prepared(view, workspace, window, cx),
                    Ok(None) => this.session_settled(window, cx),
                    Err(error) => {
                        this.error = Some((Field::of(&error), error.to_string()));
                        this.session_settled(window, cx)
                    }
                }
            })
            .log_err();
        });
    }

    fn set_prepared(
        &mut self,
        view: Entity<ConversationView>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let observation = cx.observe_in(&view, window, |this, _, window, cx| {
            this.prepared_changed(window, cx)
        });
        self.prepared = Some(Prepared {
            view,
            workspace,
            editor: None,
            model_selection_error: None,
            _observation: observation,
        });
        self.prepared_changed(window, cx);
    }

    fn prepared_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(prepared) = self.prepared.as_mut() else {
            return;
        };
        if prepared.editor.is_some() {
            return;
        }
        let view = prepared.view.read(cx);
        if view.is_loading() && self.session_settled {
            self.session_settled = false;
            self.set_preparing(true, cx);
            return;
        }
        let editor = view.message_editor(cx);
        if editor.is_none()
            && !view.has_load_error()
            && !(self.options.allow_offline_prompt && view.needs_authentication())
        {
            return;
        }
        if let Some(message) = prepared
            .view
            .update(cx, |view, _| view.take_model_selection_warning())
        {
            if self.options.confirm_model_fallback {
                prepared.model_selection_error = Some(message);
            } else {
                self.error = Some((Field::Worktree, message));
            }
        }
        prepared.editor = editor.clone();
        self.session_settled(window, cx);
        let Some(editor) = editor else {
            return;
        };
        let text = self.prompt.read(cx).text(cx);
        // Editing the plain prompt in the meantime leaves the saved content out of date.
        let content = self
            .restore
            .take()
            .filter(|(restored_text, _)| *restored_text == text);
        editor.update(cx, |editor, cx| match content {
            Some((_, content)) => editor.set_message(content, window, cx),
            None => editor.insert_text(&text, window, cx),
        });
    }

    fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // shortcut: always the system folder picker, because the in-app one is a modal that would replace this form; upgrade if `use_system_path_prompts: false` must be honored here.
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add Project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let Some(paths) = selection.await?? else {
                    return anyhow::Ok(());
                };
                this.update_in(cx, |this, window, cx| {
                    this.add_project_paths(PathList::new(&paths), window, cx)
                })?
                .await
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    this.error = Some((Field::Project, error.to_string()));
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
    }

    pub(super) fn add_project_paths(
        &mut self,
        paths: PathList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let sidebar = self.sidebar.clone();
        let Some(owner) = sidebar.read(cx).multi_workspace.upgrade() else {
            return Task::ready(Ok(()));
        };
        let open = owner.update(cx, |owner, cx| {
            // An existing workspace is selected as is, because opening it again would activate it and dismiss this form.
            match owner.workspace_for_paths(&paths, None, cx) {
                Some(workspace) => Task::ready(Ok(workspace)),
                None => owner.find_or_create_local_workspace(
                    paths,
                    None,
                    None,
                    OpenMode::Add,
                    None,
                    window,
                    cx,
                ),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let workspace = open.await?;
            this.update_in(cx, |this, window, cx| {
                this.refresh_projects(cx);
                let destination = Destination {
                    project: workspace.read(cx).project_group_key(cx),
                    paths: workspace_path_list(&workspace, cx),
                    new_worktree: false,
                };
                this.set_destination(destination, window, cx);
            })
        })
    }

    pub(super) fn changing_model_selection(&self, cx: &App) -> bool {
        self.prepared
            .as_ref()
            .and_then(|prepared| prepared.view.read(cx).root_thread_view())
            .and_then(|thread| thread.read(cx).config_options_view.clone())
            .is_some_and(|options| options.read(cx).is_changing_selection())
    }
}

impl Render for ThreadForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let project_label = self
            .project()
            .map(|project| project.label.clone())
            .unwrap_or_else(|| "Select project".into());
        let worktree_label = self.worktree_label();
        let modal = cx.entity();
        let project_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            menu = menu
                .entry("Add Project…", None, {
                    let modal = modal.downgrade();
                    move |window, cx| {
                        modal
                            .update(cx, |modal, cx| modal.add_project(window, cx))
                            .log_err();
                    }
                })
                .separator();
            for (index, project) in self.projects.iter().enumerate() {
                if index == 1 {
                    menu = menu.separator();
                }
                let key = project.key.clone();
                let modal = modal.downgrade();
                menu = menu.entry(project.label.clone(), None, move |window, cx| {
                    modal
                        .update(cx, |modal, cx| {
                            let destination = Destination {
                                paths: modal
                                    .sidebar
                                    .read(cx)
                                    .multi_workspace
                                    .upgrade()
                                    .map(|owner| default_paths(&key, owner.read(cx), cx))
                                    .unwrap_or_else(|| key.path_list().clone()),
                                project: key.clone(),
                                new_worktree: false,
                            };
                            modal.set_destination(destination, window, cx);
                        })
                        .log_err();
                });
            }
            menu
        });
        let can_create_worktree = self
            .project()
            .is_some_and(|project| self.sidebar.read(cx).can_create_worktree(&project.key, cx));
        let worktree_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            if let Some(project) = self.project() {
                if can_create_worktree {
                    let destination = Destination {
                        project: project.key.clone(),
                        paths: project.key.path_list().clone(),
                        new_worktree: true,
                    };
                    let modal = modal.downgrade();
                    menu = menu
                        .entry("New Worktree", None, move |window, cx| {
                            modal
                                .update(cx, |modal, cx| {
                                    modal.set_destination(destination.clone(), window, cx)
                                })
                                .log_err();
                        })
                        .separator();
                }
                for (paths, label) in &project.worktrees {
                    let destination = Destination {
                        project: project.key.clone(),
                        paths: paths.clone(),
                        new_worktree: false,
                    };
                    let modal = modal.downgrade();
                    menu = menu.entry(label.clone(), None, move |window, cx| {
                        modal
                            .update(cx, |modal, cx| {
                                modal.set_destination(destination.clone(), window, cx)
                            })
                            .log_err();
                    });
                }
            }
            menu
        });
        let agent_store = self.sidebar.read(cx).active_workspace(cx).map(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .agent_server_store()
                .clone()
        });
        let agent_label = |agent: &Agent| match (agent, &agent_store) {
            (Agent::Custom { id }, Some(store)) => store
                .read(cx)
                .agent_display_name(id)
                .unwrap_or_else(|| agent.label()),
            _ => agent.label(),
        };
        let selected_agent_label = agent_label(&self.agent);
        let prepared_editor = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.editor.clone());
        // Fills the space between a field's label and its control.
        let field_message = |id: &'static str, message: Option<(SharedString, Color)>| {
            h_flex().id(id).flex_1().min_w_0().justify_end().when_some(
                message,
                |this, (message, color)| {
                    this.tooltip(Tooltip::text(message.clone())).child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(color)
                            .truncate(),
                    )
                },
            )
        };
        let field_error = |field: Field| {
            self.error
                .as_ref()
                .filter(|(error_field, _)| *error_field == field)
                .map(|(_, message)| (SharedString::from(message.clone()), Color::Error))
        };
        let needs_sign_in = self.needs_sign_in(cx);
        let preparing = self.preparing;
        let changing_model = self.changing_model_selection(cx);
        let model_selection_error = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.model_selection_error.clone());
        let accepts_drops = !needs_sign_in
            && !preparing
            && self.prepared.as_ref().is_some_and(|prepared| {
                prepared.editor.is_some()
                    && prepared.workspace.read(cx).project().read(cx).is_local()
            });
        let loading_label = format!("Starting {selected_agent_label}…");
        let session_status = if needs_sign_in {
            Some((self.options.sign_in_message)(&selected_agent_label))
        } else if !preparing
            && self
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.view.read(cx).has_load_error())
        {
            Some(format!(
                "{selected_agent_label} failed to start. Its commands and skills are unavailable."
            ))
        } else {
            None
        };
        let agents = std::iter::once(Agent::NativeAgent)
            .chain(agent_store.iter().flat_map(|store| {
                store
                    .read(cx)
                    .external_agents()
                    .cloned()
                    .map(Agent::from)
                    .collect::<Vec<_>>()
            }))
            .map(|agent| (agent_label(&agent), agent))
            .collect::<Vec<_>>();
        let controls = if preparing
            && !needs_sign_in
            && (!self.session_settled || prepared_editor.is_some())
        {
            None
        } else if let Some(thread) = self
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.view.read(cx).root_thread_view())
        {
            thread.update(cx, |thread, cx| {
                thread.render_modal_model_and_thinking_controls(window, cx)
            })
        } else {
            Some([None, None])
        };
        let loading_models = controls.is_none();
        let [model_selector, effort_selector] = controls.unwrap_or_default();
        let agent_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for (label, agent) in agents {
                let modal = modal.downgrade();
                menu = menu.entry(label, None, move |window, cx| {
                    modal
                        .update(cx, |modal, cx| modal.set_agent(agent.clone(), window, cx))
                        .log_err();
                });
            }
            menu
        });
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_4()
                    .child(div().flex_none().child(Label::new("Agent:")))
                    .child(field_message(
                        "agent-message",
                        session_status.map(|status| (status.into(), Color::Muted)),
                    ))
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_wrap()
                            .justify_end()
                            .gap_1()
                            .child(
                                div()
                                    .flex_none()
                                    .debug_selector(|| "thread-agent-dropdown".into())
                                    .child(
                                        DropdownMenu::new(
                                            "thread-agent",
                                            selected_agent_label,
                                            agent_menu,
                                        )
                                        .aria_label("Agent")
                                        .track_trigger_focus(&self.agent_focus)
                                        .trigger_size(ButtonSize::Medium)
                                        .style(DropdownStyle::Outlined),
                                    ),
                            )
                            .when(loading_models, |row| {
                                row.child(
                                    div()
                                        .debug_selector(|| "thread-models-loading".into())
                                        .child(
                                            Button::new("loading-models", "Loading models…")
                                                .style(ButtonStyle::Outlined)
                                                .size(ButtonSize::Medium)
                                                .loading(true)
                                                .disabled(true),
                                        ),
                                )
                            })
                            .when_some(model_selector, |row, model| {
                                row.child(
                                    div()
                                        .id("thread-model")
                                        .debug_selector(|| "thread-model".into())
                                        .child(model),
                                )
                            })
                            .when_some(effort_selector, |row, effort| {
                                row.child(
                                    div()
                                        .id("thread-thinking")
                                        .debug_selector(|| "thread-thinking".into())
                                        .child(effort),
                                )
                            }),
                    ),
            )
            .when_some(model_selection_error, |form, message| {
                form.child(
                    h_flex()
                        .gap_2()
                        .child(field_message(
                            "thread-form-model-message",
                            Some((message.into(), Color::Error)),
                        ))
                        .child(
                            div()
                                .debug_selector(|| "thread-form-use-selected-model".into())
                                .child(
                                    Button::new(
                                        "use-selected-model",
                                        "Use selected model settings",
                                    )
                                    .style(ButtonStyle::Outlined)
                                    .size(ButtonSize::Compact)
                                    .tab_index(0_isize)
                                    .disabled(preparing || changing_model || loading_models)
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            if let Some(prepared) = &mut this.prepared {
                                                prepared.model_selection_error = None;
                                                cx.notify();
                                            }
                                        },
                                    )),
                                ),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_4()
                    .child(div().flex_none().child(Label::new("Project:")))
                    .child(field_message(
                        "project-message",
                        field_error(Field::Project),
                    ))
                    .child(
                        div()
                            .debug_selector(|| "thread-project-trigger".into())
                            .child(
                                PopoverMenu::new("thread-project")
                                    .trigger(
                                        Button::new("thread-project-trigger", project_label)
                                            .aria_label("Project")
                                            .style(ButtonStyle::Outlined)
                                            .size(ButtonSize::Medium)
                                            .end_icon(
                                                Icon::new(IconName::ChevronUpDown)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .disabled(changing_model)
                                            .track_focus(&self.project_focus),
                                    )
                                    .menu(move |_, _| Some(project_menu.clone())),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .child(div().flex_none().child(Label::new("Worktree:")))
                    .child(field_message(
                        "worktree-message",
                        field_error(Field::Worktree),
                    ))
                    .child(
                        div().debug_selector(|| "thread-worktree".into()).child(
                            DropdownMenu::new(
                                "thread-worktree",
                                worktree_label.unwrap_or_else(|| "Select worktree".into()),
                                worktree_menu,
                            )
                            .aria_label("Worktree")
                            .tab_index(2)
                            .trigger_size(ButtonSize::Medium)
                            .style(DropdownStyle::Outlined)
                            .disabled(
                                changing_model
                                    || self
                                        .project()
                                        .is_none_or(|project| project.key.path_list().is_empty()),
                            ),
                        ),
                    ),
            )
            .when(self.coordinator.is_some(), |form| {
                let supported = self.supports_coordinator(cx);
                let description = if supported {
                    "Splits work across worker threads in their own worktrees"
                } else {
                    "Coordinators need a Git project"
                };
                form.child(
                    h_flex()
                        .id("thread-coordinator")
                        .justify_between()
                        .tooltip(Tooltip::text(description))
                        .child(Label::new("Coordinator:"))
                        .child(
                            div()
                                .debug_selector(|| "thread-coordinator-switch".into())
                                .child(
                                    Switch::new("coordinator-mode", self.is_coordinator(cx).into())
                                        .aria_label("Coordinator")
                                        .aria_description(description)
                                        .tab_index(2_isize)
                                        .disabled(!supported)
                                        .on_click(cx.listener(
                                            |this, state: &ToggleState, _, cx| {
                                                this.coordinator = Some(state.selected());
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                )
            })
            .when(self.options.allow_offline_prompt && needs_sign_in, |form| {
                form.when_some(self.prepared.as_ref(), |form, prepared| {
                    form.child(
                        div()
                            .id("thread-form-sign-in")
                            .debug_selector(|| "thread-form-sign-in".into())
                            .h(rems(7.))
                            .overflow_y_scroll()
                            .child(prepared.view.clone()),
                    )
                })
            })
            .child(
                // A new thread's message editor fills its container, so the container needs a height.
                v_flex()
                    .track_focus(&self.prompt_focus)
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        if let Some(connection) = &this.connection_prompt {
                            connection.update(cx, |prompt, cx| prompt.confirm(window, cx));
                            // The password editor disappears while the connection is still pending.
                            this.prompt_focus.focus(window, cx);
                        } else {
                            cx.emit(ThreadFormSubmit);
                        }
                    }))
                    .h(rems(10.))
                    .p_2()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_md()
                    .bg(cx.theme().colors().editor_background)
                    .overflow_hidden()
                    .relative()
                    .map(|prompt| {
                        if let Some(connection) = &self.connection_prompt {
                            prompt.child(connection.clone())
                        } else if needs_sign_in && self.options.allow_offline_prompt {
                            prompt
                                .debug_selector(|| "signed-out-thread-form-prompt".into())
                                .child(self.prompt.clone())
                        } else if needs_sign_in {
                            prompt
                        } else if preparing {
                            prompt.items_center().justify_center().child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::ArrowCircle)
                                            .size(IconSize::Small)
                                            .color(Color::Muted)
                                            .with_rotate_animation(2),
                                    )
                                    .child(Label::new(loading_label).color(Color::Muted)),
                            )
                        } else if let Some(editor) = prepared_editor {
                            prompt.child(editor)
                        } else {
                            prompt.child(self.prompt.clone())
                        }
                    })
                    .when(accepts_drops, |prompt| {
                        // An overlay, because the editor paints over the container's background.
                        prompt.child(
                            div()
                                .invisible()
                                .absolute()
                                .top_0()
                                .right_0()
                                .bottom_0()
                                .left_0()
                                .bg(cx.theme().colors().drop_target_background)
                                .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
                                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                                    this.insert_dropped_paths(paths, window, cx);
                                })),
                        )
                    }),
            )
    }
}

#[cfg(test)]
pub(super) mod test_helpers {
    use super::*;
    use gpui::VisualTestContext;

    pub(crate) fn assert_created_thread_is_active(
        sidebar: &Entity<Sidebar>,
        owner: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) {
        sidebar.read_with(cx, |sidebar, cx| {
            let workspace = owner.read(cx).workspace().clone();
            let panel = workspace.read(cx).panel::<AgentPanel>(cx).unwrap();
            let created = panel.read(cx).active_thread_id(cx).unwrap();
            assert!(
                matches!(
                    &sidebar.active_entry,
                    Some(crate::ActiveEntry::Thread { thread_id, workspace: active, .. })
                        if *thread_id == created && *active == workspace
                ),
                "the created thread should be the sidebar's active entry, got {:?}",
                sidebar.active_entry
            );
            let index = sidebar
                .contents
                .entries
                .iter()
                .position(|entry| matches!(entry, ListEntry::Thread(thread) if thread.metadata.thread_id == created));
            assert!(index.is_some(), "the created thread should be listed");
        });
    }

    pub(crate) fn settle(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(MINIMUM_LOAD);
        cx.run_until_parked();
    }
}
