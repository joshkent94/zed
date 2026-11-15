use super::*;
use agent_ui::SavedThreadSettings;
use anyhow::{Context as _, Result, ensure};
use db::sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection};
use gpui::{AsyncWindowContext, Global};
use jiff::{
    Timestamp,
    civil::{Time, Weekday},
    tz::TimeZone,
};
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Repeat {
    Once,
    #[default]
    Daily,
    Weekdays,
    Weekly,
}

impl Repeat {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Once => "Once",
            Self::Daily => "Daily",
            Self::Weekdays => "Weekdays",
            Self::Weekly => "Weekly",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(super) enum AutomationDestination {
    #[default]
    ExistingWorktree,
    NoProject,
    NewWorktree,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Automation {
    pub id: Uuid,
    pub title: String,
    pub project_name: String,
    #[serde(default)]
    pub destination: AutomationDestination,
    pub roots: Vec<PathBuf>,
    pub host: Option<workspace::RemoteConnectionIdentity<'static>>,
    pub paths: Vec<PathBuf>,
    pub agent: Agent,
    pub settings: SavedThreadSettings,
    pub content: Vec<acp::ContentBlock>,
    pub time: String,
    pub zone: String,
    pub repeat: Repeat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekday: Option<chrono::Weekday>,
}

impl Automation {
    fn recurrence(&self) -> String {
        if let (Repeat::Weekly, Some(weekday)) = (self.repeat, self.weekday) {
            format!("Weekly {weekday} {}", self.time)
        } else {
            format!("{} {}", self.repeat.label(), self.time)
        }
    }

    pub(super) fn next(&self, now: Timestamp, previous: Option<i64>) -> Result<Option<i64>> {
        if self.repeat == Repeat::Once && previous.is_some() {
            return Ok(None);
        }
        let zone = TimeZone::get(&self.zone)?;
        let time: Time = format!("{}:00", self.time)
            .parse()
            .context("Enter a time in HH:MM format")?;
        let mut day = now.to_zoned(zone.clone()).date();
        let weekday = match (self.repeat, self.weekday, previous) {
            (Repeat::Weekly, Some(weekday), _) => Some(Weekday::from_monday_zero_offset(
                weekday.num_days_from_monday() as i8,
            )?),
            // Older weekly schedules are anchored to the weekday of their pending run.
            (Repeat::Weekly, None, Some(slot)) => Some(
                Timestamp::from_second(slot)?
                    .to_zoned(zone.clone())
                    .weekday(),
            ),
            _ => None,
        };
        loop {
            let slot = day
                .at(time.hour(), time.minute(), 0, 0)
                .to_zoned(zone.clone())?
                .timestamp();
            let eligible = match self.repeat {
                Repeat::Weekdays => !matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday),
                Repeat::Weekly => weekday.is_none_or(|weekday| weekday == day.weekday()),
                _ => true,
            };
            if eligible && slot > now {
                return Ok(Some(slot.as_second()));
            }
            day = day.tomorrow()?;
        }
    }
}

pub(super) struct AutomationDb(ThreadSafeConnection);
impl Domain for AutomationDb {
    const NAME: &str = "SidebarAutomations";
    const MIGRATIONS: &[&str] = &[
        "CREATE TABLE automations(id TEXT PRIMARY KEY, project_key TEXT NOT NULL, configuration TEXT NOT NULL, next_run INTEGER, last_slot INTEGER, run_status TEXT) STRICT;",
        "ALTER TABLE automations ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE automations ADD COLUMN title TEXT NOT NULL DEFAULT 'Unreadable automation';
         ALTER TABLE automations ADD COLUMN project_name TEXT NOT NULL DEFAULT '';
         ALTER TABLE automations ADD COLUMN recurrence TEXT NOT NULL DEFAULT '';
         UPDATE automations SET title=coalesce(json_extract(configuration,'$.title'),title),
            project_name=coalesce(json_extract(configuration,'$.project_name'),''),
            recurrence=coalesce(json_extract(configuration,'$.repeat') || ' ' || json_extract(configuration,'$.time'),'')
            WHERE json_valid(configuration);
         CREATE INDEX automation_deadlines ON automations(next_run) WHERE next_run IS NOT NULL;",
    ];
}
db::static_connection!(AutomationDb, []);

pub(super) fn project_key(key: &ProjectGroupKey) -> Result<String> {
    Ok(serde_json::to_string(&(
        key.host().map(RemoteConnectionOptions::identity),
        key.path_list().paths(),
    ))?)
}

impl AutomationDb {
    pub(super) fn load(&self, id: &str) -> Result<(Automation, i64)> {
        let (configuration, revision, next_run) = self
            .select_row_bound::<_, (String, i64, Option<i64>)>(
                "SELECT configuration,revision,next_run FROM automations WHERE id=?",
            )?(id)?
        .context("Automation was deleted")?;
        let mut automation: Automation = serde_json::from_str(&configuration)?;
        ensure!(automation.id.to_string() == id, "Mismatched automation ID");
        if automation.repeat == Repeat::Weekly
            && automation.weekday.is_none()
            && let Some(slot) = next_run
        {
            let local = Timestamp::from_second(slot)?.to_zoned(TimeZone::get(&automation.zone)?);
            automation.weekday = Some(chrono::Weekday::try_from(
                local.weekday().to_monday_zero_offset() as u8,
            )?);
        }
        Ok((automation, revision))
    }

