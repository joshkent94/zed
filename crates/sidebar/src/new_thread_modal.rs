use super::thread_form::{
    Destination, Field, Prepared, ThreadForm, ThreadFormDraft, ThreadFormOptions, ThreadFormSubmit,
    close_background_workspace, ensure_worktree_exists, local_folders_exist, modal_frame,
    show_prompt_modal,
};
use super::{Sidebar, connect_remote, workspace_path_list};
use agent_client_protocol::v2::schema::ContentBlock;
use agent_ui::{Agent, AgentPanel, PreparedThreadSettings, ProjectError, remap_mention_paths};
use anyhow::{Result, anyhow, ensure};
use git_ui_core::worktree_service::remap_worktree_path;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Subscription, Task, TaskExt as _, Window, prelude::*,
};
use std::sync::Arc;
use ui::{TintColor, prelude::*};
use util::path_list::PathList;
use workspace::{ModalView, MultiWorkspace, OpenMode, Workspace};

pub fn open_new_thread_modal(use_focused_row: bool, window: &mut Window, cx: &mut App) {
    open_modal(use_focused_row, false, window, cx)
}
pub(super) fn open_modal(
    use_focused_row: bool,
    coordinator: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((sidebar, owner)) = Sidebar::workspace_for_prompt_modal(window, cx) else {
        return;
    };
    let draft = ThreadFormDraft::new(
        sidebar.read(cx),
        owner.read(cx),
        use_focused_row,
        window,
        cx,
    );
    show_modal(sidebar, owner, draft, coordinator, window, cx);
}

#[cfg(test)]
fn show_thread_modal(
    sidebar: Entity<Sidebar>,
    owner: Entity<MultiWorkspace>,
    draft: ThreadFormDraft,
    window: &mut Window,
    cx: &mut App,
) {
    show_modal(sidebar, owner, draft, false, window, cx);
}

fn show_modal(
    sidebar: Entity<Sidebar>,
    owner: Entity<MultiWorkspace>,
    draft: ThreadFormDraft,
    coordinator: bool,
    window: &mut Window,
    cx: &mut App,
) {
    show_prompt_modal(
        sidebar,
        owner,
        draft,
        ThreadFormOptions {
            sign_in_message: |agent| {
                format!("{agent} needs you to sign in before a thread can start.")
            },
            allow_offline_prompt: false,
            confirm_model_fallback: false,
            coordinator: Some(coordinator),
        },
        window,
        cx,
        NewThreadModal::new,
    );
}

pub(super) struct NewThreadModal {
    pub(super) form: Entity<ThreadForm>,
    form_focus: FocusHandle,
    cancel_focus: FocusHandle,
    submit_focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DismissEvent> for NewThreadModal {}
impl ModalView for NewThreadModal {}

impl Focusable for NewThreadModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let form = self.form.read(cx);
        if form.worktree_label().is_some() {
            form.prompt_focus.clone()
        } else {
            form.project_focus.clone()
        }
    }
}

