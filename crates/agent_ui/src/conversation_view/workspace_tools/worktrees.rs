use std::path::PathBuf;

use acp_thread::ListZedWorktrees;
use git::repository::Worktree;
use gpui::AppContext;
use project::{
    git_store::{list_project_worktrees, list_remote_project_worktrees},
    worktree_store::WorktreePaths,
};
use util::paths::PathStyle;

use super::*;
use crate::{
    terminal_thread_metadata_store::TerminalThreadMetadataStore,
    thread_metadata_store::{ThreadMetadataStore, ThreadMetadataStoreEvent},
    thread_worktree_archive as archive,
};

pub(super) fn idle_children(thread: &acp_thread::AcpThread, cx: &App) -> bool {
    thread.subagents().all(|child| {
        let child = child.read(cx);
        threads::activity(Some(child)) == "idle" && idle_children(child, cx)
    })
}

fn ensure_inactive(path: &Path, target: &Entity<Workspace>, cx: &App) -> Result<()> {
    if let Some(terminal) = target.read(cx).project().read(cx).busy_terminal(cx) {
        anyhow::bail!(
            "Worktree has a busy terminal: {}",
            terminal.read(cx).title(true)
        );
    }
    let workspaces = archive::all_open_workspaces(cx);
    ensure!(
        !workspaces.iter().any(|workspace| workspace != target
            && workspace
                .read(cx)
                .root_paths(cx)
                .iter()
                .any(|root| root.starts_with(path))),
        "Worktree is open in another workspace"
    );
    if let Some(panel) = target.read(cx).panel::<AgentPanel>(cx) {
        for view in panel.read(cx).conversation_views() {
            let view = view.read(cx);
            if let Some(thread) = view.root_thread_view() {
                let thread = thread.read(cx);
                ensure!(
                    thread.can_receive_workspace_message(cx)
                        && idle_children(thread.thread.read(cx), cx)
                        && view
                            .as_native_thread(cx)
                            .is_none_or(|native| !native.read(cx).has_running_subagents()),
                    "Worktree has a busy agent or queued messages"
                );
            } else {
                ensure!(
                    !view.is_loading() && !view.has_load_error(),
                    "Worktree has an unavailable agent"
                );
            }
        }
    }
    let store = ThreadMetadataStore::global(cx).read(cx);
    ensure!(store.is_loaded(), "Thread metadata is unavailable");
    for entry in store.entries().filter(|entry| {
        !entry.archived
            && entry.matches_remote_connection(None)
            && entry.references_folder_path(path)
    }) {
        ensure!(
            !crate::coordinators::is_coordinator(entry.thread_id, cx),
            "Archive the coordinator before deleting its checkout"
        );
        ensure!(
            !crate::draft_prompt_store::draft_has_user_content(entry.thread_id, &workspaces, cx),
            "Worktree has an unsent draft"
        );
    }
    if let Some(terminals) = TerminalThreadMetadataStore::try_global(cx) {
        let terminals = terminals.read(cx);
        ensure!(
            terminals.is_loaded()
                && !terminals
                    .entries()
                    .any(|terminal| terminal.remote_connection.is_none()
                        && terminal
                            .folder_paths()
                            .paths()
                            .iter()
                            .any(|root| root.starts_with(path))),
            "Could not rule out open terminals in the worktree"
        );
    }
    Ok(())
}

struct GitCheckouts {
    by_root: HashMap<PathBuf, Vec<Worktree>>,
    warnings: Vec<String>,
    path_style: PathStyle,
}

impl WorkspaceToolSession {
    pub(super) fn checkout(&self, handle: &str) -> Result<Checkout> {
        self.checkouts
            .borrow()
            .get(handle)
            .cloned()
            .context("Unknown worktree handle. Call list_worktrees for current handles")
    }