    pub(super) async fn save(
        &self,
        automation: Automation,
        expected_revision: Option<i64>,
    ) -> Result<i64> {
        self.write(move |conn| {
            ensure!(
                conn.persistent() || cfg!(test),
                "Automations require a persistent database"
            );
            let next = automation.next(Timestamp::now(), None)?;
            let key = serde_json::to_string(&(&automation.host, PathList::new(&automation.roots).paths()))?;
            let json = serde_json::to_string(&automation)?;
            let recurrence = automation.recurrence();
            let bindings = (
                automation.id.to_string(), key, json, next, automation.title,
                automation.project_name, recurrence,
            );
            if let Some(revision) = expected_revision {
                conn.select_row_bound::<_, i64>(
                    "UPDATE automations SET project_key=?2, configuration=?3,
                     next_run=CASE WHEN recurrence=?7 AND json_extract(configuration,'$.zone')=json_extract(?3,'$.zone')
                                   THEN next_run ELSE ?4 END,
                     title=?5, project_name=?6, recurrence=?7, revision=revision+1
                     WHERE id=?1 AND revision=?8 RETURNING revision",
                )?((bindings, revision))?.context("Automation changed or was deleted. Reopen it to edit the latest setup.")
            } else {
                conn.select_row_bound::<_, i64>(
                    "INSERT INTO automations(id,project_key,configuration,next_run,title,project_name,recurrence)
                     VALUES (?,?,?,?,?,?,?) RETURNING revision",
                )?(bindings)?.context("Saving automation returned no revision")
            }
        }).await
    }

    fn rows(&self) -> Result<Vec<AutomationRow>> {
        let mut select = self.select::<(
            String,
            String,
            String,
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
        )>(
            "SELECT id,title,project_key,project_name,recurrence,next_run,run_status,
                    CASE WHEN json_valid(configuration) THEN configuration -> '$.agent' END
             FROM automations ORDER BY rowid",
        )?;
        Ok(select()?
            .into_iter()
            .map(
                |(id, title, project_key, project, recurrence, next_run, status, agent)| {
                    AutomationRow {
                        id,
                        title,
                        agent: agent.and_then(|json| serde_json::from_str(&json).ok()),
                        project_key,
                        project,
                        recurrence,
                        next_run,
                        status,
                    }
                },
            )
            .collect())
    }

    async fn due(&self, now: Timestamp) -> Result<Vec<DueAutomation>> {
        let rows = self.select_bound::<_, (String, String, i64, i64)>(
            "SELECT id,configuration,next_run,revision FROM automations WHERE next_run <= ? ORDER BY next_run,id",
        )?(now.as_second())?;
        let mut due = Vec::new();
        for (id, configuration, slot, revision) in rows {
            let decoded = (|| {
                let automation: Automation = serde_json::from_str(&configuration)?;
                ensure!(automation.id.to_string() == id, "Mismatched automation ID");
                let next = automation.next(now, Some(slot))?;
                anyhow::Ok(DueAutomation {
                    automation,
                    slot,
                    next,
                    revision,
                })
            })();
            match decoded {
                Ok(automation) => due.push(automation),
                Err(error) => {
                    let status = format!("Cannot run saved automation: {error:#}");
                    self.write(move |conn| {
                        conn.exec_bound(
                            "UPDATE automations SET next_run=NULL,run_status=? WHERE id=? AND next_run=? AND revision=?",
                        )?((status, id, slot, revision))
                    }).await?;
                }
            }
        }
        Ok(due)
    }

    async fn claim(&self, due: &DueAutomation) -> Result<bool> {
        let bindings = (
            due.next,
            due.slot,
            due.automation.id.to_string(),
            due.slot,
            due.revision,
        );
        self.write(move |conn| {
            let mut claim = conn.select_row_bound::<_, String>(
                "UPDATE automations SET next_run=?,last_slot=?,run_status='Run started; completion unconfirmed'
                 WHERE id=? AND next_run=? AND revision=? RETURNING id",
            )?;
            Ok(claim(bindings)?.is_some())
        }).await
    }

