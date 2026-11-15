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

    pub(super) async fn list_worktrees(
        &self,
        request: ListZedWorktrees,
        cx: &mut AsyncApp,
    ) -> Result<Value> {
        let group = cx.update(|cx| self.project_key(request.project_id.as_deref(), cx))?;
        let targets = self.git_checkouts(&group, cx).await?;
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
                let handle = if let Some(checkout) = checkouts.values().find(|checkout| {
                    checkout.group.matches_identity(&group) && checkout.paths == paths
                }) {
                    checkout.handle.clone()
                } else {
                    let handle = Uuid::new_v4().to_string();
                    checkouts.insert(handle.clone(), Checkout {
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