    pub(super) async fn resolve_checkout(
        &self,
        checkout: &Checkout,
        cx: &mut AsyncApp,
    ) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        let targets = self.git_checkouts(&checkout.group, cx).await?;
        cx.update(|cx| {
            self.origin(cx)?;
            ensure!(
                self.group_is_visible(&checkout.group, cx)?,
                "The worktree's project is no longer in the sidebar"
            );
            ensure!(
                checkout_combinations(self, &checkout.group, &targets, cx)
                    .iter()
                    .any(|candidate| candidate.paths == checkout.paths),
                "The selected Git worktree is no longer available. Call list_worktrees again"
            );
            Ok::<_, anyhow::Error>(())
        })?;
        if let Some(existing) = cx.update(|cx| self.loaded_checkout(checkout, cx)) {
            return Ok(existing);
        }
        self.open_workspace(&checkout.group, &checkout.paths, cx)
            .await
    }

    pub(super) fn loaded_checkout(
        &self,
        checkout: &Checkout,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        let (window, workspace) = checkout.workspace.as_ref()?;
        let workspace = workspace.upgrade()?;
        self.check_workspace(*window, &workspace, cx).ok()?;
        (workspace_roots(&workspace, cx) == checkout.paths).then_some((*window, workspace))
    }

    pub(super) async fn delete_worktree(
        &self,
        request: acp_thread::DeleteZedWorktree,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let checkout = self.checkout(&request.worktree)?;
        let created_at = checkout
            .created_at
            .context("Cannot verify the identity of a single local linked worktree")?;
        let [path] = checkout.paths.paths() else {
            anyhow::bail!("Expected a single project root")
        };
        ensure!(
            checkout.paths == checkout.checkout_paths && checkout.group.host().is_none(),
            "Expected a local worktree root"
        );
        self.view.read_with(cx, |view, cx| {
            ensure!(
                !crate::coordinators::is_coordinator(view.thread_id, cx)
                    || !view
                        .project()
                        .read(cx)
                        .repositories(cx)
                        .values()
                        .any(
                            |repo| repo.read(cx).snapshot().work_directory_abs_path.as_ref()
                                == path.as_path()
                        ),
                "Cannot delete the coordinator’s own checkout"
            );
            anyhow::Ok(())
        })??;
        let (window, workspace) = self.resolve_checkout(&checkout, cx).await?;
        workspace
            .read_with(cx, |workspace, cx| workspace.worktree_scans_complete(cx))
            .await;
        // Opening a closed worktree restores its thread, which can't be checked until it loads.
        for _ in 0..300 {
            let is_loading = workspace.read_with(cx, |workspace, cx| {
                workspace.panel::<AgentPanel>(cx).is_some_and(|panel| {
                    panel
                        .read(cx)
                        .conversation_views()
                        .iter()
                        .any(|view| view.read(cx).is_loading())
                })
            });
            if !is_loading {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
        }
        let root = cx.update(|cx| {
            self.origin(cx)?;
            ensure!(
                window.read(cx)?.workspace() != &workspace,
                "Cannot remove the displayed workspace"
            );
            let root = archive::linked_worktree_plan(
                path,
                None,
                std::slice::from_ref(&workspace),
                created_at,
                cx,
            )
            .context("Expected a linked Git worktree")?;
            root.ensure_buffers_saved(cx)?;
            ensure_inactive(path, &workspace, cx)?;
            anyhow::Ok(root)
        })?;
        let current = root
            .worktree_repo
            .update(cx, |repo, _| repo.worktree_created_at(path.clone()))
            .await??;
        ensure!(
            current == Some(created_at),
            "Worktree was replaced. Call list_worktrees again"
        );
        let binary = root
            .worktree_repo
            .read_with(cx, |repository, cx| repository.git_binary_path(cx))
            .await
            .context("Git is unavailable")?;
        project::git_store::check_merged_worktree(
            &binary,
            &root.main_repo_path,
            path,
            cx.background_executor(),
        )
        .await?;
        let (repository, project) =
            archive::find_or_create_repository(&root.main_repo_path, None, cx).await?;
        // Once closing starts, finish checkpoint rollback or archival even if the caller disconnects.
        let session = self.clone();
        let (sender, receiver) = oneshot::channel();
        let path = path.clone();
        let handle = request.worktree.clone();
        cx.spawn(async move |cx| {
            let path = &path;
            let _project = project;
            let result = async {
                let close = cx.update(|cx| {
                    session.origin(cx)?;
                    root.ensure_buffers_saved(cx)?;
                    ensure_inactive(path, &workspace, cx)?;
                    window.update(cx, |owner, window, cx| {
                        ensure!(
                            owner.workspace() != &workspace,
                            "Cannot remove the displayed workspace"
                        );
                        Ok(owner.remove(
                            [workspace.clone()],
                            workspace::RemovalIntent::KeepProject,
                            window,
                            cx,
                        ))
                    })?
                })?;
                ensure!(close.await?, "Workspace close cancelled");
                let threads = cx.update(|cx| {
                    ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entries()
                        .filter(|entry| {
                            entry.matches_remote_connection(None)
                                && entry.references_folder_path(path)
                                && !entry.is_draft()
                        })
                        .map(|entry| entry.thread_id)
                        .collect::<Vec<_>>()
                });
                let checkpoint = if threads.is_empty() {
                    None
                } else {
                    Some(archive::persist_worktree_state(&root, cx).await?)
                };
                let remove = repository.update(cx, |repo, _| {
                    let session = session.clone();
                    let root = root.clone();
                    let workspace = workspace.clone();
                    // A queued Git job can outlive the workspace close and a subsequent reopen.
                    repo.remove_merged_worktree(path.clone(), created_at, move |cx| {
                        session.origin(cx)?;
                        ensure_inactive(&root.root_path, &workspace, cx)?;
                        root.ensure_buffers_saved(cx)
                    })
                });
                let removal = remove
                    .await
                    .context("Worktree removal cancelled")
                    .and_then(|result| result);
                if let Err(error) = removal {
                    if let Some(checkpoint) = checkpoint {
                        archive::rollback_persist(checkpoint, &root, cx).await;
                    }
                    return Err(error);
                }
                session.checkouts.borrow_mut().remove(&handle);
                cx.update(|cx| {
                    let project = workspace.read(cx).project().clone();
                    project.update(cx, |project, cx| project.close_terminals(cx));
                    let drafts = ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entries()
                        .filter(|entry| {
                            entry.is_draft()
                                && !entry.archived
                                && entry.matches_remote_connection(None)
                                && entry.references_folder_path(path)
                                && !crate::draft_prompt_store::draft_has_user_content(
                                    entry.thread_id,
                                    [&workspace],
                                    cx,
                                )
                        })
                        .map(|entry| entry.thread_id)
                        .collect::<Vec<_>>();
                    ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                        for id in drafts {
                            store.delete(id, cx);
                        }
                        for id in threads {
                            if store.entry(id).is_some_and(|entry| !entry.archived) {
                                crate::coordinators::deleted(id, cx);
                                store.archive(id, None, cx);
                            }
                        }
                        cx.emit(ThreadMetadataStoreEvent::WorktreeDeleted(path.clone()));
                    });
                    git_ui_core::created_worktrees::forget_created_worktree(path, None, cx)
                })
                .await
                .log_err();
                anyhow::Ok(())
            }
            .await;
            if let Err(Err(error)) = sender.send(result) {
                log::error!("Background worktree deletion failed: {error:#}");
            }
        })
        .detach();
        receiver.await??;
        Ok(json!({"worktree": request.worktree, "status":"deleted"}))
    }

    pub(super) async fn list_worktrees(
        &self,
        request: ListZedWorktrees,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let group = cx.update(|cx| self.project_key(request.project_id.as_deref(), cx))?;
        let targets = self.git_checkouts(&group, cx).await?;
        let mut identities = HashMap::default();
        if group.host().is_none() && group.path_list().paths().len() == 1 {
            let paths = targets
                .by_root
                .values()
                .flatten()
                .filter(|entry| !entry.is_main)
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>();
            identities = cx
                .background_spawn(async move {
                    paths
                        .into_iter()
                        .filter_map(|path| {
                            let created_at =
                                git::repository::linked_worktree_created_at(&path).log_err()?;
                            Some((path, created_at))
                        })
                        .collect::<HashMap<_, _>>()
                })
                .await;
        }
        cx.update(|cx| {
            self.origin(cx)?;
            ensure!(self.group_is_visible(&group, cx)?, "The selected project is no longer in the sidebar");
            let candidates = checkout_combinations(self, &group, &targets, cx);
            let mut worktrees = Vec::new();
            let mut checkouts = self.checkouts.borrow_mut();
            for WorktreeCandidate { paths, repositories } in candidates {
                let repositories = repositories.into_iter().map(|entry| {
                    json!({
                        "path": entry.path.display().to_string(),
                        "branch": entry.branch_name(),
                        "commit": if entry.sha.is_empty() { None } else { Some(entry.sha.as_ref()) },
                    })
                }).collect::<Vec<_>>();
                let open = self.workspace_for_paths(&group, &paths, cx).is_some();
                let created_at = paths.paths().first().and_then(|path| identities.get(path)).copied();
                let handle = if let Some(checkout) = checkouts.values().find(|checkout| {
                    checkout.group.matches_identity(&group)
                        && checkout.paths == paths
                        && (created_at.is_none() || checkout.created_at == created_at)
                }) {
                    checkout.handle.clone()
                } else {
                    let handle = Uuid::new_v4().to_string();
                    checkouts.insert(handle.clone(), Checkout {
                        created_at,
                        workspace: None,
                        group: group.clone(),
                        handle: handle.clone(),
                        paths: paths.clone(),
                        checkout_paths: paths.clone(),
                        consolidated: false,
                    });
                    handle
                };
                worktrees.push(json!({
                    "worktree": handle,
                    "paths": display_paths(&paths),
                    "repositories": repositories,
                    "is_main": paths == *group.path_list(),
                    "open": open,
                }));
            }
            Ok(json!({"worktrees": worktrees, "warnings": targets.warnings}))
        })
    }

    pub(super) fn group_is_visible(&self, group: &ProjectGroupKey, cx: &App) -> Result<bool> {
        Ok(self.project_key(None, cx)?.matches_identity(group)
            || self
                .project_keys(self.sidebar_window()?.read(cx)?, cx)
                .iter()
                .any(|key| key.matches_identity(group)))
    }

    async fn git_checkouts(
        &self,
        group: &ProjectGroupKey,
        cx: &mut AsyncApp,
    ) -> Result<GitCheckouts> {
        let (fs, client, path_style) = cx.update(|cx| {
            let (origin, _) = self.origin(cx)?;
            let fs = origin.read(cx).app_state().fs.clone();
            let client = group.host().and_then(|host| {
                self.windows(cx).find_map(|window| {
                    window.read(cx).ok()?.workspaces().find_map(|workspace| {
                        let project = workspace.read(cx).project().read(cx);
                        let connection = project.remote_connection_options(cx)?;
                        if connection.identity() != host.identity() {
                            return None;
                        }
                        project.remote_client().filter(|client| {
                            client.read(cx).connection_state() == remote::ConnectionState::Connected
                        })
                    })
                })
            });
            let path_style = client
                .as_ref()
                .map_or(PathStyle::local(), |client| client.read(cx).path_style());
            Ok::<_, anyhow::Error>((fs, client, path_style))
        })?;
        let roots = group.path_list().ordered_paths().cloned();
        let results = stream::iter(roots)
            .map(|root| {
                let fs = fs.clone();
                let client = client.clone();
                let mut cx = cx.clone();
                async move {
                    let result = if let Some(client) = client {
                        list_remote_project_worktrees(&client, &root, &mut cx).await
                    } else if group.host().is_some() {
                        Err(anyhow::anyhow!(
                            "Connect to the project's remote host to list its Git worktrees"
                        ))
                    } else {
                        let path = root.clone();
                        cx.background_spawn(async move {
                            list_project_worktrees(fs.as_ref(), &path, true).await
                        })
                        .await
                    };
                    (root, result)
                }
            })
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        let mut by_root = HashMap::default();
        let mut warnings = Vec::new();
        for (root, result) in results {
            match result {
                Ok(mut worktrees) => {
                    worktrees.retain(|worktree| !worktree.is_bare && !worktree.is_prunable);
                    by_root.insert(root, worktrees);
                }
                Err(error) => warnings.push(format!("{}: {error:#}", root.display())),
            }
        }
        Ok(GitCheckouts {
            by_root,
            warnings,
            path_style,
        })
    }
}