    async fn requeue_edited_claim(&self, due: &DueAutomation) -> Result<bool> {
        let bindings = (
            due.automation.id.to_string(),
            due.revision,
            due.slot,
            due.next,
            due.automation.recurrence(),
            due.automation.zone.clone(),
        );
        self.write(move |conn| {
            let mut requeue = conn.select_row_bound::<_, String>(
                "UPDATE automations SET next_run=last_slot,last_slot=NULL,run_status=NULL
                 WHERE id=? AND revision!=? AND last_slot=? AND next_run IS ?
                   AND recurrence=? AND json_extract(configuration,'$.zone')=? RETURNING id",
            )?;
            Ok(requeue(bindings)?.is_some())
        })
        .await
    }
}

struct DueAutomation {
    automation: Automation,
    slot: i64,
    next: Option<i64>,
    revision: i64,
}

#[derive(PartialEq)]
pub(super) struct AutomationRow {
    pub agent: Option<Agent>,
    pub id: String,
    pub title: String,
    pub project_key: String,
    pub project: String,
    pub recurrence: String,
    pub next_run: Option<i64>,
    pub status: Option<String>,
}
#[derive(Default)]
pub(super) struct Automations {
    pub rows: Vec<AutomationRow>,
    scanning: bool,
    refresh_generation: usize,
}
impl Global for Automations {}

pub fn init(cx: &mut App) {
    cx.set_global(Automations::default());
    cx.set_global(workspace::ProjectGroupMutation(update_group));
}

pub fn start_scheduler(cx: &mut App) {
    cx.on_system_wake(scan).detach();
    cx.spawn(async |cx| {
        loop {
            cx.update(scan);
            cx.background_executor()
                .timer(Duration::from_millis(
                    60000 - Timestamp::now().as_millisecond().rem_euclid(60000) as u64,
                ))
                .await;
        }
    })
    .detach();
}

pub(super) fn refresh(cx: &mut App) -> Task<Result<()>> {
    let db = AutomationDb::global(cx);
    let store = cx.default_global::<Automations>();
    store.refresh_generation += 1;
    let generation = store.refresh_generation;
    let rows = cx.background_spawn(async move { db.rows() });
    cx.spawn(async move |cx| {
        let rows = rows.await?;
        cx.update(|cx| {
            let store = cx.global::<Automations>();
            if store.refresh_generation == generation && store.rows != rows {
                cx.global_mut::<Automations>().rows = rows;
            }
        });
        Ok(())
    })
}

fn update_group(old: &ProjectGroupKey, new: Option<&ProjectGroupKey>, cx: &mut App) {
    if old.path_list().is_empty() {
        return;
    }
    let old = old.clone();
    let new = new.cloned();
    let db = AutomationDb::global(cx);
    let write = db.write(move |conn| {
        let old_key = project_key(&old)?;
        if let Some(new) = new {
            let new_key = project_key(&new)?;
            let roots = serde_json::to_string(&new.path_list().ordered_paths().collect::<Vec<_>>())?;
            let host = new.host().map(RemoteConnectionOptions::identity);
            let host_changed = old.host().map(RemoteConnectionOptions::identity) != host;
            let host = serde_json::to_string(&host)?;
            conn.exec_bound(
                "UPDATE automations SET project_key=?,revision=revision+?,configuration=CASE WHEN json_valid(configuration)
                 THEN json_set(configuration,'$.roots',json(?),'$.host',json(?)) ELSE configuration END
                 WHERE project_key=?",
            )?((new_key, i64::from(host_changed), roots, host, old_key))
        } else {
            conn.exec_bound("DELETE FROM automations WHERE project_key=?")?(old_key)
        }
    });
    cx.spawn(async move |cx| {
        write.await?;
        cx.update(refresh).await
    })
    .detach_and_log_err(cx);
}

fn agent_enabled(cx: &App) -> bool {
    !project::DisableAiSettings::get_global(cx).disable_ai && AgentSettings::get_global(cx).enabled
}

pub(super) fn scan(cx: &mut App) {
    if !agent_enabled(cx) || cx.global::<Automations>().scanning {
        return;
    }
    let db = AutomationDb::global(cx);
    cx.global_mut::<Automations>().scanning = true;
    cx.spawn(async move |cx| {
        let result: Result<()> = async {
            let now = Timestamp::now();
            let rows = cx
                .background_spawn({
                    let db = db.clone();
                    async move { db.due(now).await }
                })
                .await?;
            for due in rows {
                if !cx.update(|cx| agent_enabled(cx)) {
                    break;
                }
                claim_and_dispatch(&db, due, cx).await?;
            }
            cx.update(refresh).await
        }
        .await;
        cx.update(|cx| cx.global_mut::<Automations>().scanning = false);
        result
    })
    .detach_and_log_err(cx);
}

async fn claim_and_dispatch(
    db: &AutomationDb,
    due: DueAutomation,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    if !db.claim(&due).await? {
        return Ok(());
    }
    let automation = &due.automation;
    let target = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find(|window| {
                window.read(cx).is_ok_and(|owner| {
                    owner.workspaces().any(|workspace| {
                        workspace_path_list(workspace, cx) == PathList::new(&automation.paths)
                            && workspace
                                .read(cx)
                                .project()
                                .read(cx)
                                .remote_connection_options(cx)
                                .map(RemoteConnectionOptions::identity)
                                == automation.host
                    })
                })
            })
            .or_else(|| Sidebar::most_recent_workspace_window(cx))
    });
    let target = match target {
        Some(target) => Ok(target),
        None => cx
            .update(|cx| {
                Workspace::new_local(
                    Vec::new(),
                    workspace::AppState::global(cx),
                    None,
                    None,
                    None,
                    OpenMode::Add,
                    cx,
                )
            })
            .await
            .map(|opened| opened.window),
    };
    let db = db.clone();
    let run_task =
        cx.spawn(async move |cx| {
            let start = async {
                let (owner, mut window_cx) =
                    target?.update(cx, |_, window, cx| (cx.entity(), window.to_async(cx)))?;
                run(
                    &due.automation,
                    due.revision,
                    &owner,
                    &mut None,
                    &mut window_cx,
                )
                .await
            }
            .await;
            let result = match start {
                Ok((_, _, submission)) => submission.await,
                Err(error) => {
                    // An edit can invalidate a claim before we hand off the prompt.
                    if db.requeue_edited_claim(&due).await? {
                        return cx.update(refresh).await;
                    }
                    Err(error)
                }
            };
            let status = result.err().map(|err| format!("Run failed: {err:#}"));
            db.write(move |conn| {
                conn.exec_bound("UPDATE automations SET run_status=? WHERE id=? AND last_slot=?")?(
                    (status, due.automation.id.to_string(), due.slot),
                )
            })
            .await?;
            cx.update(refresh).await
        });
    cx.update(|cx| run_task.detach_and_log_err(cx));
    Ok(())
}

#[derive(Default)]
pub(super) struct RunCheckout {
    creation: git_ui_core::worktree_service::AutomationWorktree,
    opened: Option<OpenedCheckout>,
}

struct OpenedCheckout {
    workspace: Entity<Workspace>,
    paths: PathList,
    remapping: Vec<(PathBuf, PathBuf)>,
}