impl NewThreadModal {
    fn new(form: Entity<ThreadForm>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observation = cx.observe(&form, |_, _, cx| cx.notify());
        let subscription = cx.subscribe_in(
            &form,
            window,
            |this, _, _: &ThreadFormSubmit, window, cx| {
                this.submit(window, cx);
            },
        );
        Self {
            form,
            form_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            submit_focus: cx.focus_handle(),
            _subscriptions: [observation, subscription],
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = self.form.read(cx);
        if !form.preparing && !form.changing_model_selection(cx) {
            self.create(window, cx);
        }
    }

    /// Hands the waiting session to the agent panel, where sign-in can use the workspace's terminal.
    fn sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.read(cx).needs_sign_in(cx) {
            self.create(window, cx);
        }
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = self.form.read(cx);
        let Some(mut destination) = form.destination.clone() else {
            return;
        };
        if form.worktree_label().is_none() || form.sidebar.read(cx).creating_prompted_thread {
            return;
        }
        let Some(owner) = form.sidebar.read(cx).multi_workspace.upgrade() else {
            return;
        };
        let sidebar = form.sidebar.clone();
        let agent = form.agent.clone();
        let text = form.prompt_text(cx);
        let waiting_for_sign_in = form.needs_sign_in(cx);
        let coordinator = form.is_coordinator(cx);
        let settings = form.current_settings(cx);
        sidebar.update(cx, |sidebar, _| sidebar.creating_prompted_thread = true);
        // The thread owns the session workspace unless creation fails or it was only a new worktree's base.
        let (prepared, saved, mut opened_workspace) = self.form.update(cx, |form, _| {
            (
                form.prepared.take(),
                form.restore.take(),
                form.opened_workspace.take(),
            )
        });
        // A new worktree needs its own session rooted in the newly created directory.
        let (prepared, base_session) = if destination.new_worktree {
            (None, prepared)
        } else {
            (
                prepared.filter(|prepared| prepared.editor.is_some() || waiting_for_sign_in),
                None,
            )
        };
        let content = base_session
            .as_ref()
            .and_then(|session| session.editor.as_ref())
            .filter(|editor| !editor.read(cx).is_empty(cx))
            .map(|editor| editor.update(cx, |editor, cx| editor.draft_contents(cx)));
        // Without a session's editor, the mentions and images saved from the previous session still belong to the prompt.
        let saved = saved
            .filter(|(saved_text, _)| *saved_text == text)
            .map(|(_, content)| content);
        let mut restore = prepared
            .as_ref()
            .and_then(|prepared| prepared.editor.as_ref())
            .map(|editor| editor.read(cx).draft_content_blocks_snapshot(cx))
            .or(saved);
        let closes_base = destination.new_worktree;
        cx.emit(DismissEvent);
        window
            .spawn(cx, async move |cx| {
                let result = match prepared {
                    Some(prepared) => {
                        if coordinator {
                            wait_for_repositories(&prepared.workspace, cx).await;
                        }
                        match ensure_worktree_exists(&prepared.workspace, &destination.paths, cx)
                            .await
                        {
                            Ok(()) => cx.update(|window, cx| {
                                adopt_thread(
                                    coordinator,
                                    &owner,
                                    &sidebar,
                                    &destination,
                                    prepared,
                                    &text,
                                    restore.clone(),
                                    window,
                                    cx,
                                )
                            })?,
                            Err(error) => Err(error),
                        }
                    }
                    None => {
                        // A prompt sent without the mentions and images it was written with would mislead the agent.
                        let content = match content {
                            Some(content) => content.await.map(Some),
                            None => Ok(restore.take()),
                        };
                        drop(base_session);
                        match content {
                            Ok(content) => {
                                restore = content;
                                create_thread(
                                    coordinator,
                                    &owner,
                                    &sidebar,
                                    &mut destination,
                                    agent.clone(),
                                    settings.clone(),
                                    &text,
                                    &mut restore,
                                    &mut opened_workspace,
                                    cx,
                                )
                                .await
                            }
                            Err(error) => Err(error),
                        }
                    }
                };
                sidebar.update(cx, |sidebar, _| sidebar.creating_prompted_thread = false);
                if (closes_base || result.is_err())
                    && let Some(workspace) = opened_workspace
                {
                    cx.update(|window, cx| {
                        close_background_workspace(&owner, workspace, window, cx)
                    })?;
                }
                if let Err(error) = result {
                    cx.update(|window, cx| {
                        show_modal(
                            sidebar,
                            owner,
                            ThreadFormDraft {
                                agent,
                                destination: Some(destination),
                                text,
                                content: restore,
                                error: Some((Field::of(&error), error.to_string())),
                                settings,
                            },
                            coordinator,
                            window,
                            cx,
                        )
                    })?;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }
}

/// A project opened for the thread has no repositories until its first scan finishes.
async fn wait_for_repositories(workspace: &Entity<Workspace>, cx: &mut AsyncWindowContext) {
    workspace
        .read_with(cx, |workspace, cx| {
            workspace.project().read(cx).wait_for_initial_scan(cx)
        })
        .await;
}

fn adopt_thread(
    coordinator: bool,
    owner: &Entity<MultiWorkspace>,
    sidebar: &Entity<Sidebar>,
    destination: &Destination,
    prepared: Prepared,
    text: &str,
    content: Option<Vec<ContentBlock>>,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let Prepared {
        view,
        workspace,
        editor,
        ..
    } = prepared;
    let panel = workspace.read(cx).panel::<AgentPanel>(cx).ok_or_else(|| {
        anyhow!(ProjectError(
            "The agent panel is unavailable in this project"
        ))
    })?;
    ensure!(
        PathList::new(&workspace.read(cx).root_paths(cx)) == destination.paths,
        "The selected worktree changed. Choose a worktree and try again."
    );
    if coordinator {
        ensure!(
            !workspace
                .read(cx)
                .project()
                .read(cx)
                .repositories(cx)
                .is_empty(),
            "Coordinator requires a Git project"
        );
        agent_ui::coordinators::enable(view.read(cx).parent_id(), cx)?;
    }
    // Before a sign-in the session has no editor, so the prompt is still the form's own.
    let pending_prompt =
        (editor.is_none() && !text.trim().is_empty()).then(|| (text.to_owned(), content));
    let send = editor.is_some_and(|editor| {
        // The panel's message editor is not part of a tab group.
        drop(editor.focus_handle(cx).tab_index(0).tab_stop(false));
        !editor.read(cx).is_empty(cx)
    });
    owner.update(cx, |owner, cx| {
        owner.activate(workspace.clone(), None, window, cx);
        owner.retain_active_workspace(cx);
    });
    panel.update(cx, |panel, cx| {
        panel.adopt_prepared_thread(view, send, pending_prompt, window, cx)
    });
    workspace.update(cx, |workspace, cx| {
        workspace.focus_panel::<AgentPanel>(window, cx);
    });
    sidebar.update(cx, |sidebar, cx| {
        sidebar.reveal_created_thread(&workspace, cx)
    });
    Ok(())
}

async fn create_thread(
    coordinator: bool,
    owner: &Entity<MultiWorkspace>,
    sidebar: &Entity<Sidebar>,
    // Updated once a worktree is created, so a retry after a later failure uses it instead of creating another.
    destination: &mut Destination,
    agent: Agent,
    settings: PreparedThreadSettings,
    text: &str,
    content: &mut Option<Vec<ContentBlock>>,
    // Set when a new worktree's base is opened here, for the caller to close.
    opened_workspace: &mut Option<Entity<Workspace>>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let key = &destination.project.clone();
    let paths = &destination.paths.clone();
    ensure!(
        key.host().is_some() || local_folders_exist(owner, paths, cx).await,
        "The selected worktree no longer exists"
    );
    let original = owner.read_with(cx, |owner, _| owner.workspace().clone());
    let connection_host = original.clone();
    let open = owner.update_in(cx, |owner, window, cx| {
        if owner.project_group_key_for_workspace(owner.workspace(), cx) == *key {
            owner.retain_active_workspace(cx);
        }
        ensure!(
            paths.is_empty() || owner.project_group_keys(cx).contains(key),
            ProjectError("This project is no longer in the sidebar")
        );
        // A new worktree's base only lends its repository, so it stays out of sight.
        if destination.new_worktree && key.host().is_none() {
            return Ok(match owner.workspace_for_paths(paths, None, cx) {
                Some(workspace) => (Task::ready(Ok(workspace)), false),
                None => (
                    owner.find_or_create_local_workspace(
                        paths.clone(),
                        Some(key.clone()),
                        None,
                        OpenMode::Add,
                        None,
                        window,
                        cx,
                    ),
                    true,
                ),
            });
        }
        Ok((
            owner.find_or_create_workspace(
                paths.clone(),
                key.host().cloned(),
                Some(key.clone()),
                move |options, window, cx| connect_remote(connection_host, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            ),
            false,
        ))
    })??;
    let (open, opened_base) = open;
    let result = open.await;
    remote_connection::dismiss_connection_modal(&original, cx);
    let workspace = result?;
    if opened_base {
        *opened_workspace = Some(workspace.clone());
    }
    ensure_worktree_exists(&workspace, paths, cx).await?;
    let pending_thread = destination
        .new_worktree
        .then(|| Arc::new(workspace::PendingWorktreeThread));
    let (workspace, paths) = if let Some(thread) = &pending_thread {
        let created = Sidebar::create_default_worktree(&workspace, Some(thread), cx).await?;
        let workspace = created.workspace;
        let (paths, path_style) = cx.update(|_, cx| {
            (
                workspace_path_list(&workspace, cx),
                workspace.read(cx).project().read(cx).path_style(cx),
            )
        })?;
        *content = content.take().map(|content| {
            remap_mention_paths(content, path_style, |path| {
                remap_worktree_path(path, &created.path_remapping)
            })
        });
        *destination = Destination {
            project: key.clone(),
            paths: paths.clone(),
            new_worktree: false,
        };
        (workspace, paths)
    } else {
        (workspace, paths.clone())
    };
    let content = content.clone();
    let paths = &paths;
    if let Some(task) = workspace.update(cx, |workspace, _| workspace.take_panels_task()) {
        task.await?;
    }
    let panel = Sidebar::ensure_agent_panel(&workspace.downgrade(), cx).await?;
    if coordinator {
        wait_for_repositories(&workspace, cx).await;
    }
    workspace.update_in(cx, |workspace, window, cx| {
        ensure!(
            workspace.project().read(cx).remote_connection_options(cx) == key.host()
                && PathList::new(&workspace.root_paths(cx)) == *paths,
            "The selected worktree changed. Choose a worktree and try again."
        );
        if coordinator {
            ensure!(
                !workspace.project().read(cx).repositories(cx).is_empty(),
                "Coordinator requires a Git project"
            );
        }
        panel.update(cx, |panel, cx| {
            panel.create_thread_from_prompt(
                agent,
                paths.clone(),
                text.to_owned(),
                content,
                settings,
                coordinator,
                window,
                cx,
            )
        })?;
        workspace.focus_panel::<AgentPanel>(window, cx);
        anyhow::Ok(())
    })??;
    sidebar.update(cx, |sidebar, cx| {
        sidebar.reveal_created_thread(&workspace, cx)
    });
    Ok(())
}

impl Render for NewThreadModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.read(cx);
        let needs_sign_in = form.needs_sign_in(cx);
        let create_disabled = !needs_sign_in
            && (form.worktree_label().is_none()
                || form.preparing
                || form.changing_model_selection(cx));
        let create_label = if form.is_coordinator(cx) {
            "Create coordinator"
        } else {
            "Create thread"
        };
        let first_focus = form.agent_focus.clone();
        let last_focus = if create_disabled {
            self.cancel_focus.clone()
        } else {
            self.submit_focus.clone()
        };

        modal_frame("new-thread-modal", &self.form_focus, cx)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(move |this, _: &menu::SelectNext, window, cx| {
                if last_focus.is_focused(window) || this.submit_focus.is_focused(window) {
                    first_focus.focus(window, cx);
                } else {
                    window.focus_next(cx);
                }
            }))
            .on_action(
                cx.listener(move |this, _: &menu::SelectPrevious, window, cx| {
                    if this.form.read(cx).agent_focus.is_focused(window) {
                        let focus = if create_disabled {
                            &this.cancel_focus
                        } else {
                            &this.submit_focus
                        };
                        focus.focus(window, cx);
                    } else {
                        window.focus_prev(cx);
                    }
                }),
            )
            .child(self.form.clone())
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Medium)
                            .track_focus(&self.cancel_focus.clone().tab_index(4).tab_stop(true))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(if needs_sign_in {
                        Button::new("sign-in", "Sign in")
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .size(ButtonSize::Medium)
                            .track_focus(&self.submit_focus.clone().tab_index(5).tab_stop(true))
                            .on_click(cx.listener(|this, _, window, cx| this.sign_in(window, cx)))
                    } else {
                        Button::new("create", create_label)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .size(ButtonSize::Medium)
                            .track_focus(
                                &self
                                    .submit_focus
                                    .clone()
                                    .tab_index(5)
                                    .tab_stop(!create_disabled),
                            )
                            .disabled(create_disabled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread_form::test_helpers::{assert_created_thread_is_active, settle};
    use gpui::TestAppContext;

    use crate::ListEntry;
    use crate::automation_modal::{AutomationModal, show_automation_modal};
    use crate::sidebar_tests::{
        add_agent_panel, init_delete_worktree_test, init_test_project_with_agent_panel,
        save_thread_metadata_with_main_paths, setup_sidebar, setup_sidebar_closed,
    };
    use crate::thread_form::{initial_destination, no_project_key, projects};
    use agent_ui::thread_metadata_store::ThreadMetadataStore;
    use gpui::{ExternalPaths, VisualTestContext};
    use std::{path::Path, time::Duration};
    use workspace::{ProjectGroupKey, RemovalIntent};

    #[gpui::test]
    async fn coordinator_modal_pins_thread_and_keeps_switcher_entry(cx: &mut TestAppContext) {
        let (_fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        let connection = acp_thread::StubAgentConnection::new().with_supports_load_session(true);
        panel
            .read_with(cx, |panel, _| panel.connection_store().clone())
            .update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    std::rc::Rc::new(agent_ui::test_support::StubAgentServer::new(connection)),
                    cx,
                );
            });
        settle(cx);
        cx.update(|window, cx| open_modal(false, true, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx));
        });
        settle(cx);
        let is_coordinator = |cx: &mut VisualTestContext| {
            modal.read_with(cx, |modal, cx| modal.form.read(cx).is_coordinator(cx))
        };
        assert!(is_coordinator(cx));
        let switch = cx.debug_bounds("thread-coordinator-switch").unwrap();
        cx.simulate_click(switch.center(), Default::default());
        assert!(!is_coordinator(cx));
        modal.update_in(cx, |modal, window, cx| {
            let project_focus = modal.form.read(cx).project_focus.clone();
            project_focus.focus(window, cx);
            window.focus_next(cx);
            window.focus_next(cx);
        });
        cx.simulate_keystrokes("space");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("space").unwrap(),
        });
        assert!(
            is_coordinator(cx),
            "the switch follows Worktree in the tab order"
        );
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap()
                .update(cx, |editor, cx| {
                    editor.insert_text("Coordinate tests", window, cx)
                });
            modal.submit(window, cx);
        });
        settle(cx);
        modal.read_with(cx, |modal, cx| {
            assert!(
                modal.form.read(cx).error.is_none(),
                "{:?}",
                modal.form.read(cx).error
            )
        });
        let id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
        agent_ui::test_support::type_draft_prompt(&panel, "Keep this unsent", cx);
        assert!(
            cx.update(|_, cx| agent_ui::draft_prompt_store::read(id, cx))
                .is_some_and(|blocks| !blocks.is_empty())
        );
        sidebar.update(cx, |sidebar, cx| {
            sidebar.update_entries(cx);
            assert!(agent_ui::coordinators::is_coordinator(id, cx));
            assert!(sidebar.contents.managed.iter().any(|(_, thread)| thread.metadata.thread_id == id));
            assert!(!sidebar.contents.entries.iter().any(|row| {
                matches!(row, ListEntry::Thread(thread) if thread.metadata.thread_id == id)
            }));
            let entries = sidebar.mru_entries_for_switcher(cx);
            let count = entries.iter().filter(|entry| {
                matches!(entry, crate::ThreadSwitcherEntry::Thread(thread) if thread.metadata.thread_id == id)
            }).count();
            assert_eq!(count, 1);
            agent_ui::coordinators::forget(id, cx);
        });
    }

    #[gpui::test]
    async fn new_thread_modal_recovers_a_stalled_session_with_its_draft(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        let stalled = acp_thread::StubAgentConnection::new().with_stalled_new_sessions();
        panel
            .read_with(cx, |panel, _| panel.connection_store().clone())
            .update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    std::rc::Rc::new(agent_ui::test_support::StubAgentServer::new(stalled)),
                    cx,
                );
            });
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        cx.run_until_parked();
        modal.read_with(cx, |modal, cx| {
            let form = modal.form.read(cx);
            assert!(form.prepared.as_ref().unwrap().editor.is_some());
            assert!(form.preparing);
        });
        cx.executor().advance_clock(Duration::from_millis(999));
        cx.run_until_parked();
        assert!(cx.debug_bounds("thread-models-loading").is_some());
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(
            !modal.read_with(cx, |modal, cx| modal.form.read(cx).preparing),
            "a ready session should enable the form after one second"
        );
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap()
                .update(cx, |editor, cx| {
                    editor.insert_text("Keep this draft", window, cx)
                });
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx));
        });
        settle(cx);
        assert!(cx.debug_bounds("thread-models-loading").is_some());
        assert!(modal.read_with(cx, |modal, cx| modal.form.read(cx).preparing));
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        modal.read_with(cx, |modal, cx| {
            assert!(!modal.form.read(cx).preparing);
            let prepared = modal.form.read(cx).prepared.as_ref().unwrap();
            assert_eq!(prepared.workspace, workspace);
            assert_eq!(
                prepared.editor.as_ref().unwrap().read(cx).text(cx),
                "Keep this draft"
            );
        });
    }

    #[gpui::test]
    async fn new_thread_modal_keeps_tab_focus_in_the_form(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        cx.update(|cx| {
            cx.bind_keys([
                gpui::KeyBinding::new("tab", menu::SelectNext, None),
                gpui::KeyBinding::new("shift-tab", menu::SelectPrevious, None),
                gpui::KeyBinding::new("enter", menu::Confirm, None),
            ]);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(modal.read(cx).form.read(cx).prompt_focus.is_focused(window));
        });
        cx.simulate_keystrokes("tab");
        let cancel = cx.update(|window, cx| {
            let cancel = modal.read(cx).cancel_focus.clone();
            assert!(cancel.is_focused(window));
            cancel
        });
        settle(cx);
        cx.simulate_keystrokes("shift-tab");
        cx.update(|window, cx| {
            let modal = modal.read(cx);
            assert!(
                modal
                    .form
                    .read(cx)
                    .prepared
                    .as_ref()
                    .unwrap()
                    .editor
                    .is_some()
            );
            assert!(modal.form.read(cx).prompt_focus.is_focused(window));
        });
        cx.simulate_keystrokes("shift-tab shift-tab shift-tab");
        cx.update(|window, cx| {
            assert!(
                modal
                    .read(cx)
                    .form
                    .read(cx)
                    .project_focus
                    .is_focused(window)
            )
        });
        cx.simulate_keystrokes("tab tab tab");
        cx.update(|window, cx| {
            assert!(modal.read(cx).form.read(cx).prompt_focus.is_focused(window))
        });
        let previous_thread = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx));
        cx.simulate_keystrokes("tab");
        cx.update(|window, _| assert!(cancel.is_focused(window)));
        cx.simulate_keystrokes("tab tab");
        cx.update(|window, cx| {
            assert!(modal.read(cx).form_focus.contains_focused(window, cx));
            assert_eq!(window.focused(cx).unwrap().tab_index, 0, "wrap to Agent");
        });
        cx.simulate_keystrokes("shift-tab shift-tab enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<NewThreadModal>(cx).is_none());
            assert_eq!(panel.read(cx).active_thread_id(cx), previous_thread);
        });
    }

    #[gpui::test]
    async fn new_thread_modal_submits_once_and_preserves_drafts(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar_closed(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        assert!(!owner.read_with(cx, |owner, _| owner.active_workspace_is_retained()));
        let key = workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        let mut created = Vec::new();
        for text in ["", " \t\n", "  first line\nsecond line  "] {
            sidebar.update(cx, |sidebar, cx| {
                sidebar.set_group_expanded(&key, false, cx)
            });
            cx.update(|window, cx| open_new_thread_modal(false, window, cx));
            let modal = owner.read_with(cx, |owner, cx| {
                owner.active_modal::<NewThreadModal>(cx).unwrap()
            });
            settle(cx);
            let last_used = panel.read_with(cx, |panel, cx| panel.selected_agent(cx));
            let first = modal.update_in(cx, |modal, window, cx| {
                assert_eq!(modal.form.read(cx).agent, last_used);
                assert!(modal.form.read(cx).worktree_label().is_some());
                let first = modal
                    .form
                    .read(cx)
                    .prepared
                    .as_ref()
                    .unwrap()
                    .view
                    .downgrade();
                modal
                    .form
                    .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx));
                first
            });
            settle(cx);
            assert!(
                first.upgrade().is_none(),
                "changing the agent should discard the previous session"
            );
            let prepared = modal.update_in(cx, |modal, window, cx| {
                let prepared = modal.form.read(cx).prepared.as_ref().unwrap();
                let view = prepared.view.clone();
                prepared
                    .editor
                    .clone()
                    .expect("stub session should be ready")
                    .update(cx, |editor, cx| editor.insert_text(text, window, cx));
                view
            });
            let prepared_id = prepared.read_with(cx, |view, cx| {
                assert!(
                    ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entry(view.parent_id())
                        .is_none(),
                    "a prepared session should not be listed"
                );
                view.parent_id()
            });
            drop(prepared);
            panel.read_with(cx, |panel, cx| {
                assert_eq!(panel.selected_agent(cx), last_used);
                assert_ne!(panel.active_thread_id(cx), Some(prepared_id));
                assert!(!panel.is_retained_thread(&prepared_id));
            });
            cx.update(|window, cx| open_new_thread_modal(false, window, cx));
            assert_eq!(
                modal.entity_id(),
                owner.read_with(cx, |owner, cx| owner
                    .active_modal::<NewThreadModal>(cx)
                    .unwrap()
                    .entity_id())
            );
            modal.update_in(cx, |modal, window, cx| {
                assert_eq!(modal.form.read(cx).prompt_text(cx), text);
                modal.submit(window, cx);
                modal.submit(window, cx);
            });
            settle(cx);
            panel.update_in(cx, |panel, window, cx| {
                let id = panel.active_thread_id(cx).expect("thread should be open");
                assert_eq!(id, prepared_id, "the prepared session should become the thread");
                assert!(
                    ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entry(id)
                        .is_some()
                );
                assert!(!created.contains(&id));
                for previous in &created {
                    assert!(panel.is_retained_thread(previous));
                }
                assert_eq!(panel.selected_agent(cx), Agent::Stub);
                let thread = panel.active_agent_thread(cx).expect("stub session should be ready");
                let thread = thread.read(cx);
                assert_eq!(thread.work_dirs(), Some(&PathList::new(&["/project"])));
                let messages = thread.entries().iter()
                    .filter_map(|entry| entry.user_message())
                    .map(|message| message.content.source_blocks())
                    .collect::<Vec<_>>();
                if text.trim().is_empty() {
                    assert!(messages.is_empty());
                    let view = panel.active_thread_view(cx).unwrap();
                    assert!(view.read(cx).message_editor.focus_handle(cx).contains_focused(window, cx));
                } else {
                    assert_eq!(messages.len(), 1);
                    assert!(matches!(messages[0], [agent_client_protocol::v2::schema::ContentBlock::Text(block)] if block.text.trim() == text.trim()));
                }
                created.push(id);
            });
            assert_created_thread_is_active(&sidebar, &owner, cx);
        }
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        settle(cx);
        let (cancelled, cancelled_id) = owner.read_with(cx, |owner, cx| {
            let modal = owner.active_modal::<NewThreadModal>(cx).unwrap();
            let view = &modal.read(cx).form.read(cx).prepared.as_ref().unwrap().view;
            (view.downgrade(), view.read(cx).parent_id())
        });
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert!(owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).is_none()
        }));
        assert!(
            cancelled.upgrade().is_none(),
            "closing the form should discard its session"
        );
        cx.update(|_, cx| {
            assert!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(cancelled_id)
                    .is_none()
            );
        });
        assert_eq!(
            created.last().copied(),
            panel.read_with(cx, |panel, cx| panel.active_thread_id(cx))
        );
    }

    #[gpui::test]
    async fn new_thread_modal_uses_sidebar_destinations_and_restores_failed_prompt(
        cx: &mut TestAppContext,
    ) {
        use fs::Fs as _;
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let key = owner.read_with(cx, |owner, cx| {
            owner.workspace().read(cx).project_group_key(cx)
        });
        owner.update(cx, |owner, cx| {
            owner.group_state_by_key_mut(&key, cx).unwrap().custom_name = Some("Personal".into())
        });
        sidebar.update(cx, |sidebar, cx| {
            sidebar.update_entries(cx);
            sidebar.selection = sidebar.contents.entries.iter().position(|entry| {
                matches!(
                    entry,
                    ListEntry::WorktreeHeader {
                        is_linked: true,
                        ..
                    }
                )
            });
        });
        let linked = sidebar.read_with(cx, |sidebar, cx| {
            initial_destination(sidebar, owner.read(cx), true, cx)
        });
        assert_ne!(linked.paths, *key.path_list());
        let active = sidebar.read_with(cx, |sidebar, cx| {
            initial_destination(sidebar, owner.read(cx), false, cx)
        });
        assert_eq!(active.paths, *key.path_list());
        sidebar.update(cx, |sidebar, cx| {
            sidebar.set_group_expanded(&key, false, cx)
        });
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(linked.clone()),
                    text: "keep me".into(),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        modal.read_with(cx, |modal, cx| {
            assert_eq!(
                modal.form.read(cx).project().unwrap().label.as_ref(),
                "Personal"
            );
            assert_eq!(modal.form.read(cx).project().unwrap().worktrees.len(), 2);
        });
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.form.read(cx).preparing);
            modal.submit(window, cx);
        });
        settle(cx);
        assert_eq!(
            modal.entity_id(),
            owner.read_with(cx, |owner, cx| owner
                .active_modal::<NewThreadModal>(cx)
                .unwrap()
                .entity_id()),
            "a thread cannot be created while its session is starting"
        );
        fs.remove_dir(
            &linked.paths.paths()[0],
            fs::RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        modal.update_in(cx, |modal, window, cx| {
            let editor = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap();
            editor.update(cx, |editor, cx| {
                editor.append_message(
                    vec![ContentBlock::ResourceLink(
                        agent_client_protocol::v2::schema::ResourceLink::new(
                            "src",
                            "file:///project/src/",
                        ),
                    )],
                    Some(" "),
                    window,
                    cx,
                )
            });
            modal.submit(window, cx)
        });
        settle(cx);
        let restored = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        restored.read_with(cx, |modal, cx| {
            assert!(matches!(
                modal.form.read(cx).error,
                Some((Field::Worktree, _))
            ));
            assert!(
                modal
                    .form
                    .read(cx)
                    .prompt
                    .read(cx)
                    .text(cx)
                    .starts_with("keep me")
            );
            let content = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .and_then(|prepared| prepared.editor.as_ref())
                .map(|editor| editor.read(cx).draft_content_blocks_snapshot(cx))
                .or_else(|| {
                    modal
                        .form
                        .read(cx)
                        .restore
                        .clone()
                        .map(|(_, content)| content)
                })
                .expect("the failed prompt's content should be kept");
            assert!(
                content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ResourceLink(_))),
                "a failed prompt should keep its mentions: {content:?}"
            );
        });
    }
    #[gpui::test]
    async fn new_thread_modal_selects_model_and_effort_for_new_worktree(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;
        use language_model::{LanguageModelEffortLevel, LanguageModelRegistry, Speed};

        let (_, project) = init_delete_worktree_test(false, cx).await;
        let provider = cx.update(LanguageModelRegistry::test);
        provider.update_model("reasoning", |model| {
            model.supports_thinking = true;
            model.supports_disabling_thinking = true;
            model.supports_fast_mode = true;
            model.supports_tools = true;
            model.supported_effort_levels = ["Low", "High"]
                .map(|name| LanguageModelEffortLevel {
                    name: name.into(),
                    value: name.to_lowercase().into(),
                    is_default: name == "Low",
                    supports_disabling_thinking: None,
                })
                .into();
        });

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(r#"{"agent":{"favorite_models":[{"provider":"fake","model":"reasoning","enable_thinking":false,"speed":"fast"}]}}"#, cx).unwrap();
            });
            cx.bind_keys([gpui::KeyBinding::new("enter", menu::Confirm, None)]);
        });

        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&workspace, cx);
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let loading = cx
            .debug_bounds("thread-models-loading")
            .expect("loading indicator beside the agent");
        let agent = cx
            .debug_bounds("thread-agent-dropdown")
            .expect("agent dropdown");
        assert!(loading.left() >= agent.right());
        assert_eq!(loading.size.height, agent.size.height);
        assert!(cx.debug_bounds("thread-model").is_none());
        settle(cx);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        let model = cx.debug_bounds("thread-model").expect("model dropdown");
        assert!(cx.debug_bounds("thread-models-loading").is_none());
        assert_eq!(model.size.height, loading.size.height);
        modal.update_in(cx, |modal, window, cx| {
            modal.form.read(cx).project_focus.clone().focus(window, cx);
            window.focus_prev(cx);
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        cx.update(|window, _| {
            assert!(
                window
                    .context_stack()
                    .iter()
                    .any(|context| context.contains("Picker")),
                "Enter on Model should open the picker: {:?}",
                window.context_stack()
            )
        });
        cx.simulate_input("reasoning");
        cx.run_until_parked();
        cx.dispatch_action(menu::SecondaryConfirm);
        settle(cx);

        modal.read_with(cx, |modal, cx| {
            let thread = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .view
                .read(cx)
                .as_native_thread(cx)
                .unwrap();
            assert_eq!(
                thread.read(cx).model().unwrap().id().0.as_ref(),
                "reasoning"
            );
            assert!(!thread.read(cx).thinking_enabled());
        });
        assert!(cx.debug_bounds("ICON-ThinkingModeOff").is_some());
        modal.update_in(cx, |modal, window, cx| {
            modal.form.read(cx).project_focus.clone().focus(window, cx);
            window.focus_prev(cx);
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        cx.run_until_parked();
        let effort = cx
            .debug_bounds("thread-thinking")
            .expect("selected model's thinking dropdown");
        assert_eq!(effort.size.height, model.size.height);
        assert!(effort.left() >= cx.debug_bounds("thread-model").unwrap().right());
        cx.simulate_click(effort.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let high = cx.debug_bounds("MENU_ITEM-High").expect("High effort");
        cx.simulate_click(high.center(), gpui::Modifiers::none());
        settle(cx);

        let base = modal.read_with(cx, |modal, cx| {
            modal.form.read(cx).destination.clone().unwrap()
        });
        let linked = linked_worktree_destination(&sidebar, &owner, cx);
        assert_ne!(base.paths, linked.paths);
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_destination(linked, window, cx))
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            let native = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .view
                .read(cx)
                .as_native_thread(cx)
                .unwrap();
            assert_eq!(
                native.read(cx).model().unwrap().id().0.as_ref(),
                "reasoning"
            );
            assert_eq!(
                native.read(cx).thinking_effort().map(String::as_str),
                Some("high")
            );
            assert_eq!(native.read(cx).speed(), Some(Speed::Fast));
            modal.form.update(cx, |form, cx| {
                form.set_destination(
                    Destination {
                        new_worktree: true,
                        ..base
                    },
                    window,
                    cx,
                )
            });
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| modal.submit(window, cx));
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert_ne!(owner.workspace(), &workspace);
            let panel = owner.workspace().read(cx).panel::<AgentPanel>(cx).unwrap();
            let thread = panel
                .read(cx)
                .active_conversation_view()
                .unwrap()
                .read(cx)
                .as_native_thread(cx)
                .unwrap();
            let thread = thread.read(cx);
            assert_eq!(thread.model().unwrap().id().0.as_ref(), "reasoning");
            assert_eq!(thread.thinking_effort().map(String::as_str), Some("high"));
            assert!(thread.is_thread_only());
            assert_eq!(thread.speed(), Some(Speed::Fast));
        });
    }

    #[gpui::test]
    async fn new_thread_modal_saves_model_defaults_only_on_create(cx: &mut TestAppContext) {
        use language_model::LanguageModelRegistry;
        use settings::Settings as _;

        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let fs: std::sync::Arc<dyn fs::Fs> = fs;
        let before = settings::SettingsStore::load_settings(&fs).await.unwrap();
        cx.update(|cx| {
            LanguageModelRegistry::test(cx).model("alternative");
            cx.bind_keys([gpui::KeyBinding::new("enter", menu::Confirm, None)]);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&workspace, cx);

        for create in [false, true] {
            cx.update(|window, cx| open_new_thread_modal(false, window, cx));
            settle(cx);
            let modal = owner.read_with(cx, |owner, cx| {
                owner.active_modal::<NewThreadModal>(cx).unwrap()
            });
            let model = cx.debug_bounds("thread-model").unwrap();
            cx.simulate_click(model.center(), gpui::Modifiers::none());
            for _ in 0..2 {
                cx.update(|window, cx| window.simulate_next_frame(cx));
            }
            cx.simulate_input("alternative");
            cx.run_until_parked();
            cx.dispatch_action(menu::Confirm);
            settle(cx);
            modal.read_with(cx, |modal, cx| {
                let native = modal
                    .form
                    .read(cx)
                    .prepared
                    .as_ref()
                    .unwrap()
                    .view
                    .read(cx)
                    .as_native_thread(cx)
                    .unwrap();
                assert_eq!(
                    native.read(cx).model().unwrap().id().0.as_ref(),
                    "alternative"
                );
                assert!(!native.read(cx).is_thread_only());
            });
            assert_eq!(
                settings::SettingsStore::load_settings(&fs).await.unwrap(),
                before
            );
            if create {
                modal.update_in(cx, |modal, window, cx| {
                    modal.form.read(cx).prompt_focus.clone().focus(window, cx)
                });
                cx.simulate_keystrokes("enter");
            } else {
                cx.dispatch_action(menu::Cancel);
            }
            settle(cx);
            if create {
                cx.update(|_, cx| {
                    assert_eq!(
                        agent_settings::AgentSettings::get_global(cx)
                            .default_model
                            .as_ref()
                            .unwrap()
                            .model,
                        "alternative"
                    )
                });
            } else {
                assert_eq!(
                    settings::SettingsStore::load_settings(&fs).await.unwrap(),
                    before
                );
            }
        }
    }

    #[gpui::test]
    async fn new_thread_modal_creates_worktree_with_thread(cx: &mut TestAppContext) {
        use fs::Fs as _;
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let main_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&main_workspace, cx);
        main_workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.select_agent(Agent::Stub, window, cx);
        });
        settle(cx);
        let existing_draft = panel
            .read_with(cx, |panel, cx| panel.active_thread_id(cx))
            .unwrap();
        let sessions = cx.new(|_| Vec::new());
        let _session_observation = cx.update(|_, cx| {
            cx.observe_new({
                let sessions = sessions.clone();
                move |thread: &mut acp_thread::AcpThread, _, cx| {
                    sessions.update(cx, |sessions, _| sessions.push(thread.work_dirs().cloned()));
                }
            })
        });
        let key = main_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        let repository = fs.open_repo(Path::new("/project/.git"), None).unwrap();
        let worktree_count = repository.worktrees().await.unwrap().len();
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key.clone(),
                        paths: key.path_list().clone(),
                        new_worktree: true,
                    }),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        assert_eq!(repository.worktrees().await.unwrap().len(), worktree_count);
        let prepared_view = modal.update_in(cx, |modal, window, cx| {
            assert_eq!(
                modal.form.read(cx).worktree_label().unwrap().as_ref(),
                "New Worktree"
            );
            let prepared = modal.form.read(cx).prepared.as_ref().unwrap();
            assert_eq!(prepared.workspace, main_workspace);
            let prepared_view = prepared.view.downgrade();
            prepared
                .editor
                .clone()
                .expect("the base worktree's session should offer the agent's commands")
                .update(cx, |editor, cx| {
                    use agent_client_protocol::v2::schema::{
                        ContentBlock, ResourceLink, TextContent,
                    };
                    editor.set_message(
                        vec![
                            // The new worktree's session has not announced its commands when the thread is created.
                            ContentBlock::Text(TextContent::new("use /some-skill to see ")),
                            ContentBlock::ResourceLink(ResourceLink::new(
                                "src",
                                "file:///project/src/",
                            )),
                        ],
                        window,
                        cx,
                    )
                });
            modal.submit(window, cx);
            prepared_view
        });
        for _ in 0..8 {
            settle(cx);
        }
        assert_eq!(
            repository.worktrees().await.unwrap().len(),
            worktree_count + 1
        );
        assert!(
            prepared_view.upgrade().is_none(),
            "the base preparation should be released"
        );
        let thread = owner.read_with(cx, |owner, cx| {
            let panel = owner.workspace().read(cx).panel::<AgentPanel>(cx).unwrap();
            panel.read(cx).active_agent_thread(cx).unwrap()
        });
        assert!(
            thread.read_with(cx, |thread, _| thread.entries().is_empty()),
            "the prompt should wait for the session to announce its commands"
        );
        thread
            .update(cx, |thread, cx| {
                use agent_client_protocol::v1::schema as acp_v1;
                thread.handle_session_update(
                    acp_v1::SessionUpdate::AvailableCommandsUpdate(
                        acp_v1::AvailableCommandsUpdate::new(vec![acp_v1::AvailableCommand::new(
                            "some-skill",
                            "A skill",
                        )]),
                    ),
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<NewThreadModal>(cx).is_none());
            let workspace = owner.workspace();
            assert_ne!(workspace, &main_workspace);
            assert_eq!(workspace.read(cx).project_group_key(cx), key);
            let panel = workspace.read(cx).panel::<AgentPanel>(cx).unwrap();
            let thread = panel.read(cx).active_agent_thread(cx).unwrap().read(cx);
            let paths = workspace_path_list(workspace, cx);
            assert_eq!(
                sessions.read(cx).as_slice(),
                &[Some(workspace_path_list(&main_workspace, cx)), Some(paths.clone())],
                "one preparation in the base checkout and one prompted session in the new worktree"
            );
            let store = ThreadMetadataStore::global(cx);
            assert_eq!(store.read(cx).entries_for_path(&paths, None).count(), 1);
            assert_eq!(thread.work_dirs(), Some(&paths));
            let messages = thread
                .entries()
                .iter()
                .filter_map(|entry| entry.user_message())
                .map(|message| message.content.source_blocks())
                .collect::<Vec<_>>();
            assert_eq!(messages.len(), 1);
            assert!(
                messages[0].iter().any(|block| !matches!(
                    block,
                    agent_client_protocol::v2::schema::ContentBlock::Text(_)
                )),
                "a mention typed into the base worktree's session should reach the new worktree: {:?}",
                messages[0]
            );
            let sent = format!("{:?}", messages[0]);
            let root = workspace.read(cx).root_paths(cx)[0].clone();
            assert!(
                sent.contains(&format!("file://{}/src", root.display()))
                    && !sent.contains("file:///project/src"),
                "the mention should point into the new worktree {root:?}: {sent}"
            );
            let base_panel = main_workspace.read(cx).panel::<AgentPanel>(cx).unwrap();
            assert_eq!(base_panel.read(cx).active_thread_id(cx), Some(existing_draft));
        });
        assert_created_thread_is_active(&sidebar, &owner, cx);
    }

    #[gpui::test]
    async fn new_thread_modal_starts_session_for_non_git_project(cx: &mut TestAppContext) {
        let (fs, _) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let project = project::Project::test(fs, [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&workspace, cx);
        cx.run_until_parked();
        sidebar.read_with(cx, |sidebar, cx| {
            let key = workspace.read(cx).project_group_key(cx);
            assert!(
                !sidebar.can_create_worktree(&key, cx),
                "not a Git repository"
            );
        });
        cx.update(|window, cx| open_modal(false, true, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        let switch = cx.debug_bounds("thread-coordinator-switch").unwrap();
        cx.simulate_click(switch.center(), Default::default());
        modal.read_with(cx, |modal, cx| {
            assert!(!modal.form.read(cx).is_coordinator(cx));
            assert!(modal.form.read(cx).worktree_label().is_some());
            assert!(
                modal
                    .form
                    .read(cx)
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| prepared.editor.is_some()),
                "a non-Git project should get a session"
            );
        });
    }

    #[gpui::test]
    async fn new_thread_modal_inserts_dropped_files(cx: &mut TestAppContext) {
        let (fs, _) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"notes.txt": "hello"}))
            .await;
        let project = project::Project::test(fs, [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&workspace, cx);
        cx.run_until_parked();
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            let paths = ExternalPaths(vec!["/other/notes.txt".into()].into());
            modal
                .form
                .update(cx, |form, cx| form.insert_dropped_paths(&paths, window, cx));
        });
        cx.run_until_parked();
        let text = modal.read_with(cx, |modal, cx| modal.form.read(cx).prompt_text(cx));
        assert!(
            text.contains("notes.txt"),
            "the dropped file should be mentioned, got {text:?}"
        );
    }

    #[gpui::test]
    async fn new_thread_modal_starts_session_for_closed_non_git_project(cx: &mut TestAppContext) {
        let (fs, main_project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let other_project = project::Project::test(fs, [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let main_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&main_workspace, cx);
        let other_workspace = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(other_project, window, cx)
        });
        cx.run_until_parked();
        let key = other_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        owner
            .update_in(cx, |owner, window, cx| {
                owner.activate(main_workspace.clone(), None, window, cx);
                owner.remove([other_workspace], RemovalIntent::KeepProject, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key.clone(),
                        paths: key.path_list().clone(),
                        new_worktree: false,
                    }),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        modal.read_with(cx, |modal, cx| {
            assert!(
                modal.form.read(cx).project().is_some(),
                "the closed project should be listed"
            );
            assert!(
                modal.form.read(cx).worktree_label().is_some(),
                "a closed non-Git project should offer its folder"
            );
            assert!(
                modal
                    .form
                    .read(cx)
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| prepared.editor.is_some()),
                "a closed non-Git project should get a session"
            );
        });
    }

    #[gpui::test]
    async fn closed_git_project_supports_coordinators(cx: &mut TestAppContext) {
        let (fs, git_project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        for path in ["/project", "/other"] {
            let paths = PathList::new(&[Path::new(path)]);
            save_thread_metadata_with_main_paths(
                path,
                path,
                paths.clone(),
                paths,
                chrono::Utc::now(),
                cx,
            );
        }
        let folder_project = project::Project::test(fs, [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(folder_project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let folder_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&folder_workspace, cx);
        let git_workspace = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(git_project, window, cx)
        });
        cx.run_until_parked();
        let key = git_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        owner
            .update_in(cx, |owner, window, cx| {
                owner.activate(folder_workspace.clone(), None, window, cx);
                owner.remove([git_workspace], RemovalIntent::KeepProject, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        for (path, supported) in [("/other", false), ("/project", true)] {
            let (index, id) = sidebar.read_with(cx, |sidebar, _| {
                sidebar
                    .contents
                    .entries
                    .iter()
                    .enumerate()
                    .find_map(|(index, entry)| match entry {
                        ListEntry::Thread(thread)
                            if thread.metadata.display_title().as_ref() == path =>
                        {
                            Some((index, thread.metadata.thread_id))
                        }
                        _ => None,
                    })
                    .unwrap()
            });
            let row = cx
                .debug_bounds(format!("icon-thread-entry-{index}").leak())
                .unwrap()
                .center();
            cx.simulate_mouse_down(row, gpui::MouseButton::Right, Default::default());
            cx.simulate_mouse_up(row, gpui::MouseButton::Right, Default::default());
            cx.run_until_parked();
            assert!(cx.debug_bounds("MENU_ITEM-Rename Title").is_some());
            let item = cx.debug_bounds("MENU_ITEM-Make Coordinator");
            assert_eq!(item.is_some(), supported, "{path}");
            if let Some(item) = item {
                cx.simulate_click(item.center(), Default::default());
                cx.run_until_parked();
                cx.update(|_, cx| {
                    assert!(agent_ui::coordinators::is_coordinator(id, cx));
                    agent_ui::coordinators::forget(id, cx);
                });
            } else {
                cx.dispatch_action(menu::Cancel);
                cx.run_until_parked();
            }
        }

        cx.update(|window, cx| {
            show_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key.clone(),
                        paths: key.path_list().clone(),
                        new_worktree: false,
                    }),
                    ..Default::default()
                },
                true,
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        modal.read_with(cx, |modal, cx| {
            assert!(
                modal.form.read(cx).is_coordinator(cx),
                "before it is opened"
            );
        });
        settle(cx);
        modal.read_with(cx, |modal, cx| {
            assert!(modal.form.read(cx).is_coordinator(cx), "once it is open");
        });
    }

    #[gpui::test]
    async fn new_thread_modal_creates_projectless_thread(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let project_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&project_workspace, cx);
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: no_project_key(),
                        paths: PathList::default(),
                        new_worktree: false,
                    }),
                    text: "hello".into(),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            assert_eq!(
                modal.form.read(cx).project().unwrap().label.as_ref(),
                "No Project"
            );
            let prepared = modal.form.read(cx).prepared.as_ref().unwrap();
            assert!(
                prepared.editor.is_some(),
                "a session should start without a project"
            );
            assert_ne!(prepared.workspace, project_workspace);
            assert!(prepared.workspace.read(cx).root_paths(cx).is_empty());
            modal.submit(window, cx)
        });
        settle(cx);
        assert!(owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).is_none()
        }));
        let host = owner.read_with(cx, |owner, _| owner.workspace().clone());
        assert_ne!(host, project_workspace);
        let id = host.read_with(cx, |workspace, cx| {
            assert!(workspace.root_paths(cx).is_empty());
            let panel = workspace.panel::<AgentPanel>(cx).unwrap().read(cx);
            assert_eq!(
                panel.active_agent_thread(cx).unwrap().read(cx).work_dirs(),
                Some(&workspace.project().read(cx).default_path_list(cx)),
                "a thread without a project runs in the default directory, as in the agent panel"
            );
            panel.active_thread_id(cx).unwrap()
        });
        sidebar.read_with(cx, |sidebar, cx| {
            assert!(matches!(
                sidebar.contents.entries.first(),
                Some(ListEntry::Thread(thread))
                    if thread.metadata.thread_id == id && thread.metadata.is_projectless()
            ));
            assert!(
                initial_destination(sidebar, owner.read(cx), false, cx).project == no_project_key()
            );
        });
        assert_created_thread_is_active(&sidebar, &owner, cx);
        assert!(cx.debug_bounds("workspace-welcome-content").is_none());
        host.update_in(cx, |workspace, window, cx| {
            workspace.close_all_docks(window, cx)
        });
        settle(cx);
        assert!(
            cx.debug_bounds("workspace-welcome-content").is_some(),
            "folderless workspaces still have a welcome page when the conversation is hidden"
        );
    }

    #[gpui::test]
    async fn new_thread_modal_adds_project_without_leaving_form(cx: &mut TestAppContext) {
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let original = owner.read_with(cx, |owner, _| owner.workspace().clone());
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        let other = PathList::new(&[Path::new("/other")]);
        modal
            .update_in(cx, |modal, window, cx| {
                modal.form.update(cx, |form, cx| {
                    form.add_project_paths(other.clone(), window, cx)
                })
            })
            .await
            .unwrap();
        settle(cx);
        assert_eq!(
            owner.read_with(cx, |owner, _| owner.workspace().clone()),
            original
        );
        assert_eq!(
            modal.entity_id(),
            owner.read_with(cx, |owner, cx| owner
                .active_modal::<NewThreadModal>(cx)
                .unwrap()
                .entity_id())
        );
        modal.read_with(cx, |modal, cx| {
            assert_eq!(
                modal.form.read(cx).destination.as_ref().unwrap().paths,
                other
            );
            assert!(modal.form.read(cx).worktree_label().is_some());
        });
        sidebar.read_with(cx, |sidebar, cx| {
            assert!(
                projects(sidebar, owner.read(cx), cx)
                    .iter()
                    .any(|project| *project.key.path_list() == other)
            );
        });
    }

    #[gpui::test]
    async fn new_thread_modal_keeps_multi_root_paths_and_sidebar_order(cx: &mut TestAppContext) {
        let (fs, first) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let multi_root = project::Project::test(
            fs,
            [
                Path::new("/other"),
                Path::new("/worktrees/project/feature-a/project"),
            ],
            cx,
        )
        .await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(first, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let active = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(multi_root, window, cx)
        });
        settle(cx);
        let key = active.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        owner.update(cx, |owner, cx| {
            owner.move_project_group_up(&key, cx);
        });
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.filter_editor.update(cx, |editor, cx| {
                editor.set_text("no matching project", window, cx)
            });
            sidebar.update_entries(cx);
            assert!(sidebar.contents.entries.is_empty());
            let choices = projects(sidebar, owner.read(cx), cx);
            assert_eq!(
                choices
                    .iter()
                    .skip(1)
                    .map(|choice| choice.key.clone())
                    .collect::<Vec<_>>(),
                owner.read(cx).project_group_keys(cx)
            );
            let selection = initial_destination(sidebar, owner.read(cx), false, cx);
            let project = choices
                .iter()
                .find(|choice| choice.key == selection.project)
                .unwrap();
            let (paths, _) = project
                .worktrees
                .iter()
                .find(|(paths, _)| *paths == selection.paths)
                .unwrap();
            assert_eq!(paths.paths().len(), 2);
            assert!(paths.ordered_paths().eq(selection.paths.ordered_paths()));
        });
    }

    fn mention_prompt() -> Vec<ContentBlock> {
        use agent_client_protocol::v2::schema::{ResourceLink, TextContent};
        vec![
            ContentBlock::Text(TextContent::new("see ")),
            ContentBlock::ResourceLink(ResourceLink::new("src", "file:///project/src/")),
        ]
    }

    fn linked_worktree_destination(
        sidebar: &Entity<Sidebar>,
        owner: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Destination {
        sidebar.update(cx, |sidebar, cx| {
            sidebar.update_entries(cx);
            sidebar.selection = sidebar.contents.entries.iter().position(|entry| {
                matches!(
                    entry,
                    ListEntry::WorktreeHeader {
                        is_linked: true,
                        ..
                    }
                )
            });
        });
        sidebar.read_with(cx, |sidebar, cx| {
            initial_destination(sidebar, owner.read(cx), true, cx)
        })
    }

    /// A thread in a new worktree whose prompt waits for commands the stub agent never announces.
    async fn worktree_thread_awaiting_commands(
        cx: &mut TestAppContext,
    ) -> (Entity<AgentPanel>, &mut VisualTestContext) {
        let (_fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let main_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&main_workspace, cx);
        let key = main_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key.clone(),
                        paths: key.path_list().clone(),
                        new_worktree: true,
                    }),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            let editor = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap();
            editor.update(cx, |editor, cx| {
                editor.set_message(mention_prompt(), window, cx)
            });
            modal.submit(window, cx)
        });
        for _ in 0..3 {
            settle(cx);
        }
        let panel = owner.read_with(cx, |owner, cx| {
            owner.workspace().read(cx).panel::<AgentPanel>(cx).unwrap()
        });
        assert_eq!(
            sent_messages(&panel, cx),
            0,
            "the stub agent announces no commands"
        );
        (panel, cx)
    }

    fn sent_messages(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) -> usize {
        panel.read_with(cx, |panel, cx| {
            let thread = panel.active_agent_thread(cx).unwrap();
            thread
                .read(cx)
                .entries()
                .iter()
                .filter_map(|entry| entry.user_message())
                .count()
        })
    }

    #[gpui::test]
    async fn new_thread_modal_sends_the_prompt_when_no_commands_are_announced(
        cx: &mut TestAppContext,
    ) {
        let (panel, cx) = worktree_thread_awaiting_commands(cx).await;
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert_eq!(sent_messages(&panel, cx), 1);
    }

    #[gpui::test]
    async fn new_thread_modal_leaves_a_prompt_the_user_already_sent(cx: &mut TestAppContext) {
        let (panel, cx) = worktree_thread_awaiting_commands(cx).await;
        let view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
        let sent = |cx: &mut VisualTestContext| sent_messages(&panel, cx);
        view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        assert_eq!(sent(cx), 1);
        view.update_in(cx, |view, window, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text("follow-up", window, cx))
        });
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert_eq!(
            sent(cx),
            1,
            "giving up the wait should not send a follow-up being typed"
        );
        assert_eq!(
            view.read_with(cx, |view, cx| view.message_editor.read(cx).text(cx)),
            "follow-up"
        );
    }

    #[gpui::test]
    async fn new_thread_modal_leaves_open_workspaces_alone_for_a_missing_worktree(
        cx: &mut TestAppContext,
    ) {
        use fs::Fs as _;
        let (fs, main_project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let other_project = project::Project::test(fs.clone(), [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let main_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&main_workspace, cx);
        let linked = linked_worktree_destination(&sidebar, &owner, cx);
        let other_workspace = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(other_project, window, cx)
        });
        cx.run_until_parked();
        add_agent_panel(&other_workspace, cx);
        owner.update_in(cx, |owner, window, cx| {
            owner.activate(other_workspace.clone(), None, window, cx);
            owner.retain_active_workspace(cx);
        });
        cx.run_until_parked();
        fs.remove_dir(
            &linked.paths.paths()[0],
            fs::RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(linked.clone()),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert_eq!(owner.workspace(), &other_workspace);
            let modal = owner
                .active_modal::<NewThreadModal>(cx)
                .expect("the form should stay open");
            assert!(modal.read(cx).form.read(cx).opened_workspace.is_none());
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| modal.submit(window, cx));
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert_eq!(
                owner.workspace(),
                &other_workspace,
                "a thread that cannot be created should not switch workspaces"
            );
            let modal = owner.active_modal::<NewThreadModal>(cx).unwrap();
            assert!(modal.read(cx).form.read(cx).error.is_some());
        });
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        owner.read_with(cx, |owner, _| {
            assert!(
                owner
                    .workspaces()
                    .any(|workspace| workspace == &main_workspace),
                "a workspace the form did not open should stay open"
            );
        });
    }

    #[gpui::test]
    async fn new_thread_modal_keeps_mentions_without_a_session(cx: &mut TestAppContext) {
        use fs::Fs as _;
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let main_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&main_workspace, cx);
        let linked = linked_worktree_destination(&sidebar, &owner, cx);
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        let fingerprint = modal.read_with(cx, |modal, cx| modal.form.read(cx).projects_fingerprint);
        modal.update_in(cx, |modal, window, cx| {
            let editor = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap();
            editor.update(cx, |editor, cx| {
                editor.set_message(mention_prompt(), window, cx)
            });
        });
        cx.run_until_parked();
        assert_eq!(
            modal.read_with(cx, |modal, cx| modal.form.read(cx).projects_fingerprint),
            fingerprint,
            "editing the prompt changes no project"
        );
        fs.remove_dir(
            &linked.paths.paths()[0],
            fs::RemoveOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        modal.update_in(cx, |modal, window, cx| {
            modal.form.update(cx, |form, cx| {
                form.set_destination(linked.clone(), window, cx)
            })
        });
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            assert!(
                modal.form.read(cx).prepared.is_none(),
                "a missing worktree gets no session"
            );
            modal.submit(window, cx)
        });
        settle(cx);
        let restored = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        restored.read_with(cx, |modal, cx| {
            assert!(modal.form.read(cx).error.is_some());
            let (_, content) = modal
                .form
                .read(cx)
                .restore
                .as_ref()
                .expect("the failed prompt's content should be kept");
            assert!(
                content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ResourceLink(_))),
                "a prompt created without a session should keep its mentions: {content:?}"
            );
        });
    }

    #[gpui::test]
    async fn new_thread_modal_lists_worktrees_added_to_a_collapsed_project(
        cx: &mut TestAppContext,
    ) {
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        add_agent_panel(&workspace, cx);
        let key = workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        sidebar.update(cx, |sidebar, cx| {
            sidebar.set_group_expanded(&key, false, cx);
            sidebar.update_entries(cx);
        });
        cx.update(|window, cx| open_new_thread_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        let worktree_count = modal.read_with(cx, |modal, cx| {
            modal.form.read(cx).project().unwrap().worktrees.len()
        });
        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            git::repository::Worktree {
                path: "/worktrees/project/added-later/project".into(),
                ref_name: Some("refs/heads/added-later".into()),
                sha: "abc".into(),
                is_main: false,
                is_bare: false,
                is_prunable: false,
            },
        )
        .await;
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| modal
                .form
                .read(cx)
                .project()
                .unwrap()
                .worktrees
                .len()),
            worktree_count + 1
        );
    }

    #[gpui::test]
    async fn new_thread_modal_keeps_the_base_worktree_out_of_sight(cx: &mut TestAppContext) {
        let (fs, main_project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src": {}}))
            .await;
        let other_project = project::Project::test(fs.clone(), [Path::new("/other")], cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(other_project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let other_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let other_panel = add_agent_panel(&other_workspace, cx);
        let main_workspace = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(main_project, window, cx)
        });
        cx.run_until_parked();
        let key = main_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        owner
            .update_in(cx, |owner, window, cx| {
                // Removing the active workspace would reopen its project.
                owner.activate(other_workspace.clone(), None, window, cx);
                owner.remove([main_workspace], RemovalIntent::KeepProject, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        other_panel
            .update_in(cx, |panel, window, cx| {
                let paths = PathList::new(&[Path::new("/other")]);
                panel.create_thread_from_prompt(
                    Agent::Stub,
                    paths,
                    "hi".into(),
                    None,
                    Default::default(),
                    false,
                    window,
                    cx,
                )
            })
            .unwrap();
        settle(cx);
        let other_thread = other_panel.read_with(cx, |panel, cx| panel.active_thread_id(cx));
        let base_is_open = |cx: &mut VisualTestContext| {
            owner.read_with(cx, |owner, cx| {
                owner
                    .workspace_for_paths(key.path_list(), None, cx)
                    .is_some()
            })
        };

        cx.update(|window, cx| {
            show_thread_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key.clone(),
                        paths: key.path_list().clone(),
                        new_worktree: true,
                    }),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<NewThreadModal>(cx).unwrap()
        });
        settle(cx);
        assert_eq!(
            owner.read_with(cx, |owner, _| owner.workspace().clone()),
            other_workspace,
            "the base worktree should open in the background"
        );
        modal.update_in(cx, |modal, window, cx| modal.submit(window, cx));
        for _ in 0..8 {
            settle(cx);
        }
        let created = owner.read_with(cx, |owner, _| owner.workspace().clone());
        assert_ne!(created, other_workspace);
        assert!(
            !base_is_open(cx),
            "the base worktree should be closed once the new worktree exists"
        );

        let created_root =
            created.read_with(cx, |workspace, cx| workspace.root_paths(cx)[0].clone());
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.update_entries(cx);
            let id = sidebar
                .contents
                .entries
                .iter()
                .find_map(|entry| match entry {
                    ListEntry::WorktreeHeader {
                        id,
                        path,
                        is_linked: true,
                        ..
                    } if Path::new(path.as_ref()) == created_root.as_ref() => Some(id.clone()),
                    _ => None,
                })
                .expect("the new worktree should have a header");
            sidebar.delete_worktree_group(&id, window, cx);
        });
        for _ in 0..8 {
            settle(cx);
        }
        assert_eq!(
            owner.read_with(cx, |owner, _| owner.workspace().clone()),
            other_workspace,
            "deleting the worktree should open the next thread"
        );
        assert!(
            !base_is_open(cx),
            "a workspace with nothing open should not be left behind"
        );
        sidebar.read_with(cx, |sidebar, _| {
            assert!(
                matches!(
                    &sidebar.active_entry,
                    Some(crate::ActiveEntry::Thread { thread_id, .. })
                        if Some(*thread_id) == other_thread
                ),
                "the next thread should be the sidebar's active entry, got {:?}",
                sidebar.active_entry
            );
        });
    }
    #[gpui::test]
    async fn new_thread_modal_prepares_unopened_remote_worktree(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            remote_server::HeadlessProject::init(cx);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let original = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let paths = PathList::new(&["/project"]);
        for scheduling in [false, true] {
            let fs = fs::FakeFs::new(server_cx.executor());
            fs.insert_tree("/project", serde_json::json!({ "src": {} }))
                .await;
            let (options, session, guard) = remote::RemoteClient::fake_server(cx, server_cx);
            let executor = server_cx.executor();
            let _server = server_cx.new(|cx| {
                remote_server::HeadlessProject::new(
                    remote_server::HeadlessAppState {
                        session: session.clone(),
                        fs,
                        http_client: Arc::new(http_client::BlockedHttpClient),
                        managed_resources: remote_server::HeadlessProject::create_managed_resources(
                            session, cx,
                        ),
                        languages: Arc::new(language::LanguageRegistry::new(executor)),
                        extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            });
            let key = ProjectGroupKey::new(Some(options.clone()), paths.clone());
            owner.update(cx, |owner, cx| {
                owner.test_add_project_group(
                    workspace::ProjectGroup {
                        key: key.clone(),
                        expanded: true,
                        workspaces: Vec::new(),
                    },
                    cx,
                )
            });
            sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
            cx.update(|window, cx| {
                let draft = ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(Destination {
                        project: key,
                        paths: paths.clone(),
                        new_worktree: false,
                    }),
                    text: "draft".into(),
                    ..Default::default()
                };
                if scheduling {
                    show_automation_modal(sidebar.clone(), owner.clone(), draft, None, window, cx);
                } else {
                    show_thread_modal(sidebar.clone(), owner.clone(), draft, window, cx);
                }
            });
            cx.run_until_parked();
            let form = owner.read_with(cx, |owner, cx| {
                if scheduling {
                    owner
                        .active_modal::<AutomationModal>(cx)
                        .unwrap()
                        .read(cx)
                        .form
                        .clone()
                } else {
                    owner
                        .active_modal::<NewThreadModal>(cx)
                        .unwrap()
                        .read(cx)
                        .form
                        .clone()
                }
            });
            let (reply, mut response) = futures::channel::oneshot::channel();
            let (_cancel, cancellation) = futures::channel::oneshot::channel();
            form.update_in(cx, |form, window, cx| {
                form.connection_prompt
                    .as_ref()
                    .expect("inline connection prompt")
                    .update(cx, |prompt, cx| {
                        prompt.set_prompt("Password:".into(), reply, cancellation, window, cx);
                    });
            });
            cx.simulate_input("test");
            cx.dispatch_action(menu::Confirm);
            assert!(
                response.try_recv().unwrap().is_some(),
                "confirm answers SSH inside the form"
            );

            drop(guard);
            settle(cx);
            form.read_with(cx, |form, cx| {
                let prepared = form.prepared.as_ref().expect("remote session prepared");
                assert!(prepared.editor.is_some());
                assert_eq!(
                    prepared
                        .workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .remote_connection_options(cx),
                    Some(&options)
                );
                assert_eq!(form.prompt_text(cx), "draft");
                assert_eq!(owner.read(cx).workspace(), &original);
            });
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                assert!(form.read(cx).prompt_focus.is_focused(window));
            });
            drop(form);
            cx.dispatch_action(menu::Cancel);
            settle(cx);
            owner.read_with(cx, |owner, cx| {
                assert!(owner.active_modal::<NewThreadModal>(cx).is_none());
                assert!(owner.active_modal::<AutomationModal>(cx).is_none());
                assert!(
                    owner
                        .workspace_for_paths(&paths, Some(&options), cx)
                        .is_none()
                );
            });
        }
    }
}