struct WorktreeCandidate<'a> {
    paths: PathList,
    repositories: Vec<&'a Worktree>,
}

fn checkout_combinations<'a>(
    session: &WorkspaceToolSession,
    group: &ProjectGroupKey,
    targets: &'a GitCheckouts,
    cx: &App,
) -> Vec<WorktreeCandidate<'a>> {
    let main_paths = group.path_list();
    let mut candidates = vec![WorktreePaths::from_folder_paths(main_paths)];
    if main_paths.paths().len() == 1 {
        for worktree in targets
            .by_root
            .values()
            .flatten()
            .filter(|worktree| !worktree.is_main)
        {
            let paths = PathList::new(std::slice::from_ref(&worktree.path));
            if let Ok(paths) = WorktreePaths::from_path_lists(main_paths.clone(), paths) {
                candidates.push(paths);
            }
        }
    } else {
        for window in session.windows(cx) {
            let Ok(owner) = window.read(cx) else { continue };
            if let Some(sidebar) = owner.sidebar() {
                candidates.extend(sidebar.saved_worktree_groups(group, cx));
            }
            candidates.extend(owner.workspaces().filter_map(|workspace| {
                let workspace = workspace.read(cx);
                (workspace.project_group_key(cx).matches_identity(group))
                    .then(|| workspace.project().read(cx).worktree_paths(cx))
            }));
        }
        if let Some(store) = crate::thread_metadata_store::ThreadMetadataStore::try_global(cx) {
            candidates.extend(
                store
                    .read(cx)
                    .entries_for_main_worktree_path(main_paths, group.host())
                    .map(|entry| entry.worktree_paths.clone()),
            );
        }
    }

    let mut seen = collections::HashSet::default();
    let mut checkouts = Vec::new();
    for candidate in candidates {
        if candidate.main_worktree_path_list() != main_paths {
            continue;
        }
        let mut repositories = Vec::new();
        let valid = candidate.ordered_pairs().all(|(main, folder)| {
            let worktree = targets.by_root.get(main).and_then(|worktrees| {
                worktrees
                    .iter()
                    .filter(|worktree| {
                        worktree.path == *folder
                            || (main == folder
                                && targets.path_style.starts_with(folder, &worktree.path))
                    })
                    .max_by_key(|worktree| worktree.path.as_os_str().len())
            });
            if let Some(worktree) = worktree {
                repositories.push(worktree);
            }
            main == folder || worktree.is_some()
        });
        let paths = candidate.folder_path_list().clone();
        if valid && !repositories.is_empty() && seen.insert(paths.clone()) {
            checkouts.push(WorktreeCandidate {
                paths,
                repositories,
            });
        }
    }

    // Creation can replace multiple source folders with one checkout of their containing repository.
    for checkout in
        session.checkouts.borrow().values().filter(|checkout| {
            checkout.workspace.is_some() && checkout.group.matches_identity(group)
        })
    {
        let repositories = checkout
            .checkout_paths
            .ordered_paths()
            .map(|path| {
                targets
                    .by_root
                    .values()
                    .flatten()
                    .find(|worktree| worktree.path == *path)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(repositories) = repositories
            && !repositories.is_empty()
            && seen.insert(checkout.paths.clone())
        {
            checkouts.push(WorktreeCandidate {
                paths: checkout.paths.clone(),
                repositories,
            });
        }
    }

    checkouts.sort_by(|left, right| {
        let left = &left.paths;
        let right = &right.paths;
        (left != main_paths, left.paths()).cmp(&(right != main_paths, right.paths()))
    });
    checkouts
}