pub(super) async fn run(
    automation: &Automation,
    revision: i64,
    owner: &Entity<MultiWorkspace>,
    checkout: &mut Option<RunCheckout>,
    cx: &mut AsyncWindowContext,
) -> Result<(Entity<Workspace>, ThreadId, Task<Result<()>>)> {
    // Read after queued group migrations, since a claim can outlive its original group key.
    let db = cx.update(|_, cx| AutomationDb::global(cx))?;
    let id = automation.id.to_string();
    let saved_roots = db
        .write(move |conn| {
            conn.select_row_bound::<_, String>(
                "SELECT json_extract(project_key,'$[1]') FROM automations WHERE id=? AND revision=?",
            )?((id, revision))
        })
        .await?
        .context("Automation changed or was deleted while starting")?;
    let saved_roots = PathList::new(&serde_json::from_str::<Vec<PathBuf>>(&saved_roots)?);
    let paths = match automation.destination {
        AutomationDestination::NewWorktree => saved_roots.clone(),
        _ => PathList::new(&automation.paths),
    };
    let folderless = automation.destination == AutomationDestination::NoProject;
    ensure!(
        if folderless {
            saved_roots.is_empty() && paths.is_empty() && automation.host.is_none()
        } else {
            !paths.is_empty() && !saved_roots.is_empty()
        },
        "Invalid automation destination"
    );
    ensure!(
        automation.host.is_some()
            || super::thread_form::local_folders_exist(owner, &paths, cx).await,
        "The scheduled worktree no longer exists"
    );
    let workspace = owner
        .update_in(cx, |owner, window, cx| {
            ensure!(agent_enabled(cx), "AI is disabled");
            let host = if folderless {
                None
            } else {
                owner
                    .project_group_keys(cx)
                    .into_iter()
                    .find(|key| {
                        key.host().map(RemoteConnectionOptions::identity) == automation.host
                            && key.path_list() == &saved_roots
                    })
                    .context("The automation project is unavailable")?
                    .host()
                    .cloned()
            };

            Ok::<_, anyhow::Error>(owner.find_or_create_workspace(
                paths.clone(),
                host,
                None,
                |options, _, cx| remote_connection::connect_reusing_pool(options, cx),
                None,
                OpenMode::Add,
                None,
                window,
                cx,
            ))
        })??
        .await?;
    let check_worktree = |workspace: &Workspace, paths: &PathList, cx: &App| -> Result<()> {
        let project = workspace.project().read(cx);
        ensure!(agent_enabled(cx), "AI is disabled");
        ensure!(
            project
                .remote_connection_options(cx)
                .map(RemoteConnectionOptions::identity)
                == automation.host
                && PathList::new(&workspace.root_paths(cx)) == *paths
                && !project.is_disconnected(cx),
            "Scheduled worktree changed or disconnected"
        );
        ensure!(
            !project::trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(
                &project.worktree_store(),
                cx
            ),
            "Trust this worktree before running an automation"
        );
        let saved_revision = db
            .select_row_bound::<_, i64>("SELECT revision FROM automations WHERE id=?")?(
            automation.id.to_string(),
        )?;
        ensure!(
            saved_revision == Some(revision),
            "Automation changed or was deleted while starting"
        );
        Ok(())
    };
    workspace.read_with(cx, |base, cx| check_worktree(base, &paths, cx))?;
    super::thread_form::ensure_worktree_exists(&workspace, &paths, cx).await?;
    let base = workspace.clone();
    let base_paths = paths.clone();
    let mut content = automation.content.clone();
    let (workspace, paths) = if automation.destination == AutomationDestination::NewWorktree {
        let checkout = checkout.get_or_insert_with(RunCheckout::default);
        if checkout.opened.is_none() {
            let branch_target = Sidebar::default_worktree_branch_target(&workspace, cx).await;
            let (sender, receiver) = async_channel::bounded(1);
            let observation = cx.update(|_, cx| {
                cx.subscribe(&workspace, move |_, event, _| {
                    if matches!(event, workspace::Event::WorktreeCreationChanged) {
                        sender.try_send(()).ok();
                    }
                })
            })?;
            let task = loop {
                let task = workspace.update_in(cx, |base, window, cx| {
                    check_worktree(base, &paths, cx)?;
                    anyhow::Ok(base.active_worktree_creation().label.is_none().then(|| {
                        checkout
                            .creation
                            .open(base, branch_target.clone(), window, cx)
                    }))
                })??;
                if let Some(task) = task {
                    break task;
                }
                receiver.recv().await?;
            };
            drop(observation);
            let created = task.await?;
            checkout.opened = Some(OpenedCheckout {
                paths: cx.update(|_, cx| workspace_path_list(&created.workspace, cx))?,
                workspace: created.workspace,
                remapping: created.path_remapping,
            });
        }
        let created = checkout
            .opened
            .as_ref()
            .context("Missing automation checkout")?;
        super::thread_form::ensure_worktree_exists(&created.workspace, &created.paths, cx).await?;
        let style = created
            .workspace
            .read_with(cx, |ws, cx| ws.project().read(cx).path_style(cx));
        content = agent_ui::remap_mention_paths(content, style, |path| {
            git_ui_core::worktree_service::remap_worktree_path(path, &created.remapping)
        });
        (created.workspace.clone(), created.paths.clone())
    } else {
        (workspace, paths)
    };
    if let Some(task) = workspace.update(cx, |workspace, _| workspace.take_panels_task()) {
        task.await?;
    }
    let loaded = cx.update(|_, cx| ThreadMetadataStore::global(cx).read(cx).reload_task())?;
    loaded.await;
    let panel = Sidebar::ensure_agent_panel(&workspace.downgrade(), cx).await?;
    let view = panel.update_in(cx, |panel, window, cx| {
        check_worktree(workspace.read(cx), &paths, cx)?;
        panel.prepare_thread(
            automation.agent.clone(),
            paths.clone(),
            automation.settings.clone().into(),
            agent_ui::AgentThreadSource::Sidebar,
            window,
            cx,
        )
    })??;
    let (sender, receiver) = async_channel::bounded(1);
    let observation = cx.update(|_, cx| {
        cx.observe(&view, move |_, _| {
            sender.try_send(()).ok();
        })
    })?;
    let mut timeout = cx.background_executor().timer(Duration::from_secs(120));
    loop {
        if view.read_with(cx, |view, cx| {
            view.message_editor(cx).is_some()
                || view.failed_to_start()
                || view.needs_authentication()
        }) {
            break;
        }
        match futures::future::select(Box::pin(receiver.recv()), &mut timeout).await {
            futures::future::Either::Left((received, _)) => received?,
            futures::future::Either::Right(_) => anyhow::bail!("Timed out starting the agent"),
        }
    }
    drop(observation);
    let (id, submission) = panel.update_in(cx, |panel, window, cx| {
        check_worktree(workspace.read(cx), &paths, cx)?;
        if automation.destination == AutomationDestination::NewWorktree {
            check_worktree(base.read(cx), &base_paths, cx)?;
        }
        panel.submit_automation(view, automation.title.clone().into(), content, window, cx)
    })??;
    Ok((workspace, id, submission))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daily() -> Automation {
        Automation {
            id: Uuid::new_v4(),
            title: "Review".into(),
            project_name: "Project".into(),
            destination: AutomationDestination::ExistingWorktree,
            roots: vec!["/project".into()],
            host: None,
            paths: vec!["/project".into()],
            agent: Agent::Stub,
            settings: Default::default(),
            content: vec![acp::ContentBlock::Text(acp::TextContent::new(
                "Review changes",
            ))],
            time: "09:00".into(),
            zone: "Europe/London".into(),
            repeat: Repeat::Daily,
            weekday: None,
        }
    }

    #[test]
    fn next_slot_after_dst_and_missed_days() {
        let mut automation = daily();
        let now: Timestamp = "2026-03-29T07:59:00Z".parse().unwrap();
        let expected: Timestamp = "2026-03-29T08:00:00Z".parse().unwrap();
        let friday: Timestamp = "2026-03-20T09:00:00Z".parse().unwrap();
        assert_eq!(
            automation.next(now, Some(friday.as_second())).unwrap(),
            Some(expected.as_second())
        );
        automation.repeat = Repeat::Weekdays;
        let monday: Timestamp = "2026-03-30T08:00:00Z".parse().unwrap();
        assert_eq!(
            automation.next(now, Some(friday.as_second())).unwrap(),
            Some(monday.as_second())
        );
        automation.repeat = Repeat::Weekly;
        let next_friday: Timestamp = "2026-04-03T08:00:00Z".parse().unwrap();
        assert_eq!(
            automation.next(now, Some(friday.as_second())).unwrap(),
            Some(next_friday.as_second())
        );
        automation.weekday = Some(chrono::Weekday::Mon);
        assert_eq!(
            automation.next(now, None).unwrap(),
            Some(monday.as_second())
        );
        assert_eq!(
            automation.next(now, Some(friday.as_second())).unwrap(),
            Some(monday.as_second())
        );
        automation.repeat = Repeat::Once;
        assert_eq!(
            automation.next(now, Some(friday.as_second())).unwrap(),
            None
        );
    }

    #[test]
    fn legacy_automation_targets_its_existing_checkout() {
        let original = daily();
        let mut json = serde_json::to_value(&original).unwrap();
        json.as_object_mut().unwrap().remove("destination");
        assert!(serde_json::from_value::<Automation>(json).unwrap() == original);
    }

    #[gpui::test]
    async fn editing_the_weekly_day_updates_the_next_run() {
        let db = AutomationDb::open_test_db("edit-weekly-automation").await;
        let mut automation = daily();
        automation.repeat = Repeat::Weekly;
        automation.weekday = Some(chrono::Weekday::Fri);
        let revision = db.save(automation.clone(), None).await.unwrap();
        let zone = TimeZone::get(&automation.zone).unwrap();
        let deadline = |expected_day| {
            let slot = db.rows().unwrap().remove(0).next_run.unwrap();
            let local = Timestamp::from_second(slot).unwrap().to_zoned(zone.clone());
            assert_eq!(local.weekday(), expected_day);
            assert_eq!(local.time(), Time::constant(9, 0, 0, 0));
            slot
        };
        let friday = deadline(Weekday::Friday);
        let due = db
            .due(Timestamp::from_second(friday).unwrap())
            .await
            .unwrap()
            .remove(0);
        assert!(db.claim(&due).await.unwrap());
        assert!(deadline(Weekday::Friday) > friday);

        automation.weekday = Some(chrono::Weekday::Sun);
        db.save(automation, Some(revision)).await.unwrap();
        assert!(!db.requeue_edited_claim(&due).await.unwrap());
        deadline(Weekday::Sunday);
    }

    #[gpui::test]
    async fn scheduled_automation_creates_distinct_remote_checkouts(
        cx: &mut gpui::TestAppContext,
        server_cx: &mut gpui::TestAppContext,
    ) {
        use crate::sidebar_tests::{init_test_project_with_agent_panel, setup_sidebar};
        use fs::Fs as _;
        use futures::StreamExt as _;
        let local = init_test_project_with_agent_panel("/project", cx).await;
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            remote_server::HeadlessProject::init(cx);
        });
        let fs = fs::FakeFs::new(server_cx.executor());
        fs.insert_tree("/project", serde_json::json!({".git": {}, "src": {}}))
            .await;
        let (host, _, _) = remote::RemoteClient::fake_server(cx, server_cx);
        let _sessions = remote::MockConnection::serve_sessions(&host, cx, server_cx, {
            let fs = fs.clone();
            let mut servers = Vec::new();
            move |session, cx| {
                servers.push(cx.new(|cx| {
                    remote_server::HeadlessProject::new(
                        remote_server::HeadlessAppState {
                            managed_resources:
                                remote_server::HeadlessProject::create_managed_resources(
                                    session.clone(),
                                    cx,
                                ),
                            session,
                            fs: fs.clone(),
                            http_client: Arc::new(http_client::BlockedHttpClient),
                            languages: Arc::new(language::LanguageRegistry::new(
                                cx.background_executor().clone(),
                            )),
                            extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                            startup_time: std::time::Instant::now(),
                        },
                        false,
                        cx,
                    )
                }));
            }
        });
        let db = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
            AutomationDb::global(cx)
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(local, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let original = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let base_paths = PathList::new(&["/project"]);
        owner.update(cx, |owner, cx| {
            owner.test_add_project_group(
                workspace::ProjectGroup {
                    key: ProjectGroupKey::new(Some(host.clone()), base_paths.clone()),
                    workspaces: vec![],
                    expanded: false,
                },
                cx,
            );
        });
        let mut automation = daily();
        automation.destination = AutomationDestination::NewWorktree;
        automation.host = Some(host.identity().into_owned());
        automation
            .content
            .push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                "src",
                "file:///project/src/",
            )));
        db.save(automation.clone(), None).await.unwrap();
        let focus = sidebar.read_with(cx, |sidebar, cx| sidebar.filter_editor.focus_handle(cx));
        for slot in 1..=2_i64 {
            if slot == 2 {
                // Fire both schedules against the base workspace opened by the first run.
                automation.id = Uuid::new_v4();
                db.save(automation.clone(), None).await.unwrap();
            }
            db.write(move |conn| conn.exec_bound("UPDATE automations SET next_run=?")?(slot))
                .await
                .unwrap();
            cx.update(|window, cx| {
                focus.focus(window, cx);
                scan(cx);
            });
            cx.run_until_parked();
            for row in db.rows().unwrap() {
                assert!(row.status.is_none(), "{:?}", row.status);
                assert!(row.next_run.unwrap() > slot);
            }
            cx.update(|window, _| assert!(focus.is_focused(window)));
        }
        let checkouts = owner.read_with(cx, |owner, cx| {
            assert_eq!(owner.workspace(), &original);
            let mut paths = Vec::new();
            for entry in ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .filter(|entry| entry.title_override.as_deref() == Some("Review"))
            {
                let checkout = owner
                    .workspace_for_paths(entry.folder_paths(), Some(&host), cx)
                    .unwrap();
                let panel = checkout.read(cx).panel::<AgentPanel>(cx).unwrap();
                let view = &panel.read(cx).retained_threads()[&entry.thread_id];
                let thread_view = view.read(cx).root_thread_view().unwrap();
                let thread = thread_view.read(cx).thread.read(cx);
                let message = thread
                    .entries()
                    .iter()
                    .find_map(|entry| entry.user_message())
                    .unwrap();
                let root = &checkout.read(cx).root_paths(cx)[0];
                let expected = format!("file://{}/src", root.display());
                assert!(message.content.source_blocks().iter().any(|block| matches!(
                    block, acp::ContentBlock::ResourceLink(link) if link.uri.trim_end_matches('/') == expected
                )), "{:?}", message.content.source_blocks());
                paths.push(root.clone());
            }
            assert_eq!(paths.len(), 3);
            assert_eq!(paths.iter().collect::<HashSet<_>>().len(), 3);
            paths
        });
        for checkout in &checkouts {
            assert!(fs.metadata(&checkout.join(".git")).await.unwrap().is_some());
        }
        let client = owner.read_with(cx, |owner, cx| {
            owner
                .workspace_for_paths(&base_paths, Some(&host), cx)
                .unwrap()
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .unwrap()
        });
        client.update(cx, |client, cx| client.force_server_not_running(cx));
        db.write(|conn| conn.exec("UPDATE automations SET next_run=3")?())
            .await
            .unwrap();
        cx.update(|_, cx| scan(cx));
        cx.run_until_parked();
        assert!(
            db.rows().unwrap()[0]
                .status
                .as_deref()
                .unwrap()
                .starts_with("Run failed")
        );
        assert_eq!(
            fs.read_dir(Path::new("/worktrees/project"))
                .await
                .unwrap()
                .count()
                .await,
            checkouts.len()
        );
    }

    #[gpui::test]
    async fn automation_new_worktree_retry_checks_trust_and_reuses_checkout(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::sidebar_tests::{init_delete_worktree_test, setup_sidebar};
        use fs::Fs as _;
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
        let (fs, base) = init_delete_worktree_test(false, cx).await;
        let db = cx.update(|cx| {
            trusted_worktrees::init(Default::default(), cx);
            AutomationDb::global(cx)
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(base.clone(), window, cx));
        setup_sidebar(&owner, cx);
        let mut automation = daily();
        automation.destination = AutomationDestination::NewWorktree;
        let revision = db.save(automation.clone(), None).await.unwrap();
        let repo = fs.open_repo(Path::new("/project/.git"), None).unwrap();
        let before = repo.worktrees().await.unwrap().len();
        let mut window_cx = cx.update(|window, cx| window.to_async(cx));
        let mut checkout = None;
        let set_trust = |project: &Entity<project::Project>, trusted, cx: &mut App| {
            let store = project.read(cx).worktree_store();
            let paths = project
                .read(cx)
                .worktrees(cx)
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect();
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |state, cx| {
                    if trusted {
                        state.trust(&store, paths, cx)
                    } else {
                        state.restrict(store.downgrade(), paths, cx)
                    }
                });
        };
        cx.update(|_, cx| set_trust(&base, false, cx));
        let error = run(&automation, revision, &owner, &mut checkout, &mut window_cx)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("Trust this worktree"));
        assert_eq!(repo.worktrees().await.unwrap().len(), before);
        cx.update(|_, cx| set_trust(&base, true, cx));
        let during_start = cx.update(|_, cx| {
            cx.observe_new(move |thread: &mut acp_thread::AcpThread, _, cx| {
                set_trust(thread.project(), false, cx);
            })
        });
        let error = run(&automation, revision, &owner, &mut checkout, &mut window_cx)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("Trust this worktree"), "{error}");
        assert_eq!(repo.worktrees().await.unwrap().len(), before + 1);
        drop(during_start);
        let created = &checkout
            .as_ref()
            .unwrap()
            .opened
            .as_ref()
            .unwrap()
            .workspace;
        cx.update(|_, cx| set_trust(&created.read(cx).project().clone(), true, cx));
        let (_, _, submission) = run(&automation, revision, &owner, &mut checkout, &mut window_cx)
            .await
            .unwrap();
        submission.await.unwrap();
        assert_eq!(repo.worktrees().await.unwrap().len(), before + 1);
    }

    #[gpui::test]
    async fn overdue_automation_opens_closed_target_without_changing_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::sidebar_tests::{init_delete_worktree_test, setup_sidebar};
        let (fs, main_project) = init_delete_worktree_test(false, cx).await;
        fs.insert_tree("/other", serde_json::json!({"src":{}}))
            .await;
        let other_project = project::Project::test(fs, [Path::new("/other")], cx).await;
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project, window, cx));
        let sidebar = setup_sidebar(&owner, cx);
        let original = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let other = owner.update_in(cx, |owner, window, cx| {
            owner.test_add_workspace(other_project, window, cx)
        });
        cx.run_until_parked();
        owner
            .update_in(cx, |owner, window, cx| {
                owner.activate(original.clone(), None, window, cx);
                owner.remove([other], RemovalIntent::KeepProject, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let mut automation = daily();
        automation.paths = vec!["/other".into()];
        automation.roots = automation.paths.clone();
        let db = cx.update(|_, cx| AutomationDb::global(cx));
        db.save(automation.clone(), None).await.unwrap();
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();
        let focus = sidebar.read_with(cx, |sidebar, cx| sidebar.filter_editor.focus_handle(cx));
        cx.update(|window, cx| {
            focus.focus(window, cx);
            scan(cx);
            scan(cx);
        });
        cx.run_until_parked();
        let rows = db.rows().unwrap();
        assert!(rows[0].status.is_none(), "{:?}", rows[0].status);
        assert!(rows[0].next_run.unwrap() > 1);
        let key = owner.read_with(cx, |owner, cx| {
            assert_eq!(owner.workspace(), &original);
            let target = owner
                .workspace_for_paths(&PathList::new(&automation.paths), None, cx)
                .unwrap();
            assert_eq!(
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entries()
                    .filter(|entry| entry.title_override.as_deref() == Some("Review")
                        && entry.folder_paths() == &PathList::new(&automation.paths))
                    .count(),
                1
            );
            target.read(cx).project_group_key(cx)
        });
        cx.update(|window, _| assert!(focus.is_focused(window)));
        owner
            .update_in(cx, |owner, window, cx| {
                owner.remove_project_group(&key, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(db.rows().unwrap().is_empty());
    }

    #[gpui::test]
    async fn automation_rekey_preserves_the_selected_checkout(cx: &mut gpui::TestAppContext) {
        use super::super::sidebar_tests::{
            DELETED_WORKTREE_PATH, init_delete_worktree_test, setup_sidebar,
        };
        let (_, project) = init_delete_worktree_test(false, cx).await;
        let db = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
            AutomationDb::global(cx)
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let mut automation = daily();
        automation.paths = vec![DELETED_WORKTREE_PATH.into()];
        automation.roots = automation.paths.clone();
        automation.repeat = Repeat::Once;
        db.save(automation.clone(), None).await.unwrap();
        let slot = db.rows().unwrap().pop().unwrap().next_run.unwrap();
        let due = db
            .due(Timestamp::from_second(slot).unwrap())
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(db.claim(&due).await.unwrap());
        let old = ProjectGroupKey::new(None, PathList::new(&automation.paths));
        let new = ProjectGroupKey::new(None, PathList::new(&[Path::new("/project")]));
        cx.update(|_, cx| update_group(&old, Some(&new), cx));
        let mut window_cx = cx.update(|window, cx| window.to_async(cx));
        let (workspace, id, submission) = run(
            &due.automation,
            due.revision,
            &owner,
            &mut None,
            &mut window_cx,
        )
        .await
        .unwrap();
        submission.await.unwrap();
        cx.update(|_, cx| {
            assert_eq!(
                workspace_path_list(&workspace, cx),
                PathList::new(&automation.paths)
            );
            assert!(ThreadMetadataStore::global(cx).read(cx).entry(id).is_some());
        });
        assert!(db.rows().unwrap()[0].next_run.is_none());
    }

    #[gpui::test]
    async fn unreadable_automations_leave_other_due_rows_runnable() {
        let db = AutomationDb::open_test_db("unreadable-automations").await;
        let healthy = daily();
        db.save(healthy.clone(), None).await.unwrap();
        let invalid = Uuid::new_v4().to_string();
        let mut unknown = serde_json::to_value(daily()).unwrap();
        unknown["agent"] = serde_json::json!("unknown_agent");
        db.write(move |conn| {
            let mut insert = conn.exec_bound("INSERT INTO automations(id,project_key,configuration,next_run) VALUES(?, '', ?, 1)")?;
            insert((invalid, "{".to_owned()))?;
            insert((unknown["id"].as_str().unwrap().to_owned(), unknown.to_string()))?;
            conn.exec("UPDATE automations SET next_run=1")?()
        }).await.unwrap();
        let now = Timestamp::now();
        let due = db.due(now).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].automation.id, healthy.id);
        assert!(db.claim(&due[0]).await.unwrap());
        let rows = db.rows().unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.next_run.is_none()
                    && row
                        .status
                        .as_deref()
                        .unwrap()
                        .starts_with("Cannot run saved automation"))
                .count(),
            2
        );
    }

    #[gpui::test]
    async fn disabled_automation_waits_and_reports_agent_rejection(cx: &mut gpui::TestAppContext) {
        use super::super::sidebar_tests::{
            add_agent_panel, init_test_project_with_agent_panel, setup_sidebar,
        };
        use gpui::UpdateGlobal as _;
        let project = init_test_project_with_agent_panel("/project", cx).await;
        let db = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
            AutomationDb::global(cx)
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let workspace = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let panel = add_agent_panel(&workspace, cx);
        let connection = acp_thread::StubAgentConnection::new();
        let reject = connection.defer_next_prompt_response();
        panel
            .read_with(cx, |panel, _| panel.connection_store().clone())
            .update(cx, |store, cx| {
                store.restart_connection(
                    Agent::Stub,
                    std::rc::Rc::new(agent_ui::test_support::StubAgentServer::new(connection)),
                    cx,
                );
            });
        let mut automation = daily();
        automation.repeat = Repeat::Once;
        let revision = db.save(automation.clone(), None).await.unwrap();
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();
        for settings in [
            r#"{"disable_ai":true}"#,
            r#"{"agent":{"enabled":false}}"#,
            "{}",
        ] {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.set_user_settings(settings, cx).unwrap()
                });
                scan(cx);
            });
            cx.run_until_parked();
            let row = db.rows().unwrap().pop().unwrap();
            if settings != "{}" {
                assert_eq!(row.next_run, Some(1));
                assert!(row.status.is_none());
            } else {
                assert!(row.next_run.is_none());
                assert!(row.status.as_deref().unwrap().contains("unconfirmed"));
            }
        }
        automation.title = "Edited after submission".into();
        db.save(automation, Some(revision)).await.unwrap();
        reject
            .send(Err(anyhow::anyhow!("rejected by test agent")))
            .unwrap();
        cx.run_until_parked();
        let row = db.rows().unwrap().pop().unwrap();
        assert!(row.next_run.is_none());
        assert!(
            row.status
                .as_deref()
                .unwrap()
                .contains("rejected by test agent")
        );
    }

    #[gpui::test]
    async fn editing_a_claimed_one_shot_keeps_its_occurrence(cx: &mut gpui::TestAppContext) {
        use crate::sidebar_tests::{init_delete_worktree_test, setup_sidebar};
        let (_, project) = init_delete_worktree_test(false, cx).await;
        let db = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
            AutomationDb::global(cx)
        });
        let (owner, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        setup_sidebar(&owner, cx);
        let base = owner.read_with(cx, |owner, _| owner.workspace().clone());
        let busy = |busy: bool, cx: &mut gpui::VisualTestContext| {
            base.update(cx, |workspace, cx| {
                workspace.set_active_worktree_creation(
                    busy.then(|| "Other worktree".into()),
                    false,
                    cx,
                );
            });
        };
        let mut automation = daily();
        automation.repeat = Repeat::Once;
        automation.destination = AutomationDestination::NewWorktree;
        let revision = db.save(automation.clone(), None).await.unwrap();
        db.write(|conn| conn.exec("UPDATE automations SET next_run=1")?())
            .await
            .unwrap();

        busy(true, cx);
        cx.update(|_, cx| scan(cx));
        cx.run_until_parked();
        let row = db.rows().unwrap().pop().unwrap();
        assert!(row.next_run.is_none());
        assert!(row.status.unwrap().contains("unconfirmed"));

        automation.title = "Edited review".into();
        db.save(automation, Some(revision)).await.unwrap();
        busy(false, cx);
        cx.run_until_parked();
        let row = db.rows().unwrap().pop().unwrap();
        assert_eq!(row.next_run, Some(1));
        assert!(row.status.is_none());

        cx.update(|_, cx| scan(cx));
        cx.run_until_parked();
        let row = db.rows().unwrap().pop().unwrap();
        assert!(row.next_run.is_none());
        assert!(row.status.is_none(), "{:?}", row.status);
        cx.update(|_, cx| {
            let titles: Vec<_> = ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .filter_map(|entry| entry.title_override.as_deref())
                .collect();
            assert_eq!(titles, ["Edited review"]);
        });
    }

    #[gpui::test]
    async fn editing_a_completed_automation_preserves_its_schedule_and_rejects_stale_edits() {
        let db = AutomationDb::open_test_db("edit-completed-automation").await;
        let mut automation = daily();
        automation.repeat = Repeat::Once;
        let revision = db.save(automation.clone(), None).await.unwrap();
        let slot = db.rows().unwrap().pop().unwrap().next_run.unwrap();
        let due = db
            .due(Timestamp::from_second(slot).unwrap())
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(db.claim(&due).await.unwrap());
        db.write(|conn| conn.exec("UPDATE automations SET run_status=NULL")?())
            .await
            .unwrap();
        automation.title = "New title".into();
        automation.agent = Agent::Custom { id: "codex".into() };
        let edited_revision = db.save(automation.clone(), Some(revision)).await.unwrap();
        assert_eq!(
            db.rows().unwrap()[0].agent.as_ref(),
            Some(&automation.agent)
        );
        assert!(db.rows().unwrap()[0].next_run.is_none());
        assert!(db.save(automation.clone(), Some(revision)).await.is_err());
        automation.repeat = Repeat::Daily;
        db.save(automation.clone(), Some(edited_revision))
            .await
            .unwrap();
        assert!(db.rows().unwrap()[0].next_run.is_some());
        db.write(|conn| conn.exec("DELETE FROM automations")?())
            .await
            .unwrap();
        assert!(
            db.save(automation, Some(edited_revision + 1))
                .await
                .is_err()
        );
        assert!(db.rows().unwrap().is_empty());
    }

    #[gpui::test]
    async fn automation_occurrence_is_claimed_only_once(cx: &mut gpui::TestAppContext) {
        let db = AutomationDb::open_test_db("automation-claims").await;
        let automation = daily();
        db.save(automation.clone(), None).await.unwrap();
        let row = db.rows().unwrap().pop().unwrap();
        let due = row.next_run.unwrap();
        let now = Timestamp::from_second(due).unwrap();
        let due_occurrence = db.due(now).await.unwrap().pop().unwrap();
        let (first, second) = futures::join!(db.claim(&due_occurrence), db.claim(&due_occurrence));
        assert_ne!(first.unwrap(), second.unwrap());
        claim_and_dispatch(&db, due_occurrence, &mut cx.to_async())
            .await
            .unwrap();
        cx.update(|cx| assert!(cx.windows().is_empty()));
        let row = db.rows().unwrap().pop().unwrap();
        assert!(row.next_run.unwrap() > due);
        assert!(row.status.is_some());
    }
}
