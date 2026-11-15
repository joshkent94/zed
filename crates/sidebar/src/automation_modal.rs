mod automation_time_picker;

use super::Sidebar;
use super::automations::{self, Automation, AutomationDb, AutomationDestination, Repeat};
use super::thread_form::{
    Destination, Field, ThreadForm, ThreadFormDraft, ThreadFormOptions, ThreadFormSubmit,
    modal_frame, no_project_key, show_prompt_modal,
};
use agent_client_protocol::v2::schema::ContentBlock;
use agent_ui::AgentPanel;
use anyhow::{Context as _, Result, ensure};
use chrono::Weekday;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, SharedString,
    Subscription, Task, TaskExt as _, Window, prelude::*,
};
use ui::{ContextMenu, DropdownMenu, DropdownStyle, PopoverMenu, TintColor, prelude::*};
use ui_input::InputField;
use util::{ResultExt as _, path_list::PathList};
use workspace::{ModalView, MultiWorkspace, Workspace};

pub(super) fn edit_automation(id: &str, window: &mut Window, cx: &mut App) {
    match AutomationDb::global(cx).load(id) {
        Ok(saved) => open_automation_modal(false, Some(saved), window, cx),
        Err(error) => {
            if let Some(owner) = window.root::<MultiWorkspace>().flatten() {
                super::show_error_toast(
                    owner.read(cx).workspace().clone(),
                    "open automation",
                    error,
                    cx,
                );
            }
        }
    }
}

pub fn open_new_automation_modal(use_focused_row: bool, window: &mut Window, cx: &mut App) {
    open_automation_modal(use_focused_row, None, window, cx);
}

fn open_automation_modal(
    use_focused_row: bool,
    saved: Option<(Automation, i64)>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((sidebar, owner)) = Sidebar::workspace_for_prompt_modal(window, cx) else {
        return;
    };
    let draft = if let Some((automation, _)) = &saved {
        saved_draft(automation, owner.read(cx), cx)
    } else {
        ThreadFormDraft::new(
            sidebar.read(cx),
            owner.read(cx),
            use_focused_row,
            window,
            cx,
        )
    };
    show_automation_modal(sidebar, owner, draft, saved, window, cx);
}

fn saved_draft(automation: &Automation, owner: &MultiWorkspace, cx: &App) -> ThreadFormDraft {
    let roots = PathList::new(&automation.roots);
    let project = if automation.destination == AutomationDestination::NoProject {
        Some(no_project_key())
    } else {
        owner.project_group_keys(cx).into_iter().find(|key| {
            key.path_list() == &roots && key.host().map(|host| host.identity()) == automation.host
        })
    };
    let error = project.is_none().then(|| {
        (
            Field::Project,
            format!(
                "{} is unavailable. Choose a project.",
                automation.project_name
            ),
        )
    });
    let destination = project.map(|project| Destination {
        project,
        paths: PathList::new(&automation.paths),
        new_worktree: automation.destination == AutomationDestination::NewWorktree,
    });
    let text = automation
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            ContentBlock::ResourceLink(link) => Some(link.uri.as_str()),
            _ => None,
        })
        .collect::<String>();
    ThreadFormDraft {
        agent: automation.agent.clone(),
        destination,
        text,
        content: Some(automation.content.clone()),
        settings: automation.settings.clone().into(),
        error,
    }
}

pub(super) fn show_automation_modal(
    sidebar: Entity<Sidebar>,
    owner: Entity<MultiWorkspace>,
    draft: ThreadFormDraft,
    saved: Option<(Automation, i64)>,
    window: &mut Window,
    cx: &mut App,
) {
    show_prompt_modal(
        sidebar,
        owner,
        draft,
        ThreadFormOptions {
            sign_in_message: |agent| format!("Sign in to {agent} before this automation runs."),
            allow_offline_prompt: true,
            confirm_model_fallback: true,
            coordinator: None,
        },
        window,
        cx,
        |form, window, cx| AutomationModal::new(form, saved, window, cx),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScheduleSubmission {
    Idle,
    Saving,
    Running,
}

struct ScheduleForm {
    id: uuid::Uuid,
    title: Entity<InputField>,
    time: SharedString,
    time_focus: FocusHandle,
    repeat_focus: FocusHandle,
    run_focus: FocusHandle,
    repeat: Repeat,
    weekday: Weekday,
    zone: String,
    submission: ScheduleSubmission,
    saved: Option<(Automation, i64)>,
    checkout: Option<automations::RunCheckout>,
    started: Option<(Entity<Workspace>, agent_ui::ThreadId)>,
}

pub(super) struct AutomationModal {
    pub(super) form: Entity<ThreadForm>,
    schedule: ScheduleForm,
    form_focus: FocusHandle,
    cancel_focus: FocusHandle,
    submit_focus: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DismissEvent> for AutomationModal {}

impl ModalView for AutomationModal {
    fn on_before_dismiss(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(self.schedule.submission != ScheduleSubmission::Saving)
    }
}

impl Focusable for AutomationModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.schedule.title.focus_handle(cx)
    }
}

impl AutomationModal {
    fn new(
        form: Entity<ThreadForm>,
        saved: Option<(Automation, i64)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observation = cx.observe(&form, |_, _, cx| cx.notify());
        let subscription = cx.subscribe_in(
            &form,
            window,
            |this, _, _: &ThreadFormSubmit, window, cx| {
                this.submit(window, cx);
            },
        );
        let mut schedule = ScheduleForm {
            id: uuid::Uuid::new_v4(),
            title: cx.new(|cx| InputField::new(window, cx, "Automation title").tab_index(-1)),
            time: "09:00".into(),
            time_focus: cx.focus_handle().tab_index(4).tab_stop(true),
            repeat_focus: cx.focus_handle().tab_index(6).tab_stop(true),
            run_focus: cx.focus_handle().tab_index(8),
            repeat: Repeat::Daily,
            weekday: Weekday::Mon,
            zone: jiff::tz::TimeZone::system()
                .iana_name()
                .unwrap_or("UTC")
                .to_owned(),
            submission: ScheduleSubmission::Idle,
            saved: None,
            checkout: None,
            started: None,
        };
        if let Some((automation, revision)) = saved {
            schedule.id = automation.id;
            schedule.title.update(cx, |field, cx| {
                field.set_text(&automation.title, window, cx)
            });
            schedule.time = automation.time.clone().into();
            schedule.zone = automation.zone.clone();
            schedule.repeat = automation.repeat;
            schedule.weekday = automation.weekday.unwrap_or(Weekday::Mon);
            schedule.saved = Some((automation, revision));
        }
        Self {
            form,
            schedule,
            form_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            submit_focus: cx.focus_handle(),
            _subscriptions: [observation, subscription],
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = self.form.read(cx);
        if !form.preparing && !form.changing_model_selection(cx) {
            self.schedule_thread(false, window, cx);
        }
    }

    fn has_prompt(&self, cx: &App) -> bool {
        let form = self.form.read(cx);
        if let Some(editor) = form
            .prepared
            .as_ref()
            .and_then(|prepared| prepared.editor.as_ref())
        {
            return !editor.read(cx).is_empty(cx);
        }
        let prompt = form.prompt.read(cx).text(cx);
        if !prompt.trim().is_empty() {
            return true;
        }
        form.restore.as_ref().is_some_and(|(text, blocks)| {
            text == &prompt
                && blocks.iter().any(|block| match block {
                    ContentBlock::Text(text) => !text.text.trim().is_empty(),
                    _ => true,
                })
        })
    }

    fn schedule_thread(&mut self, run_now: bool, window: &mut Window, cx: &mut Context<Self>) {
        let schedule = &self.schedule;
        let form = self.form.read(cx);
        if schedule.submission != ScheduleSubmission::Idle || !self.has_prompt(cx) {
            return;
        }
        let Some(owner) = form.sidebar.read(cx).multi_workspace.upgrade() else {
            return;
        };
        if run_now && let Some((workspace, id)) = schedule.started.clone() {
            if let Err(error) = self.open_run(&owner, workspace, id, window, cx) {
                self.show_submission_error(error.to_string(), cx);
            }
            return;
        }
        let result = (|| {
            let form = self.form.read(cx);
            let destination = form.destination.clone().context("Choose a project")?;
            let title = schedule.title.read(cx).text(cx).trim().to_owned();
            ensure!(!title.is_empty(), "Enter an automation title");
            let prompt = form.prompt_text(cx);
            let editor = form
                .prepared
                .as_ref()
                .and_then(|prepared| prepared.editor.clone());
            let content = if let Some(editor) = editor {
                editor.update(cx, |editor, cx| editor.draft_contents(cx))
            } else if let Some((_, blocks)) =
                form.restore.as_ref().filter(|(text, _)| text == &prompt)
            {
                Task::ready(Ok(blocks.clone()))
            } else {
                Task::ready(Ok(vec![ContentBlock::Text(
                    agent_client_protocol::v2::schema::TextContent::new(prompt),
                )]))
            };
            let form = self.form.read(cx);
            let automation = Automation {
                id: schedule.id,
                destination: if destination.project == no_project_key() {
                    AutomationDestination::NoProject
                } else if destination.new_worktree {
                    AutomationDestination::NewWorktree
                } else {
                    AutomationDestination::ExistingWorktree
                },
                title,
                project_name: form
                    .project()
                    .context("Choose a project")?
                    .label
                    .to_string(),
                roots: destination
                    .project
                    .path_list()
                    .ordered_paths()
                    .cloned()
                    .collect(),
                host: destination
                    .project
                    .host()
                    .map(|host| host.identity().into_owned()),
                paths: destination.paths.ordered_paths().cloned().collect(),
                agent: form.agent.clone(),
                settings: form.current_settings(cx).into(),
                content: vec![],
                time: schedule.time.to_string(),
                zone: schedule.zone.clone(),
                repeat: schedule.repeat,
                weekday: (schedule.repeat == Repeat::Weekly).then_some(schedule.weekday),
            };
            automation.next(jiff::Timestamp::now(), None)?;
            anyhow::Ok((automation, content))
        })();
        let (mut automation, content) = match result {
            Ok(values) => values,
            Err(error) => {
                self.show_submission_error(error.to_string(), cx);
                return;
            }
        };
        let expected_revision = schedule.saved.as_ref().map(|(_, revision)| *revision);
        self.schedule.submission = if run_now {
            ScheduleSubmission::Running
        } else {
            ScheduleSubmission::Saving
        };
        self.form.update(cx, |form, cx| {
            form.error = None;
            cx.notify();
        });
        let pending_form = run_now.then(|| {
            cx.emit(DismissEvent);
            cx.entity()
        });
        cx.notify();
        let db = AutomationDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                automation.content = content.await?;
                ensure!(
                    !automation.content.is_empty()
                        && automation
                            .content
                            .iter()
                            .all(acp_thread::content::can_convert_to_v1),
                    "The prompt contains unsupported content"
                );
                let saved_revision = this.read_with(cx, |this, _| {
                    this.schedule
                        .saved
                        .as_ref()
                        .and_then(|(saved, revision)| (saved == &automation).then_some(*revision))
                })?;
                let revision = if let Some(revision) = saved_revision {
                    revision
                } else {
                    let revision = db.save(automation.clone(), expected_revision).await?;
                    this.update(cx, |this, _| {
                        this.schedule.checkout = None;
                        this.schedule.saved = Some((automation.clone(), revision));
                    })?;
                    revision
                };
                cx.update(|_, cx| automations::refresh(cx))?
                    .await
                    .context("Schedule saved, but the sidebar could not be refreshed")?;
                if run_now {
                    let mut checkout = this.update(cx, |this, _| this.schedule.checkout.take())?;
                    let run =
                        automations::run(&automation, revision, &owner, &mut checkout, cx).await;
                    this.update(cx, |this, _| {
                        this.schedule.checkout = checkout;
                    })?;
                    Ok(Some(run.context("Schedule saved, but Run now failed")?))
                } else {
                    Ok(None)
                }
            }
            .await;
            let error = this.update_in(cx, |this, window, cx| {
                this.schedule.submission = ScheduleSubmission::Idle;
                let result = match result {
                    Ok(Some((workspace, id, submission))) => {
                        submission.detach_and_log_err(cx);
                        this.schedule.started = Some((workspace.clone(), id));
                        this.open_run(&owner, workspace, id, window, cx)
                    }
                    Ok(None) => {
                        cx.emit(DismissEvent);
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = &result {
                    this.show_submission_error(format!("{error:#}"), cx);
                }
                result.err()
            })?;
            if let (Some(form), Some(error)) = (pending_form, error) {
                cx.update(|window, cx| {
                    let workspace = owner.read(cx).workspace().clone();
                    if !workspace.update(cx, |workspace, cx| {
                        workspace.restore_modal(form, window, cx)
                    }) {
                        super::show_error_toast(workspace, "run automation", error, cx);
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn show_submission_error(&self, message: String, cx: &mut Context<Self>) {
        self.form.update(cx, |form, cx| {
            form.error = Some((Field::Submission, message));
            cx.notify();
        });
    }

    fn open_run(
        &mut self,
        owner: &Entity<MultiWorkspace>,
        workspace: Entity<Workspace>,
        id: agent_ui::ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let panel = workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .context("The thread started but its panel could not be opened")?;
        let (agent, sidebar) = self.form.update(cx, |form, _| {
            form.opened_workspace.take_if(|opened| opened == &workspace);
            (form.agent.clone(), form.sidebar.clone())
        });
        cx.emit(DismissEvent);
        let owner = owner.clone();
        window.defer(cx, move |window, cx| {
            owner.update(cx, |owner, cx| {
                owner.activate(workspace.clone(), None, window, cx)
            });
            panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    agent,
                    id,
                    None,
                    None,
                    true,
                    agent_ui::AgentThreadSource::Sidebar,
                    window,
                    cx,
                )
            });
            workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<AgentPanel>(window, cx)
            });
            sidebar.update(cx, |sidebar, cx| {
                sidebar.reveal_created_thread(&workspace, cx)
            });
        });
        Ok(())
    }
}

impl Render for AutomationModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.read(cx);
        let submission_error = form
            .error
            .as_ref()
            .and_then(|(field, message)| (*field == Field::Submission).then(|| message.clone()));
        let schedule = &self.schedule;
        let modal = cx.entity();
        let needs_sign_in = form.needs_sign_in(cx);
        let cancel_disabled = schedule.submission != ScheduleSubmission::Idle;
        let schedule_disabled = cancel_disabled
            || form.preparing
            || form.changing_model_selection(cx)
            || !self.has_prompt(cx);
        let first_focus = schedule.title.focus_handle(cx);
        let last_focus = if !schedule_disabled {
            self.submit_focus.clone()
        } else if cancel_disabled {
            schedule.repeat_focus.clone()
        } else {
            self.cancel_focus.clone()
        };
        let first_enabled_focus = first_focus.clone();
        let last_enabled_focus = last_focus.clone();
        let repeat_menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for repeat in [
                Repeat::Once,
                Repeat::Daily,
                Repeat::Weekdays,
                Repeat::Weekly,
            ] {
                let modal = modal.downgrade();
                menu = menu.entry(repeat.label(), None, move |_, cx| {
                    modal
                        .update(cx, |modal, cx| {
                            modal.schedule.repeat = repeat;
                            cx.notify();
                        })
                        .log_err();
                });
            }
            menu
        });
        let weekday_picker = (schedule.repeat == Repeat::Weekly).then(|| {
            let weekdays = [
                (Weekday::Mon, "Monday"),
                (Weekday::Tue, "Tuesday"),
                (Weekday::Wed, "Wednesday"),
                (Weekday::Thu, "Thursday"),
                (Weekday::Fri, "Friday"),
                (Weekday::Sat, "Saturday"),
                (Weekday::Sun, "Sunday"),
            ];
            let weekday = schedule.weekday;
            let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for (day, label) in weekdays {
                    let modal = modal.downgrade();
                    menu = menu.toggleable_entry(
                        label,
                        day == weekday,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            modal
                                .update(cx, |modal, cx| {
                                    modal.schedule.weekday = day;
                                    cx.notify();
                                })
                                .log_err();
                        },
                    );
                }
                menu
            });
            div().debug_selector(|| "automation-weekday".into()).child(
                DropdownMenu::new(
                    "automation-weekday",
                    weekdays[weekday.num_days_from_monday() as usize].1,
                    menu,
                )
                .aria_label("Day of the week")
                .tab_index(5)
                .trigger_size(ButtonSize::Medium)
                .style(DropdownStyle::Outlined),
            )
        });

        modal_frame("automation-modal", &self.form_focus, cx)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(move |this, _: &menu::SelectNext, window, cx| {
                if last_enabled_focus.is_focused(window)
                    || this.submit_focus.is_focused(window)
                    || (cancel_disabled && this.cancel_focus.is_focused(window))
                    || (schedule_disabled && this.schedule.run_focus.is_focused(window))
                {
                    first_focus.focus(window, cx);
                } else {
                    window.focus_next(cx);
                }
            }))
            .on_action(cx.listener(move |_, _: &menu::SelectPrevious, window, cx| {
                if first_enabled_focus.is_focused(window) {
                    last_focus.focus(window, cx);
                } else {
                    window.focus_prev(cx);
                }
            }))
            .child(
                h_flex()
                    .gap_4()
                    .justify_between()
                    .child(Label::new("Title:"))
                    .child(
                        div()
                            .w(rems(26.))
                            .debug_selector(|| "automation-title".into())
                            .child(schedule.title.clone()),
                    ),
            )
            .child(self.form.clone())
            .child(
                h_flex().justify_between().child(Label::new("When:")).child(
                    PopoverMenu::new("automation-time")
                        .anchor(gpui::Anchor::TopRight)
                        .attach(gpui::Anchor::BottomRight)
                        .trigger(
                            Button::new("automation-time-trigger", schedule.time.clone())
                                .aria_label(format!("When: {}", schedule.time))
                                .style(ButtonStyle::Outlined)
                                .size(ButtonSize::Medium)
                                .end_icon(
                                    Icon::new(IconName::ChevronUpDown)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .track_focus(&schedule.time_focus),
                        )
                        .menu({
                            let modal = modal.downgrade();
                            move |window, cx| automation_time_picker::open(&modal, window, cx)
                        }),
                ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new("Repeat:"))
                    .child(
                        h_flex().gap_2().children(weekday_picker).child(
                            div().debug_selector(|| "automation-repeat".into()).child(
                                DropdownMenu::new(
                                    "automation-repeat",
                                    schedule.repeat.label(),
                                    repeat_menu,
                                )
                                .track_trigger_focus(&schedule.repeat_focus)
                                .trigger_size(ButtonSize::Medium)
                                .style(DropdownStyle::Outlined),
                            ),
                        ),
                    ),
            )
            .when_some(submission_error, |form, message| {
                form.child(
                    Label::new(message)
                        .color(Color::Error)
                        .size(LabelSize::Small),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new(
                            "cancel",
                            if schedule.saved.is_some() {
                                "Close"
                            } else {
                                "Cancel"
                            },
                        )
                        .style(ButtonStyle::Transparent)
                        .size(ButtonSize::Medium)
                        .track_focus(
                            &self
                                .cancel_focus
                                .clone()
                                .tab_index(7)
                                .tab_stop(!cancel_disabled),
                        )
                        .disabled(cancel_disabled)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("run-now", "Save and run now")
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Medium)
                            .track_focus(
                                &schedule
                                    .run_focus
                                    .clone()
                                    .tab_stop(!schedule_disabled && !needs_sign_in),
                            )
                            .disabled(schedule_disabled || needs_sign_in)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.schedule_thread(true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("save-schedule", "Save schedule")
                            .size(ButtonSize::Medium)
                            .track_focus(
                                &self
                                    .submit_focus
                                    .clone()
                                    .tab_index(9)
                                    .tab_stop(!schedule_disabled),
                            )
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .disabled(schedule_disabled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.schedule_thread(false, window, cx)
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread_form::test_helpers::{assert_created_thread_is_active, settle};
    use gpui::TestAppContext;

    use crate::sidebar_tests::{
        add_agent_panel, init_delete_worktree_test, init_test_project_with_agent_panel,
        setup_sidebar,
    };
    use crate::thread_form::initial_destination;
    use crate::{ListEntry, workspace_path_list};
    use agent_ui::{Agent, thread_metadata_store::ThreadMetadataStore};
    use gpui::VisualTestContext;
    use std::path::Path;

    #[gpui::test]
    async fn automation_time_picker_navigates_confirms_and_cancels(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            cx.bind_keys([
                gpui::KeyBinding::new("enter", menu::Confirm, None),
                gpui::KeyBinding::new("escape", menu::Cancel, None),
                gpui::KeyBinding::new("up", menu::SelectPrevious, None),
                gpui::KeyBinding::new("home", menu::SelectFirst, None),
                gpui::KeyBinding::new("end", menu::SelectLast, None),
            ]);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        cx.update(|window, cx| open_new_automation_modal(false, window, cx));
        settle(cx);

        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        let open = |cx: &mut VisualTestContext| {
            modal.update_in(cx, |modal, window, cx| {
                modal.schedule.time_focus.focus(window, cx);
            });
            cx.simulate_keystrokes("enter");
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("enter").unwrap(),
            });
            for _ in 0..2 {
                cx.update(|window, cx| window.simulate_next_frame(cx));
            }
            cx.debug_bounds("automation-times")
                .expect("open time picker")
        };
        let verify = |expected: &str, cx: &mut VisualTestContext| {
            assert!(cx.debug_bounds("automation-times").is_none());
            cx.update(|window, cx| {
                assert!(owner.read(cx).active_modal::<AutomationModal>(cx).is_some());
                let schedule = &modal.read(cx).schedule;
                assert_eq!(schedule.time.as_ref(), expected);
                assert!(schedule.time_focus.is_focused(window));
            });
        };

        let list = open(cx);
        // The default 09:00 sits in the middle row, just below 08:45.
        cx.simulate_click(
            list.center() - gpui::point(px(0.), list.size.height / 7.),
            gpui::Modifiers::none(),
        );
        verify("08:45", cx);
        open(cx);
        cx.simulate_keystrokes("1 7 enter");
        verify("17:00", cx);
        open(cx);
        cx.simulate_keystrokes("up escape");
        verify("17:00", cx);
        open(cx);
        cx.simulate_keystrokes("end enter");
        verify("23:45", cx);
        open(cx);
        cx.simulate_keystrokes("home enter");
        verify("00:00", cx);

        open(cx);
        cx.simulate_resize(gpui::size(px(900.), px(260.)));
        cx.run_until_parked();
        let compact = cx.debug_bounds("automation-times").unwrap();
        assert!(compact.size.height < list.size.height);
        assert!(compact.top() >= px(0.) && compact.bottom() <= px(260.));
        cx.simulate_keystrokes("escape");
        verify("00:00", cx);
    }

    #[gpui::test]
    async fn automation_picker_saves_new_worktree_without_creating_it(cx: &mut TestAppContext) {
        let (fs, project) = init_delete_worktree_test(false, cx).await;
        let db = cx.update(|cx| AutomationDb::global(cx));
        use fs::Fs as _;
        let repo = fs.open_repo(Path::new("/project/.git"), None).unwrap();
        let before = repo.worktrees().await.unwrap();
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        cx.update(|window, cx| open_new_automation_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx))
        });
        settle(cx);
        let click = |name: &'static str, cx: &mut VisualTestContext| {
            let bounds = cx
                .debug_bounds(name)
                .unwrap_or_else(|| panic!("missing {name}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            settle(cx);
        };
        click("thread-worktree", cx);
        click("MENU_ITEM-New Worktree", cx);
        modal.update_in(cx, |modal, window, cx| {
            assert_eq!(
                modal.form.read(cx).worktree_label().as_deref(),
                Some("New Worktree")
            );
            assert!(!modal.has_prompt(cx));
            modal
                .schedule
                .title
                .update(cx, |field, cx| field.set_text("Save only", window, cx));
            let editor = modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap();
            editor.update(cx, |editor, cx| editor.insert_text("  ", window, cx));
            modal.submit(window, cx);
            assert!(modal.form.read(cx).error.is_none());
            assert!(modal.schedule.submission == ScheduleSubmission::Idle);
            editor.update(cx, |editor, cx| {
                editor.clear(window, cx);
                editor.insert_text("Review", window, cx);
            });
            assert!(modal.has_prompt(cx));
            modal.schedule_thread(false, window, cx);
        });
        settle(cx);
        assert!(owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).is_none()
        }));
        assert_eq!(repo.worktrees().await.unwrap(), before);
        assert_eq!(
            db.select::<String>(
                "SELECT json_extract(configuration,'$.destination') FROM automations"
            )
            .unwrap()()
            .unwrap(),
            ["NewWorktree"]
        );

        let (id, revision) = db
            .select_row::<(String, i64)>("SELECT id,revision FROM automations")
            .unwrap()()
        .unwrap()
        .unwrap();
        click("automation-row", cx);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        assert!(cx.debug_bounds("automation-weekday").is_none());
        click("automation-repeat", cx);
        click("MENU_ITEM-Weekly", cx);
        let weekday_picker = cx.debug_bounds("automation-weekday").unwrap();
        let repeat_picker = cx.debug_bounds("automation-repeat").unwrap();
        assert!(weekday_picker.right() <= repeat_picker.left());
        modal.read_with(cx, |modal, _| {
            assert_eq!(modal.schedule.weekday, Weekday::Mon);
        });
        click("automation-weekday", cx);
        let weekday_positions = [
            "MENU_ITEM-Monday",
            "MENU_ITEM-Tuesday",
            "MENU_ITEM-Wednesday",
            "MENU_ITEM-Thursday",
            "MENU_ITEM-Friday",
            "MENU_ITEM-Saturday",
            "MENU_ITEM-Sunday",
        ]
        .map(|selector| cx.debug_bounds(selector).unwrap().top());
        assert!(weekday_positions.windows(2).all(|days| days[0] < days[1]));
        click("MENU_ITEM-Friday", cx);
        modal.update_in(cx, |modal, window, cx| {
            assert_eq!(
                modal.form.read(cx).worktree_label().as_deref(),
                Some("New Worktree")
            );
            assert_eq!(modal.form.read(cx).prompt_text(cx), "Review");
            assert_eq!(modal.form.read(cx).agent, Agent::Stub);
            let schedule = &mut modal.schedule;
            assert_eq!(schedule.title.read(cx).text(cx), "Save only");
            schedule
                .title
                .update(cx, |field, cx| field.set_text("Weekly review", window, cx));
            schedule.time = "16:45".into();
            modal.submit(window, cx);
        });
        settle(cx);
        let (edited, updated_revision) = db.load(&id).unwrap();
        assert_eq!(updated_revision, revision + 1);
        assert_eq!(edited.title, "Weekly review");
        assert_eq!(edited.time, "16:45");
        assert!(edited.repeat == Repeat::Weekly);
        assert_eq!(edited.weekday, Some(Weekday::Fri));
        assert_eq!(
            db.select::<String>("SELECT id FROM automations").unwrap()().unwrap(),
            [id]
        );
        assert_eq!(repo.worktrees().await.unwrap(), before);

        click("automation-row", cx);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            assert_eq!(modal.schedule.weekday, Weekday::Fri);
            modal.schedule_thread(true, window, cx)
        });
        drop(modal);
        assert!(owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).is_none()
        }));
        settle(cx);
        assert_eq!(repo.worktrees().await.unwrap().len(), before.len() + 1);
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<AutomationModal>(cx).is_none());
            let panel = owner.workspace().read(cx).panel::<AgentPanel>(cx).unwrap();
            assert!(panel.read(cx).active_thread_id(cx).is_some());
        });
    }

    #[gpui::test]
    async fn automation_no_project_runs_manually_and_on_schedule_from_remote(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let _local = init_test_project_with_agent_panel("/local", cx).await;
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let state = cx.update(|cx| {
            let state = workspace::AppState::test(cx);
            workspace::init(state.clone(), cx);
            state
        });
        let fs = fs::FakeFs::new(server_cx.executor());
        fs.insert_tree("/remote", serde_json::json!({})).await;
        let (project, _server, _) = crate::sidebar_tests::start_remote_project(
            &fs,
            Path::new("/remote"),
            &state,
            None,
            cx,
            server_cx,
        )
        .await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let remote_workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        cx.update(|window, cx| open_new_automation_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx))
        });
        settle(cx);
        let project = cx.debug_bounds("thread-project-trigger").unwrap();
        cx.simulate_click(project.center(), gpui::Modifiers::none());
        settle(cx);
        let item = cx.debug_bounds("MENU_ITEM-No Project").unwrap();
        cx.simulate_click(item.center(), gpui::Modifiers::none());
        settle(cx);
        modal.update_in(cx, |modal, window, cx| {
            assert_eq!(
                modal.form.read(cx).worktree_label().as_deref(),
                Some("None")
            );
            modal
                .schedule
                .title
                .update(cx, |field, cx| field.set_text("Folderless", window, cx));
            modal
                .form
                .read(cx)
                .prepared
                .as_ref()
                .unwrap()
                .editor
                .clone()
                .unwrap()
                .update(cx, |editor, cx| editor.insert_text("Review", window, cx));
            modal.schedule_thread(true, window, cx);
        });
        settle(cx);
        modal.read_with(cx, |modal, cx| {
            assert!(
                modal.form.read(cx).error.is_none(),
                "{:?}",
                modal.form.read(cx).error
            )
        });
        owner.read_with(cx, |owner, cx| {
            assert!(owner.workspace().read(cx).project().read(cx).is_local());
            assert!(workspace_path_list(owner.workspace(), cx).is_empty());
            assert!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entries()
                    .any(|thread| thread.is_projectless()
                        && thread.title_override.as_deref() == Some("Folderless"))
            );

            // The manual run consumed the stub's only response. Finish the scheduled turn too.
            let panel = owner.workspace().read(cx).panel::<AgentPanel>(cx).unwrap();
            let thread = panel.read(cx).active_agent_thread(cx).unwrap();
            thread
                .read(cx)
                .connection()
                .clone()
                .downcast::<acp_thread::StubAgentConnection>()
                .unwrap()
                .set_next_prompt_action(|_, _| Ok(()));
        });
        assert_created_thread_is_active(&sidebar, &owner, cx);
        owner.update_in(cx, |owner, window, cx| {
            owner.activate(remote_workspace.clone(), None, window, cx);
        });
        let db = cx.update(|_, cx| AutomationDb::global(cx));
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();
        cx.update(|_, cx| automations::scan(cx));
        settle(cx);
        assert_eq!(
            db.select_row::<bool>("SELECT last_slot = 1 AND run_status IS NULL FROM automations")
                .unwrap()()
            .unwrap(),
            Some(true)
        );
        owner.read_with(cx, |owner, cx| {
            assert_eq!(owner.workspace(), &remote_workspace);
            assert_eq!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entries()
                    .filter(|thread| thread.is_projectless()
                        && thread.title_override.as_deref() == Some("Folderless"))
                    .count(),
                2
            );
        });
    }

    #[gpui::test]
    async fn automation_run_now_saves_then_opens_one_titled_thread(cx: &mut TestAppContext) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let root = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        cx.run_until_parked();
        let header = cx.debug_bounds("automations-header").unwrap();
        cx.simulate_mouse_move(header.center(), None, gpui::Modifiers::none());
        let add = cx.debug_bounds("add-automation").unwrap();
        cx.simulate_click(add.center(), gpui::Modifiers::none());
        assert!(!sidebar.read_with(cx, |sidebar, _| sidebar.automations_collapsed));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        settle(cx);
        assert_eq!(
            cx.debug_bounds("automation-title").unwrap().right(),
            cx.debug_bounds("thread-project-trigger").unwrap().right(),
        );
        modal.update_in(cx, |modal, window, cx| {
            let schedule = &modal.schedule;
            assert!(schedule.title.focus_handle(cx).is_focused(window));
            schedule
                .title
                .update(cx, |title, cx| title.set_text("Morning review", window, cx));
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx));
        });
        settle(cx);
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
        let restrict_during_startup = cx.update(|_, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let store = store.clone();
            cx.observe_new(move |_: &mut acp_thread::AcpThread, _, cx| {
                TrustedWorktrees::try_get_global(cx)
                    .unwrap()
                    .update(cx, |trust, cx| {
                        trust.restrict(
                            store.downgrade(),
                            [PathTrust::Worktree(root)].into_iter().collect(),
                            cx,
                        );
                    });
            })
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.schedule.repeat = Repeat::Once;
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
                    editor.insert_text("Review changes", window, cx)
                });
            modal.schedule_thread(true, window, cx);
            modal.schedule_thread(true, window, cx);
        });
        drop(modal);
        assert!(owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).is_none()
        }));
        settle(cx);
        drop(restrict_during_startup);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.read_with(cx, |modal, cx| {
            let (field, error) = modal.form.read(cx).error.as_ref().unwrap();
            assert_eq!(*field, Field::Submission);
            assert!(
                error.contains("Schedule saved") && error.contains("Trust this worktree"),
                "{error}"
            );
        });
        let db = cx.update(|_, cx| AutomationDb::global(cx));
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();
        cx.update(|_, cx| automations::scan(cx));
        settle(cx);
        cx.update(|_, cx| {
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(root)].into_iter().collect(),
                        cx,
                    );
                });
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.schedule_thread(true, window, cx)
        });
        settle(cx);
        modal.read_with(cx, |modal, cx| {
            assert!(
                modal.form.read(cx).error.is_none(),
                "{:?}",
                modal.form.read(cx).error
            )
        });
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<AutomationModal>(cx).is_none())
        });
        assert_created_thread_is_active(&sidebar, &owner, cx);
        cx.update(|_, cx| {
            let rows = &cx.global::<automations::Automations>().rows;
            assert_eq!(rows.len(), 1);
            assert!(rows[0].next_run.is_none());
            assert!(
                rows[0]
                    .status
                    .as_deref()
                    .unwrap()
                    .contains("Trust this worktree")
            );
            let id = panel.read(cx).active_thread_id(cx).unwrap();
            assert_eq!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(id)
                    .unwrap()
                    .title_override
                    .as_deref(),
                Some("Morning review")
            );
        });
    }

    #[gpui::test]
    async fn automation_uses_the_saved_model_and_effort_for_runs_and_reopen(
        cx: &mut TestAppContext,
    ) {
        use acp_thread::{AgentSessionConfigOptions, StubAgentConnection};
        use agent_client_protocol::v2::schema as acp;
        use std::{
            cell::{Cell, RefCell},
            collections::HashMap,
            rc::Rc,
        };

        struct ConfigOptions(RefCell<Vec<acp::SessionConfigOption>>);

        impl Default for ConfigOptions {
            fn default() -> Self {
                let select = |id, category, default, other| {
                    acp::SessionConfigOption::select(
                        id,
                        id,
                        default,
                        vec![
                            acp::SessionConfigSelectOption::new(default, default),
                            acp::SessionConfigSelectOption::new(other, other),
                        ],
                    )
                    .category(category)
                };
                Self(RefCell::new(vec![
                    select(
                        "model",
                        acp::SessionConfigOptionCategory::Model,
                        "fable",
                        "opus",
                    ),
                    select(
                        "effort",
                        acp::SessionConfigOptionCategory::ThoughtLevel,
                        "medium",
                        "high",
                    ),
                ]))
            }
        }

        impl AgentSessionConfigOptions for ConfigOptions {
            fn config_options(&self) -> Vec<acp::SessionConfigOption> {
                self.0.borrow().clone()
            }

            fn set_config_option(
                &self,
                id: acp::SessionConfigId,
                value: acp::SessionConfigOptionValue,
                cx: &mut App,
            ) -> Task<Result<Vec<acp::SessionConfigOption>>> {
                let mut options = self.0.borrow_mut();
                let option = options
                    .iter_mut()
                    .find(|option| option.config_id == id)
                    .unwrap();
                let (
                    acp::SessionConfigKind::Select(select),
                    acp::SessionConfigOptionValue::Id { value },
                ) = (&mut option.kind, value)
                else {
                    panic!("expected a select option and an ID");
                };
                if value.0.as_ref() != "high" || !cx.global::<SessionOptions>().reject_high.get() {
                    select.current_value = value;
                }
                Task::ready(Ok(options.clone()))
            }
        }

        #[derive(Default)]
        struct SessionOptions {
            by_session: RefCell<HashMap<acp::SessionId, Rc<ConfigOptions>>>,
            reject_high: Cell<bool>,
        }
        impl gpui::Global for SessionOptions {}

        let project = init_test_project_with_agent_panel("/project", cx).await;
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            cx.set_global(SessionOptions::default());
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        let connection = StubAgentConnection::new().with_config_options(|id, cx| {
            cx.global::<SessionOptions>()
                .by_session
                .borrow_mut()
                .entry(id.clone())
                .or_default()
                .clone()
        });
        panel
            .read_with(cx, |panel, _| panel.connection_store().clone())
            .update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    Rc::new(agent_ui::test_support::StubAgentServer::new(
                        connection.clone(),
                    )),
                    cx,
                );
            });
        let (submitted, prompts) = async_channel::bounded(1);
        let record_next_prompt = || {
            let submitted = submitted.clone();
            connection.set_next_prompt_action(move |thread, cx| {
                let options = thread
                    .connection()
                    .session_config_options(thread.session_id(), cx)
                    .unwrap();
                let values: Vec<_> = options
                    .config_options()
                    .into_iter()
                    .map(|option| {
                        let acp::SessionConfigKind::Select(select) = option.kind else {
                            panic!("expected a select option");
                        };
                        select.current_value.0.to_string()
                    })
                    .collect();
                submitted.try_send(values)?;
                Ok(())
            });
        };

        cx.update(|window, cx| open_new_automation_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx))
        });
        settle(cx);
        let draft_options = cx.update(|_, cx| {
            let options = cx.global::<SessionOptions>().by_session.borrow();
            assert_eq!(options.len(), 1);
            options.values().next().unwrap().clone()
        });
        for (id, value) in [("model", "opus"), ("effort", "high")] {
            cx.update(|_, cx| {
                draft_options.set_config_option(
                    id.into(),
                    acp::SessionConfigOptionValue::id(value),
                    cx,
                )
            })
            .await
            .unwrap();
        }

        record_next_prompt();
        modal.update_in(cx, |modal, window, cx| {
            modal
                .schedule
                .title
                .update(cx, |title, cx| title.set_text("Review", window, cx));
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
                    editor.insert_text("Review changes", window, cx)
                });
            modal.schedule_thread(true, window, cx);
        });
        settle(cx);
        assert_eq!(prompts.try_recv().unwrap(), ["opus", "high"]);

        let db = cx.update(|_, cx| AutomationDb::global(cx));
        let id = db
            .select_row::<String>("SELECT id FROM automations")
            .unwrap()()
        .unwrap()
        .unwrap();
        let (saved, _) = db.load(&id).unwrap();
        let expected =
            serde_json::json!({"selection": {"Config": [["model", "opus"], ["effort", "high"]]}});
        assert_eq!(serde_json::to_value(saved.settings).unwrap(), expected);

        record_next_prompt();
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();
        cx.update(|_, cx| automations::scan(cx));
        settle(cx);
        assert_eq!(prompts.try_recv().unwrap(), ["opus", "high"]);

        cx.update(|window, cx| edit_automation(&id, window, cx));
        settle(cx);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.read_with(cx, |modal, cx| {
            assert_eq!(modal.form.read(cx).agent, Agent::Stub);
            assert!(
                modal.form.read(cx).error.is_none(),
                "{:?}",
                modal.form.read(cx).error
            );
            let view = modal.form.read(cx).prepared.as_ref().unwrap().view.read(cx);
            let reopened = agent_ui::SavedThreadSettings::from(view.prepared_model_settings(cx));
            assert_eq!(serde_json::to_value(reopened).unwrap(), expected);
        });

        cx.update(|_, cx| cx.global::<SessionOptions>().reject_high.set(true));
        record_next_prompt();
        db.write(|conn| conn.exec("UPDATE automations SET next_run=2")?())
            .await
            .unwrap();
        cx.update(|_, cx| automations::scan(cx));
        settle(cx);
        assert!(prompts.is_empty());
        let status = db
            .select_row::<String>("SELECT run_status FROM automations")
            .unwrap()()
        .unwrap()
        .unwrap();
        assert!(
            status.contains("Agent did not accept effort = high"),
            "{status}"
        );

        modal.update_in(cx, |_, _, cx| cx.emit(DismissEvent));
        cx.update(|window, cx| edit_automation(&id, window, cx));
        settle(cx);
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        assert!(cx.debug_bounds("thread-form-use-selected-model").is_some());
        modal.update_in(cx, |modal, window, cx| {
            modal.schedule.title.update(cx, |title, cx| {
                title.set_text("Review again", window, cx);
            });
            modal.schedule_thread(true, window, cx);
        });
        settle(cx);
        assert!(prompts.is_empty());
        let (saved, _) = db.load(&id).unwrap();
        assert_eq!(saved.title, "Review again");
        assert_eq!(serde_json::to_value(saved.settings).unwrap(), expected);

        let choose = cx.debug_bounds("thread-form-use-selected-model").unwrap();
        cx.simulate_click(choose.center(), gpui::Modifiers::none());
        modal.update_in(cx, |modal, window, cx| {
            modal.schedule_thread(true, window, cx)
        });
        settle(cx);
        assert_eq!(prompts.try_recv().unwrap(), ["opus", "medium"]);
        let (saved, _) = db.load(&id).unwrap();
        assert_eq!(
            serde_json::to_value(saved.settings).unwrap(),
            serde_json::json!({"selection": {"Config": [["model", "opus"], ["effort", "medium"]]}})
        );
    }

    #[gpui::test]
    async fn signed_out_automation_can_be_saved_and_tracks_project_renames(
        cx: &mut TestAppContext,
    ) {
        let project = init_test_project_with_agent_panel("/project", cx).await;
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-enter",
                menu::Confirm,
                Some("NewThreadModal > Editor"),
            )]);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        use agent_client_protocol::v2::schema::{AuthMethod, AuthMethodAgent};
        let connection =
            acp_thread::StubAgentConnection::new().with_auth_methods(vec![AuthMethod::Agent(
                AuthMethodAgent::new("login", "Sign in"),
            )]);
        connection.set_next_new_session_error(anyhow::anyhow!(acp_thread::AuthRequired::new()));
        panel
            .read_with(cx, |panel, _| panel.connection_store().clone())
            .update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    std::rc::Rc::new(agent_ui::test_support::StubAgentServer::new(connection)),
                    cx,
                );
            });
        cx.update(|window, cx| open_new_automation_modal(false, window, cx));
        let modal = owner.read_with(cx, |owner, cx| {
            owner.active_modal::<AutomationModal>(cx).unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal
                .form
                .update(cx, |form, cx| form.set_agent(Agent::Stub, window, cx))
        });
        settle(cx);
        assert!(cx.debug_bounds("thread-form-sign-in").is_some());
        let prompt = cx.debug_bounds("signed-out-thread-form-prompt").unwrap();
        cx.simulate_click(prompt.center(), gpui::Modifiers::none());
        cx.simulate_input("Review changes");
        cx.update(|window, cx| crate::open_new_thread_modal(false, window, cx));
        owner.read_with(cx, |owner, cx| {
            assert_eq!(
                owner.active_modal::<AutomationModal>(cx),
                Some(modal.clone())
            );
        });
        let key = modal.update_in(cx, |modal, window, cx| {
            assert!(modal.form.read(cx).needs_sign_in(cx));
            assert!(!modal.form.read(cx).preparing);
            let key = modal
                .form
                .read(cx)
                .destination
                .as_ref()
                .unwrap()
                .project
                .clone();
            modal
                .schedule
                .title
                .update(cx, |editor, cx| editor.set_text("Morning", window, cx));
            assert_eq!(modal.form.read(cx).prompt_text(cx), "Review changes");
            assert!(modal.form.read(cx).prompt_focus.is_focused(window));
            key
        });
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<AutomationModal>(cx).is_none())
        });
        sidebar.update(cx, |sidebar, cx| {
            sidebar.apply_project_rename(&key, "Renamed".into(), cx);
            let labels = sidebar.automation_project_labels(cx);
            let rows = &cx.global::<automations::Automations>().rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(labels[&rows[0].project_key].as_ref(), "Renamed");
        });
    }

    #[gpui::test]
    async fn automation_modal_closes_workspace_opened_for_its_session(cx: &mut TestAppContext) {
        let (_fs, project) = init_delete_worktree_test(false, cx).await;
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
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
        let active_workspace = owner.read_with(cx, |owner, cx| {
            assert!(owner.workspace_for_paths(&linked.paths, None, cx).is_none());
            owner.workspace().clone()
        });
        let _focus_time = cx.update(|_, cx| {
            let owner = owner.clone();
            cx.observe_new(move |_: &mut Workspace, window, cx| {
                let modal = owner.read(cx).active_modal::<AutomationModal>(cx).unwrap();
                modal
                    .read(cx)
                    .schedule
                    .time_focus
                    .clone()
                    .focus(window.unwrap(), cx);
            })
        });
        cx.update(|window, cx| {
            show_automation_modal(
                sidebar.clone(),
                owner.clone(),
                ThreadFormDraft {
                    agent: Agent::Stub,
                    destination: Some(linked.clone()),
                    ..Default::default()
                },
                None,
                window,
                cx,
            )
        });
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert_eq!(owner.workspace(), &active_workspace);
            let opened = owner
                .workspace_for_paths(&linked.paths, None, cx)
                .expect("the worktree should open in the background");
            let modal = owner
                .active_modal::<AutomationModal>(cx)
                .expect("the form should stay open");
            assert_eq!(
                modal.read(cx).form.read(cx).opened_workspace.as_ref(),
                Some(&opened)
            );
        });
        cx.update(|window, cx| {
            let modal = owner.read(cx).active_modal::<AutomationModal>(cx).unwrap();
            assert!(
                modal.read(cx).schedule.time_focus.is_focused(window),
                "the field selected while opening the workspace should keep focus"
            );
        });
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        owner.read_with(cx, |owner, cx| {
            assert!(owner.active_modal::<AutomationModal>(cx).is_none());
            assert_eq!(owner.workspace(), &active_workspace);
            assert!(owner.workspace_for_paths(&linked.paths, None, cx).is_none());
        });
    }
}
