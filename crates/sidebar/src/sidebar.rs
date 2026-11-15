use agent_ui::coordinators;
mod automation_modal;
pub use automation_modal::open_new_automation_modal;
mod automations;
pub use automations::{init as init_automations, start_scheduler as start_automation_scheduler};
mod new_thread_modal;
pub use new_thread_modal::open_new_thread_modal;
mod thread_form;
mod thread_switcher;

use acp_thread::ThreadStatus;
use action_log::DiffStats;
use agent::{ThreadStore, ZED_AGENT_ID};
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentSettings, THREADS_LIST_MAX_WIDTH, THREADS_LIST_MIN_WIDTH};
use agent_ui::terminal_thread_metadata_store::{
    TerminalThreadMetadata, TerminalThreadMetadataStore, terminal_title_prefix,
};
use agent_ui::thread_metadata_store::{
    ThreadMetadata, ThreadMetadataStore, ThreadMetadataStoreEvent, WorktreePaths,
    worktree_info_from_thread_paths,
};
use agent_ui::threads_archive_view::{
    ThreadsArchiveView, ThreadsArchiveViewEvent, format_history_entry_timestamp,
    fuzzy_match_positions,
};
use agent_ui::{
    AcpThreadImportOnboarding, Agent, AgentPanel, AgentPanelEvent, AgentThreadSource,
    ArchiveSelectedThread, CrossChannelImportOnboarding, DEFAULT_THREAD_TITLE, NewTerminalThread,
    RenameSelectedThread, TerminalId, ThreadId, ThreadImportModal, ThreadTitleRegenerationResult,
    channels_with_threads, import_threads_from_other_channels,
};
use agent_ui::{MessageEditorEvent, StateChange, thread_worktree_archive};
use chrono::{DateTime, Utc};
use editor::Editor;
use feature_flags::{
    AgentThreadWorktreeLabel, AgentThreadWorktreeLabelFlag, FeatureFlag, FeatureFlagAppExt as _,
};
use gpui::{
    Action as _, AnimationExt as _, AnyElement, App, BorrowAppContext as _, ClickEvent, Context,
    Decorations, DismissEvent, DragMoveEvent, Entity, EntityId, FocusHandle, Focusable, KeyContext,
    ListState, Modifiers, Pixels, Point, Render, SharedString, Task, TaskExt, WeakEntity, Window,
    WindowHandle, linear_color_stop, linear_gradient, list, prelude::*, px,
};
use itertools::Itertools;
use language_model::LanguageModelRegistry;
use menu::{
    Cancel, Confirm, SelectChild, SelectFirst, SelectLast, SelectNext, SelectParent, SelectPrevious,
};
use notifications::status_toast::StatusToast;
use platform_title_bar::{SidebarWindowControls, TitleBarSettings, apply_title_bar_insets};
use project::project_settings::ProjectSettings;
use project::{AgentId, AgentRegistryStore, Event as ProjectEvent, WorktreeId};
use recent_projects::sidebar_recent_projects::SidebarRecentProjects;
use remote::{RemoteConnectionIdentity, RemoteConnectionOptions};
use ui::utils::platform_title_bar_height;

use serde::{Deserialize, Serialize};
use settings::{Settings as _, SettingsStore};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use theme::{ActiveTheme, CLIENT_SIDE_DECORATION_ROUNDING};
use ui::{
    AgentThreadStatus, CommonAnimationExt, ContextMenu, ContextMenuEntry, Divider,
    HighlightedLabel, Indicator, KeyBinding, PopoverMenu, PopoverMenuHandle, ProjectEmptyState,
    SIDEBAR_ACTION_RIGHT_INSET, ScrollAxes, Scrollbars, Tab, ThreadItem, ThreadItemWorktreeInfo,
    TintColor, Tooltip, WithScrollbar, WorktreeKind, prelude::*, render_modifiers,
    right_click_menu, sidebar_action_hover_background,
};
use unicode_segmentation::UnicodeSegmentation as _;
use util::ResultExt as _;
use util::path_list::PathList;
use util::paths::PathExt as _;
use workspace::{
    CloseWindow, FocusWorkspaceSidebar, MoveProjectDown, MoveProjectUp, MultiWorkspace,
    MultiWorkspaceEvent, NextProject, NextThread, Open, OpenMode, PreviousProject, PreviousThread,
    ProjectGroupKey, RemovalIntent, SaveIntent, Sidebar as WorkspaceSidebar, SidebarSide, Toast,
    ToggleWorkspaceSidebar, Workspace,
    notifications::{NotificationId, NotifyTaskExt as _},
    sidebar_side_context_menu,
};

use git_ui_core::notifications::show_error_toast;
use git_ui_core::worktree_labels::workspace_menu_worktree_labels;
use git_ui_core::worktree_picker::WorktreePicker;
use git_ui_core::worktree_service::{RemoteBranchName, worktree_create_targets};
use util::paths::PathStyle;
use zed_actions::editor::{MoveDown, MoveUp};
use zed_actions::{CreateWorktree, NewWorktreeBranchTarget, OpenRecent};

use zed_actions::agents_sidebar::{FocusSidebarFilter, ToggleThreadSwitcher};

use crate::thread_switcher::{
    ThreadSwitcher, ThreadSwitcherEntry, ThreadSwitcherEvent, ThreadSwitcherSelection,
    ThreadSwitcherTerminalEntry, ThreadSwitcherThreadEntry,
};

#[cfg(test)]
mod sidebar_tests;

gpui::actions!(
    agents_sidebar,
    [
        /// Creates a new thread in the currently selected or active project group.
        NewThreadInGroup,
        /// Starts a local agent thread with no project folders.
        NewProjectlessThread,
        /// Toggles between the thread list and the thread history.
        ToggleThreadHistory,
    ]
);

gpui::actions!(
    dev,
    [
        /// Dumps multi-workspace state (projects, worktrees, active threads) into a new buffer.
        DumpWorkspaceInfo,
    ]
);

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SerializedSidebarView {
    #[default]
    ThreadList,
    #[serde(alias = "Archive")]
    History,
}

#[derive(Clone, Copy)]
enum NewEntryTarget {
    LastCreatedKind,
    Terminal,
}

#[derive(Default, Serialize, Deserialize)]
struct SerializedSidebar {
    #[serde(default)]
    width: Option<f32>,
    /// Whether `width` came from the user dragging the divider.
    ///
    /// Legacy state recorded every width without this flag. A width other than
    /// the old default of 300 pixels still identifies a manual resize. Only
    /// that ambiguous default falls back to `agent.threads_sidebar.default_width`.
    #[serde(default)]
    width_set_by_user: bool,
    #[serde(default)]
    active_view: SerializedSidebarView,
    #[serde(default)]
    worktree_group_order: Vec<String>,
    #[serde(default)]
    collapsed_worktree_groups: Vec<String>,
    #[serde(default)]
    projectless_collapsed: bool,
    #[serde(default)]
    coordinators_collapsed: bool,
    #[serde(default)]
    collapsed_coordinators: HashSet<ThreadId>,
    #[serde(default)]
    automations_collapsed: bool,
    /// Root combinations of multi-root projects. A worktree group of such a
    /// project has no other record once its threads and workspace are gone.
    #[serde(default)]
    multi_root_worktree_groups: Vec<SerializedWorktreeGroup>,
    #[serde(default)]
    ssh_worktrees: Vec<(WorktreeLocation, Vec<git::repository::Worktree>)>,
}

/// The main worktree and folder of each root, in the same order.
#[derive(Serialize, Deserialize)]
struct SerializedWorktreeGroup {
    #[serde(default)]
    host: Option<RemoteConnectionIdentity<'static>>,
    main_paths: Vec<PathBuf>,
    folder_paths: Vec<PathBuf>,
}

#[derive(Debug, Default)]
enum SidebarView {
    #[default]
    ThreadList,
    Archive(Entity<ThreadsArchiveView>),
}

enum ArchiveWorktreeOutcome {
    Success,
    Cancelled,
}

#[derive(Clone, Debug)]
enum ActiveEntry {
    Thread {
        thread_id: agent_ui::ThreadId,
        /// Stable remote identifier, used for matching when thread_id
        /// differs (e.g. after cross-window activation creates a new
        /// local ThreadId).
        session_id: Option<acp::SessionId>,
        workspace: Entity<Workspace>,
    },
    Terminal {
        terminal_id: TerminalId,
        workspace: Entity<Workspace>,
    },
}

impl ActiveEntry {
    fn workspace(&self) -> &Entity<Workspace> {
        match self {
            ActiveEntry::Thread { workspace, .. } | ActiveEntry::Terminal { workspace, .. } => {
                workspace
            }
        }
    }

    fn is_active_thread(&self, thread_id: &agent_ui::ThreadId) -> bool {
        matches!(self, ActiveEntry::Thread { thread_id: active_thread_id, .. } if active_thread_id == thread_id)
    }

    fn is_active_terminal(&self, terminal_id: TerminalId) -> bool {
        matches!(self, ActiveEntry::Terminal { terminal_id: active_terminal_id, .. } if *active_terminal_id == terminal_id)
    }

    fn matches_entry(&self, entry: &ListEntry) -> bool {
        match (self, entry) {
            (
                ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    ..
                },
                ListEntry::Thread(thread),
            ) => {
                *thread_id == thread.metadata.thread_id
                    || session_id
                        .as_ref()
                        .zip(thread.metadata.session_id.as_ref())
                        .is_some_and(|(a, b)| a == b)
            }
            (ActiveEntry::Terminal { terminal_id, .. }, ListEntry::Terminal(terminal)) => {
                *terminal_id == terminal.metadata.terminal_id
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveThreadInfo {
    thread_id: ThreadId,
    status: AgentThreadStatus,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    is_background: bool,
    is_title_generating: bool,
    diff_stats: DiffStats,
}

#[derive(Clone)]
enum ThreadEntryWorkspace {
    Open(Entity<Workspace>),
    Closed {
        /// The paths this entry uses (may point to linked worktrees).
        folder_paths: PathList,
        /// The project group this entry belongs to.
        project_group_key: ProjectGroupKey,
    },
}

/// If the title begins with a decorative prefix (such as a leading emoji,
/// spinner glyph, or symbol the agent prefixed the title with), splits that
/// prefix off so a single representative glyph can be displayed in place of the
/// entry's icon.
fn split_leading_icon_char(
    title: &SharedString,
    highlight_positions: &[usize],
) -> Option<(SharedString, SharedString, Vec<usize>)> {
    let prefix = terminal_title_prefix(title)?;
    let icon_char = pick_icon_glyph(prefix)?;

    let stripped_len = prefix.len();
    let trimmed_title = &title[stripped_len..];
    if trimmed_title.is_empty() {
        return None;
    }

    let adjusted_positions = highlight_positions
        .iter()
        .filter(|&&position| position >= stripped_len)
        .map(|&position| position - stripped_len)
        .collect();

    Some((
        icon_char,
        trimmed_title.to_string().into(),
        adjusted_positions,
    ))
}

/// Picks a single glyph to render as the icon from a detected title prefix.
///
/// We only ever show one glyph, so this makes a best effort to choose a
/// meaningful one by glancing at the leading characters of the prefix:
/// runs of `.` are condensed into a single ellipsis, surrounding ASCII brackets
/// are stripped (so `[!]` yields `!`), and a leading run of the same character
/// is collapsed (so `>>>` yields `>`). The result is the first grapheme cluster
/// of whatever remains, keeping multi-codepoint emoji intact.
fn pick_icon_glyph(prefix: &str) -> Option<SharedString> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return None;
    }

    // Strip a single pair of surrounding ASCII brackets, e.g. `[!]` -> `!`.
    let unwrapped = match prefix.chars().next() {
        Some('[') => prefix.strip_prefix('[').and_then(|s| s.strip_suffix(']')),
        Some('(') => prefix.strip_prefix('(').and_then(|s| s.strip_suffix(')')),
        Some('{') => prefix.strip_prefix('{').and_then(|s| s.strip_suffix('}')),
        Some('<') => prefix.strip_prefix('<').and_then(|s| s.strip_suffix('>')),
        _ => None,
    };
    let prefix = unwrapped
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(prefix);

    // Condense a leading run of dots (`...`) into a single ellipsis.
    if prefix.starts_with("..") {
        return Some("\u{2026}".into());
    }

    // Take the first grapheme cluster so multi-codepoint emoji stay intact.
    let first_grapheme = prefix.graphemes(true).next()?;
    if first_grapheme.trim().is_empty() {
        return None;
    }

    Some(first_grapheme.to_string().into())
}

fn draft_display_label_for_thread_metadata(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    fallback_workspace: Option<&Entity<Workspace>>,
    cx: &App,
) -> Option<(SharedString, DraftKind)> {
    let workspace = match workspace {
        ThreadEntryWorkspace::Open(workspace) => Some(workspace),
        ThreadEntryWorkspace::Closed { .. } => None,
    };

    let panel = workspace.and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx));
    if let Some(label) = agent_ui::draft_prompt_store::display_label_for_draft(
        panel.as_ref().map(|panel| panel.read(cx)),
        metadata.thread_id,
        cx,
    ) {
        return Some((label, DraftKind::WithContent));
    }

    // A closed workspace has no agent registry, so its placeholder would show the raw
    // agent id until the workspace opens.
    let placeholder = agent_ui::draft_prompt_store::empty_draft_placeholder_label(
        workspace.or(fallback_workspace),
        &metadata.agent_id,
        cx,
    );
    Some((placeholder, DraftKind::Empty))
}

fn thread_metadata_would_render_sidebar_row(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    cx: &App,
) -> bool {
    if !metadata.is_draft() {
        return true;
    }

    draft_display_label_for_thread_metadata(metadata, workspace, None, cx).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DraftKind {
    WithContent,
    Empty,
}

#[derive(Clone)]
struct ThreadEntry {
    metadata: ThreadMetadata,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    status: AgentThreadStatus,
    workspace: ThreadEntryWorkspace,
    is_live: bool,
    is_background: bool,
    is_title_generating: bool,
    draft: Option<DraftKind>,
    highlight_positions: Vec<usize>,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    diff_stats: DiffStats,
}

#[derive(Clone)]
struct TerminalEntry {
    metadata: TerminalThreadMetadata,
    workspace: ThreadEntryWorkspace,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    has_notification: bool,
    highlight_positions: Vec<usize>,
}

impl ThreadEntry {
    fn pull_request_targets(&self) -> Vec<(WorktreeLocation, SharedString)> {
        pull_request_targets(
            self.metadata.remote_connection.as_ref(),
            self.worktrees
                .iter()
                .map(|worktree| (&worktree.full_path, worktree.branch_name.as_ref())),
        )
    }

    /// Updates this thread entry with active thread information.
    ///
    /// The existing [`ThreadEntry`] was likely deserialized from the database
    /// but if we have a correspond thread already loaded we want to apply the
    /// live information.
    fn apply_active_info(&mut self, info: &ActiveThreadInfo) {
        self.status = info.status;
        self.icon = info.icon;
        self.icon_from_external_svg = info.icon_from_external_svg.clone();
        self.is_live = true;
        self.is_background = info.is_background;
        self.is_title_generating = info.is_title_generating;
        self.diff_stats = info.diff_stats;
    }
}

#[derive(Clone)]
enum ListEntry {
    ProjectHeader {
        key: ProjectGroupKey,
        label: SharedString,
        highlight_positions: Vec<usize>,
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        has_threads: bool,
    },
    WorktreeHeader {
        /// Unique across projects, unlike `path`. See [`worktree_group_id`].
        id: SharedString,
        path: SharedString,
        /// Every root of the group, in order. `path` is the first.
        roots: Vec<SharedString>,
        label: SharedString,
        branch: Option<SharedString>,
        extra_worktrees: Vec<(SharedString, Option<SharedString>)>,
        /// A linked git worktree that still exists, so it can be deleted.
        is_linked: bool,
        has_rows: bool,
        is_collapsed: bool,
        /// The rows hidden by collapsing, which the thread switcher still lists.
        collapsed_rows: Vec<ListEntry>,
        previous: Option<SharedString>,
        next: Option<SharedString>,
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_active_agent: bool,
        has_notifications: bool,
        pull_request_targets: Vec<(WorktreeLocation, SharedString)>,
        pull_request: Option<HeaderPullRequest>,
    },
    Thread(Arc<ThreadEntry>),
    Terminal(TerminalEntry),
}

#[derive(Clone)]
struct DraggedWorktreeHeader {
    id: SharedString,
    label: SharedString,
}

impl Render for DraggedWorktreeHeader {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        dragged_header_preview(self.label.clone(), cx)
    }
}

const PULL_REQUEST_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const PULL_REQUEST_REFRESH_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(2);

/// Ordered by how much attention a state needs: a header with several pull requests shows the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PullRequestState {
    Failed,
    Waiting,
    Open,
    Draft,
    Closed,
    Merged,
}

impl PullRequestState {
    fn label_and_color(self, merged_color: gpui::Hsla) -> (&'static str, Color) {
        match self {
            Self::Open => ("Open", Color::Success),
            Self::Waiting => ("Open", Color::Warning),
            Self::Failed => ("Open", Color::Error),
            Self::Draft => ("Draft", Color::Muted),
            Self::Closed => ("Closed", Color::Error),
            Self::Merged => ("Merged", Color::Custom(merged_color)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct WorktreeLocation {
    host: Option<RemoteConnectionIdentity<'static>>,
    path: PathBuf,
}

impl WorktreeLocation {
    fn new(host: Option<&RemoteConnectionOptions>, path: &Path) -> Self {
        Self {
            host: host.map(|options| options.identity().into_owned()),
            path: path.to_owned(),
        }
    }
}

type DiscoveryConnection = futures::future::Shared<Task<Option<Entity<remote::RemoteClient>>>>;

#[derive(Default)]
struct DiscoveryConnections(HashMap<RemoteConnectionIdentity<'static>, DiscoveryConnection>);

impl gpui::Global for DiscoveryConnections {}

impl DiscoveryConnections {
    fn connection(mut options: RemoteConnectionOptions, cx: &mut App) -> DiscoveryConnection {
        cx.update_default_global(|connections: &mut Self, cx| {
            let identity = options.identity().into_owned();
            if connections
                .0
                .get(&identity)
                .and_then(DiscoveryConnection::peek)
                .is_some_and(|client| {
                    client
                        .as_ref()
                        .is_none_or(|client| client.read(cx).is_disconnected())
                })
            {
                connections.0.remove(&identity);
            }
            connections
                .0
                .entry(identity)
                .or_insert_with(|| {
                    // A cold sidebar lookup must not claim forwarded ports or take over an interactive login.
                    if !remote::has_active_connection(&options, cx)
                        && let RemoteConnectionOptions::Ssh(ssh) = &mut options
                    {
                        ssh.args.get_or_insert_with(Vec::new).splice(
                            0..0,
                            [
                                "-oBatchMode=yes".to_owned(),
                                "-oClearAllForwardings=yes".to_owned(),
                            ],
                        );
                    }
                    let connect = remote_connection::connect_reusing_pool(options, cx);
                    let timeout = gpui::FutureExt::with_timeout(
                        connect,
                        std::time::Duration::from_secs(90),
                        cx.background_executor(),
                    );
                    futures::FutureExt::shared(
                        cx.spawn(async move |_| timeout.await.log_err()?.log_err()?),
                    )
                })
                .clone()
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct WorktreePullRequest {
    branch: SharedString,
    pull_request: Option<PullRequest>,
}

#[derive(Clone, Debug, PartialEq)]
struct HeaderPullRequest {
    requests: Vec<PullRequest>,
    state: PullRequestState,
}

fn pull_request_targets<'a>(
    host: Option<&RemoteConnectionOptions>,
    checkouts: impl Iterator<Item = (&'a SharedString, Option<&'a SharedString>)>,
) -> Vec<(WorktreeLocation, SharedString)> {
    if !matches!(host, None | Some(RemoteConnectionOptions::Ssh(_))) {
        return Vec::new();
    }
    checkouts
        .filter_map(|(root, branch)| {
            Some((
                WorktreeLocation::new(host, Path::new(root.as_ref())),
                branch?.clone(),
            ))
        })
        .collect()
}

fn header_pull_request(
    targets: &[(WorktreeLocation, SharedString)],
    worktree_pull_requests: &HashMap<WorktreeLocation, WorktreePullRequest>,
) -> Option<HeaderPullRequest> {
    let requests: Vec<_> = targets
        .iter()
        .filter_map(|(root, branch)| {
            let cached = worktree_pull_requests.get(root)?;
            if cached.branch != *branch {
                return None;
            }
            cached.pull_request.clone()
        })
        .unique_by(|request| request.url.clone())
        .collect();
    Some(HeaderPullRequest {
        state: requests.iter().map(|request| request.state).min()?,
        requests,
    })
}

#[derive(Clone, Debug, PartialEq)]
struct PullRequest {
    state: PullRequestState,
    url: SharedString,
    title: SharedString,
    details: Vec<(Color, SharedString)>,
}

#[derive(Clone)]
enum PullRequestOwner {
    WorktreeGroup(SharedString),
    Worker(ThreadId),
}

struct PullRequestTooltip {
    sidebar: WeakEntity<Sidebar>,
    owner: PullRequestOwner,
}

impl Render for PullRequestTooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(sidebar) = self.sidebar.upgrade() else {
            return div().into_any_element();
        };
        let Some(header) = sidebar.read(cx).pull_request(&self.owner) else {
            return div().into_any_element();
        };
        let merged_color = cx.theme().colors().terminal_ansi_magenta;
        let list = v_flex()
            .id("pull-request-list")
            .max_h(window.viewport_size().height * 0.75)
            .overflow_y_scroll()
            .gap_1()
            .children(header.requests.iter().enumerate().map(|(index, request)| {
                let (label, color) = request.state.label_and_color(merged_color);
                v_flex()
                    .flex_none()
                    .gap_0p5()
                    .when(index > 0, |this| this.child(Divider::horizontal()))
                    .child(
                        div()
                            .debug_selector(move || format!("pull-request-link-{index}"))
                            .mb_1p5()
                            .child(
                                ui::ButtonLink::new(request.title.clone(), request.url.to_string())
                                    .label_size(LabelSize::Small)
                                    .no_icon(true)
                                    .underline_on_hover()
                                    .line_clamp(3),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Circle)
                                    .size(IconSize::Small)
                                    .color(color),
                            )
                            .child(Label::new(label).size(LabelSize::Small)),
                    )
                    .children(request.details.iter().map(|(color, text)| {
                        let icon = match color {
                            Color::Success => IconName::Check,
                            Color::Error => IconName::Close,
                            Color::Warning => IconName::Clock,
                            _ => IconName::Circle,
                        };
                        h_flex()
                            .gap_1()
                            .child(Icon::new(icon).size(IconSize::Small).color(*color))
                            .child(Label::new(text.clone()).size(LabelSize::Small))
                    }))
            }));
        ui::tooltip_container(cx, |container, _| container.w_96().child(list)).into_any_element()
    }
}

fn parse_gh_pull_request(stdout: &[u8]) -> Option<PullRequest> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Output {
        state: String,
        is_draft: bool,
        url: String,
        number: Option<u64>,
        title: Option<String>,
        review_decision: Option<String>,
        reviews: Option<Vec<Review>>,
        mergeable: Option<String>,
        status_check_rollup: Option<Vec<Check>>,
    }
    #[derive(Deserialize)]
    struct Review {
        author: Option<ReviewAuthor>,
        state: String,
    }
    #[derive(Deserialize)]
    struct ReviewAuthor {
        login: String,
    }
    #[derive(Deserialize)]
    struct Check {
        state: Option<String>,
        status: Option<String>,
        conclusion: Option<String>,
    }
    let output: Output = serde_json::from_slice(stdout).ok()?;
    if !(output.url.starts_with("https://") || output.url.starts_with("http://")) {
        return None;
    }
    let title = match (output.number, output.title) {
        (Some(number), Some(title)) => format!("#{number} · {title}"),
        _ => "Open pull request".into(),
    };
    let state = match output.state.as_str() {
        "MERGED" => PullRequestState::Merged,
        "CLOSED" => PullRequestState::Closed,
        "OPEN" if output.is_draft => PullRequestState::Draft,
        "OPEN" => PullRequestState::Open,
        _ => return None,
    };
    let finished = matches!(state, PullRequestState::Merged | PullRequestState::Closed);
    let checks = output.status_check_rollup.unwrap_or_default();
    let total = checks.len();
    let mut failed = 0;
    let mut expired = 0;
    let mut pending = 0;
    let mut passed = 0;
    for check in checks {
        // GitHub returns both legacy commit statuses and check runs.
        let result = check.state.as_deref().or_else(|| {
            if check.status.as_deref() == Some("COMPLETED") {
                check.conclusion.as_deref()
            } else {
                None
            }
        });
        match result {
            Some("SUCCESS") => passed += 1,
            Some("STALE") => expired += 1,
            Some("SKIPPED" | "NEUTRAL") => {}
            Some(
                "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                | "STARTUP_FAILURE",
            ) => failed += 1,
            _ => pending += 1,
        }
    }
    let mut details = Vec::with_capacity(3);
    details.push(if expired > 0 {
        let summary = if failed > 0 {
            format!("{failed} failed, {expired} expired")
        } else if total == 1 {
            "1 check expired".into()
        } else {
            format!("{expired} of {total} checks expired")
        };
        (Color::Error, summary.into())
    } else if failed > 0 {
        (
            Color::Error,
            format!("{failed} of {total} checks failed").into(),
        )
    } else if pending > 0 {
        (
            Color::Warning,
            format!("{} of {total} checks completed", total - pending).into(),
        )
    } else if total == 0 {
        (Color::Muted, "No checks reported".into())
    } else if passed < total {
        (
            Color::Muted,
            format!("{passed} passed, {} skipped or neutral", total - passed).into(),
        )
    } else if total == 1 {
        (Color::Success, "1 check passed".into())
    } else {
        (Color::Success, format!("All {total} checks passed").into())
    });
    // GitHub leaves the decision blank when its own settings don't require reviews.
    let review_decision = output
        .review_decision
        .filter(|decision| !decision.is_empty())
        .or_else(|| {
            let decisions = output
                .reviews
                .unwrap_or_default()
                .into_iter()
                .filter(|review| {
                    matches!(
                        review.state.as_str(),
                        "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                    )
                })
                .map(|review| (review.author.map(|author| author.login), review.state))
                .collect::<HashMap<_, _>>();
            ["CHANGES_REQUESTED", "APPROVED"]
                .into_iter()
                .find(|decision| decisions.values().any(|state| state == decision))
                .map(String::from)
        });
    details.push(match review_decision.as_deref() {
        Some("CHANGES_REQUESTED") => (Color::Error, "Changes requested".into()),
        Some("REVIEW_REQUIRED") if finished => (Color::Muted, "Review required".into()),
        Some("REVIEW_REQUIRED") => (Color::Warning, "Awaiting approval".into()),
        Some("APPROVED") => (Color::Success, "Approved".into()),
        _ => (Color::Muted, "No review decision".into()),
    });
    details.push(match output.mergeable.as_deref() {
        Some("CONFLICTING") => (Color::Error, "Merge conflicts".into()),
        Some("MERGEABLE") => (Color::Success, "No merge conflicts".into()),
        _ if finished => (Color::Muted, "Conflict status unavailable".into()),
        _ => (Color::Warning, "Checking for merge conflicts".into()),
    });
    let state = if state != PullRequestState::Open {
        state
    } else if details.iter().any(|(color, _)| *color == Color::Error) {
        PullRequestState::Failed
    } else if details.iter().any(|(color, _)| *color == Color::Warning) {
        PullRequestState::Waiting
    } else {
        PullRequestState::Open
    };
    Some(PullRequest {
        state,
        url: output.url.into(),
        title: title.into(),
        details,
    })
}

/// `gh auth status` would also fail for a broken account on a host these lookups never use.
async fn gh_is_authenticated(environment: &HashMap<String, String>) -> bool {
    util::command::new_command("gh")
        .args(["auth", "token"])
        .envs(environment)
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

#[derive(Clone, Copy)]
enum RemoteGhAvailability {
    Available,
    RetryAfter(std::time::Instant),
}

fn worktree_group_id(key: &ProjectGroupKey, path: &str) -> SharedString {
    format!("{key:?}\n{path}").into()
}

/// Roots are sorted so the id doesn't depend on the order a thread stored them in.
fn worktree_group_id_for_roots<'a>(
    key: &ProjectGroupKey,
    paths: impl IntoIterator<Item = &'a str>,
) -> SharedString {
    let mut paths: Vec<&str> = paths.into_iter().collect();
    paths.sort_unstable();
    worktree_group_id(key, &paths.join("\0"))
}

fn worktree_group_project(id: &str) -> &str {
    id.rsplit_once('\n').map_or(id, |(project, _)| project)
}

fn worktree_group_ids(entries: &[ListEntry]) -> impl DoubleEndedIterator<Item = &SharedString> {
    entries.iter().filter_map(|entry| match entry {
        ListEntry::WorktreeHeader { id, .. } => Some(id),
        _ => None,
    })
}

fn collapsed_group_status(
    waiting_indicator_id: impl Into<gpui::ElementId>,
    has_running_threads: bool,
    waiting_thread_count: usize,
    has_notifications: bool,
) -> Vec<AnyElement> {
    let mut indicators = Vec::new();
    if has_running_threads {
        indicators.push(
            Icon::new(IconName::LoadCircle)
                .size(IconSize::XSmall)
                .color(Color::Muted)
                .with_rotate_animation(2)
                .into_any_element(),
        );
    }
    if waiting_thread_count > 0 {
        let tooltip_text = if waiting_thread_count == 1 {
            "1 thread is waiting for confirmation".to_string()
        } else {
            format!("{waiting_thread_count} threads are waiting for confirmation")
        };
        indicators.push(
            div()
                .id(waiting_indicator_id)
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::XSmall)
                        .color(Color::Warning),
                )
                .tooltip(Tooltip::text(tooltip_text))
                .into_any_element(),
        );
    }
    if has_notifications && !has_running_threads && waiting_thread_count == 0 {
        indicators.push(
            Icon::new(IconName::Circle)
                .size(IconSize::Small)
                .color(Color::Accent)
                .into_any_element(),
        );
    }
    indicators
}

fn dragged_header_preview(label: SharedString, cx: &App) -> impl IntoElement {
    let color = cx.theme().colors();
    h_flex()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(color.border)
        .bg(color.elevated_surface_background)
        .shadow_md()
        .child(Label::new(label))
}

#[derive(Clone)]
struct DraggedProjectHeader {
    key: ProjectGroupKey,
    label: SharedString,
}

impl Render for DraggedProjectHeader {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        dragged_header_preview(self.label.clone(), cx)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameTarget {
    Thread(ThreadId),
    Terminal(TerminalId),
    Project(ProjectGroupKey),
}

impl RenameTarget {
    fn from_entry(entry: &ListEntry) -> Option<(Self, SharedString)> {
        match entry {
            ListEntry::Thread(thread) => Some((
                Self::Thread(thread.metadata.thread_id),
                thread.metadata.display_title(),
            )),
            ListEntry::Terminal(terminal) => Some((
                Self::Terminal(terminal.metadata.terminal_id),
                terminal.metadata.editable_title(),
            )),
            ListEntry::ProjectHeader { key, label, .. } => {
                Some((Self::Project(key.clone()), label.clone()))
            }
            ListEntry::WorktreeHeader { .. } => None,
        }
    }
}

#[derive(Clone)]
enum ActivatableEntry {
    Thread {
        metadata: ThreadMetadata,
    },
    Terminal {
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
    },
}

impl ActivatableEntry {
    fn from_list_entry(entry: &ListEntry) -> Option<Self> {
        match entry {
            ListEntry::Thread(thread) => Some(Self::Thread {
                metadata: thread.metadata.clone(),
            }),
            ListEntry::Terminal(terminal) => Some(Self::Terminal {
                metadata: terminal.metadata.clone(),
                workspace: terminal.workspace.clone(),
            }),
            ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. } => None,
        }
    }
}

#[cfg(test)]
impl ListEntry {
    fn session_id(&self) -> Option<&acp::SessionId> {
        match self {
            ListEntry::Thread(thread_entry) => thread_entry.metadata.session_id.as_ref(),
            ListEntry::Terminal(_)
            | ListEntry::ProjectHeader { .. }
            | ListEntry::WorktreeHeader { .. } => None,
        }
    }

    fn reachable_workspaces<'a>(
        &'a self,
        multi_workspace: &'a workspace::MultiWorkspace,
        cx: &'a App,
    ) -> Vec<Entity<Workspace>> {
        match self {
            ListEntry::Thread(thread) => match &thread.workspace {
                ThreadEntryWorkspace::Open(ws) => vec![ws.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::Terminal(terminal) => match &terminal.workspace {
                ThreadEntryWorkspace::Open(workspace) => vec![workspace.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::ProjectHeader { key, .. } => multi_workspace
                .workspaces_for_project_group(key, cx)
                .cloned()
                .collect(),
            ListEntry::WorktreeHeader { .. } => Vec::new(),
        }
    }
}

impl From<ThreadEntry> for ListEntry {
    fn from(thread: ThreadEntry) -> Self {
        ListEntry::Thread(Arc::new(thread))
    }
}

impl From<TerminalEntry> for ListEntry {
    fn from(terminal: TerminalEntry) -> Self {
        ListEntry::Terminal(terminal)
    }
}

struct RebuiltSidebar {
    contents: SidebarContents,
    thread_ids: HashSet<ThreadId>,
    terminal_ids: HashSet<TerminalId>,
    live_statuses: HashMap<ThreadId, AgentThreadStatus>,
}

#[derive(Default)]
struct SidebarContents {
    managed: Vec<(SharedString, Arc<ThreadEntry>)>,
    entries: Vec<ListEntry>,
    notified_threads: HashSet<agent_ui::ThreadId>,
    notified_terminals: HashSet<TerminalId>,
    project_header_indices: Vec<usize>,
    has_open_projects: bool,
    has_projectless_threads: bool,
}

/// Identity-and-layout key for a [`ListEntry`] used to preserve measured list items
/// across rebuilds. Equal shapes must render to the same height; add any new
/// height-affecting state here.
#[derive(Debug, PartialEq, Eq)]
enum EntryShape {
    ProjectHeader {
        key: ProjectGroupKey,
        has_threads: bool,
        is_collapsed: bool,
    },
    WorktreeHeader {
        id: SharedString,
        // The "No threads yet" row is rendered when `!is_collapsed && !has_rows`.
        has_rows: bool,
        is_collapsed: bool,
    },
    Thread(ThreadId),
    Terminal(TerminalId),
}

impl EntryShape {
    fn same_entry(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ProjectHeader { key, .. }, Self::ProjectHeader { key: other, .. }) => {
                key == other
            }
            (Self::WorktreeHeader { id, .. }, Self::WorktreeHeader { id: other, .. }) => {
                id == other
            }
            _ => self == other,
        }
    }
}

impl SidebarContents {
    fn visible_projectless_thread_count(&self) -> usize {
        self.project_header_indices
            .first()
            .copied()
            .unwrap_or(self.entries.len())
    }

    fn is_thread_notified(&self, thread_id: &agent_ui::ThreadId) -> bool {
        self.notified_threads.contains(thread_id)
    }

    fn is_terminal_notified(&self, terminal_id: TerminalId) -> bool {
        self.notified_terminals.contains(&terminal_id)
    }
}

// TODO: The mapping from workspace root paths to git repositories needs a
// unified approach across the codebase: this function, `AgentPanel::classify_worktrees`,
// thread persistence (which PathList is saved to the database), and thread
// querying (which PathList is used to read threads back). All of these need
// to agree on how repos are resolved for a given workspace, especially in
// multi-root and nested-repo configurations.
fn root_repository_snapshots(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = project::git_store::RepositorySnapshot> {
    let path_list = workspace_path_list(workspace, cx);
    let project = workspace.read(cx).project().read(cx);
    project.repositories(cx).values().filter_map(move |repo| {
        let snapshot = repo.read(cx).snapshot();
        let is_root = path_list
            .paths()
            .iter()
            .any(|p| p.as_path() == snapshot.work_directory_abs_path.as_ref());
        is_root.then_some(snapshot)
    })
}

fn provisional_group_for_paths(key: &ProjectGroupKey, paths: &PathList) -> Option<ProjectGroupKey> {
    // A standalone checkout discovered under a multi-root group must never fall back to opening all roots.
    (key.path_list().paths().len() <= 1 || paths.paths().len() != 1).then(|| key.clone())
}

fn workspace_path_list(workspace: &Entity<Workspace>, cx: &App) -> PathList {
    PathList::new(&workspace.read(cx).root_paths(cx))
}

fn workspace_owns_thread(workspace: &Entity<Workspace>, id: ThreadId, cx: &App) -> bool {
    workspace
        .read(cx)
        .panel::<AgentPanel>(cx)
        .is_some_and(|panel| {
            let panel = panel.read(cx);
            panel.active_thread_id(cx) == Some(id)
                || panel.is_retained_thread(&id)
                || panel.ephemeral_draft_thread_id(cx) == Some(id)
        })
}

fn find_workspace_for_thread(
    multi_workspace: &MultiWorkspace,
    thread: &ThreadMetadata,
    cx: &App,
) -> Option<Entity<Workspace>> {
    multi_workspace
        .workspaces()
        .find(|workspace| {
            if thread.is_projectless() {
                return workspace.read(cx).project().read(cx).is_local()
                    && workspace_owns_thread(workspace, thread.thread_id, cx);
            }
            if workspace_path_list(workspace, cx) != *thread.folder_paths() {
                return false;
            }

            thread.matches_remote_connection(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
            )
        })
        .cloned()
}

const WORKTREE_GROUP_INDENT: f32 = 8.;
const WORKTREE_HEADER_LEFT_PADDING: f32 = 10. + WORKTREE_GROUP_INDENT - 2.;
// ThreadItem adds a one-pixel border before its padding.
const SECTION_THREAD_LEFT_PADDING: f32 = WORKTREE_HEADER_LEFT_PADDING - 1.;
const THREAD_LEFT_PADDING: f32 = 10. + 2. * WORKTREE_GROUP_INDENT;

#[derive(Clone)]
struct WorktreeTarget {
    main_path: PathBuf,
    path: PathBuf,
}

/// A worktree group being deleted. `path` is the group's first root, which hides it.
struct WorktreeDeletion {
    guard: Option<coordinators::ArchiveGuard>,
    path: PathBuf,
    roots: Vec<PathBuf>,
    targets: Vec<WorktreeTarget>,
}

/// Marks a worktree as being deleted until dropped, however the deletion ends.
struct DeletingWorktree {
    paths: Rc<RefCell<HashSet<WorktreeLocation>>>,
    deleting: Vec<WorktreeLocation>,
}

impl Drop for DeletingWorktree {
    fn drop(&mut self) {
        let mut paths = self.paths.borrow_mut();
        for path in &self.deleting {
            paths.remove(path);
        }
    }
}

/// A worktree that gets a header even when it has no rows.
struct KnownWorktree {
    path: SharedString,
    roots: Vec<SharedString>,
    label: SharedString,
    is_linked: bool,
    extra_worktrees: Vec<(SharedString, Option<SharedString>)>,
}

fn legacy_delta_main_paths(worktree_paths: &WorktreePaths) -> Option<PathList> {
    let legacy_main_path = |main_path: &PathBuf, folder_path: &PathBuf| {
        let clone = worktree_paths.delta_clone(folder_path)?;
        let legacy_main_path =
            project::repo_identity_path(&clone.path, util::paths::PathStyle::local());
        (legacy_main_path != main_path.as_path()).then(|| legacy_main_path.to_path_buf())
    };
    worktree_paths
        .ordered_pairs()
        .any(|(main_path, folder_path)| legacy_main_path(main_path, folder_path).is_some())
        .then(|| {
            PathList::new(
                &worktree_paths
                    .ordered_pairs()
                    .map(|(main_path, folder_path)| {
                        legacy_main_path(main_path, folder_path)
                            .unwrap_or_else(|| main_path.clone())
                    })
                    .collect::<Vec<_>>(),
            )
        })
}

fn regroup_unused_legacy_delta_project_groups(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut App,
) {
    let thread_store = ThreadMetadataStore::global(cx);
    let terminal_store = TerminalThreadMetadataStore::global(cx);
    // Before both stores load, every legacy header looks unused and would be replaced.
    if !thread_store.read(cx).is_loaded() || !terminal_store.read(cx).is_loaded() {
        return;
    }
    let regrouped = {
        let multi_workspace = multi_workspace.read(cx);
        let thread_store = thread_store.read(cx);
        let terminal_store = terminal_store.read(cx);
        let unused_keys = multi_workspace
            .project_group_keys(cx)
            .into_iter()
            .filter(|key| {
                key.host().is_none()
                    && multi_workspace
                        .workspaces_for_project_group(key, cx)
                        .next()
                        .is_none()
                    && thread_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
                    && terminal_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
            })
            .collect::<Vec<_>>();
        if unused_keys.is_empty() {
            return;
        }
        let mut group_paths_by_legacy_paths = HashMap::<PathList, Vec<PathList>>::default();
        let saved_paths = thread_store
            .entries()
            .filter(|thread| thread.remote_connection.is_none() && !thread.archived)
            .map(|thread| &thread.worktree_paths)
            .chain(
                terminal_store
                    .entries()
                    .filter(|terminal| terminal.remote_connection.is_none())
                    .map(|terminal| &terminal.worktree_paths),
            )
            .filter_map(|worktree_paths| {
                Some((
                    legacy_delta_main_paths(worktree_paths)?,
                    worktree_paths.main_worktree_path_list().clone(),
                ))
            });
        let open_paths = multi_workspace
            .workspaces()
            .filter(|workspace| workspace.read(cx).project().read(cx).is_local())
            .map(|workspace| {
                (
                    git_project_group_key(workspace, cx).path_list().clone(),
                    workspace.read(cx).project_group_key(cx).path_list().clone(),
                )
            })
            .filter(|(git_paths, group_paths)| git_paths != group_paths);
        for (legacy_paths, group_paths) in saved_paths.chain(open_paths) {
            let group_paths_for_legacy_paths =
                group_paths_by_legacy_paths.entry(legacy_paths).or_default();
            if !group_paths_for_legacy_paths.contains(&group_paths) {
                group_paths_for_legacy_paths.push(group_paths);
            }
        }
        unused_keys
            .into_iter()
            .filter_map(|key| {
                let group_paths = group_paths_by_legacy_paths.get(key.path_list())?;
                let mut group_keys = group_paths
                    .iter()
                    .map(|group_paths| ProjectGroupKey::new(None, group_paths.clone()))
                    .collect::<Vec<_>>();
                group_keys.sort_by(|a, b| a.path_list().paths().cmp(b.path_list().paths()));
                Some((key, group_keys))
            })
            .collect::<Vec<_>>()
    };
    if regrouped.is_empty() {
        return;
    }
    multi_workspace.update(cx, |multi_workspace, cx| {
        for (legacy_key, group_keys) in regrouped {
            multi_workspace.replace_project_group(&legacy_key, group_keys, cx);
        }
    });
}

fn git_project_group_key(workspace: &Entity<Workspace>, cx: &App) -> ProjectGroupKey {
    let project = workspace.read(cx).project().read(cx);
    ProjectGroupKey::from_worktree_paths(
        &project.git_worktree_paths(cx),
        project.remote_connection_options(cx).cloned(),
    )
}

fn worktree_creation_base_workspace<'a>(
    active_workspace: &Entity<Workspace>,
    mut group_workspaces: impl Iterator<Item = &'a Entity<Workspace>>,
) -> Option<&'a Entity<Workspace>> {
    let first = group_workspaces.next()?;
    if first == active_workspace {
        return Some(first);
    }
    group_workspaces
        .find(|workspace| *workspace == active_workspace)
        .or(Some(first))
}

fn root_paths_tooltip(root_paths: impl IntoIterator<Item = impl AsRef<Path>>) -> SharedString {
    root_paths
        .into_iter()
        .map(|root_path| root_path.as_ref().compact().to_string_lossy().into_owned())
        .join("\n")
        .into()
}

// Enter runs an entry's handler while the menu is being updated, so dismissing it directly would panic.
fn defer_menu_dismissal(menu: &WeakEntity<ContextMenu>, window: &mut Window, cx: &mut App) {
    let menu = menu.clone();
    window.defer(cx, move |_, cx| {
        menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    });
}

fn worktree_picker_workspace(
    multi_workspace: &MultiWorkspace,
    project_group_key: &ProjectGroupKey,
    cx: &App,
) -> Option<Entity<Workspace>> {
    if !ProjectSettings::get_global(cx).git.enabled.status {
        return None;
    }
    let has_worktree_picker = |workspace: &Entity<Workspace>| {
        let project = workspace.read(cx).project().read(cx);
        !project.is_via_collab()
            && !project.is_disconnected(cx)
            && project.active_repository(cx).is_some()
    };
    multi_workspace
        .last_active_workspace_for_group(project_group_key, cx)
        .filter(&has_worktree_picker)
        .or_else(|| {
            multi_workspace
                .workspaces_for_project_group(project_group_key, cx)
                .find(|workspace| has_worktree_picker(workspace))
                .cloned()
        })
}

fn open_worktree_picker(
    multi_workspace: &WeakEntity<MultiWorkspace>,
    project_group_key: &ProjectGroupKey,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(multi_workspace) = multi_workspace.upgrade() else {
        return;
    };
    let Some(workspace) =
        worktree_picker_workspace(multi_workspace.read(cx), project_group_key, cx)
    else {
        return;
    };
    multi_workspace.update(cx, |multi_workspace, cx| {
        if multi_workspace.workspace() != &workspace {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        }
    });
    workspace.update(cx, |workspace, cx| {
        if workspace.active_modal::<WorktreePicker>(cx).is_some() {
            workspace.hide_modal(window, cx);
        }
        let project = workspace.project().clone();
        let workspace_handle = workspace.weak_handle();
        let focused_dock = workspace.focused_dock_position(window, cx);
        workspace.toggle_modal(window, cx, |window, cx| {
            WorktreePicker::new_modal(project, workspace_handle, focused_dock, window, cx)
        });
    });
}

fn apply_worktree_label_mode(
    mut worktrees: Vec<ThreadItemWorktreeInfo>,
    mode: AgentThreadWorktreeLabel,
) -> Vec<ThreadItemWorktreeInfo> {
    match mode {
        AgentThreadWorktreeLabel::Both => {}
        AgentThreadWorktreeLabel::Worktree => {
            for wt in &mut worktrees {
                wt.branch_name = None;
            }
        }
        AgentThreadWorktreeLabel::Branch => {
            for wt in &mut worktrees {
                // Fall back to showing the worktree name when no branch is
                // known; an empty chip would be worse.
                if wt.branch_name.is_some() {
                    wt.worktree_name = None;
                }
            }
        }
    }
    worktrees
}

/// Shows a [`RemoteConnectionModal`] on the given workspace and establishes
/// an SSH connection. Suitable for passing to
/// [`MultiWorkspace::find_or_create_workspace`] as the `connect_remote`
/// argument.
fn connect_remote(
    modal_workspace: Entity<Workspace>,
    connection_options: RemoteConnectionOptions,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> gpui::Task<anyhow::Result<Option<Entity<remote::RemoteClient>>>> {
    remote_connection::connect_with_modal(&modal_workspace, connection_options, window, cx)
}

// Mirrors the behavior of the worktree picker's "Create new worktree" entries.
fn create_worktree_in_workspace(
    workspace: &Entity<Workspace>,
    branch_target: NewWorktreeBranchTarget,
    pending_thread: Option<&Arc<workspace::PendingWorktreeThread>>,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Task<anyhow::Result<git_ui_core::worktree_service::CreatedWorktreeWorkspace>> {
    workspace.update(cx, |workspace, cx| {
        let focused_dock = workspace.focused_dock_position(window, cx);
        git_ui_core::worktree_service::create_worktree_workspace_and_activate(
            workspace,
            &CreateWorktree {
                worktree_name: None,
                branch_target,
            },
            window,
            focused_dock,
            pending_thread,
            cx,
        )
    })
}

/// The sidebar re-derives its entire entry list from scratch on every
/// change via `update_entries` → `rebuild_contents`. Avoid adding
/// incremental or inter-event coordination state — if something can
/// be computed from the current world state, compute it in the rebuild.
pub struct Sidebar {
    creating_prompted_thread: bool,
    /// The workspace shown after a worktree was deleted, which had nothing open. Opening the
    /// next entry may finish later, so it is closed once the window has moved on from it.
    empty_workspace_to_close: Option<WeakEntity<Workspace>>,
    window_last_active: Option<std::time::Instant>,
    multi_workspace: WeakEntity<MultiWorkspace>,
    width: Pixels,
    /// Whether `width` came from the user rather than from
    /// `agent.threads_sidebar.default_width`. Only a user-chosen width is persisted, so
    /// that changing the setting is not overridden by a width the user never
    /// picked. Serialization runs on many triggers besides resizing.
    width_set_by_user: bool,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    rename_editor: Entity<Editor>,
    list_state: ListState,
    coordinators_collapsed: bool,
    collapsed_coordinators: HashSet<ThreadId>,
    automation_scroll: gpui::ScrollHandle,
    coordinator_scroll: gpui::ScrollHandle,
    contents: SidebarContents,
    /// The index of the list item that currently has the keyboard focus
    ///
    /// Note: This is NOT the same as the active item.
    selection: Option<usize>,
    /// Tracks which sidebar entry is currently active (highlighted).
    active_entry: Option<ActiveEntry>,
    hovered_thread_index: Option<usize>,
    hovered_automation: Option<String>,
    rename_target: Option<RenameTarget>,
    thread_rename_original: Option<Option<SharedString>>,
    /// The group a dragged project header would land on, and whether it
    /// lands below that group rather than above it.
    project_drop_target: Option<(ProjectGroupKey, bool)>,
    worktree_drop_target: Option<(SharedString, bool)>,
    /// Git's worktree listing for projects without an open workspace, which have
    /// no live git state.
    closed_group_worktrees: HashMap<WorktreeLocation, Vec<git::repository::Worktree>>,
    groups_creating_worktree: HashSet<ProjectGroupKey>,
    closed_group_worktree_tasks: HashMap<WorktreeLocation, (Option<EntityId>, Task<()>)>,
    worktree_pull_requests: HashMap<WorktreeLocation, WorktreePullRequest>,
    worktree_pull_request_tasks: HashMap<WorktreeLocation, (SharedString, Task<()>)>,
    remote_gh_availability: HashMap<RemoteConnectionIdentity<'static>, RemoteGhAvailability>,
    gh_available: Option<bool>,
    gh_environment: Arc<HashMap<String, String>>,
    gh_availability_check: Option<Task<()>>,
    pull_request_refresh: Option<Task<()>>,
    _pull_request_poll: Task<()>,
    deleting_worktree_paths: Rc<RefCell<HashSet<WorktreeLocation>>>,
    /// Worktrees git still registers whose folders are missing. Their drafts and
    /// terminal entries are kept, but hidden until the folder is back.
    prunable_worktree_paths: HashSet<PathBuf>,
    /// Display order of worktree group ids. One list serves every project.
    worktree_group_order: Vec<SharedString>,
    collapsed_worktree_groups: HashSet<SharedString>,
    projectless_collapsed: bool,
    automations_collapsed: bool,
    /// Root combinations seen in multi-root projects, so that their worktree groups
    /// outlive their rows and workspaces.
    multi_root_worktree_groups: Vec<(ProjectGroupKey, WorktreePaths)>,
    /// Restored groups may have been deleted from disk while Zed was closed.
    multi_root_worktree_groups_unchecked: bool,
    initial_scan_shown: bool,
    multi_root_worktree_groups_check: Option<Task<()>>,
    unlisted_worktrees_check: Option<Task<()>>,
    /// Removed worktrees the user still wants: their workspace was not allowed to close,
    /// or one of their threads was restored. They are left alone until Zed restarts.
    unlisted_worktrees_kept_open: HashSet<PathBuf>,
    /// Threads in the database-backed regeneration path need their own loading
    /// state because they do not have a live `agent::Thread` to report it.
    regenerating_titles: HashMap<ThreadId, Task<()>>,
    /// Starting a rename must seed the current title into the title editor,
    /// so this prevents that BufferEdited event from being interpreted as user input.
    suppress_next_rename_edit: bool,

    /// Updated only in response to explicit user actions (clicking a
    /// thread, confirming in the thread switcher, etc.) — never from
    /// background data changes. Used to sort the thread switcher popup.
    thread_last_accessed: HashMap<ThreadId, DateTime<Utc>>,
    terminal_last_accessed: HashMap<TerminalId, DateTime<Utc>>,
    thread_switcher: Option<Entity<ThreadSwitcher>>,
    _thread_switcher_subscriptions: Vec<gpui::Subscription>,
    pending_thread_activation: Option<agent_ui::ThreadId>,
    /// Persists live thread statuses across rebuilds so that Running→Completed
    /// transitions can be detected even when the group is collapsed (and
    /// thread entries are not present in the list).
    live_thread_statuses: HashMap<ThreadId, AgentThreadStatus>,
    /// Remembers whether each draft last rendered as empty or with content so
    /// that when a draft that was empty gains content again, we refresh
    /// its interaction time.
    draft_kinds: HashMap<ThreadId, DraftKind>,
    view: SidebarView,
    restoring_tasks: HashMap<agent_ui::ThreadId, Task<()>>,
    recent_projects_popover_handle: PopoverMenuHandle<SidebarRecentProjects>,
    project_header_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    worktree_header_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    _subscriptions: Vec<gpui::Subscription>,
    _draft_editor_observations: Vec<gpui::Subscription>,
    update_task: Option<Task<()>>,
    /// For the thread import banners, if there is just one we show "Import
    /// Threads" but if we are showing both the external agents and other
    /// channels import banners then we change the text to disambiguate the
    /// buttons. This field tracks whether we were using verbose labels so they
    /// can stay stable after dismissing one of the banners.
    import_banners_use_verbose_labels: Option<bool>,
    /// Display names of other release channels that have threads available to
    /// import.
    cross_channel_import_channels: Vec<SharedString>,
}

impl Sidebar {
    fn workspace_for_prompt_modal(
        window: &mut Window,
        cx: &mut App,
    ) -> Option<(Entity<Self>, Entity<MultiWorkspace>)> {
        let owner = window.root::<MultiWorkspace>().flatten()?;
        let multi_workspace = owner.read(cx);
        let sidebar = multi_workspace
            .sidebar()?
            .to_any()
            .downcast::<Self>()
            .ok()?;
        if sidebar.read(cx).creating_prompted_thread {
            return None;
        }
        let open_form = multi_workspace
            .active_modal::<new_thread_modal::NewThreadModal>(cx)
            .map(|modal| modal.read(cx).form.clone())
            .or_else(|| {
                multi_workspace
                    .active_modal::<automation_modal::AutomationModal>(cx)
                    .map(|modal| modal.read(cx).form.clone())
            });
        if let Some(form) = open_form {
            form.read(cx).prompt_focus.clone().focus(window, cx);
            return None;
        }
        Some((sidebar, owner))
    }

    pub fn new(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, Self::focus_in)
            .detach();
        cx.observe_global::<coordinators::Coordinators>(|this, cx| {
            this.schedule_update_entries(false, cx)
        })
        .detach();
        cx.observe_global::<automations::Automations>(|_, cx| cx.notify())
            .detach();
        // Worktrees of closed projects may have changed outside Zed in the meantime.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.window_last_active = Some(std::time::Instant::now());
                if this.gh_available == Some(false) {
                    this.gh_available = None;
                }
                this.refresh_worktree_pull_requests(true, cx);
                this.fetch_closed_group_worktrees(true, cx);
                this.clean_up_unlisted_worktrees(window, cx);
            }
        })
        .detach();
        // Worktrees may also have been removed while Zed was closed.
        let threads_loaded = ThreadMetadataStore::global(cx).read(cx).reload_task();
        cx.spawn_in(window, async move |this, cx| {
            threads_loaded.await;
            this.update_in(cx, |this, window, cx| {
                this.clean_up_unlisted_worktrees(window, cx);
            })
            .ok();
        })
        .detach();

        AgentThreadWorktreeLabelFlag::watch(cx);

        let mut previous_default_width =
            AgentSettings::get_global(cx).threads_sidebar.default_width;
        cx.observe_global::<SettingsStore>(move |this, cx| {
            let width = AgentSettings::get_global(cx).threads_sidebar.default_width;
            if previous_default_width != width {
                previous_default_width = width;
                this.set_width(None, cx);
                this.serialize(cx);
            }
        })
        .detach();

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search threads…", window, cx);
            editor
        });
        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));

        cx.subscribe_in(
            &multi_workspace,
            window,
            |this, _multi_workspace, event: &MultiWorkspaceEvent, window, cx| match event {
                MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } => {
                    this.close_left_empty_workspace(window, cx);
                    this.sync_active_entry_from_active_workspace(cx);
                    this.replace_archived_panel_thread(window, cx);
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::WorkspaceAdded(workspace) => {
                    this.subscribe_to_workspace(workspace, window, cx);
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::WorkspaceRemoved(workspace_id) => {
                    if this
                        .active_entry
                        .as_ref()
                        .is_some_and(|entry| entry.workspace().entity_id() == *workspace_id)
                    {
                        this.active_entry = None;
                    }
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::ProjectGroupsChanged => {
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();

        cx.subscribe(&filter_editor, |this: &mut Self, _, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                let query = this.filter_editor.read(cx).text(cx);
                if !query.is_empty() {
                    this.selection.take();
                }
                this.schedule_update_entries(!query.is_empty(), cx);
            }
        })
        .detach();

        cx.subscribe_in(
            &rename_editor,
            window,
            |this, title_editor, event, window, cx| {
                this.handle_rename_editor_event(title_editor, event, window, cx);
            },
        )
        .detach();

        cx.observe(&ThreadMetadataStore::global(cx), |this, _store, cx| {
            this.schedule_update_entries(false, cx);
        })
        .detach();
        cx.subscribe(
            &ThreadMetadataStore::global(cx),
            |this, _store, event, cx| {
                if let ThreadMetadataStoreEvent::WorktreeDeleted(path) = event {
                    let location = WorktreeLocation::new(None, path);
                    this.deleting_worktree_paths
                        .borrow_mut()
                        .insert(location.clone());
                    let deleting = DeletingWorktree {
                        paths: this.deleting_worktree_paths.clone(),
                        deleting: vec![location],
                    };
                    let forgotten = this.forget_deleted_worktrees(None, vec![path.clone()], cx);
                    cx.spawn(async move |_, _| {
                        let _deleting = deleting;
                        forgotten.await
                    })
                    .detach_and_log_err(cx);
                }
            },
        )
        .detach();

        cx.observe(
            &TerminalThreadMetadataStore::global(cx),
            |this, _store, cx| {
                this.schedule_update_entries(false, cx);
            },
        )
        .detach();

        let channels_with_threads = channels_with_threads(cx);
        cx.spawn(async move |this, cx| {
            let channels = channels_with_threads.await;
            this.update(cx, |this, cx| {
                this.cross_channel_import_channels = channels;
                cx.notify();
            })
            .ok();
        })
        .detach();

        let deferred_multi_workspace = multi_workspace.downgrade();
        cx.defer_in(window, move |this, window, cx| {
            if let Some(multi_workspace) = deferred_multi_workspace.upgrade() {
                let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
                for workspace in &workspaces {
                    this.subscribe_to_workspace(workspace, window, cx);
                }
            }
            this.schedule_update_entries(false, cx);
        });

        Self {
            multi_workspace: multi_workspace.downgrade(),
            width: AgentSettings::get_global(cx).threads_sidebar.default_width,
            width_set_by_user: false,
            focus_handle,
            filter_editor,
            rename_editor,
            automation_scroll: gpui::ScrollHandle::new(),
            coordinator_scroll: gpui::ScrollHandle::new(),
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(1000.)),
            contents: SidebarContents::default(),
            selection: None,
            active_entry: None,
            hovered_thread_index: None,
            hovered_automation: None,
            rename_target: None,
            thread_rename_original: None,
            project_drop_target: None,
            worktree_drop_target: None,
            closed_group_worktrees: HashMap::new(),
            groups_creating_worktree: HashSet::new(),
            closed_group_worktree_tasks: HashMap::new(),
            worktree_pull_requests: HashMap::new(),
            worktree_pull_request_tasks: HashMap::new(),
            remote_gh_availability: HashMap::new(),
            gh_available: None,
            gh_environment: Arc::default(),
            gh_availability_check: None,
            pull_request_refresh: None,
            _pull_request_poll: cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(PULL_REQUEST_POLL_INTERVAL)
                        .await;
                    let refreshed = this.update_in(cx, |this, window, cx| {
                        if window.is_window_active() {
                            this.refresh_worktree_pull_requests(true, cx);
                        }
                    });
                    if refreshed.is_err() {
                        break;
                    }
                }
            }),
            deleting_worktree_paths: Rc::default(),
            prunable_worktree_paths: HashSet::new(),
            creating_prompted_thread: false,
            empty_workspace_to_close: None,
            window_last_active: window.is_window_active().then(std::time::Instant::now),
            worktree_group_order: Vec::new(),
            collapsed_worktree_groups: HashSet::new(),
            projectless_collapsed: false,
            coordinators_collapsed: false,
            collapsed_coordinators: HashSet::new(),
            automations_collapsed: false,
            multi_root_worktree_groups: Vec::new(),
            multi_root_worktree_groups_unchecked: false,
            initial_scan_shown: false,
            multi_root_worktree_groups_check: None,
            unlisted_worktrees_check: None,
            unlisted_worktrees_kept_open: HashSet::new(),
            regenerating_titles: HashMap::new(),
            suppress_next_rename_edit: false,

            thread_last_accessed: HashMap::new(),
            terminal_last_accessed: HashMap::new(),
            thread_switcher: None,
            _thread_switcher_subscriptions: Vec::new(),
            pending_thread_activation: None,
            live_thread_statuses: HashMap::new(),
            draft_kinds: HashMap::new(),
            view: SidebarView::default(),
            restoring_tasks: HashMap::new(),
            recent_projects_popover_handle: PopoverMenuHandle::default(),
            project_header_menu_handles: HashMap::new(),
            worktree_header_menu_handles: HashMap::new(),
            _subscriptions: Vec::new(),
            _draft_editor_observations: Vec::new(),
            update_task: None,
            import_banners_use_verbose_labels: None,
            cross_channel_import_channels: Vec::new(),
        }
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        cx.emit(workspace::SidebarEvent::SerializeNeeded);
    }

    fn is_group_collapsed(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        self.multi_workspace
            .upgrade()
            .and_then(|mw| {
                mw.read(cx)
                    .group_state_by_key(key, cx)
                    .map(|state| !state.expanded)
            })
            .unwrap_or(false)
    }

    fn set_group_expanded(&self, key: &ProjectGroupKey, expanded: bool, cx: &mut Context<Self>) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                if let Some(state) = multi_workspace.group_state_by_key_mut(key, cx) {
                    state.expanded = expanded;
                }
                multi_workspace.serialize(cx);
            });
        }
    }

    fn is_active_workspace(&self, workspace: &Entity<Workspace>, cx: &App) -> bool {
        self.multi_workspace
            .upgrade()
            .map_or(false, |mw| mw.read(cx).workspace() == workspace)
    }

    fn subscribe_to_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        if project.read(cx).is_via_collab() {
            return;
        }

        cx.subscribe_in(
            &project,
            window,
            |this, project, event, _window, cx| match event {
                ProjectEvent::WorktreeAdded(_)
                | ProjectEvent::WorktreeRemoved(_)
                | ProjectEvent::WorktreeOrderChanged => {
                    this.schedule_update_entries(false, cx);
                }
                ProjectEvent::WorktreePathsChanged { old_worktree_paths } => {
                    this.move_entry_paths(project, old_worktree_paths, cx);
                    this.schedule_update_entries(false, cx);
                }
                _ => {}
            },
        )
        .detach();

        if let Some(client) = project.read(cx).remote_client() {
            cx.subscribe(&client, |this, client, event, cx| {
                if matches!(event, remote::RemoteClientEvent::Reconnected) {
                    this.closed_group_worktree_tasks
                        .retain(|_, (source, _)| *source != Some(client.entity_id()));
                    this.schedule_update_entries(false, cx);
                }
            })
            .detach();
        }

        let scan_wait = project
            .read(cx)
            .worktree_store()
            .read(cx)
            .wait_for_initial_scan();
        cx.spawn(async move |this, cx| {
            scan_wait.await;
            this.update(cx, |this, cx| this.update_entries(cx)).ok();
        })
        .detach();

        let git_store = workspace.read(cx).project().read(cx).git_store().clone();
        cx.subscribe_in(
            &git_store,
            window,
            |this, _, event: &project::git_store::GitStoreEvent, window, cx| {
                let project::git_store::GitStoreEvent::RepositoryUpdated(_, event, _) = event
                else {
                    return;
                };
                match event {
                    project::git_store::RepositoryEvent::GitWorktreeListChanged => {
                        this.clean_up_unlisted_worktrees(window, cx);
                        this.schedule_update_entries(false, cx);
                    }
                    project::git_store::RepositoryEvent::HeadChanged => {
                        this.schedule_update_entries(false, cx);
                        this.schedule_pull_request_refresh(cx);
                    }
                    project::git_store::RepositoryEvent::BranchListChanged => {
                        this.schedule_pull_request_refresh(cx);
                    }
                    _ => {}
                }
            },
        )
        .detach();

        cx.subscribe_in(
            workspace,
            window,
            move |this, workspace, event: &workspace::Event, window, cx| match event {
                workspace::Event::PanelAdded(view) => {
                    if let Ok(agent_panel) = view.clone().downcast::<AgentPanel>() {
                        this.subscribe_to_agent_panel(workspace, &agent_panel, window, cx);
                        this.schedule_update_entries(false, cx);
                    }
                }
                workspace::Event::WorktreeCreationChanged => cx.notify(),
                _ => {}
            },
        )
        .detach();

        self.observe_docks(workspace, cx);

        if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
            self.subscribe_to_agent_panel(workspace, &agent_panel, window, cx);
        }
    }

    fn move_entry_paths(
        &mut self,
        project: &Entity<project::Project>,
        old_paths: &WorktreePaths,
        cx: &mut Context<Self>,
    ) {
        if project.read(cx).is_via_collab() {
            return;
        }

        let new_paths = project.read(cx).worktree_paths(cx);
        let old_folder_paths = old_paths.folder_path_list().clone();

        let added_pairs: Vec<_> = new_paths
            .ordered_pairs()
            .filter(|(main, folder)| {
                !old_paths
                    .ordered_pairs()
                    .any(|(old_main, old_folder)| old_main == *main && old_folder == *folder)
                    || old_paths.delta_clone(folder) != new_paths.delta_clone(folder)
            })
            .map(|(main, folder)| {
                (
                    main.clone(),
                    folder.clone(),
                    new_paths.delta_clone(folder).cloned(),
                )
            })
            .collect();

        let new_folder_paths = new_paths.folder_path_list();
        let removed_folder_paths: Vec<PathBuf> = old_folder_paths
            .paths()
            .iter()
            .filter(|p| !new_folder_paths.paths().contains(p))
            .cloned()
            .collect();

        if added_pairs.is_empty() && removed_folder_paths.is_empty() {
            return;
        }

        let remote_connection = project.read(cx).remote_connection_options(cx).cloned();
        // The rows of the old roots move to the new ones, so the old group would
        // linger empty. It is saved again if another workspace still has those roots.
        let saved_group_count = self.multi_root_worktree_groups.len();
        self.multi_root_worktree_groups.retain(|(key, paths)| {
            key.host().map(|host| host.identity())
                != remote_connection.as_ref().map(|host| host.identity())
                || paths.folder_path_list().paths() != old_folder_paths.paths()
        });
        if self.multi_root_worktree_groups.len() != saved_group_count {
            self.serialize(cx);
        }
        let apply_path_changes = |paths: &mut WorktreePaths| {
            for (main_path, folder_path, clone) in &added_pairs {
                paths.add_path(main_path, folder_path);
                paths.set_delta_clone(folder_path, clone.clone());
            }
            for path in &removed_folder_paths {
                paths.remove_folder_path(path);
            }
        };
        // Empty local paths are shared by unrelated folderless sessions in every window.
        if !old_folder_paths.is_empty() || remote_connection.is_some() {
            ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
                store.change_worktree_paths(
                    &old_folder_paths,
                    remote_connection.as_ref(),
                    &apply_path_changes,
                    store_cx,
                );
            });
        }
        TerminalThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            store.change_worktree_paths(
                &old_folder_paths,
                remote_connection.as_ref(),
                &apply_path_changes,
                store_cx,
            );
        });
    }

    fn move_saved_entries_of_open_checkouts(
        &mut self,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let projects = multi_workspace
            .read(cx)
            .workspaces()
            .map(|workspace| workspace.read(cx).project().clone())
            .collect::<Vec<_>>();
        for project in projects {
            let git_worktree_paths = project.read(cx).git_worktree_paths(cx);
            if git_worktree_paths != project.read(cx).worktree_paths(cx) {
                self.move_entry_paths(&project, &git_worktree_paths, cx);
            }
        }
    }

    fn subscribe_to_agent_panel(
        &mut self,
        workspace: &Entity<Workspace>,
        agent_panel: &Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = workspace.downgrade();
        cx.subscribe_in(
            agent_panel,
            window,
            move |this, agent_panel, event: &AgentPanelEvent, window, cx| match event {
                AgentPanelEvent::ActiveViewChanged
                | AgentPanelEvent::ActiveViewFocused
                | AgentPanelEvent::EntryChanged => {
                    this.sync_active_entry_from_panel(agent_panel, cx);
                    this.schedule_update_entries(false, cx);
                }
                AgentPanelEvent::TerminalCloseRequested { metadata } => {
                    if let Some(workspace) = workspace.upgrade() {
                        let workspace = ThreadEntryWorkspace::Open(workspace);
                        this.close_terminal(metadata, &workspace, window, cx);
                    }
                }
                AgentPanelEvent::ThreadInteracted { thread_id } => {
                    this.record_thread_interacted(thread_id, cx);
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();
    }

    fn sync_active_entry_from_active_workspace(&mut self, cx: &App) {
        let panel = self
            .active_workspace(cx)
            .and_then(|ws| ws.read(cx).panel::<AgentPanel>(cx));
        if let Some(panel) = panel {
            self.sync_active_entry_from_panel(&panel, cx);
        }
    }

    /// When switching workspaces, the active panel may still be showing
    /// a thread that was archived from a different workspace. In that
    /// case, create a fresh draft so the panel has valid content and
    /// `active_entry` can point at it.
    fn replace_archived_panel_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let Some(thread_id) = panel.read(cx).active_thread_id(cx) else {
            return;
        };
        let is_archived = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .is_some_and(|m| m.archived);
        if is_archived {
            self.create_new_thread(&workspace, window, cx);
        }
    }

    /// Syncs `active_entry` from the agent panel's current state.
    /// Called from `ActiveViewChanged` — the panel has settled into its
    /// new view, so we can safely read it without race conditions.
    ///
    /// Also resolves `pending_thread_activation` when the panel's
    /// active thread matches the pending activation.
    fn sync_active_entry_from_panel(&mut self, agent_panel: &Entity<AgentPanel>, cx: &App) -> bool {
        let Some(active_workspace) = self.active_workspace(cx) else {
            return false;
        };

        // Only sync when the event comes from the active workspace's panel.
        let is_active_panel = active_workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|p| p == *agent_panel);
        if !is_active_panel {
            return false;
        }

        let panel = agent_panel.read(cx);

        if let Some(pending_thread_id) = self.pending_thread_activation {
            let panel_thread_id = panel
                .active_conversation_view()
                .map(|cv| cv.read(cx).parent_id());

            if panel_thread_id == Some(pending_thread_id) {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: pending_thread_id,
                    session_id,
                    workspace: active_workspace,
                });
                self.pending_thread_activation = None;
                return true;
            }
            // Pending activation not yet resolved — keep current active_entry.
            return false;
        }

        if let Some(terminal_id) = panel.active_terminal_id() {
            self.active_entry = Some(ActiveEntry::Terminal {
                terminal_id,
                workspace: active_workspace,
            });
        } else if let Some(thread_id) = panel.active_thread_id(cx) {
            let is_archived = ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .is_some_and(|m| m.archived);
            if !is_archived {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    workspace: active_workspace,
                });
            }
        } else {
            self.active_entry = None;
        }

        false
    }

    fn observe_docks(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        let docks: Vec<_> = workspace
            .read(cx)
            .all_docks()
            .into_iter()
            .cloned()
            .collect();
        let workspace = workspace.downgrade();
        for dock in docks {
            let workspace = workspace.clone();
            cx.observe(&dock, move |this, _dock, cx| {
                let Some(workspace) = workspace.upgrade() else {
                    return;
                };
                if !this.is_active_workspace(&workspace, cx) {
                    return;
                }

                cx.notify();
            })
            .detach();
        }
    }

    fn open_workspace_for_group(
        &mut self,
        project_group_key: &ProjectGroupKey,
        path_list: PathList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let host = project_group_key.host().cloned();
        let provisional_key = provisional_group_for_paths(project_group_key, &path_list);
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |_this, cx| {
            let result = task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            result?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_workspace_and_create_entry(
        &mut self,
        project_group_key: &ProjectGroupKey,
        path_list: PathList,
        target: NewEntryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let host = project_group_key.host().cloned();
        let provisional_key = provisional_group_for_paths(project_group_key, &path_list);
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let notification_workspace = active_workspace.downgrade();

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let workspace = task.await?;
            Self::ensure_agent_panel(&workspace.downgrade(), cx).await?;
            this.update_in(cx, |this, window, cx| match target {
                NewEntryTarget::LastCreatedKind => this.create_new_entry(&workspace, window, cx),
                NewEntryTarget::Terminal => this.create_new_terminal(&workspace, window, cx),
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(notification_workspace, window, cx);
    }

    /// Rebuilds the sidebar contents from current workspace and thread state.
    ///
    /// Iterates [`MultiWorkspace::project_group_keys`] to determine project
    /// groups, then populates thread entries from the metadata store and
    /// merges live thread info from active agent panels.
    ///
    /// Aim for a single forward pass over workspaces and threads plus an
    /// O(T log T) sort. Avoid adding extra scans over the data.
    ///
    /// Properties:
    ///
    /// - Should always show every workspace in the multiworkspace
    ///     - If you have no threads, and two workspaces for the worktree and the main workspace, make sure at least one is shown
    /// - Should always show every thread, associated with each workspace in the multiworkspace
    /// - After every build_contents, our "active" state should exactly match the current workspace's, current agent panel's current thread.
    fn rebuild_contents(&mut self, cx: &App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let query = self.filter_editor.read(cx).text(cx);
        let notified = mem::take(&mut self.contents.notified_threads);
        let rebuilt = self.collect_contents(multi_workspace.read(cx), query, false, notified, cx);
        self.thread_last_accessed
            .retain(|id, _| rebuilt.thread_ids.contains(id));
        self.terminal_last_accessed
            .retain(|id, _| rebuilt.terminal_ids.contains(id));
        self.live_thread_statuses = rebuilt.live_statuses;
        self.contents = rebuilt.contents;
    }

    fn collect_contents(
        &self,
        multi_workspace: &MultiWorkspace,
        query: String,
        expand_projects: bool,
        mut notified_threads: HashSet<ThreadId>,
        cx: &App,
    ) -> RebuiltSidebar {
        let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
        let active_workspace = Some(multi_workspace.workspace().clone());

        let agent_server_store = workspaces
            .first()
            .map(|ws| ws.read(cx).project().read(cx).agent_server_store().clone());

        let old_statuses = &self.live_thread_statuses;

        let mut entries = Vec::new();
        let mut managed = Vec::new();
        let mut notified_terminals: HashSet<TerminalId> = HashSet::new();
        let mut new_live_statuses = HashMap::new();
        let mut current_session_ids: HashSet<acp::SessionId> = HashSet::new();
        let mut current_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut current_terminal_ids: HashSet<TerminalId> = HashSet::new();
        let mut project_header_indices: Vec<usize> = Vec::new();
        let all_workspaces = self.all_workspaces(cx);
        let mut active_agent_paths = HashSet::new();
        let mut live_threads_by_group =
            HashMap::<ProjectGroupKey, HashMap<ThreadId, ActiveThreadInfo>>::new();
        for workspace in &all_workspaces {
            let group = live_threads_by_group
                .entry(workspace.read(cx).project_group_key(cx))
                .or_default();
            let mut has_active_agent = false;
            for info in all_thread_infos_for_workspace(workspace, cx) {
                has_active_agent |= is_busy(info.status);
                // A second window may have an idle copy of the same session.
                if !group
                    .get(&info.thread_id)
                    .is_some_and(|current| is_busy(current.status))
                {
                    group.insert(info.thread_id, info);
                }
            }
            if has_active_agent {
                active_agent_paths.extend(
                    workspace
                        .read(cx)
                        .root_paths(cx)
                        .into_iter()
                        .map(|path| path.to_path_buf()),
                );
            }
        }
        let mut seen_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut seen_terminal_ids: HashSet<TerminalId> = HashSet::new();

        let has_open_projects = workspaces
            .iter()
            .any(|ws| !workspace_path_list(ws, cx).paths().is_empty());

        let resolve_agent_icon = |agent_id: &AgentId| -> (IconName, Option<SharedString>) {
            let agent = Agent::from(agent_id.clone());
            let icon = match agent {
                Agent::NativeAgent => IconName::ZedAgent,
                Agent::Custom { .. } => IconName::Terminal,

                _ => IconName::ZedAgent,
            };
            let icon_from_external_svg = agent_server_store
                .as_ref()
                .and_then(|store| store.read(cx).agent_icon(&agent_id));
            (icon, icon_from_external_svg)
        };

        let mut groups = multi_workspace.project_groups(cx);
        if expand_projects && !multi_workspace.active_workspace_is_retained() {
            // The editor can have a project before the sidebar pins its first group.
            let active = multi_workspace.workspace();
            let key = multi_workspace.project_group_key_for_workspace(active, cx);
            if !key.path_list().is_empty() && !groups.iter().any(|group| group.key == key) {
                groups.push(workspace::ProjectGroup {
                    key,
                    workspaces: vec![active.clone()],
                    expanded: true,
                });
            }
        }
        let mut live_notified_terminal_ids: HashSet<TerminalId> = HashSet::new();
        for workspace in &workspaces {
            if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                live_notified_terminal_ids.extend(
                    agent_panel
                        .read(cx)
                        .terminals(cx)
                        .into_iter()
                        .filter_map(|terminal| terminal.has_notification.then_some(terminal.id)),
                );
            }
        }

        let path_detail_map =
            ProjectGroupKey::path_detail_map(groups.iter().map(|group| &group.key));
        let hidden_worktree_paths: HashSet<WorktreeLocation> = self
            .deleting_worktree_paths
            .borrow()
            .iter()
            .cloned()
            .chain(
                self.prunable_worktree_paths
                    .iter()
                    .map(|path| WorktreeLocation::new(None, path)),
            )
            .collect();

        let mut branches_by_host = HashMap::<_, HashMap<PathBuf, SharedString>>::new();
        for (location, worktrees) in &self.closed_group_worktrees {
            let branches = branches_by_host.entry(location.host.clone()).or_default();
            for worktree in worktrees {
                if let Some(branch) = worktree.branch_name() {
                    branches
                        .entry(worktree.path.clone())
                        .or_insert_with(|| branch.to_owned().into());
                }
            }
        }

        for ws in &workspaces {
            let project = ws.read(cx).project().read(cx);
            let host = project
                .remote_connection_options(cx)
                .map(|options| options.identity().into_owned());
            let branch_by_path = branches_by_host.entry(host).or_insert_with(HashMap::new);
            for repo in project.repositories(cx).values() {
                let snapshot = repo.read(cx).snapshot();
                for linked_wt in snapshot.linked_worktrees() {
                    if let Some(branch) = linked_wt.branch_name() {
                        branch_by_path
                            .entry(linked_wt.path.clone())
                            .or_insert_with(|| branch.to_owned().into());
                    }
                }
                if let Some(branch) = &snapshot.branch {
                    branch_by_path.insert(
                        snapshot.work_directory_abs_path.to_path_buf(),
                        SharedString::from(Arc::<str>::from(branch.name())),
                    );
                } else if snapshot.head_commit.is_some() {
                    branch_by_path.remove(snapshot.work_directory_abs_path.as_ref());
                }
            }
        }

        let thread_store = ThreadMetadataStore::global(cx);
        let mut owners = HashMap::new();
        for group in &groups {
            for root in group.key.path_list().paths() {
                let location = WorktreeLocation::new(group.key.host(), root);
                if group.key.path_list().paths().len() == 1 {
                    owners.insert(location, &group.key);
                } else {
                    owners.entry(location).or_insert(&group.key);
                }
            }
        }
        let mut claimed = HashSet::new();
        for group in groups
            .iter()
            .filter(|group| group.key.path_list().paths().len() > 1)
        {
            let mut claim = |path: &Path| {
                claimed.insert(WorktreeLocation::new(group.key.host(), path));
            };
            for workspace in &group.workspaces {
                for root in workspace.read(cx).root_paths(cx) {
                    claim(&root);
                }
            }
            for row in thread_store
                .read(cx)
                .entries_for_main_worktree_path(group.key.path_list(), group.key.host())
            {
                for root in row.folder_paths().paths() {
                    claim(root);
                }
            }
            for (_, paths) in self
                .multi_root_worktree_groups
                .iter()
                .filter(|(key, _)| key.matches_identity(&group.key))
            {
                for root in paths.folder_path_list().paths() {
                    claim(root);
                }
            }
        }

        let mut has_projectless_threads = false;
        let projectless_group = workspace::ProjectGroup {
            key: ProjectGroupKey::new(None, PathList::default()),
            workspaces: all_workspaces
                .iter()
                .filter(|workspace| {
                    let project = workspace.read(cx).project().read(cx);
                    project.is_local() && project.visible_worktrees(cx).next().is_none()
                })
                .cloned()
                .collect(),
            expanded: true,
        };
        let empty_branches = HashMap::new();
        let separate_managed = query.is_empty() && !expand_projects && coordinators::any(cx);
        let mut listed_coordinators = HashSet::new();
        if separate_managed {
            let store = thread_store.read(cx);
            for group in std::iter::once(&projectless_group).chain(&groups) {
                let (paths, host) = (group.key.path_list(), group.key.host());
                listed_coordinators.extend(
                    store
                        .entries_for_main_worktree_path(paths, host)
                        .chain(store.entries_for_path(paths, host))
                        .map(|metadata| metadata.thread_id)
                        .filter(|id| coordinators::is_coordinator(*id, cx)),
                );
            }
        }
        // A worker whose coordinator has no row would otherwise be listed nowhere.
        let listed_under_coordinators = |id: ThreadId| {
            separate_managed
                && (coordinators::is_coordinator(id, cx)
                    || coordinators::owner(id, cx)
                        .is_some_and(|owner| listed_coordinators.contains(&owner)))
        };
        for group in std::iter::once(&projectless_group).chain(&groups) {
            let group_key = &group.key;
            let group_workspaces = &group.workspaces;
            let host = group_key
                .host()
                .map(|options| options.identity().into_owned());
            let branch_by_path = branches_by_host.get(&host).unwrap_or(&empty_branches);

            let workspace_by_path_list: HashMap<PathList, &Entity<Workspace>> = group_workspaces
                .iter()
                .map(|ws| (workspace_path_list(ws, cx), ws))
                .collect();
            let resolve_workspace = |folder_paths: &PathList| -> ThreadEntryWorkspace {
                workspace_by_path_list
                    .get(folder_paths)
                    .map(|ws| ThreadEntryWorkspace::Open((*ws).clone()))
                    .unwrap_or_else(|| ThreadEntryWorkspace::Closed {
                        folder_paths: folder_paths.clone(),
                        project_group_key: group_key.clone(),
                    })
            };
            let mut linked_roots = std::collections::BTreeMap::new();
            for root in group_key.path_list().ordered_paths() {
                let location = WorktreeLocation::new(group_key.host(), root);
                if owners.get(&location).copied() != Some(group_key) {
                    continue;
                }
                let mut add_checkout = |path: &Path| {
                    if !group_key
                        .path_list()
                        .paths()
                        .iter()
                        .any(|main| main == path)
                        && !claimed.contains(&WorktreeLocation::new(group_key.host(), path))
                    {
                        linked_roots.insert(path.to_path_buf(), root);
                    }
                };
                if group_key.path_list().paths().len() == 1 {
                    for workspace in group_workspaces {
                        if workspace.read(cx).visible_worktrees(cx).count() == 1 {
                            for snapshot in root_repository_snapshots(workspace, cx) {
                                add_checkout(&snapshot.work_directory_abs_path);
                                for worktree in snapshot.linked_worktrees() {
                                    if !worktree.is_main && !worktree.is_bare {
                                        add_checkout(&worktree.path);
                                    }
                                }
                            }
                        }
                    }
                }
                for worktree in self
                    .closed_group_worktrees
                    .get(&location)
                    .into_iter()
                    .flatten()
                {
                    if !worktree.is_main && !worktree.is_bare {
                        add_checkout(&worktree.path);
                    }
                }
            }
            let linked_worktree_path_lists = linked_roots
                .keys()
                .map(|path| PathList::new(std::slice::from_ref(path)))
                .collect::<Vec<_>>();
            let make_terminal_entry =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    let worktrees =
                        worktree_info_from_thread_paths(&metadata.worktree_paths, branch_by_path);
                    let has_notification =
                        live_notified_terminal_ids.contains(&metadata.terminal_id);
                    TerminalEntry {
                        metadata,
                        workspace,
                        worktrees,
                        has_notification,
                        highlight_positions: Vec::new(),
                    }
                };

            let mut terminals = Vec::new();
            let terminal_store = TerminalThreadMetadataStore::global(cx);
            let group_host = group_key.host();
            let mut push_terminal_metadata =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    if !seen_terminal_ids.insert(metadata.terminal_id) {
                        return;
                    }
                    terminals.push(make_terminal_entry(metadata, workspace));
                };
            for row in terminal_store
                .read(cx)
                .entries_for_main_worktree_path(group_key.path_list(), group_host)
                .cloned()
            {
                let workspace = resolve_workspace(row.folder_paths());
                push_terminal_metadata(row, workspace);
            }
            for row in terminal_store
                .read(cx)
                .entries_for_path(group_key.path_list(), group_host)
                .cloned()
            {
                let workspace = resolve_workspace(row.folder_paths());
                push_terminal_metadata(row, workspace);
            }
            for ws in group_workspaces {
                let ws_paths = workspace_path_list(ws, cx);
                if ws_paths.paths().is_empty() {
                    continue;
                }
                for row in terminal_store
                    .read(cx)
                    .entries_for_path(&ws_paths, group_host)
                    .cloned()
                {
                    push_terminal_metadata(row, ThreadEntryWorkspace::Open(ws.clone()));
                }
            }
            for worktree_path_list in &linked_worktree_path_lists {
                for row in terminal_store
                    .read(cx)
                    .entries_for_path(worktree_path_list, group_host)
                    .cloned()
                {
                    push_terminal_metadata(
                        row,
                        ThreadEntryWorkspace::Closed {
                            folder_paths: worktree_path_list.clone(),
                            project_group_key: group_key.clone(),
                        },
                    );
                }
            }
            current_terminal_ids.extend(
                terminals
                    .iter()
                    .map(|terminal| terminal.metadata.terminal_id),
            );
            notified_terminals.extend(terminals.iter().filter_map(|terminal| {
                terminal
                    .has_notification
                    .then_some(terminal.metadata.terminal_id)
            }));
            let projectless = group_key.path_list().is_empty();
            let label = if projectless {
                "No Project".into()
            } else {
                multi_workspace
                    .group_state_by_key(group_key, cx)
                    .and_then(|state| state.custom_name.clone())
                    .unwrap_or_else(|| group_key.display_name(&path_detail_map))
            };

            let fallback_label = label.clone();

            let is_collapsed = !expand_projects && self.is_group_collapsed(group_key, cx);
            let should_load_threads = !is_collapsed || !query.is_empty();

            let is_active = active_workspace
                .as_ref()
                .is_some_and(|active| group_workspaces.contains(active));

            let live_threads = live_threads_by_group.remove(group_key).unwrap_or_default();
            let project_statuses = live_threads
                .iter()
                .filter(|(id, _)| !listed_under_coordinators(**id))
                .map(|(_, info)| info.status);
            let has_running_threads = project_statuses
                .clone()
                .any(|status| status == AgentThreadStatus::Running);
            let waiting_thread_count = project_statuses
                .filter(|status| *status == AgentThreadStatus::WaitingForConfirmation)
                .count();
            let mut threads: Vec<Arc<ThreadEntry>> = Vec::new();
            let group_host = group_key.host();

            if should_load_threads || coordinators::any(cx) {
                let thread_store = ThreadMetadataStore::global(cx);

                let make_thread_entry =
                    |row: ThreadMetadata, workspace: ThreadEntryWorkspace| -> Arc<ThreadEntry> {
                        let (icon, icon_from_external_svg) = resolve_agent_icon(&row.agent_id);
                        let worktrees =
                            worktree_info_from_thread_paths(&row.worktree_paths, branch_by_path);
                        // Start drafts as `WithContent`; the post-processing
                        // pass below downgrades them to `Empty` if no draft
                        // label can be derived.
                        let draft = row.is_draft().then_some(DraftKind::WithContent);
                        Arc::new(ThreadEntry {
                            metadata: row,
                            icon,
                            icon_from_external_svg,
                            status: AgentThreadStatus::default(),
                            workspace,
                            is_live: false,
                            is_background: false,
                            is_title_generating: false,
                            draft,
                            highlight_positions: Vec::new(),
                            worktrees,
                            diff_stats: DiffStats::default(),
                        })
                    };

                // Main code path: one query per group via main_worktree_paths.
                // The main_worktree_paths column is set on all new threads and
                // points to the group's canonical paths regardless of which
                // linked worktree the thread was opened in.
                for row in thread_store
                    .read(cx)
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace = resolve_workspace(row.folder_paths());
                    threads.push(make_thread_entry(row, workspace));
                }

                // Legacy threads did not have `main_worktree_paths` populated, so they
                // must be queried by their `folder_paths`.

                // Load any legacy threads for the main worktrees of this project group.
                for row in thread_store
                    .read(cx)
                    .entries_for_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace = if projectless {
                        group_workspaces
                            .iter()
                            .find(|workspace| {
                                workspaces.contains(workspace)
                                    && workspace_owns_thread(workspace, row.thread_id, cx)
                            })
                            .map(|workspace| ThreadEntryWorkspace::Open(workspace.clone()))
                            .unwrap_or_else(|| ThreadEntryWorkspace::Closed {
                                folder_paths: PathList::default(),
                                project_group_key: group_key.clone(),
                            })
                    } else {
                        resolve_workspace(row.folder_paths())
                    };
                    threads.push(make_thread_entry(row, workspace));
                }

                // Also surface any thread whose `folder_paths` equals
                // one of this group's open workspaces' root paths.
                // The three lookups above can all miss when the
                // thread's stored `main_worktree_paths` disagree with
                // the group key (for example, a stale row whose main
                // paths equal its folder paths for a linked-worktree
                // workspace). The thread will be rewritten into the
                // correct shape the next time `handle_conversation_event`
                // fires, but until then the sidebar should still show
                // it under the group whose workspace it actually
                // belongs to.
                for ws in group_workspaces {
                    let ws_paths = workspace_path_list(ws, cx);
                    if ws_paths.paths().is_empty() {
                        continue;
                    }
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(&ws_paths, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Open(ws.clone()),
                        ));
                    }
                }

                // Load any legacy threads for any single linked worktree of this project group.
                for worktree_path_list in &linked_worktree_path_lists {
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(worktree_path_list, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Closed {
                                folder_paths: worktree_path_list.clone(),
                                project_group_key: group_key.clone(),
                            },
                        ));
                    }
                }

                // A project on another host may know the same agent by another name.
                let fallback_workspace = group_workspaces.first().or_else(|| {
                    workspaces.iter().find(|workspace| {
                        workspace
                            .read(cx)
                            .project()
                            .read(cx)
                            .remote_connection_options(cx)
                            .map(|options| options.identity())
                            == group_host.map(|options| options.identity())
                    })
                });
                for thread in &mut threads {
                    if thread.draft.is_none() {
                        continue;
                    }
                    if let Some((label, kind)) = draft_display_label_for_thread_metadata(
                        &thread.metadata,
                        &thread.workspace,
                        fallback_workspace,
                        cx,
                    ) {
                        let thread = Arc::make_mut(thread);
                        thread.metadata.title = Some(label);
                        thread.draft = Some(kind);
                    }
                }
                threads.retain(|thread| thread.draft.is_none() || thread.metadata.title.is_some());

                for thread in &mut threads {
                    let thread_id = thread.metadata.thread_id;
                    if thread.metadata.session_id.is_some()
                        && let Some(info) = live_threads.get(&thread_id)
                    {
                        Arc::make_mut(thread).apply_active_info(info);
                        new_live_statuses.insert(thread_id, info.status);
                    }

                    let is_active_thread = self.active_entry.as_ref().is_some_and(|entry| {
                        entry.is_active_thread(&thread.metadata.thread_id)
                            && active_workspace
                                .as_ref()
                                .is_some_and(|active| active == entry.workspace())
                    });

                    if thread.status == AgentThreadStatus::Completed
                        && !is_active_thread
                        && old_statuses.get(&thread_id) == Some(&AgentThreadStatus::Running)
                    {
                        notified_threads.insert(thread.metadata.thread_id);
                    }

                    if is_active_thread && !thread.is_background {
                        notified_threads.remove(&thread.metadata.thread_id);
                    }
                }

                threads.sort_by(|a, b| {
                    let a_time = Self::thread_display_time(&a.metadata);
                    let b_time = Self::thread_display_time(&b.metadata);
                    b_time.cmp(&a_time)
                });
            } else {
                for (thread_id, info) in live_threads {
                    new_live_statuses.insert(thread_id, info.status);
                    if info.status == AgentThreadStatus::Completed
                        && old_statuses.get(&thread_id) == Some(&AgentThreadStatus::Running)
                    {
                        notified_threads.insert(thread_id);
                    }
                }

                if is_active
                    && let Some(ActiveEntry::Thread { thread_id, .. }) = self.active_entry.as_ref()
                {
                    notified_threads.remove(thread_id);
                }
            }

            let mut worker_worktree_paths = HashSet::new();
            if separate_managed {
                for thread in &threads {
                    let id = thread.metadata.thread_id;
                    if coordinators::managed(id, cx) {
                        current_thread_ids.insert(id);
                        managed.push((label.clone(), thread.clone()));
                    }
                }
                threads.retain(|thread| {
                    let id = thread.metadata.thread_id;
                    let listed_under_coordinators = listed_under_coordinators(id);
                    if listed_under_coordinators && !coordinators::is_coordinator(id, cx) {
                        worker_worktree_paths.extend(
                            thread
                                .worktrees
                                .iter()
                                .filter(|worktree| worktree.kind == WorktreeKind::Linked)
                                .map(|worktree| worktree.full_path.clone()),
                        );
                    }
                    !listed_under_coordinators
                });
                if !should_load_threads {
                    threads.clear();
                }
            }
            if projectless {
                has_projectless_threads = !threads.is_empty();
                let section_matches =
                    query.is_empty() || fuzzy_match_positions(&query, &label).is_some();
                for mut thread in threads {
                    if !section_matches {
                        let Some(positions) =
                            fuzzy_match_positions(&query, &thread.metadata.display_title())
                        else {
                            continue;
                        };
                        Arc::make_mut(&mut thread).highlight_positions = positions;
                    }
                    current_thread_ids.insert(thread.metadata.thread_id);
                    if !self.projectless_collapsed || !query.is_empty() {
                        entries.push(ListEntry::Thread(thread));
                    }
                }
                continue;
            }

            let has_visible_rows = !threads.is_empty() || !terminals.is_empty();
            let has_stored_thread_rows = !should_load_threads && !has_visible_rows && {
                let store = ThreadMetadataStore::global(cx).read(cx);
                store
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .any(|metadata| {
                        let workspace = resolve_workspace(metadata.folder_paths());
                        thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                    })
                    || store
                        .entries_for_path(group_key.path_list(), group_host)
                        .any(|metadata| {
                            let workspace = resolve_workspace(metadata.folder_paths());
                            thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                        })
            };
            let has_threads = has_visible_rows || has_stored_thread_rows;

            if !query.is_empty() {
                let workspace_highlight_positions =
                    fuzzy_match_positions(&query, &label).unwrap_or_default();
                let workspace_matched = !workspace_highlight_positions.is_empty();

                let mut matched_threads: Vec<Arc<ThreadEntry>> = Vec::new();
                for mut thread in threads {
                    let mut worktree_matched = false;
                    {
                        let thread = Arc::make_mut(&mut thread);
                        let title = thread.metadata.display_title();
                        if let Some(positions) = fuzzy_match_positions(&query, title.as_ref()) {
                            thread.highlight_positions = positions;
                        }
                        for worktree in &mut thread.worktrees {
                            let Some(name) = worktree.worktree_name.as_ref() else {
                                continue;
                            };
                            if let Some(positions) = fuzzy_match_positions(&query, name) {
                                worktree.highlight_positions = positions;
                                worktree_matched = true;
                            }
                        }
                    }
                    if workspace_matched
                        || !thread.highlight_positions.is_empty()
                        || worktree_matched
                    {
                        matched_threads.push(thread);
                    }
                }

                let mut matched_terminals: Vec<TerminalEntry> = Vec::new();
                for mut terminal in terminals {
                    let mut terminal_matched = false;
                    let terminal_title = terminal.metadata.display_title();
                    if let Some(positions) = fuzzy_match_positions(&query, terminal_title.as_ref())
                    {
                        terminal.highlight_positions = positions;
                        terminal_matched = true;
                    }
                    let mut worktree_matched = false;
                    for worktree in &mut terminal.worktrees {
                        let Some(name) = worktree.worktree_name.as_ref() else {
                            continue;
                        };
                        if let Some(positions) = fuzzy_match_positions(&query, name) {
                            worktree.highlight_positions = positions;
                            worktree_matched = true;
                        }
                    }
                    if workspace_matched || terminal_matched || worktree_matched {
                        matched_terminals.push(terminal);
                    }
                }

                if matched_threads.is_empty() && matched_terminals.is_empty() && !workspace_matched
                {
                    continue;
                }

                // Check for notifications: threads that completed while not active.
                let has_thread_notifications = matched_threads
                    .iter()
                    .any(|t| notified_threads.contains(&t.metadata.thread_id));
                let has_terminal_notifications = matched_terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: workspace_highlight_positions,
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                Self::push_entries_by_display_time(
                    &mut entries,
                    matched_terminals,
                    matched_threads,
                    group_key,
                    fallback_label,
                    Vec::new(),
                    &worker_worktree_paths,
                    branch_by_path,
                    &self.worktree_pull_requests,
                    &self.worktree_group_order,
                    &HashSet::new(),
                    &hidden_worktree_paths,
                    &active_agent_paths,
                    &notified_threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            } else {
                let has_terminal_notifications = terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                // When collapsed, threads aren't loaded into `threads`, so we
                // query the store for thread IDs to check notifications and
                // to prevent the retain below from purging them.
                let has_thread_notifications = if threads.is_empty() && !notified_threads.is_empty()
                {
                    let thread_store = ThreadMetadataStore::global(cx);
                    let store = thread_store.read(cx);
                    let group_thread_ids = store
                        .entries_for_main_worktree_path(group_key.path_list(), group_host)
                        .chain(store.entries_for_path(group_key.path_list(), group_host))
                        .map(|m| m.thread_id)
                        .collect::<HashSet<_>>();
                    current_thread_ids.extend(group_thread_ids.iter());
                    group_thread_ids
                        .iter()
                        .any(|id| notified_threads.contains(id) && !listed_under_coordinators(*id))
                } else {
                    threads
                        .iter()
                        .any(|t| notified_threads.contains(&t.metadata.thread_id))
                };

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: Vec::new(),
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                if is_collapsed {
                    continue;
                }

                // Rows are grouped by their first root in its original order.
                let ordered_roots: Vec<&PathBuf> = group_key.path_list().ordered_paths().collect();
                let known_worktrees = match ordered_roots.as_slice() {
                    [] => vec![KnownWorktree {
                        path: SharedString::default(),
                        roots: vec![SharedString::default()],
                        label: fallback_label.clone(),
                        is_linked: false,
                        extra_worktrees: Vec::new(),
                    }],
                    [main_path, other_roots @ ..] => {
                        let main = KnownWorktree {
                            path: SharedString::from(main_path.display().to_string()),
                            roots: ordered_roots
                                .iter()
                                .map(|root| SharedString::from(root.display().to_string()))
                                .collect(),
                            label: main_path.file_name().map_or_else(
                                || fallback_label.clone(),
                                |name| SharedString::from(name.to_string_lossy().into_owned()),
                            ),
                            is_linked: false,
                            extra_worktrees: other_roots
                                .iter()
                                .map(|root| {
                                    (
                                        root.file_name().map_or_else(
                                            || fallback_label.clone(),
                                            |name| {
                                                SharedString::from(
                                                    name.to_string_lossy().into_owned(),
                                                )
                                            },
                                        ),
                                        branch_by_path.get(root.as_path()).cloned(),
                                    )
                                })
                                .collect(),
                        };
                        let linked = linked_roots.iter().map(|(path, owner)| {
                            let style = if group_key.host().is_some()
                                && PathStyle::Windows.is_absolute(owner)
                            {
                                PathStyle::Windows
                            } else if group_key.host().is_some() {
                                PathStyle::Unix
                            } else {
                                PathStyle::local()
                            };
                            let short_name =
                                project::linked_worktree_short_name(owner, path, style)
                                    .unwrap_or_default();
                            let label = if other_roots.is_empty() {
                                short_name
                            } else {
                                format!(
                                    "{} / {short_name}",
                                    style
                                        .file_name(owner)
                                        .unwrap_or(owner.as_os_str())
                                        .to_string_lossy()
                                )
                                .into()
                            };
                            KnownWorktree {
                                path: SharedString::from(path.display().to_string()),
                                roots: vec![SharedString::from(path.display().to_string())],
                                label,
                                is_linked: true,
                                extra_worktrees: Vec::new(),
                            }
                        });
                        let saved = self
                            .multi_root_worktree_groups
                            .iter()
                            .filter(|(key, _)| key.matches_identity(group_key))
                            .filter_map(|(_, paths)| {
                                let worktrees =
                                    worktree_info_from_thread_paths(paths, branch_by_path);
                                let first = worktrees.first()?;
                                Some(KnownWorktree {
                                    path: first.full_path.clone(),
                                    roots: worktrees
                                        .iter()
                                        .map(|worktree| worktree.full_path.clone())
                                        .collect(),
                                    label: first.worktree_name.clone()?,
                                    is_linked: paths
                                        .ordered_pairs()
                                        .any(|(main_path, folder_path)| main_path != folder_path),
                                    extra_worktrees: worktrees
                                        .iter()
                                        .skip(1)
                                        .filter_map(|worktree| {
                                            Some((
                                                worktree.worktree_name.clone()?,
                                                worktree.branch_name.clone(),
                                            ))
                                        })
                                        .collect(),
                                })
                            });
                        std::iter::once(main).chain(linked).chain(saved).collect()
                    }
                };

                Self::push_entries_by_display_time(
                    &mut entries,
                    terminals,
                    threads,
                    group_key,
                    fallback_label,
                    known_worktrees,
                    &worker_worktree_paths,
                    branch_by_path,
                    &self.worktree_pull_requests,
                    &self.worktree_group_order,
                    &self.collapsed_worktree_groups,
                    &hidden_worktree_paths,
                    &active_agent_paths,
                    &notified_threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            }
        }

        notified_threads.retain(|id| current_thread_ids.contains(id));

        RebuiltSidebar {
            thread_ids: current_thread_ids,
            terminal_ids: current_terminal_ids,
            live_statuses: new_live_statuses,
            contents: SidebarContents {
                managed,
                entries,
                notified_threads,
                notified_terminals,
                project_header_indices,
                has_open_projects,
                has_projectless_threads,
            },
        }
    }

    fn schedule_update_entries(&mut self, select_first_after_update: bool, cx: &mut Context<Self>) {
        if self.update_task.is_some() && !select_first_after_update {
            return;
        }

        self.update_task = Some(cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.update_task = None;
                this.update_entries(cx);
                if select_first_after_update {
                    this.select_first_entry();
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Rebuilds the sidebar's visible entries from already-cached state.
    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        if !multi_workspace.read(cx).multi_workspace_enabled(cx) {
            return;
        }

        self.move_saved_entries_of_open_checkouts(&multi_workspace, cx);
        regroup_unused_legacy_delta_project_groups(&multi_workspace, cx);

        let had_notifications = self.has_notifications(cx);
        let previous_fixed_count = self.contents.visible_projectless_thread_count();
        let previous_shapes: Vec<EntryShape> =
            self.entry_shapes(multi_workspace.read(cx), cx).collect();

        self.fetch_closed_group_worktrees(false, cx);
        self.rebuild_contents(cx);
        for (_, thread) in &self.contents.managed {
            if matches!(thread.workspace, ThreadEntryWorkspace::Open(_))
                && let [worktree] = thread.worktrees.as_slice()
                && let Some(branch) = &worktree.branch_name
            {
                coordinators::remember_branch(thread.metadata.thread_id, branch, cx);
            }
        }
        let saved_multi_root_groups = self.save_multi_root_worktree_groups(cx);
        if saved_multi_root_groups {
            // The new groups get their headers.
            self.rebuild_contents(cx);
        }
        if (!self.has_filter_query(cx) && self.save_new_worktree_group_positions())
            || saved_multi_root_groups
        {
            self.serialize(cx);
        }
        self.refresh_refilled_draft_times(cx);
        self.refresh_draft_editor_observations(cx);

        if let Some(selected) = self.selection.and_then(|ix| previous_shapes.get(ix)) {
            let selection = self
                .entry_shapes(multi_workspace.read(cx), cx)
                .position(|entry| selected.same_entry(&entry));
            self.selection = selection;
        }
        // Preserve measurements for unchanged entries so sticky headers do not flicker.
        self.apply_list_state_diff(
            &previous_shapes[previous_fixed_count..],
            multi_workspace.read(cx),
            cx,
        );

        self.refresh_worktree_pull_requests(false, cx);

        if had_notifications != self.has_notifications(cx) {
            multi_workspace.update(cx, |_, cx| {
                cx.notify();
            });
        }

        cx.notify();
    }

    /// Keeps the last successful listing for a root until live Git state or a new listing replaces it.
    fn fetch_closed_group_worktrees(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let groups = multi_workspace.read(cx).project_groups(cx);
        let mut roots = HashMap::new();
        for group in &groups {
            for root in group.key.path_list().paths() {
                roots.insert(
                    WorktreeLocation::new(group.key.host(), root),
                    group.key.host().cloned(),
                );
            }
        }
        self.closed_group_worktree_tasks
            .retain(|location, _| roots.contains_key(location));
        if multi_workspace.read(cx).project_groups_restored(cx) {
            self.closed_group_worktrees
                .retain(|location, _| roots.contains_key(location));
            if cx.has_global::<DiscoveryConnections>() {
                cx.global_mut::<DiscoveryConnections>()
                    .0
                    .retain(|host, _| roots.keys().any(|root| root.host.as_ref() == Some(host)));
            }
        }
        let mut clients = HashMap::new();
        let mut changed = false;
        for workspace in self.all_workspaces(cx) {
            let project = workspace.read(cx).project().read(cx);
            let host = project.remote_connection_options(cx);
            if let Some(options) = host
                && let Some(client) = project.remote_client()
                && client.read(cx).connection_state() == remote::ConnectionState::Connected
            {
                clients.insert(options.identity().into_owned(), client);
            }
            for snapshot in root_repository_snapshots(&workspace, cx) {
                if snapshot.branch.is_none() && snapshot.head_commit.is_none() {
                    continue;
                }
                let root = snapshot.linked_worktree_anchor_path();
                let location = WorktreeLocation::new(host, root);
                if !roots.contains_key(&location) {
                    continue;
                }
                let current = git::repository::Worktree {
                    path: snapshot.work_directory_abs_path.to_path_buf(),
                    ref_name: snapshot
                        .branch
                        .as_ref()
                        .map(|branch| branch.ref_name.clone()),
                    sha: snapshot
                        .head_commit
                        .as_ref()
                        .map(|commit| commit.sha.clone())
                        .unwrap_or_default(),
                    is_main: snapshot.work_directory_abs_path.as_ref() == root,
                    is_bare: false,
                    is_prunable: false,
                };
                self.closed_group_worktree_tasks.remove(&location);
                roots.remove(&location);
                if self
                    .closed_group_worktrees
                    .get(&location)
                    .and_then(|listing| listing.split_last())
                    != Some((&current, snapshot.linked_worktrees()))
                {
                    let mut worktrees = snapshot.linked_worktrees().to_vec();
                    worktrees.push(current);
                    changed |= location.host.is_some();
                    self.closed_group_worktrees.insert(location, worktrees);
                }
            }
        }
        if changed {
            self.serialize(cx);
        }
        let fs = multi_workspace
            .read(cx)
            .workspace()
            .read(cx)
            .app_state()
            .fs
            .clone();
        if refresh || mem::take(&mut self.multi_root_worktree_groups_unchecked) {
            let local_groups: Vec<WorktreePaths> = self
                .multi_root_worktree_groups
                .iter()
                .filter(|(key, _)| key.host().is_none())
                .map(|(_, paths)| paths.clone())
                .collect();
            let fs = fs.clone();
            self.multi_root_worktree_groups_check = (!local_groups.is_empty()).then(|| {
                cx.spawn(async move |this, cx| {
                    let mut deleted = Vec::new();
                    for paths in local_groups {
                        let mut exists = true;
                        for folder_path in paths.folder_path_list().paths() {
                            exists &= fs.is_dir(folder_path).await;
                        }
                        if !exists {
                            deleted.push(paths);
                        }
                    }
                    if deleted.is_empty() {
                        return;
                    }
                    this.update(cx, |this, cx| {
                        this.multi_root_worktree_groups.retain(|(key, paths)| {
                            key.host().is_some() || !deleted.contains(paths)
                        });
                        this.serialize(cx);
                        this.update_entries(cx);
                    })
                    .ok();
                })
            });
        }
        for (location, options) in roots {
            match options.as_ref() {
                None | Some(RemoteConnectionOptions::Ssh(_)) => {}
                #[cfg(test)]
                Some(RemoteConnectionOptions::Mock(_)) => {}
                _ => continue,
            }
            let client = location
                .host
                .as_ref()
                .and_then(|host| clients.get(host))
                .cloned();
            let source = client.as_ref().map(|client| client.entity_id());
            if self
                .closed_group_worktree_tasks
                .get(&location)
                .is_some_and(|(previous, task)| {
                    *previous == source && (!refresh || !task.is_ready())
                })
            {
                continue;
            }
            let listing = if let Some(options) = options {
                let connection = if let Some(client) = client {
                    futures::FutureExt::shared(Task::ready(Some(client)))
                } else {
                    if fs.is_fake() && matches!(options, RemoteConnectionOptions::Ssh(_)) {
                        continue;
                    }
                    DiscoveryConnections::connection(options, cx)
                };
                let path = location.path.clone();
                cx.spawn(async move |_, cx| {
                    let client = connection.await?;
                    let request = client.read_with(cx, |client, _| {
                        client
                            .proto_client()
                            .request(rpc::proto::ListProjectWorktrees {
                                project_id: rpc::proto::REMOTE_SERVER_PROJECT_ID,
                                root: path.to_string_lossy().into_owned(),
                                include_ancestors: false,
                            })
                    });
                    let response = gpui::FutureExt::with_timeout(
                        request,
                        std::time::Duration::from_secs(30),
                        cx.background_executor(),
                    )
                    .await
                    .log_err()?
                    .log_err()?;
                    Some(
                        response
                            .worktrees
                            .iter()
                            .map(project::git_store::proto_to_worktree)
                            .collect(),
                    )
                })
            } else {
                let fs = fs.clone();
                let path = location.path.clone();
                cx.background_spawn(async move {
                    project::git_store::list_project_worktrees(fs.as_ref(), &path, false)
                        .await
                        .log_err()
                })
            };
            self.closed_group_worktree_tasks.insert(
                location.clone(),
                (
                    source,
                    cx.spawn(async move |this, cx| {
                        let Some(worktrees) = listing.await else {
                            return;
                        };
                        this.update(cx, |this, cx| {
                            if this.closed_group_worktrees.get(&location) != Some(&worktrees) {
                                let persist = location.host.is_some();
                                if persist {
                                    this.multi_root_worktree_groups.retain(|(key, paths)| {
                                        key.host().map(|options| options.identity())
                                            != location.host
                                            || paths.ordered_pairs().all(|(main, folder)| {
                                                main != &location.path
                                                    || main == folder
                                                    || worktrees
                                                        .iter()
                                                        .any(|entry| entry.path == *folder)
                                            })
                                    });
                                }
                                this.closed_group_worktrees.insert(location, worktrees);
                                if persist {
                                    this.serialize(cx);
                                }
                                this.update_entries(cx);
                            }
                        })
                        .ok();
                    }),
                ),
            );
        }
    }

    fn schedule_pull_request_refresh(&mut self, cx: &mut Context<Self>) {
        if self.pull_request_refresh.is_some() {
            return;
        }
        self.pull_request_refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(PULL_REQUEST_REFRESH_DEBOUNCE)
                .await;
            this.update(cx, |this, cx| {
                this.pull_request_refresh = None;
                this.refresh_worktree_pull_requests(true, cx);
            })
            .ok();
        }));
    }

    fn refresh_worktree_pull_requests(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let targets: HashMap<WorktreeLocation, SharedString> = self
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::WorktreeHeader {
                    pull_request_targets,
                    ..
                } => Some(pull_request_targets),
                _ => None,
            })
            .flatten()
            .cloned()
            .chain(
                self.contents
                    .managed
                    .iter()
                    .flat_map(|(_, thread)| thread.pull_request_targets()),
            )
            .collect();
        // Results are kept: a filter or a collapsed project only hides their headers.
        self.worktree_pull_request_tasks
            .retain(|path, _| targets.contains_key(path));
        if targets.is_empty() {
            return;
        }
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        if workspace.read(cx).app_state().fs.is_fake() {
            return;
        }

        if targets.keys().any(|target| target.host.is_none())
            && self.gh_available.is_none()
            && self.gh_availability_check.is_none()
        {
            // Zed's own PATH lacks `gh` until the login shell environment has loaded.
            let environment = workspace
                .read(cx)
                .project()
                .read(cx)
                .environment()
                .clone()
                .update(cx, |environment, cx| environment.default_environment(cx));
            self.gh_availability_check = Some(cx.spawn(async move |this, cx| {
                let environment: Arc<HashMap<String, String>> =
                    Arc::new(environment.await.into_iter().flatten().collect());
                let available = cx
                    .background_spawn({
                        let environment = environment.clone();
                        async move { gh_is_authenticated(&environment).await }
                    })
                    .await;
                this.update(cx, |this, cx| {
                    this.gh_availability_check = None;
                    this.gh_available = Some(available);
                    this.gh_environment = environment;
                    if available {
                        this.refresh_worktree_pull_requests(false, cx);
                    }
                })
                .ok();
            }));
        }

        for (path, branch) in targets {
            if !self.should_lookup_pull_request(
                &path,
                &branch,
                refresh,
                cx.background_executor().now(),
            ) {
                continue;
            }
            let lookup = if let Some(host) = &path.host {
                let client = multi_workspace.read(cx).workspaces().find_map(|workspace| {
                    let project = workspace.read(cx).project().read(cx);
                    let client = project.remote_client()?;
                    (project.remote_connection_options(cx)?.identity() == *host
                        && client.read(cx).connection_state() == remote::ConnectionState::Connected)
                        .then_some(client)
                });
                let Some(client) = client else {
                    self.worktree_pull_request_tasks.remove(&path);
                    self.record_pull_request_lookup(path, branch, Ok(None), cx);
                    continue;
                };
                cx.background_spawn(client.read(cx).proto_client().request(
                    rpc::proto::GetWorktreePullRequest {
                        project_id: rpc::proto::REMOTE_SERVER_PROJECT_ID,
                        worktree_path: path.path.to_string_lossy().into_owned(),
                    },
                ))
            } else {
                if self.gh_available != Some(true) {
                    continue;
                }
                let environment = self.gh_environment.clone();
                let path = path.path.clone();
                cx.background_spawn(async move {
                    project::git_store::lookup_worktree_pull_request(&path, &environment).await
                })
            };
            self.worktree_pull_request_tasks.insert(
                path.clone(),
                (
                    branch.clone(),
                    cx.spawn(async move |this, cx| {
                        let result = lookup.await;
                        this.update(cx, |this, cx| {
                            this.finish_pull_request_lookup(path, branch, result, cx);
                        })
                        .ok();
                    }),
                ),
            );
        }
    }

    fn should_lookup_pull_request(
        &self,
        location: &WorktreeLocation,
        branch: &SharedString,
        refresh: bool,
        now: std::time::Instant,
    ) -> bool {
        if self
            .worktree_pull_request_tasks
            .get(location)
            .is_some_and(|(running, _)| running == branch)
            || (!refresh
                && self
                    .worktree_pull_requests
                    .get(location)
                    .is_some_and(|cached| cached.branch == *branch))
        {
            return false;
        }
        let Some(host) = &location.host else {
            return true;
        };
        match self.remote_gh_availability.get(host) {
            Some(RemoteGhAvailability::Available) => true,
            Some(RemoteGhAvailability::RetryAfter(deadline)) if now < *deadline => false,
            // The first lookup doubles as a probe for all worktrees on this host.
            _ => !self
                .worktree_pull_request_tasks
                .keys()
                .any(|target| target != location && target.host.as_ref() == Some(host)),
        }
    }

    fn finish_pull_request_lookup(
        &mut self,
        path: WorktreeLocation,
        branch: SharedString,
        result: anyhow::Result<rpc::proto::GetWorktreePullRequestResponse>,
        cx: &mut Context<Self>,
    ) {
        self.worktree_pull_request_tasks.remove(&path);
        let mut resume_host = false;
        if let Some(host) = &path.host {
            if result
                .as_ref()
                .is_ok_and(|response| response.gh_unavailable)
            {
                let deadline = cx.background_executor().now() + std::time::Duration::from_secs(300);
                self.remote_gh_availability
                    .insert(host.clone(), RemoteGhAvailability::RetryAfter(deadline));
                self.worktree_pull_request_tasks
                    .retain(|target, _| target.host.as_ref() != Some(host));
                self.worktree_pull_requests
                    .retain(|target, _| target.host.as_ref() != Some(host));
            } else {
                resume_host = !matches!(
                    self.remote_gh_availability
                        .insert(host.clone(), RemoteGhAvailability::Available),
                    Some(RemoteGhAvailability::Available)
                );
            }
        }
        let result = result.and_then(|response| {
            response
                .pull_request_json
                .map(|json| {
                    parse_gh_pull_request(&json)
                        .ok_or_else(|| anyhow::anyhow!("unexpected gh pr view output"))
                })
                .transpose()
        });
        self.record_pull_request_lookup(path, branch, result, cx);
        if resume_host {
            self.refresh_worktree_pull_requests(false, cx);
        }
    }

    fn record_pull_request_lookup(
        &mut self,
        path: WorktreeLocation,
        branch: SharedString,
        result: anyhow::Result<Option<PullRequest>>,
        cx: &mut Context<Self>,
    ) {
        let cached = self.worktree_pull_requests.get(&path);
        // A failed lookup counts as no pull request, so that a stale one is never shown.
        let pull_request = result.unwrap_or_else(|error| {
            let already_failed = cached
                .is_some_and(|cached| cached.branch == branch && cached.pull_request.is_none());
            if !already_failed {
                log::warn!("Pull request lookup for {branch} in {path:?} failed: {error:#}");
            }
            None
        });
        let pull_request = WorktreePullRequest {
            branch,
            pull_request,
        };
        if cached != Some(&pull_request) {
            self.worktree_pull_requests.insert(path, pull_request);
            self.schedule_update_entries(false, cx);
        }
    }

    /// Splices only the changed entry range, leaving unchanged item measurements intact.
    fn apply_list_state_diff(
        &mut self,
        previous_shapes: &[EntryShape],
        multi_workspace: &MultiWorkspace,
        cx: &App,
    ) {
        let mut new_iter = self
            .entry_shapes(multi_workspace, cx)
            .skip(self.contents.visible_projectless_thread_count());
        let mut prefix_len = 0;
        let leading_new = loop {
            match (previous_shapes.get(prefix_len), new_iter.next()) {
                (Some(prev), Some(next)) if *prev == next => prefix_len += 1,
                (None, None) => return,
                (_, leading) => break leading,
            }
        };

        let new_tail: Vec<EntryShape> = leading_new.into_iter().chain(new_iter).collect();
        let prev_tail = &previous_shapes[prefix_len..];
        let suffix_len = prev_tail
            .iter()
            .rev()
            .zip(new_tail.iter().rev())
            .take_while(|(prev, next)| prev == next)
            .count();

        let old_changed = prefix_len..previous_shapes.len() - suffix_len;
        let new_changed_count = new_tail.len() - suffix_len;
        self.list_state.splice(old_changed, new_changed_count);
    }

    fn entry_shapes<'a>(
        &'a self,
        multi_workspace: &'a MultiWorkspace,
        cx: &'a App,
    ) -> impl Iterator<Item = EntryShape> + 'a {
        self.contents.entries.iter().map(move |entry| match entry {
            ListEntry::ProjectHeader {
                key, has_threads, ..
            } => EntryShape::ProjectHeader {
                key: key.clone(),
                has_threads: *has_threads,
                is_collapsed: multi_workspace
                    .group_state_by_key(key, cx)
                    .map(|state| !state.expanded)
                    .unwrap_or(false),
            },
            ListEntry::WorktreeHeader {
                id,
                has_rows,
                is_collapsed,
                ..
            } => EntryShape::WorktreeHeader {
                id: id.clone(),
                has_rows: *has_rows,
                is_collapsed: *is_collapsed,
            },
            ListEntry::Thread(thread) => EntryShape::Thread(thread.metadata.thread_id),
            ListEntry::Terminal(terminal) => EntryShape::Terminal(terminal.metadata.terminal_id),
        })
    }

    /// Detects drafts that just went from empty back to having content and
    /// refreshes their interaction time to now, so a re-filled draft sorts to
    /// the top of the list instead of falling back to its original creation time.
    fn refresh_refilled_draft_times(&mut self, cx: &mut Context<Self>) {
        let mut new_kinds: HashMap<ThreadId, DraftKind> = HashMap::new();
        let mut refilled: Vec<ThreadId> = Vec::new();

        for entry in &self.contents.entries {
            let ListEntry::Thread(thread) = entry else {
                continue;
            };
            let Some(kind) = thread.draft else {
                continue;
            };
            let thread_id = thread.metadata.thread_id;

            if kind == DraftKind::WithContent
                && self.draft_kinds.get(&thread_id) == Some(&DraftKind::Empty)
            {
                refilled.push(thread_id);
            }
            new_kinds.insert(thread_id, kind);
        }
        self.draft_kinds = new_kinds;

        if refilled.is_empty() {
            return;
        }

        let now = Utc::now();

        ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            for thread_id in refilled {
                store.update_interacted_at(&thread_id, now, store_cx);
            }
        });
    }

    /// Re-establishes subscriptions to each visible draft's message editor
    /// so we rebuild entries (and their displayed titles) as the user types.
    fn refresh_draft_editor_observations(&mut self, cx: &mut Context<Self>) {
        self._draft_editor_observations.clear();
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let draft_conversation_views: Vec<Entity<agent_ui::ConversationView>> = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(|ws| ws.read(cx).panel::<AgentPanel>(cx))
            .flat_map(|panel| panel.read(cx).conversation_views())
            .collect();

        for cv in draft_conversation_views {
            if let Some(thread_view) = cv.read(cx).active_thread() {
                let editor = thread_view.read(cx).message_editor.clone();
                self._draft_editor_observations.push(cx.subscribe(
                    &editor,
                    |this, _editor, event, cx| match event {
                        MessageEditorEvent::Edited => this.schedule_update_entries(false, cx),
                        _ => (),
                    },
                ));
            }
            // Also subscribe to the ConversationView itself so that editor
            // replacements during lifecycle transitions (Loading →
            // Connected) re-wire the editor observation above.
            self._draft_editor_observations.push(cx.subscribe(
                &cv,
                |this, _cv, _event: &StateChange, cx| {
                    this.schedule_update_entries(false, cx);
                },
            ));
        }
    }

    fn select_first_entry(&mut self) {
        self.selection = self
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Thread(_) | ListEntry::Terminal(_)))
            .or_else(|| {
                if self.contents.entries.is_empty() {
                    None
                } else {
                    Some(0)
                }
            });
    }

    fn render_list_entry(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.contents.entries.get(ix) else {
            return div().into_any_element();
        };
        let is_focused = self.focus_handle.is_focused(window);
        // is_selected means the keyboard selector is here.
        let is_selected = is_focused && self.selection == Some(ix);

        let projectless_count = self.contents.visible_projectless_thread_count();
        let is_group_header_after_first =
            ix > projectless_count && matches!(entry, ListEntry::ProjectHeader { .. });

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|active| active.matches_entry(entry));

        let rendered = match entry {
            ListEntry::ProjectHeader {
                key,
                label,
                highlight_positions,
                has_running_threads,
                waiting_thread_count,
                has_notifications,
                is_active: is_active_group,
                has_threads,
            } => {
                self.project_header_menu_handles.entry(ix).or_default();
                self.render_project_header(
                    ix,
                    false,
                    key,
                    label,
                    highlight_positions,
                    *has_running_threads,
                    *waiting_thread_count,
                    *has_notifications,
                    *is_active_group,
                    is_selected,
                    *has_threads,
                    // has_active_draft,
                    cx,
                )
            }
            ListEntry::WorktreeHeader { .. } => {
                self.worktree_header_menu_handles.entry(ix).or_default();
                self.render_worktree_header(ix, is_selected, cx)
            }
            ListEntry::Thread(thread) => self.render_thread(ix, thread, is_active, is_selected, cx),
            ListEntry::Terminal(terminal) => {
                self.render_terminal(ix, terminal, is_active, is_selected, cx)
            }
        };

        if ix < projectless_count {
            return rendered;
        }

        // The line marks the edge of the group the dragged group lands on.
        let rendered = match self.drop_line_for_entry(ix) {
            Some(at_bottom) => div()
                .relative()
                .w_full()
                .child(rendered)
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .h(px(2.))
                        .map(|line| {
                            if at_bottom {
                                line.bottom_0()
                            } else {
                                line.top_0()
                            }
                        })
                        .bg(cx.theme().colors().drop_target_border),
                )
                .into_any_element(),
            None => rendered,
        };

        if is_group_header_after_first {
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(rendered)
                .into_any_element()
        } else if let Some(group_key) = self.group_key_for_entry(ix) {
            // Rows below a header accept drops for their group, so a group
            // can be reordered without aiming at another header.
            let worktree_group_id = match entry {
                ListEntry::Thread(_) | ListEntry::Terminal(_) => {
                    self.worktree_group_id_for_entry(ix)
                }
                ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. } => None,
            };
            div()
                .w_full()
                .child(rendered)
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedProjectHeader, _window, cx| {
                        this.drop_project_header(dragged, &group_key, cx);
                    }),
                )
                .when_some(worktree_group_id, |this, worktree_group_id| {
                    this.on_drop(cx.listener(
                        move |this, dragged: &DraggedWorktreeHeader, _window, cx| {
                            this.move_worktree_group(&dragged.id, &worktree_group_id, cx);
                        },
                    ))
                })
                .into_any_element()
        } else {
            rendered
        }
    }

    fn group_key_for_entry(&self, ix: usize) -> Option<ProjectGroupKey> {
        self.contents
            .entries
            .get(..ix)?
            .iter()
            .rev()
            .find_map(|entry| match entry {
                ListEntry::ProjectHeader { key, .. } => Some(key.clone()),
                _ => None,
            })
    }

    fn worktree_group_id_for_entry(&self, ix: usize) -> Option<SharedString> {
        self.contents
            .entries
            .get(..=ix)?
            .iter()
            .rev()
            .find_map(|entry| match entry {
                ListEntry::WorktreeHeader { id, .. } => Some(Some(id.clone())),
                ListEntry::ProjectHeader { .. } => Some(None),
                ListEntry::Thread(_) | ListEntry::Terminal(_) => None,
            })?
    }

    /// Whether a reorder drop line is drawn on this entry, and if so whether on its bottom edge.
    /// A group dropped below its target lands after the target's last row.
    fn drop_line_for_entry(&self, ix: usize) -> Option<bool> {
        let entries = &self.contents.entries;
        let entry = entries.get(ix)?;
        let next = entries.get(ix + 1);
        if let Some((target, lands_below)) = &self.project_drop_target {
            let is_target_header =
                matches!(entry, ListEntry::ProjectHeader { key, .. } if key == target);
            if !*lands_below {
                if is_target_header {
                    return Some(false);
                }
            } else if matches!(next, None | Some(ListEntry::ProjectHeader { .. }))
                && (is_target_header
                    || (!matches!(entry, ListEntry::ProjectHeader { .. })
                        && self.group_key_for_entry(ix).as_ref() == Some(target)))
            {
                return Some(true);
            }
        }
        if let Some((target, lands_below)) = &self.worktree_drop_target {
            if !*lands_below {
                if matches!(entry, ListEntry::WorktreeHeader { id, .. } if id == target) {
                    return Some(false);
                }
            } else if matches!(
                next,
                None | Some(ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. })
            ) && self.worktree_group_id_for_entry(ix).as_ref() == Some(target)
            {
                return Some(true);
            }
        }
        None
    }

    fn entry_ix_at(&self, position: Point<Pixels>) -> Option<usize> {
        (0..self.list_state.item_count())
            .find(|&ix| {
                self.list_state
                    .bounds_for_item(ix)
                    .is_some_and(|bounds| bounds.contains(&position))
            })
            .map(|ix| ix + self.contents.visible_projectless_thread_count())
    }

    fn update_worktree_drop_target(
        &mut self,
        dragged_id: &SharedString,
        position: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let target = position
            .filter(|_| !self.has_filter_query(cx))
            .and_then(|position| self.entry_ix_at(position))
            .and_then(|ix| self.worktree_group_id_for_entry(ix))
            .and_then(|target_id| {
                let project = worktree_group_project(dragged_id);
                let ids: Vec<&SharedString> = worktree_group_ids(&self.contents.entries)
                    .filter(|id| worktree_group_project(id) == project)
                    .collect();
                let from = ids.iter().position(|id| *id == dragged_id)?;
                let to = ids.iter().position(|id| **id == target_id)?;
                (from != to).then_some((target_id, from < to))
            });
        if self.worktree_drop_target != target || self.project_drop_target.is_some() {
            self.worktree_drop_target = target;
            // A target left behind by an earlier drag would draw a second line.
            self.project_drop_target = None;
            cx.notify();
        }
    }

    fn drop_project_header(
        &mut self,
        dragged: &DraggedProjectHeader,
        target_key: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) {
        self.project_drop_target = None;
        if self.has_filter_query(cx) {
            return;
        }
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.move_project_group_to(&dragged.key, target_key, cx);
            });
        }
    }

    fn update_project_drop_target(
        &mut self,
        dragged_key: &ProjectGroupKey,
        position: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let hovered_key = position
            .filter(|_| !self.has_filter_query(cx))
            .and_then(|position| self.entry_ix_at(position))
            .and_then(|ix| match self.contents.entries.get(ix) {
                Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
                _ => self.group_key_for_entry(ix),
            });
        let target = hovered_key.and_then(|target_key| {
            let keys = self
                .multi_workspace
                .upgrade()?
                .read(cx)
                .project_group_keys(cx);
            let from = keys.iter().position(|key| key == dragged_key)?;
            let to = keys.iter().position(|key| *key == target_key)?;
            (from != to).then_some((target_key, from < to))
        });
        if self.project_drop_target != target || self.worktree_drop_target.is_some() {
            self.project_drop_target = target;
            // A target left behind by an earlier drag would draw a second line.
            self.worktree_drop_target = None;
            cx.notify();
        }
    }

    fn render_remote_project_icon(
        &self,
        ix: usize,
        host: Option<&RemoteConnectionOptions>,
    ) -> Option<AnyElement> {
        let remote_icon_per_type = match host? {
            RemoteConnectionOptions::Wsl(_) => IconName::Linux,
            RemoteConnectionOptions::Docker(_) => IconName::Box,
            _ => IconName::Server,
        };

        Some(
            div()
                .id(format!("remote-project-icon-{}", ix))
                .child(
                    Icon::new(remote_icon_per_type)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text("Remote Project"))
                .into_any_element(),
        )
    }

    fn header_disclosure(
        icon: IconName,
        group: SharedString,
        keep_visible: bool,
        cx: &App,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id("header-disclosure")
            .flex_none()
            // Matches the padding of the neighboring icon buttons.
            .p(DynamicSpacing::Base02.rems(cx))
            .debug_selector(|| format!("{group}-disclosure"))
            .when(!keep_visible, |this| {
                this.absolute()
                    .group_hover(group.clone(), |style| style.relative())
            })
            .child(
                div()
                    .when(!keep_visible, |this| this.visible_on_hover(group))
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted)),
            )
    }

    fn project_header_row(cx: &App) -> gpui::Div {
        h_flex()
            .h(Tab::content_height(cx))
            .w_full()
            .pl_2()
            .pr_1p5()
            .gap_px()
            .justify_between()
            .border_1()
            .border_r_2()
            .border_color(gpui::transparent_black())
    }

    fn render_project_header(
        &self,
        ix: usize,
        is_sticky: bool,
        key: &ProjectGroupKey,
        label: &SharedString,
        highlight_positions: &[usize],
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        is_focused: bool,
        has_threads: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = key.host();

        let has_filter = self.has_filter_query(cx);

        let id_prefix = if is_sticky { "sticky-" } else { "" };
        let id = SharedString::from(format!("{id_prefix}project-header-{ix}"));
        let group_name = SharedString::from(format!("{id_prefix}header-group-{ix}"));

        let is_collapsed = self.is_group_collapsed(key, cx);
        let is_creating_worktree = self.is_creating_worktree(key, cx);
        let is_menu_open = self
            .project_header_menu_handles
            .get(&ix)
            .is_some_and(|menu| menu.is_deployed());
        let disclosure_icon = if is_collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        let key_for_toggle = key.clone();
        let key_for_focus = key.clone();

        // The editor entity can only be rendered once per frame.
        let rename_editor = (!is_sticky
            && matches!(&self.rename_target, Some(RenameTarget::Project(target)) if target == key))
        .then(|| self.render_rename_title_editor(cx));

        let color = cx.theme().colors();
        let can_drag = !has_filter && rename_editor.is_none();
        let dragged_label = label.clone();

        let label = if let Some(rename_editor) = rename_editor {
            rename_editor
        } else if highlight_positions.is_empty() {
            Label::new(label.clone()).truncate().into_any_element()
        } else {
            HighlightedLabel::new(label.clone(), highlight_positions.to_vec())
                .truncate()
                .into_any_element()
        };

        let header = Self::project_header_row(cx)
            .id(id)
            .group(&group_name)
            .when(!has_filter, |this| this.cursor_pointer())
            .relative()
            .when(is_focused, |this| this.border_color(color.panel_focused_border))
            .when(!has_filter, |this| {
                this.hover(|s| s.bg(color.ghost_element_hover))
                    .group_active(&group_name, |s| s.bg(color.ghost_element_active))
            })
            .child(
                h_flex()
                    .debug_selector(|| format!("{group_name}-labels"))
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .gap_1()
                    .child(label)
                    .when_some(self.render_remote_project_icon(ix, host), |this, icon| {
                        this.child(icon)
                    })
                    .when(is_collapsed, |this| {
                        this.children(collapsed_group_status(
                            format!("{id_prefix}waiting-indicator-{ix}"),
                            has_running_threads,
                            waiting_thread_count,
                            has_notifications,
                        ))
                    })
                    .when(!has_filter, |this| {
                        this.child(Self::header_disclosure(
                            disclosure_icon,
                            group_name.clone(),
                            is_focused || is_creating_worktree,
                            cx,
                        ))
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .id("project-header-actions")
                    .when(!is_creating_worktree && !is_menu_open, |this| {
                        this.absolute().right_1p5().group_hover(&group_name, |style| {
                            style.relative().right_0()
                        })
                    })
                    .gap_px()
                    .pr(SIDEBAR_ACTION_RIGHT_INSET - px(8.))
                    .when(self.can_create_worktree(key, cx), |this| {
                        this.child(self.render_new_worktree_button(
                            ix,
                            id_prefix,
                            key,
                            &group_name,
                            is_creating_worktree,
                            cx,
                        ))
                    })
                    .child(self.render_project_header_ellipsis_menu(
                        ix,
                        id_prefix,
                        key,
                        is_active,
                        has_threads,
                        &group_name,
                        is_creating_worktree,
                        cx,
                    ))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    }),
            )
            .on_mouse_down(gpui::MouseButton::Right, {
                let menu_handle = self
                    .project_header_menu_handles
                    .get(&ix)
                    .cloned()
                    .unwrap_or_default();
                move |_, window, cx| {
                    cx.stop_propagation();
                    menu_handle.toggle(window, cx);
                }
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.modifiers().secondary(cx) {
                        this.activate_or_open_workspace_for_group(&key_for_focus, window, cx);
                    } else if !this.has_filter_query(cx)
                        && !matches!(&this.rename_target, Some(RenameTarget::Project(target)) if *target == key_for_toggle)
                    {
                        this.toggle_collapse(&key_for_toggle, window, cx);
                    }
                }),
            )
            .when(can_drag, |this| {
                let dragged_header = DraggedProjectHeader {
                    key: key.clone(),
                    label: dragged_label,
                };
                this.on_drag(dragged_header, |dragged_header, _, _, cx| {
                    cx.new(|_| dragged_header.clone())
                })
            })
            .on_drop(cx.listener({
                let key = key.clone();
                move |this, dragged: &DraggedProjectHeader, _window, cx| {
                    this.drop_project_header(dragged, &key, cx);
                }
            }))
            .block_mouse_except_scroll();

        header.into_any_element()
    }

    fn render_worktree_header(
        &self,
        ix: usize,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(ListEntry::WorktreeHeader {
            id,
            label,
            branch,
            roots,
            extra_worktrees,
            is_linked,
            has_rows,
            is_collapsed,
            previous,
            next,
            has_running_threads,
            waiting_thread_count,
            has_active_agent,
            has_notifications,
            pull_request,
            ..
        }) = self.contents.entries.get(ix).cloned()
        else {
            return div().into_any_element();
        };
        let has_filter = self.has_filter_query(cx);
        let has_sibling_groups = previous.is_some() || next.is_some();
        // Deleting a worktree out from under a running agent would break its run.
        let managed = has_active_agent
            && coordinators::any(cx)
            && self.group_key_for_entry(ix).is_some_and(|key| {
                roots.iter().any(|path| {
                    let (threads, _, _) =
                        Self::entries_in_worktree(Path::new(path.as_ref()), key.host(), cx);
                    threads.iter().any(|id| coordinators::managed(*id, cx))
                })
            });
        let can_delete = is_linked && (!has_active_agent || managed);
        let has_menu = !has_filter && (has_sibling_groups || can_delete);
        let menu_handle = self
            .worktree_header_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();
        let right_click_handle = menu_handle.clone();
        let sidebar = cx.entity();
        let group_name = SharedString::from(format!("worktree-header-{ix}"));
        let colors = cx.theme().colors();
        let dragged_header = DraggedWorktreeHeader {
            id: id.clone(),
            label: std::iter::once(label.as_ref())
                .chain(extra_worktrees.iter().map(|(name, _)| name.as_ref()))
                .collect::<Vec<_>>()
                .join(" / ")
                .into(),
        };
        let has_pull_request = pull_request.is_some();
        let action_inset = SIDEBAR_ACTION_RIGHT_INSET - px(8.);

        let header = h_flex()
            .id(("worktree-header", ix))
            .group(group_name.clone())
            .relative()
            .w_full()
            .h(Tab::content_height(cx))
            .flex_none()
            .pr_1p5()
            .border_r_2()
            .border_color(gpui::transparent_black())
            .pl(px(WORKTREE_HEADER_LEFT_PADDING))
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(is_selected, |this| this.bg(colors.ghost_element_selected))
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .min_w_0()
                            .overflow_hidden()
                            .gap_1()
                            .debug_selector(|| format!("{group_name}-labels"))
                            .child(Icon::new(IconName::GitWorktree).size(IconSize::Small))
                            .child(Label::new(label).truncate())
                            .when_some(branch, |this, branch| {
                                this.child(
                                    Label::new("•")
                                        .color(Color::Custom(colors.text_muted.opacity(0.4))),
                                )
                                .child(Icon::new(IconName::GitBranch).size(IconSize::Small))
                                .child(Label::new(branch).truncate())
                            })
                            .children(extra_worktrees.into_iter().flat_map(|(name, branch)| {
                                [
                                    Label::new("/")
                                        .color(Color::Custom(colors.text_muted.opacity(0.4)))
                                        .into_any_element(),
                                    Icon::new(IconName::GitWorktree)
                                        .size(IconSize::Small)
                                        .into_any_element(),
                                    Label::new(name).truncate().into_any_element(),
                                ]
                                .into_iter()
                                .chain(
                                    branch.into_iter().flat_map(|branch| {
                                        [
                                            Label::new("•")
                                                .color(Color::Custom(
                                                    colors.text_muted.opacity(0.4),
                                                ))
                                                .into_any_element(),
                                            Icon::new(IconName::GitBranch)
                                                .size(IconSize::Small)
                                                .into_any_element(),
                                            Label::new(branch).truncate().into_any_element(),
                                        ]
                                    }),
                                )
                            })),
                    )
                    .when(is_collapsed, |this| {
                        this.children(collapsed_group_status(
                            ("worktree-header-waiting", ix),
                            has_running_threads,
                            waiting_thread_count,
                            has_notifications,
                        ))
                    })
                    .child(
                        Self::header_disclosure(
                            if is_collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            },
                            group_name.clone(),
                            is_selected,
                            cx,
                        )
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.selection = Some(ix);
                                this.toggle_worktree_group(&id, cx);
                            }
                        })),
                    ),
            )
            .when(!has_filter || has_pull_request, |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_0p5()
                        .when(has_pull_request, |this| this.pl_0p5().pr(action_inset))
                        .when(!has_filter, |this| {
                            this.child(
                                h_flex()
                                    // Group hover only changes layout for elements with an id.
                                    .id("worktree-header-actions")
                                    .gap_0p5()
                                    .when(!has_pull_request, |this| this.pl_0p5().pr(action_inset))
                                    // Hidden buttons leave the row so the labels can use the full width.
                                    .when(!is_menu_open, |this| {
                                        this.absolute()
                                            .right_0()
                                            .group_hover(group_name.clone(), |style| {
                                                style.relative()
                                            })
                                    })
                                    // Pressing a button must not start a header drag.
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!(
                                                "worktree-header-new-thread-{ix}"
                                            )),
                                            IconName::Plus,
                                        )
                                        .icon_size(IconSize::Small)
                                        .hover_background(sidebar_action_hover_background(cx))
                                        .active_background(colors.element_active)
                                        .tooltip(Tooltip::text("New Thread In Worktree"))
                                        .when(!is_menu_open, |this| {
                                            this.visible_on_hover(group_name.clone())
                                        })
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.new_entry_in_worktree_group(
                                                    ix,
                                                    NewEntryTarget::LastCreatedKind,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .when(has_menu, |this| {
                                        this.child(
                                            PopoverMenu::new(format!("worktree-header-menu-{ix}"))
                                                .with_handle(menu_handle)
                                                .trigger(
                                                    IconButton::new(
                                                        SharedString::from(format!(
                                                            "worktree-header-ellipsis-{ix}"
                                                        )),
                                                        IconName::Ellipsis,
                                                    )
                                                    .icon_size(IconSize::Small)
                                                    .hover_background(
                                                        sidebar_action_hover_background(cx),
                                                    )
                                                    .active_background(colors.element_active)
                                                    .selected_style(ButtonStyle::Tinted(
                                                        TintColor::Accent,
                                                    ))
                                                    .when(!is_menu_open, |this| {
                                                        this.visible_on_hover(group_name.clone())
                                                    }),
                                                )
                                                .menu({
                                                    let id = id.clone();
                                                    move |window, cx| {
                                                        let sidebar = sidebar.clone();
                                                        let id = id.clone();
                                                        let previous = previous.clone();
                                                        let next = next.clone();
                                                        let has_move_entries =
                                                            previous.is_some() || next.is_some();
                                                        Some(ContextMenu::build(
                                                            window,
                                                            cx,
                                                            move |mut menu, _window, _cx| {
                                                                for (label, action, target) in [
                                                                    (
                                                                        "Move Up",
                                                                        Box::new(MoveProjectUp)
                                                                            as Box<
                                                                                dyn gpui::Action,
                                                                            >,
                                                                        previous,
                                                                    ),
                                                                    (
                                                                        "Move Down",
                                                                        Box::new(MoveProjectDown),
                                                                        next,
                                                                    ),
                                                                ] {
                                                                    let Some(target) = target
                                                                    else {
                                                                        continue;
                                                                    };
                                                                    let sidebar = sidebar.clone();
                                                                    let id = id.clone();
                                                                    menu = menu.entry(
                                                                        label,
                                                                        Some(action),
                                                                        move |_, cx| {
                                                                            sidebar.update(
                                                                                cx,
                                                                                |sidebar, cx| {
                                                                                    sidebar
                                                                            .move_worktree_group(
                                                                                &id, &target, cx,
                                                                            );
                                                                                },
                                                                            );
                                                                        },
                                                                    );
                                                                }
                                                                if can_delete {
                                                                    if has_move_entries {
                                                                        menu = menu.separator();
                                                                    }
                                                                    menu = menu.entry(
                                                                        "Delete Worktree",
                                                                        None,
                                                                        move |window, cx| {
                                                                            sidebar.update(
                                                                                cx,
                                                                                |sidebar, cx| {
                                                                                    sidebar
                                                                            .delete_worktree_group(
                                                                                &id, window, cx,
                                                                            );
                                                                                },
                                                                            );
                                                                        },
                                                                    );
                                                                }
                                                                menu
                                                            },
                                                        ))
                                                    }
                                                }),
                                        )
                                    }),
                            )
                        })
                        .when_some(pull_request, |this, pull_request| {
                            this.child(Self::render_pull_request_button(
                                format!("worktree-header-pull-request-{ix}").into(),
                                PullRequestOwner::WorktreeGroup(id.clone()),
                                pull_request.state,
                                cx,
                            ))
                        }),
                )
            })
            .when(has_menu, |this| {
                this.on_mouse_down(gpui::MouseButton::Right, move |_, window, cx| {
                    cx.stop_propagation();
                    right_click_handle.toggle(window, cx);
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selection = Some(ix);
                this.activate_worktree_header(ix, window, cx);
            }))
            .when(!has_filter, |this| {
                this.on_drag(dragged_header, |dragged_header, _, _, cx| {
                    cx.new(|_| dragged_header.clone())
                })
            })
            .on_drop(cx.listener({
                let id = id.clone();
                move |this, dragged: &DraggedWorktreeHeader, _window, cx| {
                    this.move_worktree_group(&dragged.id, &id, cx);
                }
            }));

        if is_collapsed || has_rows {
            return header.into_any_element();
        }
        v_flex()
            .w_full()
            .on_drop(
                cx.listener(move |this, dragged: &DraggedWorktreeHeader, _window, cx| {
                    this.move_worktree_group(&dragged.id, &id, cx);
                }),
            )
            .child(header)
            .child(Self::empty_section_row(
                "No threads yet",
                THREAD_LEFT_PADDING + 1.,
                cx,
            ))
            .into_any_element()
    }

    fn pull_request(&self, owner: &PullRequestOwner) -> Option<HeaderPullRequest> {
        match owner {
            PullRequestOwner::WorktreeGroup(group_id) => {
                self.contents.entries.iter().find_map(|entry| match entry {
                    ListEntry::WorktreeHeader {
                        id, pull_request, ..
                    } if id == group_id => pull_request.clone(),
                    _ => None,
                })
            }
            PullRequestOwner::Worker(id) => {
                let (_, thread) = self
                    .contents
                    .managed
                    .iter()
                    .find(|(_, thread)| thread.metadata.thread_id == *id)?;
                header_pull_request(&thread.pull_request_targets(), &self.worktree_pull_requests)
            }
        }
    }

    fn render_pull_request_button(
        id: SharedString,
        owner: PullRequestOwner,
        state: PullRequestState,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let colors = cx.theme().colors();
        let (_, state_color) = state.label_and_color(colors.terminal_ansi_magenta);
        let sidebar = cx.weak_entity();
        div()
            .relative()
            // Pressing the button must not start a header drag.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                IconButton::new(id, IconName::PullRequest)
                    .icon_size(IconSize::Small)
                    .hover_background(sidebar_action_hover_background(cx))
                    .active_background(colors.element_active)
                    .debug_selector(match owner {
                        PullRequestOwner::WorktreeGroup(_) => "worktree-header-pull-request",
                        PullRequestOwner::Worker(_) => "worker-pull-request",
                    })
                    .cursor_style(gpui::CursorStyle::Arrow)
                    .hoverable_tooltip(move |_, cx| {
                        cx.new(|_| PullRequestTooltip {
                            sidebar: sidebar.clone(),
                            owner: owner.clone(),
                        })
                        .into()
                    })
                    .on_click(|_, _, cx| cx.stop_propagation()),
            )
            .child(
                div()
                    .absolute()
                    .top_px()
                    .right_px()
                    .child(Indicator::dot().dot_size(px(5.)).color(state_color)),
            )
    }

    fn empty_section_row(message: &'static str, left_padding: f32, cx: &App) -> gpui::Div {
        h_flex()
            .pr_2()
            .pl(px(left_padding))
            .pt_1()
            .pb_2()
            .gap_1p5()
            .child(
                Icon::new(IconName::Circle)
                    .size(IconSize::Small)
                    .color(Color::Custom(
                        cx.theme().colors().icon_placeholder.opacity(0.1),
                    )),
            )
            .child(Label::new(message).color(Color::Placeholder))
    }

    fn is_creating_worktree(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        self.groups_creating_worktree.contains(key)
            || multi_workspace
                .read(cx)
                .workspaces_for_project_group(key, cx)
                .any(|workspace| {
                    workspace
                        .read(cx)
                        .active_worktree_creation()
                        .label
                        .is_some()
                })
    }

    fn can_create_worktree(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        let mut workspaces = multi_workspace
            .read(cx)
            .workspaces_for_project_group(key, cx)
            // A project still being scanned has no repositories yet, so it counts as closed.
            .filter(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                project.is_via_collab()
                    || project.worktree_store().read(cx).initial_scan_completed()
            })
            .peekable();
        if workspaces.peek().is_none() {
            let mut all_listed = true;
            for root in key.path_list().paths() {
                match self
                    .closed_group_worktrees
                    .get(&WorktreeLocation::new(key.host(), root))
                {
                    Some(worktrees) if !worktrees.is_empty() => return true,
                    None => all_listed = false,
                    _ => {}
                }
            }
            return !all_listed && (key.host().is_some() || key.path_list().paths().len() > 1);
        }
        workspaces.any(|workspace| {
            let project = workspace.read(cx).project().read(cx);
            !project.is_via_collab() && !project.repositories(cx).is_empty()
        })
    }

    fn render_new_worktree_button(
        &self,
        ix: usize,
        id_prefix: &str,
        key: &ProjectGroupKey,
        group_name: &SharedString,
        is_creating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if is_creating {
            return h_flex()
                .size_6()
                .justify_center()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .into_any_element();
        }
        let key = key.clone();
        IconButton::new(
            SharedString::from(format!("{id_prefix}project-header-new-worktree-{ix}")),
            IconName::Plus,
        )
        // A filtered header has no hover background for these to contrast with.
        .when(!self.has_filter_query(cx), |button| {
            let color = cx.theme().colors();
            button
                .hover_background(sidebar_action_hover_background(cx))
                .active_background(color.element_active)
        })
        .icon_size(IconSize::Small)
        .visible_on_hover(group_name)
        .tooltip(Tooltip::text("Create New Worktree"))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.create_worktree_for_group(&key, window, cx);
        }))
        .into_any_element()
    }

    /// Creates a worktree from the branch the worktree picker would offer first.
    async fn create_default_worktree(
        workspace: &Entity<Workspace>,
        pending_thread: Option<&Arc<workspace::PendingWorktreeThread>>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> anyhow::Result<git_ui_core::worktree_service::CreatedWorktreeWorkspace> {
        let branch_target = Self::default_worktree_branch_target(workspace, cx).await;
        let creation = cx.update(|window, cx| {
            create_worktree_in_workspace(workspace, branch_target, pending_thread, window, cx)
        })?;
        creation.await
    }

    async fn default_worktree_branch_target(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> NewWorktreeBranchTarget {
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        project
            .read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
            .await;
        // SSH announces Git repositories separately from the worktree scan.
        let pending_repository = project.update(cx, |project, cx| {
            if project.remote_client().is_none() || !project.repositories(cx).is_empty() {
                return None;
            }
            let (sender, receiver) = async_channel::bounded(1);
            let subscription = cx.subscribe(project.git_store(), move |_, _, event, _| {
                if matches!(event, project::git_store::GitStoreEvent::RepositoryAdded) {
                    sender.try_send(()).ok();
                }
            });
            Some((subscription, receiver))
        });
        if let Some((_subscription, receiver)) = pending_repository {
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(15));
            futures::future::select(Box::pin(receiver.recv()), timeout).await;
        }
        Self::wait_for_archive_workspace_metadata(workspace, cx).await;
        let repository = workspace.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            let repository = project.active_repository(cx)?;
            let current_branch = repository
                .read(cx)
                .branch
                .as_ref()
                .map(|branch| branch.name().to_string());
            Some((
                repository,
                project.repositories(cx).len() > 1,
                current_branch,
            ))
        });
        match repository {
            Some((repository, has_multiple_repositories, current_branch)) => {
                let default_branch = repository
                    .update(cx, |repository, _| repository.default_branch(true))
                    .await
                    .log_err()
                    .and_then(|default_branch| default_branch.log_err())
                    .flatten();
                worktree_create_targets(
                    has_multiple_repositories,
                    default_branch.as_deref().and_then(RemoteBranchName::parse),
                    current_branch.as_deref(),
                )
                .first()
                .map(|target| target.branch_target())
                .unwrap_or_default()
            }
            None => NewWorktreeBranchTarget::default(),
        }
    }

    fn create_worktree_for_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        self.set_group_expanded(key, true, cx);
        self.selection = None;
        self.groups_creating_worktree.insert(key.clone());
        cx.notify();

        let open_workspace = {
            let multi_workspace = multi_workspace.read(cx);
            worktree_creation_base_workspace(
                multi_workspace.workspace(),
                multi_workspace.workspaces_for_project_group(key, cx),
            )
            .cloned()
        };
        let opened_base = open_workspace.is_none() && key.host().is_none();
        let workspace_task = match open_workspace {
            Some(workspace) => Task::ready(Ok(workspace)),
            // A local base only lends its repository, so it stays out of sight.
            None if opened_base => multi_workspace.update(cx, |this, cx| {
                this.find_or_create_local_workspace(
                    key.path_list().clone(),
                    Some(key.clone()),
                    None,
                    OpenMode::Add,
                    None,
                    window,
                    cx,
                )
            }),
            None => {
                let active_workspace = multi_workspace.read(cx).workspace().clone();
                multi_workspace.update(cx, |this, cx| {
                    this.find_or_create_workspace(
                        key.path_list().clone(),
                        key.host().cloned(),
                        Some(key.clone()),
                        |options, window, cx| connect_remote(active_workspace, options, window, cx),
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })
            }
        };

        let key = key.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let workspace = workspace_task.await?;
                let created = Self::create_default_worktree(&workspace, None, cx).await;
                if opened_base {
                    cx.update(|window, cx| {
                        thread_form::close_background_workspace(
                            &multi_workspace,
                            workspace,
                            window,
                            cx,
                        )
                    })?;
                }
                let new_workspace = match created {
                    Ok(created) => created.workspace,
                    // The workspace that would have shown the failure is hidden.
                    Err(error) if opened_base => {
                        let active_workspace = multi_workspace
                            .read_with(cx, |multi_workspace, _| {
                                multi_workspace.workspace().clone()
                            });
                        cx.update(|_window, cx| {
                            show_error_toast(active_workspace, "worktree add", error, cx)
                        })?;
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                this.update_in(cx, |this, window, cx| {
                    let workspace = new_workspace.read(cx);
                    let is_agent_panel_open =
                        workspace.panel::<AgentPanel>(cx).is_some_and(|panel| {
                            workspace.all_docks().iter().any(|dock| {
                                dock.read(cx)
                                    .visible_panel()
                                    .is_some_and(|visible| visible.panel_id() == panel.entity_id())
                            })
                        });
                    if !is_agent_panel_open {
                        this.create_new_thread(&new_workspace, window, cx);
                    }
                })?;
                anyhow::Ok(())
            }
            .await;
            this.update(cx, |this, cx| {
                this.groups_creating_worktree.remove(&key);
                cx.notify();
            })
            .log_err();
            result
        })
        .detach_and_log_err(cx);
    }

    fn render_project_header_ellipsis_menu(
        &self,
        ix: usize,
        id_prefix: &str,
        project_group_key: &ProjectGroupKey,
        is_active: bool,
        has_threads: bool,
        group_name: &SharedString,
        keep_visible: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let multi_workspace = self.multi_workspace.clone();
        let project_group_key = project_group_key.clone();

        let show_multi_project_entries = multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                project_group_key.host().is_none()
                    && multi_workspace.project_group_keys(cx).len() >= 2
            })
            .unwrap_or(false);

        let this = cx.weak_entity();
        let deleting_worktree_paths = self.deleting_worktree_paths.clone();

        let trigger_id = SharedString::from(format!("{id_prefix}-ellipsis-menu-{ix}"));
        let menu_handle = self
            .project_header_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();

        PopoverMenu::new(format!("{id_prefix}project-header-menu-{ix}"))
            .with_handle(menu_handle)
            .trigger(
                IconButton::new(trigger_id, IconName::Ellipsis)
                    .when(!is_menu_open && !self.has_filter_query(cx), |button| {
                        let color = cx.theme().colors();
                        button
                            .hover_background(sidebar_action_hover_background(cx))
                            .active_background(color.element_active)
                    })
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .icon_size(IconSize::Small)
                    .when(!is_menu_open && !keep_visible, |el| {
                        el.visible_on_hover(group_name)
                    }),
            )
            .on_open(Rc::new({
                let this = this.clone();
                move |_window, cx| {
                    this.update(cx, |_, cx| cx.notify()).ok();
                }
            }))
            .menu(move |window, cx| {
                let multi_workspace = multi_workspace.clone();
                let project_group_key = project_group_key.clone();
                let this_for_menu = this.clone();

                // A worktree being deleted stays open until its state is saved.
                let open_workspaces = multi_workspace
                    .read_with(cx, |multi_workspace, cx| {
                        let deleting_worktree_paths = deleting_worktree_paths.borrow();
                        multi_workspace
                            .workspaces_for_project_group(&project_group_key, cx)
                            .filter(|workspace| {
                                !workspace.read(cx).root_paths(cx).iter().any(|root| {
                                    deleting_worktree_paths.contains(&WorktreeLocation::new(
                                        project_group_key.host(),
                                        root,
                                    ))
                                })
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                // Compute reorder state at menu-open time so it reflects the
                // most recent group ordering.
                let (group_index, total_groups) = multi_workspace
                    .read_with(cx, |multi_workspace, cx| {
                        let keys = multi_workspace.project_group_keys(cx);
                        let index = keys.iter().position(|k| k == &project_group_key);
                        (index, keys.len())
                    })
                    .unwrap_or((None, 0));
                let show_reorder_entries = total_groups >= 2;
                let can_move_up = group_index.is_some_and(|i| i > 0);
                let can_move_down = group_index.is_some_and(|i| i + 1 < total_groups);

                let active_workspace = multi_workspace
                    .read_with(cx, |multi_workspace, _cx| {
                        multi_workspace.workspace().clone()
                    })
                    .ok();
                let workspace_labels: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| workspace_menu_worktree_labels(workspace, cx))
                    .collect();
                let workspace_is_active: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| active_workspace.as_ref() == Some(workspace))
                    .collect();

                let menu =
                    ContextMenu::build_persistent(window, cx, move |menu, _window, menu_cx| {
                        let menu = menu.end_slot_action(Box::new(menu::SecondaryConfirm));
                        let weak_menu = menu_cx.weak_entity();

                        let menu = menu.when(show_multi_project_entries, |this| {
                            this.entry(
                                "Open Project in New Window",
                                Some(Box::new(workspace::MoveProjectToNewWindow)),
                                {
                                    let project_group_key = project_group_key.clone();
                                    let multi_workspace = multi_workspace.clone();
                                    move |window, cx| {
                                        multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace
                                                    .open_project_group_in_new_window(
                                                        &project_group_key,
                                                        window,
                                                        cx,
                                                    )
                                                    .detach_and_log_err(cx);
                                            })
                                            .ok();
                                    }
                                },
                            )
                        });

                        let menu = menu
                            .custom_entry(
                                {
                                    move |_window, cx| {
                                        let action = h_flex()
                                            .opacity(0.6)
                                            .children(render_modifiers(
                                                &Modifiers::secondary_key(cx),
                                                PlatformStyle::platform(),
                                                None,
                                                Some(TextSize::Default.rems(cx).into()),
                                                false,
                                            ))
                                            .child(Label::new("-click").color(Color::Muted));

                                        let label = if has_threads {
                                            "Focus Last Project"
                                        } else {
                                            "Focus Project"
                                        };

                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .gap_4()
                                            .child(
                                                Label::new(label)
                                                    .when(is_active, |s| s.color(Color::Disabled)),
                                            )
                                            .child(action)
                                            .into_any_element()
                                    }
                                },
                                {
                                    let project_group_key = project_group_key.clone();
                                    let this = this_for_menu.clone();
                                    move |window, cx| {
                                        if is_active {
                                            return;
                                        }
                                        this.update(cx, |sidebar, cx| {
                                            sidebar.activate_or_open_workspace_for_group(
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        })
                                        .ok();
                                    }
                                },
                            )
                            .selectable(!is_active);

                        let menu = menu.entry("Rename", None, {
                            let project_group_key = project_group_key.clone();
                            let weak_menu = weak_menu.clone();
                            let this = this_for_menu.clone();
                            move |window, cx| {
                                weak_menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                                this.update(cx, |sidebar, cx| {
                                    sidebar.start_renaming_project(&project_group_key, window, cx);
                                })
                                .ok();
                            }
                        });

                        let menu = if open_workspaces.is_empty() {
                            menu
                        } else {
                            let mut menu = menu.separator().header("Open Worktrees");

                            for (
                                workspace_index,
                                ((workspace, workspace_label), is_active_workspace),
                            ) in open_workspaces
                                .iter()
                                .cloned()
                                .zip(workspace_labels.iter().cloned())
                                .zip(workspace_is_active.iter().copied())
                                .enumerate()
                            {
                                let activate_multi_workspace = multi_workspace.clone();
                                let close_multi_workspace = multi_workspace.clone();
                                let activate_weak_menu = weak_menu.clone();
                                let close_weak_menu = weak_menu.clone();
                                let activate_workspace = workspace.clone();
                                let tooltip = root_paths_tooltip(
                                    &workspace.read(menu_cx).root_paths(menu_cx),
                                );

                                menu = menu.custom_entry(
                                    move |_window, _cx| {
                                        let close_multi_workspace = close_multi_workspace.clone();
                                        let close_weak_menu = close_weak_menu.clone();
                                        let close_workspace = workspace.clone();
                                        let row_group_name = SharedString::from(format!(
                                            "workspace-menu-row-{workspace_index}"
                                        ));

                                        h_flex()
                                            .group(&row_group_name)
                                            .w_full()
                                            .gap_2()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .id(("open-worktree", workspace_index))
                                                    .min_w_0()
                                                    .gap_1()
                                                    .children(
                                                        workspace_label.iter().enumerate().map(
                                                            |(label_ix, label)| {
                                                                h_flex()
                                                                    .gap_1()
                                                                    .when(label_ix > 0, |this| {
                                                                        this.child(
                                                                            Label::new("•")
                                                                                .alpha(0.25),
                                                                        )
                                                                    })
                                                                    .child(label.render())
                                                                    .into_any_element()
                                                            },
                                                        ),
                                                    )
                                                    .tooltip(Tooltip::text(tooltip.clone())),
                                            )
                                            .when(is_active_workspace, |this| {
                                                this.pr_1().child(
                                                    Icon::new(IconName::Check)
                                                        .size(IconSize::Small)
                                                        .color(Color::Accent),
                                                )
                                            })
                                            .when(!is_active_workspace, |this| {
                                                let close_multi_workspace =
                                                    close_multi_workspace.clone();
                                                let close_weak_menu = close_weak_menu.clone();
                                                let close_workspace = close_workspace.clone();

                                                this.child(
                                                    IconButton::new(
                                                        ("close-workspace", workspace_index),
                                                        IconName::Close,
                                                    )
                                                    .icon_size(IconSize::Small)
                                                    .visible_on_hover(&row_group_name)
                                                    .tooltip(Tooltip::text("Close Worktree"))
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        window.prevent_default();
                                                        close_multi_workspace
                                                            .update(cx, |multi_workspace, cx| {
                                                                multi_workspace
                                                                    .remove(
                                                                        [close_workspace.clone()],
                                                                        RemovalIntent::CloseProject,
                                                                        window,
                                                                        cx,
                                                                    )
                                                                    .detach_and_log_err(cx);
                                                            })
                                                            .ok();
                                                        close_weak_menu
                                                            .update(cx, |_, cx| {
                                                                cx.emit(DismissEvent)
                                                            })
                                                            .ok();
                                                    }),
                                                )
                                            })
                                            .into_any_element()
                                    },
                                    move |window, cx| {
                                        activate_multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace.activate(
                                                    activate_workspace.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                        defer_menu_dismissal(&activate_weak_menu, window, cx);
                                    },
                                );
                            }

                            let shows_worktree_picker = multi_workspace
                                .read_with(menu_cx, |multi_workspace, cx| {
                                    worktree_picker_workspace(
                                        multi_workspace,
                                        &project_group_key,
                                        cx,
                                    )
                                    .is_some()
                                })
                                .unwrap_or(false);
                            if shows_worktree_picker {
                                let multi_workspace = multi_workspace.clone();
                                let project_group_key = project_group_key.clone();
                                let weak_menu = weak_menu.clone();
                                menu = menu.separator();
                                menu = menu.entry("Switch Worktree…", None, move |window, cx| {
                                    let multi_workspace = multi_workspace.clone();
                                    let project_group_key = project_group_key.clone();
                                    let weak_menu = weak_menu.clone();
                                    window.defer(cx, move |window, cx| {
                                        weak_menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                                        window.defer(cx, move |window, cx| {
                                            open_worktree_picker(
                                                &multi_workspace,
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        });
                                    });
                                });
                            }

                            menu
                        };

                        let menu = menu.when(show_reorder_entries, |this| {
                            let move_up_multi_workspace = multi_workspace.clone();
                            let move_up_key = project_group_key.clone();
                            let move_up_weak_menu = weak_menu.clone();
                            let move_down_multi_workspace = multi_workspace.clone();
                            let move_down_key = project_group_key.clone();
                            let move_down_weak_menu = weak_menu.clone();

                            this.separator()
                                .when(can_move_up, |this| {
                                    this.item(
                                        ContextMenuEntry::new("Move Up")
                                            .action(Box::new(MoveProjectUp))
                                            .handler(move |window, cx| {
                                                move_up_multi_workspace
                                                    .update(cx, |mw, cx| {
                                                        mw.move_project_group_up(&move_up_key, cx);
                                                    })
                                                    .ok();
                                                defer_menu_dismissal(
                                                    &move_up_weak_menu,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                    )
                                })
                                .when(can_move_down, |this| {
                                    this.item(
                                        ContextMenuEntry::new("Move Down")
                                            .action(Box::new(MoveProjectDown))
                                            .handler(move |window, cx| {
                                                move_down_multi_workspace
                                                    .update(cx, |mw, cx| {
                                                        mw.move_project_group_down(
                                                            &move_down_key,
                                                            cx,
                                                        );
                                                    })
                                                    .ok();
                                                defer_menu_dismissal(
                                                    &move_down_weak_menu,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                    )
                                })
                        });

                        let project_group_key = project_group_key.clone();
                        let remove_multi_workspace = multi_workspace.clone();
                        let this = this_for_menu.clone();
                        let can_remove = multi_workspace
                            .read_with(menu_cx, |multi_workspace, cx| {
                                multi_workspace.can_remove_project_group(&project_group_key, cx)
                            })
                            .unwrap_or(true);
                        let remove_label = if can_remove {
                            "Remove"
                        } else {
                            "Remove (Open in Another Window)"
                        };
                        let remove = move |window: &mut Window, cx: &mut App| {
                            let removal = remove_multi_workspace
                                .update(cx, |multi_workspace, cx| {
                                    multi_workspace.remove_project_group(
                                        &project_group_key,
                                        window,
                                        cx,
                                    )
                                })
                                .ok();
                            if let Some(removal) = removal {
                                let this = this.clone();
                                let project_group_key = project_group_key.clone();
                                cx.spawn(async move |cx| {
                                    if removal.await? {
                                        this.update(cx, |sidebar, cx| {
                                            sidebar
                                                .multi_root_worktree_groups
                                                .retain(|(key, _)| *key != project_group_key);
                                            sidebar.serialize(cx);
                                        })?;
                                    }
                                    anyhow::Ok(())
                                })
                                .detach_and_log_err(cx);
                            }
                            defer_menu_dismissal(&weak_menu, window, cx);
                        };
                        menu.separator().item(
                            ContextMenuEntry::new(remove_label)
                                .disabled(!can_remove)
                                .handler(remove),
                        )
                    });

                let this = this.clone();

                window
                    .subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _window, cx| {
                        this.update(cx, |_, cx| cx.notify()).ok();
                    })
                    .detach();

                Some(menu)
            })
            .anchor(gpui::Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(1.),
            })
            .into_any_element()
    }

    fn render_sticky_header(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.list_state.logical_scroll_top();

        let fixed_count = self.contents.visible_projectless_thread_count();
        let top_entry = scroll_top.item_ix + fixed_count;
        let &header_idx = self
            .contents
            .project_header_indices
            .iter()
            .rev()
            .find(|&&idx| idx <= top_entry)?;

        let needs_sticky = header_idx < top_entry
            || (header_idx == top_entry && scroll_top.offset_in_item > px(0.));

        if !needs_sticky {
            return None;
        }

        let ListEntry::ProjectHeader {
            key,
            label,
            highlight_positions,
            has_running_threads,
            waiting_thread_count,
            has_notifications,
            is_active,
            has_threads,
        } = self.contents.entries.get(header_idx)?
        else {
            return None;
        };

        let is_focused = self.focus_handle.is_focused(window);
        let is_selected = is_focused && self.selection == Some(header_idx);

        let header_element = self.render_project_header(
            header_idx,
            true,
            key,
            &label,
            &highlight_positions,
            *has_running_threads,
            *waiting_thread_count,
            *has_notifications,
            *is_active,
            is_selected,
            *has_threads,
            cx,
        );

        let top_offset = self
            .contents
            .project_header_indices
            .iter()
            .find(|&&idx| idx > header_idx)
            .and_then(|&next_idx| {
                let bounds = self.list_state.bounds_for_item(next_idx - fixed_count)?;
                let viewport = self.list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                let header_height = bounds.size.height;
                (y_in_viewport < header_height).then_some(y_in_viewport - header_height)
            })
            .unwrap_or(px(0.));

        let color = cx.theme().colors();
        let background = color.panel_background_for_overlay();

        let element = v_flex()
            .absolute()
            .top(top_offset)
            .left_0()
            .w_full()
            .bg(background)
            .border_b_1()
            .border_color(color.border.opacity(0.5))
            .child(header_element)
            .shadow_sm()
            .into_any_element();

        Some(element)
    }

    fn toggle_collapse(
        &mut self,
        project_group_key: &ProjectGroupKey,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_collapsed = self.is_group_collapsed(project_group_key, cx);
        self.set_group_expanded(project_group_key, is_collapsed, cx);
        self.update_entries(cx);
    }

    fn activate_worktree_header(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ListEntry::WorktreeHeader {
            roots,
            is_linked,
            id,
            ..
        }) = self.contents.entries.get(ix)
        else {
            return;
        };
        if *is_linked
            && let [root] = roots.as_slice()
            && let Some(key) = self.group_key_for_entry(ix)
            && key.path_list().paths().len() > 1
        {
            self.open_workspace_for_group(
                &key,
                PathList::new(&[PathBuf::from(root.as_ref())]),
                window,
                cx,
            );
        } else {
            let id = id.clone();
            self.toggle_worktree_group(&id, cx);
        }
    }

    fn toggle_worktree_group(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        // Search shows every group expanded, so a toggle would change saved state invisibly.
        if self.has_filter_query(cx) {
            return;
        }
        if !self.collapsed_worktree_groups.remove(id) {
            self.collapsed_worktree_groups.insert(id.clone());
        }
        self.prune_worktree_groups(id);
        self.serialize(cx);
        self.update_entries(cx);
    }

    /// Remembers the root combinations in use in multi-root projects. Returns whether
    /// any were new.
    fn save_multi_root_worktree_groups(&mut self, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        let thread_store = ThreadMetadataStore::global(cx);
        let terminal_store = TerminalThreadMetadataStore::try_global(cx);
        let mut in_use: Vec<(ProjectGroupKey, WorktreePaths)> = Vec::new();
        for group in multi_workspace.read(cx).project_groups(cx) {
            if group.key.path_list().paths().len() <= 1 {
                continue;
            }
            for workspace in &group.workspaces {
                let paths = workspace.read(cx).project().read(cx).worktree_paths(cx);
                in_use.push((group.key.clone(), paths));
            }
            for thread in thread_store
                .read(cx)
                .entries_for_main_worktree_path(group.key.path_list(), group.key.host())
            {
                in_use.push((group.key.clone(), thread.worktree_paths.clone()));
            }
            if let Some(terminal_store) = &terminal_store {
                for terminal in terminal_store
                    .read(cx)
                    .entries_for_main_worktree_path(group.key.path_list(), group.key.host())
                {
                    in_use.push((group.key.clone(), terminal.worktree_paths.clone()));
                }
            }
        }

        let mut changed = false;
        for (key, paths) in in_use {
            let is_group_of_key = key.path_list().paths().len() > 1
                && paths.main_worktree_path_list().paths() == key.path_list().paths();
            // The group of the main worktrees always has a header.
            let has_linked_root = paths
                .ordered_pairs()
                .any(|(main_path, folder_path)| main_path != folder_path);
            let is_saved = self
                .multi_root_worktree_groups
                .iter()
                .any(|(saved_key, saved)| {
                    saved_key.matches_identity(&key)
                        && saved.folder_path_list().paths() == paths.folder_path_list().paths()
                });
            if is_group_of_key && has_linked_root && !is_saved {
                self.multi_root_worktree_groups.push((key, paths));
                changed = true;
            }
        }
        changed
    }

    /// Saves the displayed position of groups that have none, so that a group does
    /// not move when its rows come and go. Returns whether anything was saved.
    fn save_new_worktree_group_positions(&mut self) -> bool {
        let order = &mut self.worktree_group_order;
        let mut changed = false;
        // New groups are shown above the saved ones of their project, in this order.
        for id in worktree_group_ids(&self.contents.entries).rev() {
            if order.contains(id) {
                continue;
            }
            let project = worktree_group_project(id);
            let position = order
                .iter()
                .position(|saved| worktree_group_project(saved) == project)
                .unwrap_or(order.len());
            order.insert(position, id.clone());
            changed = true;
        }
        changed
    }

    /// Drops saved state for groups that no longer exist in the project `id` belongs to.
    /// Only called from user actions on that project, when all of its groups are listed.
    fn prune_worktree_groups(&mut self, id: &SharedString) {
        let project = worktree_group_project(id);
        let listed: HashSet<&SharedString> = worktree_group_ids(&self.contents.entries).collect();
        let is_live = |saved: &SharedString| {
            worktree_group_project(saved) != project || listed.contains(saved)
        };
        self.worktree_group_order.retain(is_live);
        self.collapsed_worktree_groups.retain(is_live);
    }

    fn move_worktree_group(
        &mut self,
        moving: &SharedString,
        target: &SharedString,
        cx: &mut Context<Self>,
    ) {
        self.worktree_drop_target = None;
        if moving == target || self.has_filter_query(cx) {
            return;
        }
        let project = worktree_group_project(moving);
        // The displayed order, since groups without a saved position are shown first.
        let mut ids: Vec<SharedString> = worktree_group_ids(&self.contents.entries)
            .filter(|id| worktree_group_project(id) == project)
            .cloned()
            .collect();
        let positions = (
            ids.iter().position(|id| id == moving),
            ids.iter().position(|id| id == target),
        );
        let (Some(moving_position), Some(target_position)) = positions else {
            return;
        };
        let moved = ids.remove(moving_position);
        ids.insert(target_position, moved);
        let is_moving = |entry: &ListEntry| matches!(entry, ListEntry::WorktreeHeader { id, .. } if id == moving);
        let was_selected = self
            .selection
            .and_then(|ix| self.contents.entries.get(ix))
            .is_some_and(is_moving);
        self.prune_worktree_groups(moving);
        self.worktree_group_order.retain(|id| !ids.contains(id));
        self.worktree_group_order.extend(ids);
        self.serialize(cx);
        self.update_entries(cx);
        if was_selected {
            self.selection = self.contents.entries.iter().position(is_moving);
            cx.notify();
        }
    }

    fn workspace_for_worktree_group(
        &self,
        ix: usize,
        roots: &[SharedString],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let key = self.group_key_for_entry(ix)?;
        let multi_workspace = self.multi_workspace.upgrade()?;
        multi_workspace
            .read(cx)
            .workspaces_for_project_group(&key, cx)
            .find(|workspace| {
                let workspace_roots = workspace.read(cx).root_paths(cx);
                workspace_roots.len() == roots.len()
                    && workspace_roots.iter().all(|workspace_root| {
                        roots
                            .iter()
                            .any(|root| workspace_root.to_string_lossy() == root.as_ref())
                    })
            })
            .cloned()
    }

    fn move_selected_worktree_group(&mut self, offset: isize, cx: &mut Context<Self>) -> bool {
        let Some(ListEntry::WorktreeHeader {
            id, previous, next, ..
        }) = self
            .selection
            .and_then(|selected| self.contents.entries.get(selected))
        else {
            return false;
        };
        let id = id.clone();
        if let Some(target) = if offset < 0 { previous } else { next }.clone() {
            self.move_worktree_group(&id, &target, cx);
        }
        true
    }

    /// Starts a new entry in the worktree group headed by entry `ix`, opening its
    /// workspace first when it is closed. Returns false when `ix` is not a worktree header.
    fn new_entry_in_worktree_group(
        &mut self,
        ix: usize,
        target: NewEntryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ListEntry::WorktreeHeader { path, roots, .. }) = self.contents.entries.get(ix)
        else {
            return false;
        };
        let path = path.clone();
        let roots = roots.clone();
        let Some(key) = self.group_key_for_entry(ix) else {
            return false;
        };
        self.selection = None;
        if let Some(workspace) = self.workspace_for_worktree_group(ix, &roots, cx) {
            match target {
                NewEntryTarget::LastCreatedKind => self.create_new_entry(&workspace, window, cx),
                NewEntryTarget::Terminal => self.create_new_terminal(&workspace, window, cx),
            }
        } else {
            let is_project_root = roots.iter().all(|root| {
                key.path_list()
                    .paths()
                    .iter()
                    .any(|key_root| key_root.to_string_lossy() == root.as_ref())
            });
            if path.is_empty() || is_project_root {
                let path_list = key.path_list().clone();
                self.open_workspace_and_create_entry(&key, path_list, target, window, cx);
                return true;
            }
            let Some(multi_workspace) = self.multi_workspace.upgrade() else {
                return true;
            };
            let active_workspace = multi_workspace.read(cx).workspace().clone();
            let fs = active_workspace.read(cx).app_state().fs.clone();
            let is_local = key.host().is_none();
            let roots: Vec<PathBuf> = roots
                .iter()
                .map(|root| PathBuf::from(root.as_ref()))
                .collect();
            cx.spawn_in(window, async move |this, cx| {
                // A worktree removed outside Zed keeps its header while it has threads.
                let mut exists = true;
                if is_local {
                    for root in &roots {
                        exists &= fs.is_dir(root).await;
                    }
                }
                if !exists {
                    cx.update(|_window, cx| {
                        Self::show_warning_toast(
                            active_workspace,
                            "This worktree no longer exists",
                            cx,
                        )
                    })?;
                    return anyhow::Ok(());
                }
                this.update_in(cx, |this, window, cx| {
                    this.open_workspace_and_create_entry(
                        &key,
                        PathList::new(&roots),
                        target,
                        window,
                        cx,
                    )
                })
            })
            .detach_and_log_err(cx);
        }
        true
    }

    fn delete_worktree_group(
        &mut self,
        id: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((ix, path, roots, display_name)) = self
            .contents
            .entries
            .iter()
            .enumerate()
            .find_map(|(ix, entry)| match entry {
                ListEntry::WorktreeHeader {
                    id: entry_id,
                    path,
                    roots,
                    label,
                    is_linked: true,
                    ..
                } if entry_id == id => Some((
                    ix,
                    PathBuf::from(path.as_ref()),
                    roots
                        .iter()
                        .map(|root| PathBuf::from(root.as_ref()))
                        .collect::<Vec<_>>(),
                    label.clone(),
                )),
                _ => None,
            })
        else {
            return;
        };
        let Some(key) = self.group_key_for_entry(ix) else {
            return;
        };
        let targets = self.worktree_deletion_targets(id, &key, &path);
        if targets.is_empty() {
            return;
        }
        let deletion = WorktreeDeletion {
            guard: None,
            path,
            roots,
            targets,
        };

        let archive_workspaces = self.all_workspaces(cx);
        let mut draft_ids = HashSet::<ThreadId>::default();
        for target in &deletion.targets {
            draft_ids.extend(Self::entries_in_worktree(&target.path, key.host(), cx).1);
        }
        let unsent_draft_count = draft_ids
            .into_iter()
            .filter(|draft_id| {
                agent_ui::draft_prompt_store::draft_has_user_content(
                    *draft_id,
                    &archive_workspaces,
                    cx,
                )
            })
            .count();
        if unsent_draft_count == 0 {
            self.start_worktree_deletion(deletion, key, window, cx);
            return;
        }
        let detail = if unsent_draft_count == 1 {
            "Its unsent draft will be discarded.".to_string()
        } else {
            format!("Its {unsent_draft_count} unsent drafts will be discarded.")
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &format!("Delete worktree \"{display_name}\"?"),
            Some(&detail),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| {
                    this.start_worktree_deletion(deletion, key, window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// The linked worktrees a group is made of. Roots that are main worktrees stay.
    fn worktree_deletion_targets(
        &self,
        id: &SharedString,
        key: &ProjectGroupKey,
        path: &Path,
    ) -> Vec<WorktreeTarget> {
        let saved_group = self
            .multi_root_worktree_groups
            .iter()
            .filter(|(saved_key, _)| saved_key.matches_identity(key))
            .find(|(_, paths)| {
                let roots = paths
                    .ordered_pairs()
                    .filter_map(|(_, folder_path)| folder_path.to_str());
                &worktree_group_id_for_roots(key, roots) == id
            });
        if let Some((_, paths)) = saved_group {
            return paths
                .ordered_pairs()
                .filter(|(main_path, folder_path)| main_path != folder_path)
                .map(|(main_path, folder_path)| WorktreeTarget {
                    main_path: main_path.clone(),
                    path: folder_path.clone(),
                })
                .collect();
        }
        let main_paths = key.path_list().paths();
        let owner = match main_paths {
            [root] => Some(root),
            roots => roots.iter().find(|root| {
                self.closed_group_worktrees
                    .get(&WorktreeLocation::new(key.host(), root))
                    .is_some_and(|listing| {
                        listing
                            .iter()
                            .any(|entry| !entry.is_main && entry.path == path)
                    })
            }),
        };
        owner
            .map(|main_path| WorktreeTarget {
                main_path: main_path.clone(),
                path: path.to_path_buf(),
            })
            .into_iter()
            .collect()
    }

    fn start_worktree_deletion(
        &mut self,
        deletion: WorktreeDeletion,
        key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<_> = deletion
            .targets
            .iter()
            .flat_map(|target| Self::entries_in_worktree(&target.path, key.host(), cx).0)
            .unique()
            .collect();
        if ids.iter().any(|id| coordinators::managed(*id, cx)) {
            let ready = coordinators::prepare_archive(ids, true, window, cx);
            cx.spawn_in(window, async move |this, cx| {
                let result = ready.await;
                this.update_in(cx, |this, window, cx| match result {
                    Ok(Some(guard)) => {
                        let mut deletion = deletion;
                        deletion.guard = Some(guard);
                        this.delete_idle_worktree(deletion, key, window, cx);
                    }
                    Ok(None) => {}
                    Err(error) => drop(window.prompt(
                        gpui::PromptLevel::Critical,
                        "Cannot delete worktree",
                        Some(&error.to_string()),
                        &["OK"],
                        cx,
                    )),
                })
            })
            .detach_and_log_err(cx);
            return;
        }
        self.delete_idle_worktree(deletion, key, window, cx);
    }

    fn delete_idle_worktree(
        &mut self,
        deletion: WorktreeDeletion,
        key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let active_agent_paths = self.worktree_paths_with_active_agents(cx);
        if deletion
            .targets
            .iter()
            .any(|target| active_agent_paths.contains(&target.path))
        {
            return;
        }
        // Each worktree is hidden too, since a single-root project of its repository
        // lists it once the group it was part of is gone.
        let deleting_paths: Vec<WorktreeLocation> = std::iter::once(deletion.path.clone())
            .chain(deletion.targets.iter().map(|target| target.path.clone()))
            .map(|path| WorktreeLocation::new(key.host(), &path))
            .collect();
        // A deletion that shares a worktree with one in flight would unhide it early.
        if deleting_paths
            .iter()
            .any(|path| self.deleting_worktree_paths.borrow().contains(path))
        {
            return;
        }
        let deleting = DeletingWorktree {
            paths: self.deleting_worktree_paths.clone(),
            deleting: deleting_paths,
        };
        self.deleting_worktree_paths
            .borrow_mut()
            .extend(deleting.deleting.iter().cloned());
        self.update_entries(cx);
        let folder_paths = PathList::new(&deletion.roots);
        let is_loaded = multi_workspace
            .read(cx)
            .workspace_for_paths(&folder_paths, key.host(), cx)
            .is_some();
        if is_loaded {
            self.delete_loaded_worktree(deletion, key, deleting, false, None, window, cx);
        } else {
            // Saving the worktree's state needs it loaded in a workspace.
            self.open_workspace_for_archive(
                folder_paths,
                key.clone(),
                window,
                cx,
                move |this, _workspace, window, cx| {
                    this.delete_loaded_worktree(deletion, key, deleting, false, None, window, cx);
                },
                |this, cx| this.update_entries(cx),
            );
        }
    }

    /// A worktree Zed created has its state saved before it is removed, so restoring
    /// one of its archived threads brings it back. Any other worktree is removed by git,
    /// which refuses when it has changes, and forced only once the user confirms.
    ///
    /// `unloaded_changes` is whether a worktree no open workspace has loaded has
    /// uncommitted changes, or `None` while that is still unchecked.
    fn delete_loaded_worktree(
        &mut self,
        deletion: WorktreeDeletion,
        key: ProjectGroupKey,
        deleting: DeletingWorktree,
        force: bool,
        unloaded_changes: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let host = key.host().cloned();
        let targets = deletion.targets.clone();

        // Saved state is only reachable through a thread, so a worktree without one
        // takes the plain git removal, which never discards changes silently.
        let has_threads = ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .any(|thread| {
                !thread.is_draft()
                    && thread.matches_remote_connection(host.as_ref())
                    && targets
                        .iter()
                        .any(|target| thread.references_folder_path(&target.path))
            });
        let archive_workspaces = self.all_workspaces(cx);
        let roots: Vec<thread_worktree_archive::RootPlan> = if has_threads {
            targets
                .iter()
                .filter_map(|target| {
                    thread_worktree_archive::build_root_plan(
                        &target.path,
                        host.as_ref(),
                        &archive_workspaces,
                        cx,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let plain_targets: Vec<WorktreeTarget> = targets
            .iter()
            .filter(|target| !roots.iter().any(|root| root.root_path == target.path))
            .cloned()
            .collect();

        // Asked before any workspace closes, so cancelling leaves everything open.
        let has_changes = unloaded_changes == Some(true)
            || archive_workspaces.iter().any(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                project.remote_connection_identity(cx) == host.as_ref().map(|host| host.identity())
                    && project.repositories(cx).values().any(|repository| {
                        let snapshot = repository.read(cx).snapshot();
                        plain_targets.iter().any(|target| {
                            snapshot.work_directory_abs_path.as_ref() == target.path.as_path()
                        }) && snapshot.status_summary().count > 0
                    })
            });
        // Several worktrees are removed one after another, so every one of them is
        // checked first: a refusal part-way could not bring back the ones already gone.
        if !force && !has_changes && unloaded_changes.is_none() && plain_targets.len() > 1 {
            cx.spawn_in(window, async move |this, cx| {
                let mut unloaded_changes = false;
                for target in &plain_targets {
                    let repository = thread_worktree_archive::find_or_create_repository(
                        &target.path,
                        host.as_ref(),
                        cx,
                    )
                    .await
                    .log_err();
                    // The project is kept alive until the repository has been read.
                    let Some((repository, _project)) = repository else {
                        continue;
                    };
                    // A workspace opened for this deletion may still be scanning.
                    repository
                        .update(cx, |repository, _| repository.barrier())
                        .await
                        .log_err();
                    if repository.read_with(cx, |repository, _| {
                        repository.snapshot().status_summary().count > 0
                    }) {
                        unloaded_changes = true;
                        break;
                    }
                }
                this.update_in(cx, |this, window, cx| {
                    this.delete_loaded_worktree(
                        deletion,
                        key,
                        deleting,
                        false,
                        Some(unloaded_changes),
                        window,
                        cx,
                    );
                })
            })
            .detach_and_log_err(cx);
            return;
        }
        if !force && has_changes {
            let answer = window.prompt(
                gpui::PromptLevel::Warning,
                "This worktree has uncommitted changes. Delete it anyway?",
                Some("Its uncommitted changes will be lost."),
                &["Delete Anyway", "Cancel"],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                if answer.await == Ok(0) {
                    this.update_in(cx, |this, window, cx| {
                        this.delete_loaded_worktree(
                            deletion,
                            key,
                            deleting,
                            true,
                            unloaded_changes,
                            window,
                            cx,
                        );
                    })?;
                } else {
                    drop(deleting);
                    this.update(cx, |this, cx| this.update_entries(cx))?;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
            return;
        }

        let mut workspaces_to_remove = Vec::new();
        let close_item_tasks = self.close_items_for_archived_worktrees(
            &roots,
            host.as_ref(),
            &mut workspaces_to_remove,
            window,
            cx,
        );
        for workspace in multi_workspace
            .read(cx)
            .workspaces_for_project_group(&key, cx)
            .filter(|workspace| {
                workspace.read(cx).root_paths(cx).iter().any(|root| {
                    plain_targets
                        .iter()
                        .any(|target| root.as_ref() == target.path.as_path())
                })
            })
        {
            if !workspaces_to_remove.contains(workspace) {
                workspaces_to_remove.push(workspace.clone());
            }
        }

        let was_displayed = workspaces_to_remove.contains(multi_workspace.read(cx).workspace());
        let group_key = key.clone();
        // Workspaces close first, so unsaved edits are saved or the deletion is
        // cancelled before anything is removed from disk.
        self.remove_workspaces_then(
            workspaces_to_remove,
            close_item_tasks,
            window,
            cx,
            move |this, window, cx| {
                if was_displayed {
                    this.leave_empty_workspace_for_next_entry(&group_key, window, cx);
                }
                let mut thread_ids = Vec::new();
                let mut entries_by_target = Vec::new();
                for target in &targets {
                    let (threads, drafts, terminals) =
                        Self::entries_in_worktree(&target.path, host.as_ref(), cx);
                    for id in &threads {
                        if !thread_ids.contains(id) {
                            thread_ids.push(*id);
                        }
                    }
                    entries_by_target.push((target.path.clone(), threads, drafts, terminals));
                }
                // Removing a worktree strips its path from threads that are not yet archived.
                // Restoring any of them while the removal runs cancels it.
                let mut cancel_receivers = Vec::new();
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    for thread_id in &thread_ids {
                        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
                        cancel_receivers.push(cancel_rx);
                        store.archive(*thread_id, Some((Task::ready(()), cancel_tx)), cx);
                    }
                });
                cx.spawn_in(window, async move |this, cx| {
                    let mut removed = anyhow::Ok(true);
                    let mut removed_paths = Vec::new();
                    if !roots.is_empty() {
                        removed = Self::archive_worktree_roots(
                            roots,
                            &cancel_receivers,
                            &mut removed_paths,
                            cx,
                        )
                        .await
                        .map(|outcome| matches!(outcome, ArchiveWorktreeOutcome::Success));
                    }
                    // Asking part-way could not bring back the worktrees already removed.
                    let ask_on_refusal = !force && plain_targets.len() == 1;
                    for target in &plain_targets {
                        if !matches!(removed, Ok(true)) {
                            break;
                        }
                        removed = match thread_worktree_archive::find_or_create_repository(
                            &target.main_path,
                            host.as_ref(),
                            cx,
                        )
                        .await
                        {
                            // The project is kept alive until the repository has finished the removal.
                            Ok((repository, _project)) => {
                                let remove = async |force, cx: &mut gpui::AsyncWindowContext| {
                                    repository
                                        .update(cx, |repository, _| {
                                            repository
                                                .remove_worktree(target.path.to_path_buf(), force)
                                        })
                                        .await
                                        .map_err(|_| anyhow::anyhow!("worktree removal canceled"))
                                        .and_then(|result| result)
                                };
                                // A thread restored while the repository was loading still
                                // needs the worktree.
                                let is_cancelled =
                                    || cancel_receivers.iter().any(|receiver| receiver.is_closed());
                                if is_cancelled() {
                                    Ok(false)
                                } else if let Err(error) = remove(force, cx).await {
                                    if !ask_on_refusal {
                                        Err(error)
                                    } else {
                                        let answer = cx.prompt(
                                            gpui::PromptLevel::Warning,
                                            "Git could not remove this worktree. Delete it anyway?",
                                            Some(&format!(
                                                "{error:#}\n\nUncommitted changes will be lost."
                                            )),
                                            &["Delete Anyway", "Cancel"],
                                        );
                                        if answer.await == Ok(0) && !is_cancelled() {
                                            remove(true, cx).await.map(|()| true)
                                        } else {
                                            Ok(false)
                                        }
                                    }
                                } else {
                                    Ok(true)
                                }
                            }
                            Err(error) => Err(error),
                        };
                        if matches!(removed, Ok(true)) {
                            removed_paths.push(target.path.clone());
                        }
                    }
                    // The entries of a worktree that is gone are cleaned up even when a
                    // later one could not be removed, since it cannot be brought back.
                    let mut removed_thread_ids = Vec::new();
                    let mut removed_draft_ids = Vec::new();
                    let mut removed_terminal_ids = Vec::new();
                    for (path, threads, drafts, terminals) in entries_by_target {
                        if removed_paths.contains(&path) {
                            removed_thread_ids.extend(threads);
                            removed_draft_ids.extend(drafts);
                            removed_terminal_ids.extend(terminals);
                        }
                    }
                    let all_removed = matches!(removed, Ok(true));
                    if !all_removed {
                        drop(deleting);
                    }
                    let forgotten = this.update(cx, |this, cx| {
                        if let Some(guard) = &deletion.guard {
                            for id in &removed_thread_ids {
                                guard.commit(*id, true, cx);
                            }
                        }
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            for thread_id in thread_ids {
                                if removed_thread_ids.contains(&thread_id) {
                                    store.cleanup_completed_archive(thread_id);
                                } else {
                                    store.unarchive(thread_id, cx);
                                }
                            }
                            for draft_id in removed_draft_ids {
                                store.delete(draft_id, cx);
                            }
                        });
                        if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
                            store.update(cx, |store, cx| {
                                for terminal_id in removed_terminal_ids {
                                    store.delete(terminal_id, cx);
                                }
                            });
                        }
                        if removed_paths.is_empty() {
                            this.update_entries(cx);
                            None
                        } else {
                            Some(this.forget_deleted_worktrees(
                                key.host().cloned(),
                                removed_paths,
                                cx,
                            ))
                        }
                    })?;
                    match removed {
                        Ok(_) => {}
                        Err(error) => {
                            let workspace = multi_workspace.read_with(cx, |multi_workspace, _| {
                                multi_workspace.workspace().clone()
                            });
                            cx.update(|_window, cx| {
                                show_error_toast(
                                    workspace,
                                    format!("worktree remove {}", deletion.path.display()),
                                    error,
                                    cx,
                                )
                            })?;
                        }
                    }
                    if let Some(forgotten) = forgotten {
                        forgotten.await?;
                    }
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            },
            |this, cx| this.update_entries(cx),
        );
    }

    /// Drops deleted worktrees from every listing this sidebar keeps.
    fn forget_deleted_worktrees(
        &mut self,
        host: Option<RemoteConnectionOptions>,
        removed_paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let identity = host.as_ref().map(|host| host.identity().into_owned());
        // A listing that started before the removal would add the worktree back.
        self.closed_group_worktree_tasks
            .retain(|location, _| location.host != identity);
        self.forget_worktrees(host.as_ref(), &removed_paths);
        self.serialize(cx);
        self.update_entries(cx);

        // Only the repository that ran the removal knows about it. A scan that
        // read the worktree list before the removal would list it again, so
        // the scans already running finish first.
        let repositories: Vec<_> = self
            .all_workspaces(cx)
            .iter()
            .flat_map(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                project
                    .repositories(cx)
                    .values()
                    .filter(|_| {
                        project
                            .remote_connection_options(cx)
                            .map(|host| host.identity().into_owned())
                            == identity
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .collect();
        cx.spawn(async move |this, cx| {
            for repository in &repositories {
                repository
                    .update(cx, |repository, _| repository.barrier())
                    .await
                    .log_err();
            }
            this.update(cx, |this, cx| {
                for repository in repositories {
                    repository.update(cx, |repository, cx| {
                        for path in &removed_paths {
                            repository.forget_linked_worktree(path, cx);
                        }
                    });
                }
                this.update_entries(cx);
            })
        })
    }

    fn forget_worktrees(
        &mut self,
        host: Option<&RemoteConnectionOptions>,
        removed_paths: &[PathBuf],
    ) {
        // A closed project of one of the repositories lists them too.
        let identity = host.map(|host| host.identity());
        for (_, worktrees) in self
            .closed_group_worktrees
            .iter_mut()
            .filter(|(key, _)| key.host == identity)
        {
            worktrees.retain(|worktree| !removed_paths.contains(&worktree.path));
        }
        self.multi_root_worktree_groups.retain(|(key, paths)| {
            key.host().map(|host| host.identity()) != identity
                || !paths
                    .folder_path_list()
                    .paths()
                    .iter()
                    .any(|path| removed_paths.contains(path))
        });
    }

    fn clean_up_unlisted_worktrees(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut add_linked_worktrees = |paths: &WorktreePaths| {
            for (main_path, folder_path) in paths.ordered_pairs() {
                let candidate = (main_path.clone(), folder_path.clone());
                if main_path != folder_path && !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        };
        for thread in ThreadMetadataStore::global(cx).read(cx).entries() {
            if !thread.archived && thread.remote_connection.is_none() {
                add_linked_worktrees(&thread.worktree_paths);
            }
        }
        if let Some(terminal_store) = TerminalThreadMetadataStore::try_global(cx) {
            for terminal in terminal_store.read(cx).entries() {
                if terminal.remote_connection.is_none() {
                    add_linked_worktrees(&terminal.worktree_paths);
                }
            }
        }
        for workspace in multi_workspace.read(cx).workspaces() {
            let project = workspace.read(cx).project().read(cx);
            if project.is_local() {
                add_linked_worktrees(&project.worktree_paths(cx));
            }
        }
        candidates
            .retain(|(_, folder_path)| !self.unlisted_worktrees_kept_open.contains(folder_path));
        if candidates.is_empty() {
            self.unlisted_worktrees_check = None;
            self.prunable_worktree_paths.clear();
            return;
        }

        let fs = multi_workspace
            .read(cx)
            .workspace()
            .read(cx)
            .app_state()
            .fs
            .clone();
        let listing = cx.background_spawn(async move {
            let mut listings: HashMap<PathBuf, Vec<git::repository::Worktree>> = HashMap::new();
            let mut unlisted = Vec::new();
            let mut prunable = Vec::new();
            for (main_path, folder_path) in candidates {
                // A source repository's worktree list omits Delta checkouts and subfolders.
                // Only clean up a folder once the filesystem also confirms it is gone.
                if !matches!(fs.metadata(&folder_path).await, Ok(None)) {
                    continue;
                }
                if !listings.contains_key(&main_path) {
                    // A bare repository is its own git directory.
                    let repository = fs
                        .open_repo(&main_path.join(".git"), None)
                        .or_else(|_| fs.open_repo(&main_path, None));
                    let worktrees = match repository {
                        Ok(repository) => repository.worktrees().await.log_err(),
                        Err(_) => None,
                    };
                    listings.insert(main_path.clone(), worktrees.unwrap_or_default());
                }
                let Some(worktrees) = listings.get(&main_path) else {
                    continue;
                };
                // Git lists at least the main worktree, so an empty listing is a failed one.
                if worktrees.is_empty() {
                    continue;
                }
                // Git lists resolved paths, which differ from a path that has a symlink in
                // it. A removed worktree cannot be resolved itself, so its nearest existing
                // ancestor is.
                let mut resolved_path = None;
                for ancestor in folder_path.ancestors() {
                    if let Ok(resolved_ancestor) = fs.canonicalize(ancestor).await {
                        resolved_path = folder_path
                            .strip_prefix(ancestor)
                            .ok()
                            .map(|rest| resolved_ancestor.join(rest));
                        break;
                    }
                    // A dangling symlink, such as one into an unmounted volume, hides
                    // where the path led.
                    if fs.read_link(ancestor).await.is_ok() {
                        break;
                    }
                }
                let Some(resolved_path) = resolved_path else {
                    continue;
                };
                let listed = worktrees.iter().find(|worktree| {
                    worktree.path == folder_path || worktree.path == resolved_path
                });
                match listed {
                    None => unlisted.push(folder_path),
                    // Still registered, so its folder may come back, as with an unmounted volume.
                    Some(worktree) if worktree.is_prunable => prunable.push(folder_path),
                    Some(_) => {}
                }
            }
            (unlisted, prunable)
        });
        self.unlisted_worktrees_check = Some(cx.spawn_in(window, async move |this, cx| {
            let (unlisted, prunable) = listing.await;
            this.update_in(cx, |this, window, cx| {
                this.remove_unlisted_worktrees(unlisted, prunable, window, cx);
            })
            .ok();
        }));
    }

    /// Closes the workspaces and archives the threads of worktrees whose folders are
    /// gone. Drafts and terminal entries are deleted too, unless one of their folders
    /// is in `prunable_paths`: git still registers those, so they may come back.
    fn remove_unlisted_worktrees(
        &mut self,
        mut paths: Vec<PathBuf>,
        mut prunable_paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        // A worktree being deleted is cleaned up by its deletion, and one with a
        // running agent is left alone, as when deleting it by hand.
        let active_agent_paths = self.worktree_paths_with_active_agents(cx);
        {
            let deleting_worktree_paths = self.deleting_worktree_paths.borrow();
            for paths in [&mut paths, &mut prunable_paths] {
                paths.retain(|path| {
                    !active_agent_paths.contains(path)
                        && !deleting_worktree_paths.contains(&WorktreeLocation::new(None, path))
                });
            }
        }
        let prunable_worktree_paths: HashSet<PathBuf> = prunable_paths.iter().cloned().collect();
        if self.prunable_worktree_paths != prunable_worktree_paths {
            self.prunable_worktree_paths = prunable_worktree_paths;
            self.update_entries(cx);
        }
        // A worktree that may come back keeps its place in the sidebar's saved state.
        let unlisted_paths = paths.clone();
        paths.extend(prunable_paths.iter().cloned());
        if paths.is_empty() {
            return;
        }

        // A workspace or thread with another root that still exists is left alone.
        fn is_removed(folder_paths: &[PathBuf], removed_paths: &[PathBuf]) -> bool {
            !folder_paths.is_empty() && folder_paths.iter().all(|path| removed_paths.contains(path))
        }
        fn may_come_back(folder_paths: &[PathBuf], prunable_paths: &[PathBuf]) -> bool {
            folder_paths
                .iter()
                .any(|path| prunable_paths.contains(path))
        }
        let workspaces_to_remove: Vec<Entity<Workspace>> = multi_workspace
            .read(cx)
            .workspaces()
            .filter(|workspace| {
                workspace.read(cx).project().read(cx).is_local()
                    && is_removed(workspace_path_list(workspace, cx).paths(), &paths)
            })
            .cloned()
            .collect();
        let workspace_paths: Vec<PathBuf> = workspaces_to_remove
            .iter()
            .flat_map(|workspace| workspace_path_list(workspace, cx).paths().to_vec())
            .collect();
        self.remove_workspaces_then(
            workspaces_to_remove,
            Vec::new(),
            window,
            cx,
            move |this, _window, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    let (draft_ids, thread_ids): (Vec<ThreadId>, Vec<ThreadId>) = store
                        .entries()
                        .filter(|thread| {
                            !thread.archived
                                && !coordinators::managed(thread.thread_id, cx)
                                && thread.remote_connection.is_none()
                                && is_removed(thread.folder_paths().paths(), &paths)
                                && !(thread.is_draft()
                                    && may_come_back(
                                        thread.folder_paths().paths(),
                                        &prunable_paths,
                                    ))
                        })
                        .partition_map(|thread| {
                            if thread.is_draft() {
                                itertools::Either::Left(thread.thread_id)
                            } else {
                                itertools::Either::Right(thread.thread_id)
                            }
                        });
                    for thread_id in thread_ids {
                        store.archive(thread_id, None, cx);
                    }
                    for draft_id in draft_ids {
                        store.delete(draft_id, cx);
                    }
                });
                if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
                    store.update(cx, |store, cx| {
                        let terminal_ids: Vec<TerminalId> = store
                            .entries()
                            .filter(|terminal| {
                                terminal.remote_connection.is_none()
                                    && is_removed(terminal.folder_paths().paths(), &paths)
                                    && !may_come_back(
                                        terminal.folder_paths().paths(),
                                        &prunable_paths,
                                    )
                            })
                            .map(|terminal| terminal.terminal_id)
                            .collect();
                        for terminal_id in terminal_ids {
                            store.delete(terminal_id, cx);
                        }
                    });
                }
                this.forget_worktrees(None, &unlisted_paths);
                this.serialize(cx);
                this.sync_active_entry_from_active_workspace(cx);
                this.update_entries(cx);
            },
            move |this, _cx| this.unlisted_worktrees_kept_open.extend(workspace_paths),
        );
    }

    /// The roots of every open workspace in which an agent is running, waiting or
    /// possibly still running.
    fn worktree_paths_with_active_agents(&self, cx: &App) -> HashSet<PathBuf> {
        // An agent in another window uses the same directory on disk.
        self.all_workspaces(cx)
            .into_iter()
            .filter(|workspace| {
                all_thread_infos_for_workspace(workspace, cx).any(|info| is_busy(info.status))
            })
            .flat_map(|workspace| workspace.read(cx).root_paths(cx))
            .map(|path| path.to_path_buf())
            .collect()
    }

    fn entries_in_worktree(
        path: &Path,
        host: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> (Vec<ThreadId>, Vec<ThreadId>, Vec<TerminalId>) {
        let (draft_ids, thread_ids) = ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .filter(|thread| {
                !thread.archived
                    && thread.matches_remote_connection(host)
                    && thread.references_folder_path(path)
            })
            .partition_map(|thread| {
                if thread.is_draft() {
                    itertools::Either::Left(thread.thread_id)
                } else {
                    itertools::Either::Right(thread.thread_id)
                }
            });
        let terminal_ids = TerminalThreadMetadataStore::try_global(cx)
            .map(|store| {
                store
                    .read(cx)
                    .entries()
                    .filter(|terminal| {
                        terminal.remote_connection.as_ref().map(|o| o.identity())
                            == host.map(|o| o.identity())
                            && terminal
                                .folder_paths()
                                .paths()
                                .iter()
                                .any(|folder_path| folder_path.as_path() == path)
                    })
                    .map(|terminal| terminal.terminal_id)
                    .collect()
            })
            .unwrap_or_default();
        (thread_ids, draft_ids, terminal_ids)
    }

    /// A new entry must not land in a collapsed worktree group, where it would be hidden.
    fn expand_worktree_groups_for(
        &mut self,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        let key = workspace.read(cx).project_group_key(cx);
        let roots = workspace.read(cx).root_paths(cx);
        let root_strings: Vec<String> = roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect();
        let id = worktree_group_id_for_roots(&key, root_strings.iter().map(String::as_str));
        if self.collapsed_worktree_groups.remove(&id) {
            self.serialize(cx);
        }
    }

    fn dispatch_context(&self, window: &Window, cx: &Context<Self>) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("ThreadsSidebar");
        dispatch_context.add("menu");

        let is_archived_search_focused = matches!(&self.view, SidebarView::Archive(archive) if archive.read(cx).is_filter_editor_focused(window, cx));

        let is_renaming = self.rename_editor.focus_handle(cx).is_focused(window);

        let identifier = if self.filter_editor.focus_handle(cx).is_focused(window)
            || is_archived_search_focused
        {
            "searching"
        } else if is_renaming {
            "editing"
        } else {
            "not_searching"
        };

        dispatch_context.add(identifier);
        dispatch_context
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            return;
        }

        if let SidebarView::Archive(archive) = &self.view {
            let has_selection = archive.read(cx).has_selection();
            if !has_selection {
                archive.update(cx, |view, cx| view.focus_filter_editor(window, cx));
            }
        } else if self.selection.is_none() {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
            return;
        }

        if self.filter_editor.read(cx).is_focused(window) {
            if self.reset_filter_editor_text(window, cx) {
                self.selection = None;
                self.update_entries(cx);
                return;
            }

            if self.selection.is_none() {
                self.select_first_entry();
            }
            if self.selection.is_some() {
                self.focus_handle.focus(window, cx);
                cx.notify();
            }
            return;
        }

        if self.reset_filter_editor_text(window, cx) {
            self.update_entries(cx);
        } else {
            self.selection = None;
            self.filter_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn focus_sidebar_filter(
        &mut self,
        _: &FocusSidebarFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        if let SidebarView::Archive(archive) = &self.view {
            archive.update(cx, |view, cx| {
                view.clear_selection();
                view.focus_filter_editor(window, cx);
            });
        } else {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }

        cx.notify();
    }

    fn reset_filter_editor_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.filter_editor.update(cx, |editor, cx| {
            if editor.buffer().read(cx).len(cx).0 > 0 {
                editor.set_text("", window, cx);
                true
            } else {
                false
            }
        })
    }

    fn has_filter_query(&self, cx: &App) -> bool {
        !self.filter_editor.read(cx).text(cx).is_empty()
    }

    fn start_renaming_entry(
        &mut self,
        ix: usize,
        target: RenameTarget,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename_target.as_ref() == Some(&target) {
            self.rename_editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor.focus_handle(cx).focus(window, cx);
            });
            return;
        }
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
        }

        self.selection = (ix < self.contents.entries.len()).then_some(ix);
        self.rename_target = Some(target);
        self.suppress_next_rename_edit = true;
        if self.selection.is_some() {
            self.scroll_to_reveal_entry(ix);
        }
        self.rename_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn handle_rename_editor_event(
        &mut self,
        title_editor: &Entity<Editor>,
        event: &editor::EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            editor::EditorEvent::BufferEdited => {
                if self.suppress_next_rename_edit {
                    self.suppress_next_rename_edit = false;
                    return;
                }
                if !title_editor.read(cx).is_focused(window) {
                    return;
                }
                let new_title = title_editor.read(cx).text(cx);
                let Some(target) = self.rename_target.clone() else {
                    return;
                };
                if let RenameTarget::Thread(thread_id) = &target {
                    self.regenerating_titles.remove(thread_id);
                    self.thread_rename_original.get_or_insert_with(|| {
                        ThreadMetadataStore::global(cx)
                            .read(cx)
                            .entry(*thread_id)
                            .and_then(|entry| entry.title_override.clone())
                    });
                }
                if matches!(target, RenameTarget::Thread(_)) && new_title.trim().is_empty() {
                    return;
                }
                let new_title = SharedString::from(new_title);
                match target {
                    RenameTarget::Thread(thread_id) => {
                        let save = ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.set_title_override(thread_id, new_title, cx)
                        });
                        if let Some(workspace) = self.active_workspace(cx) {
                            save.detach_and_notify_err(workspace.downgrade(), window, cx);
                        } else {
                            save.detach_and_log_err(cx);
                        }
                    }
                    RenameTarget::Terminal(terminal_id) => {
                        self.apply_terminal_rename(terminal_id, new_title, cx);
                    }
                    // Applied once in `finish_entry_rename` so Escape can discard it.
                    RenameTarget::Project(_) => {}
                }
            }
            editor::EditorEvent::Blurred => {
                self.finish_entry_rename(window, cx);
            }
            _ => {}
        }
    }

    fn apply_thread_rename(
        &mut self,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut found = false;
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
            for workspace in workspaces {
                if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    if let Some(view) = agent_panel
                        .read(cx)
                        .conversation_view_for_id(&thread_id, cx)
                        && let Some(thread_view) = view.read(cx).root_thread_view()
                    {
                        thread_view.update(cx, |thread_view, cx| {
                            thread_view.rename(title.clone(), window, cx);
                        });
                        found = true;
                    }
                }
            }
        }

        if !found {
            let save = ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.set_title_override(thread_id, title, cx)
            });
            if let Some(workspace) = self.active_workspace(cx) {
                save.detach_and_notify_err(workspace.downgrade(), window, cx);
            } else {
                save.detach_and_log_err(cx);
            }
        }
    }

    fn sync_thread_rename(
        &self,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let open_view = multi_workspace.read(cx).workspaces().find_map(|workspace| {
            let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
            panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)?
                .read(cx)
                .root_thread_view()
        });
        if let Some(view) = open_view {
            view.update(cx, |view, cx| view.sync_external_title(title, window, cx));
            return;
        }

        let store = ThreadMetadataStore::global(cx);
        let Some(metadata) = store.read(cx).entry(thread_id) else {
            return;
        };
        let Some(session_id) = metadata.session_id.clone() else {
            return;
        };
        let agent = Agent::from(metadata.agent_id.clone());
        if agent.is_native() {
            return;
        }
        let workspace =
            find_workspace_for_thread(multi_workspace.read(cx), metadata, cx).or_else(|| {
                self.find_open_workspace_for_thread(metadata, cx)
                    .map(|(_, workspace)| workspace)
            });
        let Some(workspace) = workspace else { return };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let connections = panel.read(cx).connection_store().clone();
        let server = agent.server(<dyn fs::Fs>::global(cx), ThreadStore::global(cx));
        let entry = connections.update(cx, |connections, cx| {
            connections.request_connection(agent, server, cx)
        });
        let connection = entry.read(cx).wait_for_connection();
        store
            .update(cx, |store, cx| {
                store.sync_session_title(thread_id, session_id, title, connection, cx)
            })
            .detach_and_notify_err(workspace.downgrade(), window, cx);
    }

    fn apply_terminal_rename(
        &mut self,
        terminal_id: TerminalId,
        title: SharedString,
        cx: &mut Context<Self>,
    ) {
        let mut found = false;
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
            for workspace in workspaces {
                if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx)
                    && agent_panel.update(cx, |agent_panel, cx| {
                        agent_panel.rename_terminal(terminal_id, title.clone(), cx)
                    })
                {
                    found = true;
                }
            }
        }

        if !found {
            TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.rename_terminal(terminal_id, title, cx);
            });
        }
    }

    fn start_renaming_project(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let header = self
            .contents
            .entries
            .iter()
            .enumerate()
            .find_map(|(ix, entry)| match entry {
                ListEntry::ProjectHeader {
                    key: entry_key,
                    label,
                    ..
                } if entry_key == key => Some((ix, label.clone())),
                _ => None,
            });
        if let Some((ix, label)) = header {
            self.start_renaming_entry(ix, RenameTarget::Project(key.clone()), label, window, cx);
        }
    }

    fn apply_project_rename(
        &mut self,
        key: &ProjectGroupKey,
        name: SharedString,
        cx: &mut Context<Self>,
    ) {
        let name = name.trim();
        // Confirming the generated name unchanged must not pin it as a custom one.
        let is_generated_name = self.contents.entries.iter().any(|entry| {
            matches!(entry, ListEntry::ProjectHeader { key: entry_key, label, .. }
                if entry_key == key && label.as_ref() == name)
        });
        let has_custom_name = self
            .multi_workspace
            .upgrade()
            .is_some_and(|multi_workspace| {
                multi_workspace
                    .read(cx)
                    .group_state_by_key(key, cx)
                    .is_some_and(|state| state.custom_name.is_some())
            });
        if is_generated_name && !has_custom_name {
            return;
        }
        let custom_name = (!name.is_empty()).then(|| SharedString::from(name.to_string()));
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                if let Some(state) = multi_workspace.group_state_by_key_mut(key, cx) {
                    state.custom_name = custom_name;
                }
                multi_workspace.serialize(cx);
            });
        }
    }

    fn finish_entry_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.rename_target.take() else {
            return false;
        };
        if let RenameTarget::Thread(thread_id) = &target
            && let Some(previous_override) = self.thread_rename_original.take()
        {
            let title = self.rename_editor.read(cx).text(cx);
            let title = title.trim();
            if title.is_empty() {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    if let Some(mut entry) = store.entry(*thread_id).cloned() {
                        entry.title_override = previous_override;
                        store.save(entry, cx);
                    }
                });
            } else {
                let title: SharedString = title.to_owned().into();
                self.apply_thread_rename(*thread_id, title.clone(), window, cx);
                self.sync_thread_rename(*thread_id, title, window, cx);
            }
        }
        if let RenameTarget::Project(key) = target {
            let name = self.rename_editor.read(cx).text(cx);
            self.apply_project_rename(&key, name.into(), cx);
        }
        self.focus_handle.focus(window, cx);
        self.update_entries(cx);
        true
    }

    fn editor_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        self.select_next(&SelectNext, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        self.select_previous(&SelectPrevious, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.select_next(&SelectNext, window, cx);
        }
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn scroll_to_reveal_entry(&self, entry_index: usize) {
        if let Some(list_index) =
            entry_index.checked_sub(self.contents.visible_projectless_thread_count())
        {
            self.list_state.scroll_to_reveal_item(list_index);
        }
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.selection {
            Some(ix) if ix + 1 < self.contents.entries.len() => ix + 1,
            Some(_) if !self.contents.entries.is_empty() => 0,
            None if !self.contents.entries.is_empty() => 0,
            _ => return,
        };
        self.selection = Some(next);
        self.scroll_to_reveal_entry(next);
        cx.notify();
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        match self.selection {
            Some(0) => {
                self.selection = None;
                self.filter_editor.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
            Some(ix) => {
                self.selection = Some(ix - 1);
                self.scroll_to_reveal_entry(ix - 1);
                cx.notify();
            }
            None if !self.contents.entries.is_empty() => {
                let last = self.contents.entries.len() - 1;
                self.selection = Some(last);
                self.scroll_to_reveal_entry(last);
                cx.notify();
            }
            None => {}
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.contents.entries.is_empty() {
            self.selection = Some(0);
            self.scroll_to_reveal_entry(0);
            cx.notify();
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.contents.entries.len().checked_sub(1) {
            self.selection = Some(last);
            self.scroll_to_reveal_entry(last);
            cx.notify();
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_entry_rename(window, cx) {
            return;
        }

        let Some(ix) = self.selection else { return };
        let Some(entry) = self.contents.entries.get(ix) else {
            return;
        };

        match entry {
            ListEntry::ProjectHeader { key, .. } => {
                let key = key.clone();
                self.toggle_collapse(&key, window, cx);
            }
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, false, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, false, window, cx);
            }
            ListEntry::WorktreeHeader { .. } => self.activate_worktree_header(ix, window, cx),
        }
    }

    async fn ensure_agent_panel(
        workspace: &WeakEntity<Workspace>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> anyhow::Result<Entity<AgentPanel>> {
        if let Some(panel) =
            workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))?
        {
            return Ok(panel);
        }
        let panel = AgentPanel::load(workspace.clone(), cx.clone()).await?;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                workspace.add_panel(panel.clone(), window, cx);
                panel
            })
        })
    }

    fn load_agent_thread_in_workspace(
        workspace: &Entity<Workspace>,
        metadata: &ThreadMetadata,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let load_thread = |agent_panel: Entity<AgentPanel>,
                           metadata: &ThreadMetadata,
                           focus: bool,
                           window: &mut Window,
                           cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::from(metadata.agent_id.clone()),
                    metadata.thread_id,
                    Some(metadata.folder_paths().clone()),
                    metadata.title.clone(),
                    focus,
                    AgentThreadSource::Sidebar,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            load_thread(agent_panel, metadata, focus, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            return;
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |_cx| {
            let panel = Self::ensure_agent_panel(&workspace, &mut async_window_cx).await?;
            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                load_thread(panel, &metadata, focus, window, cx);
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_closed_native_thread_as_markdown(
        session_id: &acp::SessionId,
        title: Option<SharedString>,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));

        let thread_title = title
            .map(|t| t.to_string())
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.to_string());

        let workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let db_thread = load_task.await?;
                let Some(db_thread) = db_thread else {
                    anyhow::bail!("Thread not found in database");
                };

                let markdown = db_thread.to_markdown();

                cx.update(|window, cx| {
                    agent_ui::open_markdown_in_workspace(
                        thread_title,
                        markdown,
                        workspace,
                        window,
                        cx,
                    )
                })?
                .await
            })
            .detach_and_log_err(cx);
    }

    fn show_warning_toast(workspace: Entity<Workspace>, message: &'static str, cx: &mut App) {
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _cx| {
                this.icon(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .dismiss_button(true)
            });
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn show_no_thread_summary_model_toast(workspace: Entity<Workspace>, cx: &mut App) {
        Self::show_warning_toast(
            workspace,
            "No model is configured for summarizing thread titles.",
            cx,
        );
    }

    fn regenerate_thread_title(
        &mut self,
        session_id: &acp::SessionId,
        thread_id: ThreadId,
        folder_paths: PathList,
        thread_workspace: Option<Entity<Workspace>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = thread_workspace
            .as_ref()
            .and_then(|w| w.read(cx).panel::<AgentPanel>(cx))
        {
            match panel.update(cx, |panel, cx| panel.regenerate_thread_title(thread_id, cx)) {
                ThreadTitleRegenerationResult::Started
                | ThreadTitleRegenerationResult::AlreadyGenerating => return,
                ThreadTitleRegenerationResult::NoModel => {
                    if let Some(workspace) = self.active_workspace(cx) {
                        Self::show_no_thread_summary_model_toast(workspace, cx);
                    }
                    return;
                }
                ThreadTitleRegenerationResult::NotOpen => {}
            }
        }

        let Some(model) = LanguageModelRegistry::read_global(cx).thread_summary_model(cx) else {
            if let Some(workspace) = self.active_workspace(cx) {
                Self::show_no_thread_summary_model_toast(workspace, cx);
            }
            return;
        };

        if self.regenerating_titles.contains_key(&thread_id) {
            return;
        }

        let temperature = AgentSettings::temperature_for_model(&model, cx);

        let starting_override = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .and_then(|metadata| metadata.title_override.clone());
        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));
        let session_id = session_id.clone();

        cx.notify();

        let generation = cx.spawn(async move |this, cx| {
            let result: anyhow::Result<SharedString> = async {
                let Some(db_thread) = load_task.await? else {
                    anyhow::bail!("Thread not found in database");
                };

                let request = agent::build_thread_title_request(
                    &session_id,
                    &db_thread.messages,
                    temperature,
                );
                let title =
                    SharedString::from(agent::stream_thread_title(model, request, cx).await?);

                let Some(mut db_thread) = thread_store
                    .update(cx, |store, cx| store.load_thread(session_id.clone(), cx))
                    .await?
                else {
                    anyhow::bail!("Thread not found in database");
                };
                db_thread.title = title.clone();

                thread_store
                    .update(cx, |store, cx| {
                        store.save_thread(session_id, db_thread, folder_paths, cx)
                    })
                    .await?;

                anyhow::Ok(title)
            }
            .await;

            this.update(cx, |this, cx| {
                this.regenerating_titles.remove(&thread_id);
                match &result {
                    Ok(title) => {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.set_generated_title(
                                thread_id,
                                title.clone(),
                                starting_override.as_ref(),
                                cx,
                            );
                        });
                    }
                    Err(_) => {
                        if let Some(workspace) = this.active_workspace(cx) {
                            Self::show_warning_toast(
                                workspace,
                                "Failed to regenerate thread title.",
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            })
            .ok();

            result.log_err();
        });
        self.regenerating_titles.insert(thread_id, generation);
    }

    fn is_thread_active_in_workspace(
        &self,
        thread_id: &ThreadId,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        self.active_workspace(cx).as_ref() == Some(workspace)
            && self.active_entry.as_ref().is_some_and(|entry| {
                entry.is_active_thread(thread_id) && entry.workspace() == workspace
            })
    }

    fn activate_thread_locally(
        &mut self,
        metadata: &ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        if self.is_thread_active_in_workspace(&metadata.thread_id, workspace, cx) {
            workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
            return;
        }

        // Set active_entry eagerly so the sidebar highlight updates
        // immediately, rather than waiting for a deferred AgentPanel
        // event which can race with ActiveWorkspaceChanged clearing it.
        self.active_entry = Some(ActiveEntry::Thread {
            thread_id: metadata.thread_id,
            session_id: metadata.session_id.clone(),
            workspace: workspace.clone(),
        });
        self.record_thread_access(&metadata.thread_id);
        self.pending_thread_activation = Some(metadata.thread_id);

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        Self::load_agent_thread_in_workspace(workspace, metadata, true, window, cx);

        self.update_entries(cx);
    }

    fn activate_thread_in_other_window(
        &self,
        metadata: ThreadMetadata,
        workspace: Entity<Workspace>,
        target_window: WindowHandle<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let target_session_id = metadata.session_id.clone();
        let metadata_thread_id = metadata.thread_id;

        let activated = target_window
            .update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                multi_workspace.activate(workspace.clone(), None, window, cx);
                Self::load_agent_thread_in_workspace(&workspace, &metadata, true, window, cx);
            })
            .log_err()
            .is_some();

        if activated {
            if let Some(target_sidebar) = target_window
                .read(cx)
                .ok()
                .and_then(|multi_workspace| {
                    multi_workspace.sidebar().map(|sidebar| sidebar.to_any())
                })
                .and_then(|sidebar| sidebar.downcast::<Self>().ok())
            {
                target_sidebar.update(cx, |sidebar, cx| {
                    sidebar.pending_thread_activation = Some(metadata_thread_id);
                    sidebar.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata_thread_id,
                        session_id: target_session_id,
                        workspace,
                    });
                    sidebar.record_thread_access(&metadata_thread_id);
                    sidebar.update_entries(cx);
                });
            }
        }
    }

    fn activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .multi_workspace
            .upgrade()
            .is_some_and(|multi_workspace| {
                multi_workspace
                    .read(cx)
                    .workspaces()
                    .any(|candidate| candidate == workspace)
            })
        {
            self.activate_thread_locally(&metadata, &workspace, retain, window, cx);
            return;
        }

        let Some(target_window) = cx
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find(|window| {
                window.read(cx).is_ok_and(|multi_workspace| {
                    multi_workspace
                        .workspaces()
                        .any(|candidate| candidate == workspace)
                })
            })
        else {
            return;
        };

        self.activate_thread_in_other_window(metadata, workspace.clone(), target_window, cx);
    }

    fn open_workspace_and_activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        if metadata.is_projectless() {
            if let Some(workspace) =
                find_workspace_for_thread(multi_workspace.read(cx), &metadata, cx)
            {
                self.activate_thread_locally(&metadata, &workspace, true, window, cx);
                return;
            }
            if let Some((target_window, workspace)) =
                self.find_open_workspace_for_thread(&metadata, cx)
            {
                self.activate_thread_in_other_window(metadata, workspace, target_window, cx);
                return;
            }
        }

        let pending_thread_id = metadata.thread_id;
        // Mark the pending thread activation so rebuild_contents
        // preserves the Thread active_entry during loading and
        // reconciliation cannot synthesize an empty fallback draft.
        self.pending_thread_activation = Some(pending_thread_id);

        let host = project_group_key.host().cloned();
        let provisional_key = provisional_group_for_paths(project_group_key, &folder_paths);
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let notification_workspace = active_workspace.downgrade();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            // Dismiss the modal as soon as the open attempt completes so
            // failures or cancellations do not leave a stale connection modal behind.
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);

            if result.is_err() {
                this.update(cx, |this, _cx| {
                    if this.pending_thread_activation == Some(pending_thread_id) {
                        this.pending_thread_activation = None;
                    }
                })
                .ok();
            }

            let workspace = result?;
            this.update_in(cx, |this, window, cx| {
                this.activate_thread(metadata, &workspace, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(notification_workspace, window, cx);
    }

    fn find_open_workspace_for_thread(
        &self,
        thread: &ThreadMetadata,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find_map(|window| {
                let workspace = find_workspace_for_thread(window.read(cx).ok()?, thread, cx)?;

                Some((window, workspace))
            })
    }

    fn open_thread_from_archive(
        &mut self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = metadata.thread_id;
        // Its worktree may be gone, and the cleanup would archive the thread again.
        self.unlisted_worktrees_kept_open
            .extend(metadata.folder_paths().paths().iter().cloned());
        let weak_archive_view = match &self.view {
            SidebarView::Archive(view) => Some(view.downgrade()),
            _ => None,
        };

        if metadata.is_projectless() {
            let key = ProjectGroupKey::new(None, PathList::default());
            self.open_workspace_and_activate_thread(
                metadata,
                PathList::default(),
                &key,
                window,
                cx,
            );
            self.show_thread_list(window, cx);
            return;
        }
        if metadata.folder_paths().paths().is_empty() {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| store.unarchive(thread_id, cx));

            let active_workspace = self
                .multi_workspace
                .upgrade()
                .map(|w| w.read(cx).workspace().clone());

            if let Some(workspace) = active_workspace {
                self.activate_thread_locally(&metadata, &workspace, false, window, cx);
            } else {
                let path_list = metadata.folder_paths().clone();
                if let Some((target_window, workspace)) =
                    self.find_open_workspace_for_thread(&metadata, cx)
                {
                    self.activate_thread_in_other_window(metadata, workspace, target_window, cx);
                } else {
                    let key = ProjectGroupKey::from_worktree_paths(
                        &metadata.worktree_paths,
                        metadata.remote_connection.clone(),
                    );
                    self.open_workspace_and_activate_thread(metadata, path_list, &key, window, cx);
                }
            }
            self.show_thread_list(window, cx);
            return;
        }

        let store = ThreadMetadataStore::global(cx);
        let task = if metadata.archived {
            store
                .read(cx)
                .get_archived_worktrees_for_thread(thread_id, cx)
        } else {
            Task::ready(Ok(Vec::new()))
        };
        let path_list = metadata.folder_paths().clone();

        let restore_task = cx.spawn_in(window, async move |this, cx| {
            let result: anyhow::Result<()> = async {
                let archived_worktrees = task.await?;

                if archived_worktrees.is_empty() {
                    this.update_in(cx, |this, window, cx| {
                        this.restoring_tasks.remove(&thread_id);
                        if metadata.archived {
                            ThreadMetadataStore::global(cx)
                                .update(cx, |store, cx| store.unarchive(thread_id, cx));
                        }

                        let current_workspace =
                            this.multi_workspace.upgrade().and_then(|multi_workspace| {
                                find_workspace_for_thread(multi_workspace.read(cx), &metadata, cx)
                            });

                        if let Some(workspace) = current_workspace {
                            this.activate_thread_locally(&metadata, &workspace, false, window, cx);
                        } else if let Some((target_window, workspace)) =
                            this.find_open_workspace_for_thread(&metadata, cx)
                        {
                            this.activate_thread_in_other_window(
                                metadata,
                                workspace,
                                target_window,
                                cx,
                            );
                        } else {
                            let key = ProjectGroupKey::from_worktree_paths(
                                &metadata.worktree_paths,
                                metadata.remote_connection.clone(),
                            );
                            this.open_workspace_and_activate_thread(
                                metadata, path_list, &key, window, cx,
                            );
                        }
                        this.show_thread_list(window, cx);
                    })?;
                    return anyhow::Ok(());
                }

                let mut path_replacements: Vec<(PathBuf, PathBuf)> = Vec::new();
                for row in &archived_worktrees {
                    match thread_worktree_archive::restore_worktree_via_git(
                        row,
                        metadata.remote_connection.as_ref(),
                        &mut *cx,
                    )
                    .await
                    {
                        Ok(restored_path) => {
                            thread_worktree_archive::cleanup_archived_worktree_record(
                                row,
                                metadata.remote_connection.as_ref(),
                                &mut *cx,
                            )
                            .await;
                            path_replacements.push((row.worktree_path.clone(), restored_path));
                        }
                        Err(error) => {
                            log::error!("Failed to restore worktree: {error:#}");
                            this.update_in(cx, |this, _window, cx| {
                                this.restoring_tasks.remove(&thread_id);
                                if let Some(weak_archive_view) = &weak_archive_view {
                                    weak_archive_view
                                        .update(cx, |view, cx| {
                                            view.clear_restoring(&thread_id, cx);
                                        })
                                        .ok();
                                }

                                if let Some(multi_workspace) = this.multi_workspace.upgrade() {
                                    let workspace = multi_workspace.read(cx).workspace().clone();
                                    workspace.update(cx, |workspace, cx| {
                                        struct RestoreWorktreeErrorToast;
                                        workspace.show_toast(
                                            Toast::new(
                                                NotificationId::unique::<RestoreWorktreeErrorToast>(
                                                ),
                                                format!("Failed to restore worktree: {error:#}"),
                                            )
                                            .autohide(),
                                            cx,
                                        );
                                    });
                                }
                            })
                            .ok();
                            return anyhow::Ok(());
                        }
                    }
                }

                if !path_replacements.is_empty() {
                    cx.update(|_window, cx| {
                        store.update(cx, |store, cx| {
                            store.update_restored_worktree_paths(thread_id, &path_replacements, cx);
                        });
                    })?;

                    let updated_metadata =
                        cx.update(|_window, cx| store.read(cx).entry(thread_id).cloned())?;

                    if let Some(updated_metadata) = updated_metadata {
                        let new_paths = updated_metadata.folder_paths().clone();
                        let key = ProjectGroupKey::from_worktree_paths(
                            &updated_metadata.worktree_paths,
                            updated_metadata.remote_connection.clone(),
                        );

                        cx.update(|_window, cx| {
                            store.update(cx, |store, cx| {
                                store.unarchive(updated_metadata.thread_id, cx);
                            });
                        })?;

                        this.update_in(cx, |this, window, cx| {
                            this.restoring_tasks.remove(&thread_id);
                            this.open_workspace_and_activate_thread(
                                updated_metadata,
                                new_paths,
                                &key,
                                window,
                                cx,
                            );
                            this.show_thread_list(window, cx);
                        })?;
                    }
                }

                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                log::error!("{error:#}");
            }
        });
        self.restoring_tasks.insert(thread_id, restore_task);
    }

    fn expand_selected_entry(
        &mut self,
        _: &SelectChild,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                    self.update_entries(cx);
                } else if ix + 1 < self.contents.entries.len() {
                    self.selection = Some(ix + 1);
                    self.scroll_to_reveal_entry(ix + 1);
                    cx.notify();
                }
            }
            Some(ListEntry::WorktreeHeader {
                id, is_collapsed, ..
            }) => {
                if *is_collapsed {
                    let id = id.clone();
                    self.toggle_worktree_group(&id, cx);
                } else if ix + 1 < self.contents.entries.len() {
                    self.selection = Some(ix + 1);
                    self.scroll_to_reveal_entry(ix + 1);
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn collapse_selected_entry(
        &mut self,
        _: &SelectParent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if !self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, false, cx);
                    self.update_entries(cx);
                }
            }
            Some(ListEntry::WorktreeHeader {
                id,
                is_collapsed: false,
                ..
            }) => {
                let id = id.clone();
                self.toggle_worktree_group(&id, cx);
            }
            Some(
                ListEntry::Thread(_) | ListEntry::Terminal(_) | ListEntry::WorktreeHeader { .. },
            ) => {
                for i in (0..ix).rev() {
                    if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(i)
                    {
                        let key = key.clone();
                        self.selection = Some(i);
                        self.set_group_expanded(&key, false, cx);
                        self.update_entries(cx);
                        break;
                    }
                }
            }
            None => {}
        }
    }

    fn toggle_selected_fold(
        &mut self,
        _: &editor::actions::ToggleFold,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        if let Some(ListEntry::WorktreeHeader { id, .. }) = self.contents.entries.get(ix) {
            let id = id.clone();
            self.toggle_worktree_group(&id, cx);
            return;
        }

        // Find the group header for the current selection.
        let header_ix = match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { .. }) => Some(ix),
            Some(
                ListEntry::Thread(_) | ListEntry::Terminal(_) | ListEntry::WorktreeHeader { .. },
            ) => (0..ix).rev().find(|&i| {
                matches!(
                    self.contents.entries.get(i),
                    Some(ListEntry::ProjectHeader { .. })
                )
            }),
            None => None,
        };

        if let Some(header_ix) = header_ix {
            if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_ix)
            {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                } else {
                    self.selection = Some(header_ix);
                    self.set_group_expanded(&key, false, cx);
                }
                self.update_entries(cx);
            }
        }
    }

    fn fold_all(
        &mut self,
        _: &editor::actions::FoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.set_all_groups_expanded(false, cx);
            });
        }
        self.projectless_collapsed = true;
        self.serialize(cx);
        self.update_entries(cx);
    }

    fn unfold_all(
        &mut self,
        _: &editor::actions::UnfoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.set_all_groups_expanded(true, cx);
            });
        }
        self.projectless_collapsed = false;
        self.collapsed_worktree_groups.clear();
        self.collapsed_coordinators.clear();
        self.serialize(cx);
        self.update_entries(cx);
    }

    fn stop_thread(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut Context<Self>) {
        if let Some(panel) = self.busy_thread_panel(*thread_id, cx) {
            panel.update(cx, |panel, cx| panel.cancel_thread(thread_id, cx));
        }
    }

    fn busy_thread_panel(&self, thread_id: ThreadId, cx: &App) -> Option<Entity<AgentPanel>> {
        self.all_workspaces(cx)
            .into_iter()
            .find(|workspace| {
                all_thread_infos_for_workspace(workspace, cx)
                    .any(|info| info.thread_id == thread_id && is_busy(info.status))
            })
            .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
    }

    /// Find the entry to open after the entry at `current_position` is removed: the
    /// top one in its worktree group, else in its project, else in the whole list.
    fn top_entry_after_removal(&self, current_position: usize) -> Option<ListEntry> {
        let entries = &self.contents.entries;
        let section = |is_boundary: fn(&ListEntry) -> bool| {
            let start = entries
                .get(..current_position)?
                .iter()
                .rposition(is_boundary)
                .map_or(0, |header| header + 1);
            let end = entries
                .get(current_position + 1..)?
                .iter()
                .position(is_boundary)
                .map_or(entries.len(), |offset| current_position + 1 + offset);
            Some(start..end)
        };
        let worktree_group = section(|entry| {
            matches!(
                entry,
                ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. }
            )
        });
        let project = section(|entry| matches!(entry, ListEntry::ProjectHeader { .. }));

        [worktree_group, project, Some(0..entries.len())]
            .into_iter()
            .flatten()
            .find_map(|section| {
                section
                    .filter(|position| *position != current_position)
                    .filter_map(|position| entries.get(position))
                    .find(|entry| matches!(entry, ListEntry::Thread(_) | ListEntry::Terminal(_)))
            })
            .cloned()
    }

    fn activate_entry(
        &mut self,
        entry: &ActivatableEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match entry {
            ActivatableEntry::Thread { metadata, .. } => {
                if metadata.is_projectless() {
                    let key = ProjectGroupKey::new(None, PathList::default());
                    self.open_workspace_and_activate_thread(
                        metadata.clone(),
                        PathList::default(),
                        &key,
                        window,
                        cx,
                    );
                    return true;
                }
                let Some(workspace) = self.multi_workspace.upgrade().and_then(|multi_workspace| {
                    multi_workspace.read(cx).workspace_for_paths(
                        metadata.folder_paths(),
                        metadata.remote_connection.as_ref(),
                        cx,
                    )
                }) else {
                    return false;
                };

                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.activate_workspace(&workspace, window, cx);
                Self::load_agent_thread_in_workspace(&workspace, metadata, true, window, cx);
                true
            }
            ActivatableEntry::Terminal {
                metadata,
                workspace,
            } => {
                self.activate_terminal_entry(
                    metadata.clone(),
                    workspace.clone(),
                    false,
                    window,
                    cx,
                );
                true
            }
        }
    }

    fn activate_terminal_entry(
        &mut self,
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match workspace {
            ThreadEntryWorkspace::Open(workspace) => {
                self.activate_terminal_in_workspace(&workspace, metadata, retain, window, cx);
            }
            ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            } => {
                self.open_workspace_and_activate_terminal(
                    metadata,
                    folder_paths,
                    &project_group_key,
                    window,
                    cx,
                );
            }
        }
    }

    fn load_agent_terminal_in_workspace(
        workspace: &Entity<Workspace>,
        metadata: &TerminalThreadMetadata,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let restore_terminal = |agent_panel: Entity<AgentPanel>,
                                metadata: &TerminalThreadMetadata,
                                focus: bool,
                                workspace: Option<&Workspace>,
                                window: &mut Window,
                                cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.restore_terminal(
                    metadata.clone(),
                    focus,
                    AgentThreadSource::Sidebar,
                    workspace,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            restore_terminal(agent_panel, metadata, focus, None, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            return;
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |_cx| {
            let panel = AgentPanel::load(workspace.clone(), async_window_cx.clone()).await?;

            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                let panel = workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel.clone()
                });
                restore_terminal(panel, &metadata, focus, Some(workspace), window, cx);
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn activate_terminal_in_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        metadata: TerminalThreadMetadata,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let terminal_id = metadata.terminal_id;
        self.record_terminal_access(terminal_id);
        self.active_entry = Some(ActiveEntry::Terminal {
            terminal_id,
            workspace: workspace.clone(),
        });

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        Self::load_agent_terminal_in_workspace(workspace, &metadata, true, window, cx);

        self.update_entries(cx);
    }

    fn open_workspace_and_activate_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let host = project_group_key.host().cloned();
        let provisional_key = provisional_group_for_paths(project_group_key, &folder_paths);
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            let workspace = result?;
            this.update_in(cx, |this, window, cx| {
                this.activate_terminal_in_workspace(&workspace, metadata, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn all_workspaces(&self, cx: &App) -> Vec<Entity<Workspace>> {
        let multi_workspace = self.multi_workspace.upgrade();
        thread_worktree_archive::workspaces_for_archive(multi_workspace.as_ref(), cx)
    }

    async fn wait_for_archive_workspace_metadata(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::AsyncApp,
    ) {
        let scans_complete =
            workspace.read_with(cx, |workspace, cx| workspace.worktree_scans_complete(cx));
        scans_complete.await;

        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let barriers = project.update(cx, |project, cx| {
            let repositories = project
                .repositories(cx)
                .values()
                .cloned()
                .collect::<Vec<_>>();
            repositories
                .into_iter()
                .map(|repository| repository.update(cx, |repository, _| repository.barrier()))
                .collect::<Vec<_>>()
        });
        for barrier in barriers {
            let result: anyhow::Result<()> = barrier.await.map_err(|_| {
                anyhow::anyhow!("git repository barrier canceled while archiving worktree")
            });
            result.log_err();
        }
    }

    fn open_workspace_for_archive(
        &mut self,
        folder_paths: PathList,
        project_group_key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Entity<Workspace>, &mut Window, &mut Context<Self>) + 'static,
        failed: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            drop(then);
            failed(self, cx);
            return;
        };

        let host = project_group_key.host().cloned();
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let modal_workspace = active_workspace.clone();

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                Some(project_group_key),
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Add,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            remote_connection::dismiss_connection_modal(&modal_workspace, cx);
            let workspace = match result {
                Ok(workspace) => workspace,
                Err(error) => {
                    drop(then);
                    this.update(cx, |this, cx| failed(this, cx))?;
                    return Err(error);
                }
            };
            Self::wait_for_archive_workspace_metadata(&workspace, cx).await;

            this.update_in(cx, |this, window, cx| then(this, workspace, window, cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn close_terminal(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = metadata.terminal_id;
        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| entry.is_active_terminal(terminal_id));
        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Terminal(terminal)
                        if terminal.metadata.terminal_id == terminal_id
                )
            })
            .and_then(|position| self.top_entry_after_removal(position));

        self.close_terminal_entry(
            metadata,
            workspace,
            is_active,
            neighbor.as_ref(),
            window,
            cx,
        );
    }

    fn close_terminal_entry(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        is_active: bool,
        neighbor: Option<&ListEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = metadata.terminal_id;

        // Closing from the sidebar must not steal focus, since the row's
        // workspace may not be the active workspace.
        let mut was_shown = false;
        if let ThreadEntryWorkspace::Open(workspace) = workspace {
            workspace.update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        was_shown = panel.active_terminal_id() == Some(terminal_id);
                        panel.close_terminal(terminal_id, window, cx);
                    });
                }
            });
        }
        if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
            store.update(cx, |store, cx| {
                store.delete(terminal_id, cx);
            });
        }

        if is_active {
            self.activate_after_removal(neighbor, window, cx);
        }
        if was_shown {
            Self::close_empty_agent_panel(workspace, window, cx);
        }
        self.update_entries(cx);
    }

    fn remove_workspaces_then(
        &mut self,
        workspaces_to_remove: Vec<Entity<Workspace>>,
        close_item_tasks: Vec<Task<anyhow::Result<()>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        finish: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cancelled: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        if workspaces_to_remove.is_empty() && close_item_tasks.is_empty() {
            finish(self, window, cx);
            return;
        }

        let remove_task = if workspaces_to_remove.is_empty() {
            None
        } else {
            let Some(multi_workspace) = self.multi_workspace.upgrade() else {
                drop(finish);
                cancelled(self, cx);
                return;
            };
            Some(multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.remove(workspaces_to_remove, RemovalIntent::KeepProject, window, cx)
            }))
        };

        cx.spawn_in(window, async move |this, cx| {
            let removed = match remove_task {
                Some(remove_task) => remove_task.await,
                None => Ok(true),
            };
            if !matches!(removed, Ok(true)) {
                // Dropping `finish` first releases what it holds, such as a deletion guard.
                drop(finish);
                this.update(cx, |this, cx| cancelled(this, cx))?;
                removed?;
                return anyhow::Ok(());
            }

            for task in close_item_tasks {
                let result: anyhow::Result<()> = task.await;
                result.log_err();
            }

            this.update_in(cx, |this, window, cx| finish(this, window, cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn close_items_for_archived_worktrees(
        &self,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
        host: Option<&RemoteConnectionOptions>,
        workspaces_to_remove: &mut Vec<Entity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<anyhow::Result<()>>> {
        if roots_to_archive.is_empty() {
            return Vec::new();
        }

        let archive_paths: HashSet<&Path> = roots_to_archive
            .iter()
            .map(|root| root.root_path.as_path())
            .collect();

        let mut mixed_workspaces: Vec<(Entity<Workspace>, Vec<WorktreeId>)> = Vec::new();

        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let all_workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();

            for workspace in all_workspaces {
                if workspaces_to_remove.contains(&workspace) {
                    continue;
                }

                let project = workspace.read(cx).project().read(cx);
                if project.remote_connection_identity(cx) != host.map(|host| host.identity()) {
                    continue;
                }
                let visible_worktrees: Vec<_> = project
                    .visible_worktrees(cx)
                    .map(|worktree| (worktree.read(cx).id(), worktree.read(cx).abs_path()))
                    .collect();

                let archived_worktree_ids: Vec<WorktreeId> = visible_worktrees
                    .iter()
                    .filter(|(_, path)| archive_paths.contains(path.as_ref()))
                    .map(|(id, _)| *id)
                    .collect();

                if archived_worktree_ids.is_empty() {
                    continue;
                }

                if visible_worktrees.len() == archived_worktree_ids.len() {
                    workspaces_to_remove.push(workspace);
                } else {
                    mixed_workspaces.push((workspace, archived_worktree_ids));
                }
            }
        }

        let mut close_item_tasks = Vec::new();
        for (workspace, archived_worktree_ids) in &mixed_workspaces {
            let panes: Vec<_> = workspace.read(cx).panes().to_vec();
            for pane in panes {
                let items_to_close: Vec<EntityId> = pane
                    .read(cx)
                    .items()
                    .filter(|item| {
                        item.project_path(cx)
                            .is_some_and(|pp| archived_worktree_ids.contains(&pp.worktree_id))
                    })
                    .map(|item| item.item_id())
                    .collect();

                if !items_to_close.is_empty() {
                    let task = pane.update(cx, |pane, cx| {
                        pane.close_items(window, cx, SaveIntent::Close, &|item_id| {
                            items_to_close.contains(&item_id)
                        })
                    });
                    close_item_tasks.push(task);
                }
            }
        }

        close_item_tasks
    }

    fn archive_thread(
        &mut self,
        session_id: &acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (metadata, thread_entry) = self.thread_to_archive(session_id, cx);
        if let Some(entry) = &metadata
            && coordinators::managed(entry.thread_id, cx)
        {
            let id = entry.thread_id;
            let session_id = session_id.clone();
            let ready = coordinators::prepare_archive(vec![id], false, window, cx);
            cx.spawn_in(window, async move |this, cx| {
                let result = ready.await;
                this.update_in(cx, |this, window, cx| match result {
                    Ok(Some(guard)) => {
                        let (metadata, thread) = this.thread_to_archive(&session_id, cx);
                        if metadata
                            .as_ref()
                            .is_some_and(|entry| entry.thread_id == id && !entry.archived)
                        {
                            guard.commit(id, false, cx);
                            this.archive_thread_in_loaded_workspace(
                                &session_id,
                                metadata,
                                thread,
                                window,
                                cx,
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(error) => drop(window.prompt(
                        gpui::PromptLevel::Critical,
                        "Cannot archive thread",
                        Some(&error.to_string()),
                        &["OK"],
                        cx,
                    )),
                })
            })
            .detach_and_log_err(cx);
            return;
        }
        self.archive_thread_in_loaded_workspace(session_id, metadata, thread_entry, window, cx);
    }

    fn thread_to_archive(
        &self,
        session_id: &acp::SessionId,
        cx: &App,
    ) -> (Option<ThreadMetadata>, Option<Arc<ThreadEntry>>) {
        let metadata = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(session_id)
            .cloned();
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_entry = self.contents.entries.iter().find_map(|entry| match entry {
            ListEntry::Thread(thread) => metadata_thread_id
                .map_or_else(
                    || thread.metadata.session_id.as_ref() == Some(session_id),
                    |thread_id| thread.metadata.thread_id == thread_id,
                )
                .then(|| thread.clone()),
            _ => None,
        });
        (metadata, thread_entry)
    }

    fn archive_thread_in_loaded_workspace(
        &mut self,
        session_id: &acp::SessionId,
        metadata: Option<ThreadMetadata>,
        thread_entry: Option<Arc<ThreadEntry>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_id = metadata_thread_id.or_else(|| {
            thread_entry
                .as_ref()
                .map(|thread| thread.metadata.thread_id)
        });
        if thread_id.is_some_and(|id| self.busy_thread_panel(id, cx).is_some()) {
            return;
        }
        let active_workspace = thread_id.and_then(|thread_id| {
            self.active_entry.as_ref().and_then(|entry| {
                if entry.is_active_thread(&thread_id) {
                    Some(entry.workspace().clone())
                } else {
                    None
                }
            })
        });
        let thread_folder_paths = metadata
            .as_ref()
            .map(|metadata| metadata.folder_paths().clone())
            .or_else(|| {
                thread_entry
                    .as_ref()
                    .map(|thread| thread.metadata.folder_paths().clone())
            })
            .or_else(|| {
                active_workspace
                    .as_ref()
                    .map(|workspace| PathList::new(&workspace.read(cx).root_paths(cx)))
            });

        let current_pos = self.contents.entries.iter().position(|entry| match entry {
            ListEntry::Thread(thread) => thread_id.map_or_else(
                || thread.metadata.session_id.as_ref() == Some(session_id),
                |tid| thread.metadata.thread_id == tid,
            ),
            _ => false,
        });
        let neighbor = current_pos.and_then(|position| self.top_entry_after_removal(position));

        let thread_remote_connection = metadata
            .as_ref()
            .and_then(|metadata| metadata.remote_connection.clone());
        self.archive_and_activate(
            thread_id,
            neighbor.as_ref(),
            thread_folder_paths.as_ref(),
            thread_remote_connection.as_ref(),
            window,
            cx,
        );
    }

    fn archive_and_activate(
        &mut self,
        thread_id: Option<agent_ui::ThreadId>,
        neighbor: Option<&ListEntry>,
        thread_folder_paths: Option<&PathList>,
        thread_remote_connection: Option<&RemoteConnectionOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_id) = thread_id {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.archive(thread_id, None, cx);
            });
        }

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| thread_id.is_some_and(|tid| entry.is_active_thread(&tid)));

        // The archived thread must not stay on screen, and starting a fresh draft in
        // its place would put an empty row where it was.
        let workspace = thread_folder_paths.and_then(|folder_paths| {
            self.multi_workspace.upgrade().and_then(|multi_workspace| {
                multi_workspace.read(cx).workspace_for_paths(
                    folder_paths,
                    thread_remote_connection,
                    cx,
                )
            })
        });
        let panel = workspace
            .as_ref()
            .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx));
        let shows_archived_thread = panel.as_ref().is_some_and(|panel| {
            panel
                .read(cx)
                .active_conversation_view()
                .map(|conversation_view| conversation_view.read(cx).parent_id())
                .is_some_and(|live_thread_id| thread_id == Some(live_thread_id))
        });
        if shows_archived_thread && let Some(panel) = panel {
            panel.update(cx, |panel, cx| panel.clear_base_view(window, cx));
        }

        if is_active {
            self.activate_after_removal(neighbor, window, cx);
        }
        if shows_archived_thread && let Some(workspace) = workspace {
            Self::close_empty_agent_panel(&ThreadEntryWorkspace::Open(workspace), window, cx);
        }
        self.update_entries(cx);
    }

    async fn archive_worktree_roots(
        roots: Vec<thread_worktree_archive::RootPlan>,
        cancel_receivers: &[async_channel::Receiver<()>],
        removed_paths: &mut Vec<PathBuf>,
        cx: &mut gpui::AsyncApp,
    ) -> anyhow::Result<ArchiveWorktreeOutcome> {
        let is_cancelled = || cancel_receivers.iter().any(|receiver| receiver.is_closed());
        cx.update(|cx| {
            roots
                .iter()
                .try_for_each(|root| root.ensure_buffers_saved(cx))
        })?;
        let mut checkpoints = std::collections::VecDeque::new();
        let outcome = async {
            for root in roots {
                if is_cancelled() {
                    return Ok(ArchiveWorktreeOutcome::Cancelled);
                }
                let id = thread_worktree_archive::persist_worktree_state(&root, cx).await?;
                checkpoints.push_back((id, root));
            }

            while let Some((_, root)) = checkpoints.front() {
                if is_cancelled() {
                    return Ok(ArchiveWorktreeOutcome::Cancelled);
                }
                thread_worktree_archive::remove_root(root.clone(), cx).await?;
                removed_paths.push(root.root_path.clone());
                checkpoints.pop_front();
            }
            Ok(ArchiveWorktreeOutcome::Success)
        }
        .await;
        for (id, root) in checkpoints.into_iter().rev() {
            thread_worktree_archive::rollback_persist(id, &root, cx).await;
        }
        outcome
    }

    fn activate_workspace(
        &self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |mw, cx| {
                mw.activate(workspace.clone(), None, window, cx);
            });
        }
    }

    fn archive_selected_thread(
        &mut self,
        _: &ArchiveSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        match self.contents.entries.get(ix) {
            Some(ListEntry::Thread(thread)) => {
                if is_busy(thread.status) && !coordinators::managed(thread.metadata.thread_id, cx) {
                    return;
                }
                if thread.draft.is_some() {
                    let workspace = thread.workspace.clone();
                    let draft_id = thread.metadata.thread_id;
                    self.remove_draft(draft_id, &workspace, window, cx);
                } else if let Some(session_id) = thread.metadata.session_id.clone() {
                    self.archive_thread(&session_id, window, cx);
                }
            }
            Some(ListEntry::Terminal(terminal)) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.close_terminal(&metadata, &workspace, window, cx);
            }
            _ => {}
        }
    }

    fn rename_selected_thread(
        &mut self,
        _: &RenameSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        let Some((target, title)) = self
            .contents
            .entries
            .get(ix)
            .and_then(RenameTarget::from_entry)
        else {
            return;
        };
        self.start_renaming_entry(ix, target, title, window, cx);
    }

    fn record_thread_access(&mut self, id: &ThreadId) {
        self.thread_last_accessed.insert(*id, Utc::now());
    }

    fn record_terminal_access(&mut self, id: TerminalId) {
        self.terminal_last_accessed.insert(id, Utc::now());
    }

    fn record_thread_interacted(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut App) {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, cx| {
            store.update_interacted_at(thread_id, Utc::now(), cx);
        })
    }

    fn thread_display_time(metadata: &ThreadMetadata) -> DateTime<Utc> {
        metadata.interacted_at.unwrap_or(metadata.updated_at)
    }

    fn push_entries_by_display_time(
        entries: &mut Vec<ListEntry>,
        terminals: Vec<TerminalEntry>,
        threads: Vec<Arc<ThreadEntry>>,
        group_key: &ProjectGroupKey,
        fallback_label: SharedString,
        known_worktrees: Vec<KnownWorktree>,
        worker_worktree_paths: &HashSet<SharedString>,
        branch_by_path: &HashMap<PathBuf, SharedString>,
        worktree_pull_requests: &HashMap<WorktreeLocation, WorktreePullRequest>,
        worktree_group_order: &[SharedString],
        collapsed_worktree_groups: &HashSet<SharedString>,
        hidden_worktree_paths: &HashSet<WorktreeLocation>,
        active_agent_paths: &HashSet<PathBuf>,
        notified_threads: &HashSet<agent_ui::ThreadId>,
        current_session_ids: &mut HashSet<acp::SessionId>,
        current_thread_ids: &mut HashSet<agent_ui::ThreadId>,
    ) {
        fn display_time(entry: &ListEntry) -> DateTime<Utc> {
            match entry {
                ListEntry::Thread(thread) => Sidebar::thread_display_time(&thread.metadata),
                ListEntry::Terminal(terminal) => terminal.metadata.created_at,
                ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. } => {
                    unreachable!()
                }
            }
        }

        fn worktree(
            entry: &ListEntry,
        ) -> Option<(
            SharedString,
            Vec<SharedString>,
            SharedString,
            Vec<(SharedString, Option<SharedString>)>,
        )> {
            let worktrees = match entry {
                ListEntry::Thread(thread) => &thread.worktrees,
                ListEntry::Terminal(terminal) => &terminal.worktrees,
                ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. } => return None,
            };
            let first = worktrees.first()?;
            let extra_worktrees = worktrees
                .iter()
                .skip(1)
                .filter_map(|info| Some((info.worktree_name.clone()?, info.branch_name.clone())))
                .collect();
            Some((
                first.full_path.clone(),
                worktrees
                    .iter()
                    .map(|info| info.full_path.clone())
                    .collect(),
                first.worktree_name.clone()?,
                extra_worktrees,
            ))
        }

        let row_entries = terminals
            .into_iter()
            .map(ListEntry::Terminal)
            .chain(threads.into_iter().map(ListEntry::Thread))
            .sorted_by_key(|right| std::cmp::Reverse(display_time(right)));

        struct Group {
            id: SharedString,
            path: SharedString,
            roots: Vec<SharedString>,
            label: SharedString,
            extra_worktrees: Vec<(SharedString, Option<SharedString>)>,
            rows: Vec<ListEntry>,
        }
        let mut groups: Vec<Group> = Vec::new();
        for entry in row_entries {
            if let ListEntry::Thread(thread) = &entry {
                if let Some(session_id) = &thread.metadata.session_id {
                    current_session_ids.insert(session_id.clone());
                }
                current_thread_ids.insert(thread.metadata.thread_id);
            }
            let (path, roots, label, extra_worktrees) = worktree(&entry).unwrap_or_else(|| {
                (
                    SharedString::default(),
                    vec![SharedString::default()],
                    fallback_label.clone(),
                    Vec::new(),
                )
            });
            let id = worktree_group_id_for_roots(group_key, roots.iter().map(|root| root.as_ref()));
            match groups.iter_mut().find(|group| group.id == id) {
                Some(group) => group.rows.push(entry),
                None => groups.push(Group {
                    id,
                    path,
                    roots,
                    label,
                    extra_worktrees,
                    rows: vec![entry],
                }),
            }
        }

        for known in &known_worktrees {
            let id = worktree_group_id_for_roots(
                group_key,
                known.roots.iter().map(|root| root.as_ref()),
            );
            if let Some(group) = groups.iter_mut().find(|group| group.id == id) {
                if group_key.path_list().paths().len() > 1 && known.roots.len() == 1 {
                    group.label = known.label.clone();
                }
            } else if !known
                .roots
                .iter()
                .any(|root| worker_worktree_paths.contains(root))
            {
                groups.push(Group {
                    id,
                    path: known.path.clone(),
                    roots: known.roots.clone(),
                    label: known.label.clone(),
                    extra_worktrees: known.extra_worktrees.clone(),
                    rows: Vec::new(),
                });
            }
        }

        groups.retain(|group| {
            !hidden_worktree_paths.contains(&WorktreeLocation::new(
                group_key.host(),
                Path::new(group.path.as_ref()),
            ))
        });

        // Stable, so groups without a saved position stay most-recent-first, above the saved ones.
        groups.sort_by_key(|group| {
            worktree_group_order
                .iter()
                .position(|ordered| *ordered == group.id)
                .map_or(0, |position| position + 1)
        });
        let ids: Vec<SharedString> = groups.iter().map(|group| group.id.clone()).collect();
        for (
            index,
            Group {
                id,
                path,
                roots,
                label,
                extra_worktrees,
                rows,
            },
        ) in groups.into_iter().enumerate()
        {
            let is_collapsed = collapsed_worktree_groups.contains(&id);
            let threads = rows.iter().filter_map(|row| match row {
                ListEntry::Thread(thread) => Some(thread),
                _ => None,
            });
            let pull_request_targets = pull_request_targets(
                group_key.host(),
                roots
                    .iter()
                    .map(|root| (root, branch_by_path.get(Path::new(root.as_ref())))),
            );
            entries.push(ListEntry::WorktreeHeader {
                pull_request: header_pull_request(&pull_request_targets, worktree_pull_requests),
                pull_request_targets,
                branch: branch_by_path.get(Path::new(path.as_ref())).cloned(),
                extra_worktrees,
                is_linked: known_worktrees.iter().any(|known| {
                    known.is_linked
                        && worktree_group_id_for_roots(
                            group_key,
                            known.roots.iter().map(|root| root.as_ref()),
                        ) == id
                }),
                has_rows: !rows.is_empty(),
                is_collapsed,
                previous: index
                    .checked_sub(1)
                    .and_then(|index| ids.get(index).cloned()),
                next: ids.get(index + 1).cloned(),
                has_running_threads: threads
                    .clone()
                    .any(|thread| thread.status == AgentThreadStatus::Running),
                waiting_thread_count: threads
                    .clone()
                    .filter(|thread| thread.status == AgentThreadStatus::WaitingForConfirmation)
                    .count(),
                has_active_agent: active_agent_paths.contains(Path::new(path.as_ref())),
                has_notifications: rows.iter().any(|row| match row {
                    ListEntry::Thread(thread) => {
                        notified_threads.contains(&thread.metadata.thread_id)
                    }
                    ListEntry::Terminal(terminal) => terminal.has_notification,
                    _ => false,
                }),
                collapsed_rows: if is_collapsed {
                    rows.clone()
                } else {
                    Vec::new()
                },
                id,
                path,
                roots,
                label,
            });
            if !is_collapsed {
                entries.extend(rows);
            }
        }
    }

    /// The sort order used by the ctrl-tab switcher
    fn switcher_entry_cmp(
        &self,
        left: &ThreadSwitcherEntry,
        right: &ThreadSwitcherEntry,
    ) -> Ordering {
        let sort_time = |entry: &ThreadSwitcherEntry| match entry {
            ThreadSwitcherEntry::Thread(entry) => self
                .thread_last_accessed
                .get(&entry.metadata.thread_id)
                .copied()
                .or(entry.metadata.interacted_at)
                .unwrap_or(entry.metadata.updated_at),
            ThreadSwitcherEntry::Terminal(entry) => self
                .terminal_last_accessed
                .get(&entry.metadata.terminal_id)
                .copied()
                .unwrap_or(entry.metadata.created_at),
        };

        // .reverse() = most recent first
        sort_time(left).cmp(&sort_time(right)).reverse()
    }

    fn mru_entries_for_switcher(&self, cx: &App) -> Vec<ThreadSwitcherEntry> {
        let worktree_label_mode = cx.flag_value::<AgentThreadWorktreeLabelFlag>();
        let switcher_worktrees = |worktrees: &[ThreadItemWorktreeInfo]| {
            apply_worktree_label_mode(
                worktrees
                    .iter()
                    .cloned()
                    .map(|mut wt| {
                        wt.highlight_positions = Vec::new();
                        wt
                    })
                    .collect(),
                worktree_label_mode,
            )
        };
        let mut current_header_label: Option<SharedString> = None;
        let mut current_header_key: Option<ProjectGroupKey> = None;
        let mut entries: Vec<ThreadSwitcherEntry> = self
            .contents
            .entries
            .iter()
            .flat_map(|entry| {
                let collapsed_rows = match entry {
                    ListEntry::WorktreeHeader { collapsed_rows, .. } => collapsed_rows.as_slice(),
                    _ => &[],
                };
                std::iter::once(entry).chain(collapsed_rows)
            })
            .filter_map(|entry| match entry {
                ListEntry::ProjectHeader { label, key, .. } => {
                    current_header_label = Some(label.clone());
                    current_header_key = Some(key.clone());
                    None
                }
                ListEntry::WorktreeHeader { .. } => None,
                ListEntry::Thread(thread) => {
                    if thread.draft == Some(DraftKind::Empty) {
                        return None;
                    }
                    if !thread.metadata.is_projectless()
                        && let ThreadEntryWorkspace::Closed { .. } = &thread.workspace
                    {
                        let key = current_header_key.as_ref()?;
                        let multi_workspace = self.multi_workspace.upgrade()?;
                        multi_workspace
                            .read(cx)
                            .workspaces_for_project_group(key, cx)
                            .next()?;
                    }
                    let workspace = thread.workspace.clone();
                    let notified = self.contents.is_thread_notified(&thread.metadata.thread_id);
                    let timestamp: SharedString =
                        format_history_entry_timestamp(Self::thread_display_time(&thread.metadata))
                            .into();
                    Some(ThreadSwitcherEntry::Thread(ThreadSwitcherThreadEntry {
                        title: thread.metadata.display_title(),
                        icon: thread.icon,
                        icon_from_external_svg: thread.icon_from_external_svg.clone(),
                        status: thread.status,
                        metadata: thread.metadata.clone(),
                        workspace,
                        project_name: if thread.metadata.is_projectless() {
                            Some("No Project".into())
                        } else {
                            current_header_label.clone()
                        },
                        worktrees: switcher_worktrees(&thread.worktrees),
                        diff_stats: thread.diff_stats,
                        is_title_generating: thread.is_title_generating,
                        notified,
                        timestamp,
                    }))
                }
                ListEntry::Terminal(terminal) => {
                    let timestamp: SharedString =
                        format_history_entry_timestamp(terminal.metadata.created_at).into();
                    Some(ThreadSwitcherEntry::Terminal(ThreadSwitcherTerminalEntry {
                        metadata: terminal.metadata.clone(),
                        workspace: terminal.workspace.clone(),
                        project_name: current_header_label.clone(),
                        worktrees: switcher_worktrees(&terminal.worktrees),
                        notified: self
                            .contents
                            .is_terminal_notified(terminal.metadata.terminal_id),
                        timestamp,
                    }))
                }
            })
            .collect();

        for (project, thread) in &self.contents.managed {
            if entries.iter().any(|entry| {
                matches!(entry,ThreadSwitcherEntry::Thread(row) if row.metadata.thread_id==thread.metadata.thread_id)
            }) {continue}
            entries.push(ThreadSwitcherEntry::Thread(ThreadSwitcherThreadEntry {
                title: thread.metadata.display_title(),
                icon: thread.icon,
                icon_from_external_svg: thread.icon_from_external_svg.clone(),
                status: thread.status,
                metadata: thread.metadata.clone(),
                workspace: thread.workspace.clone(),
                project_name: Some(project.clone()),
                worktrees: switcher_worktrees(&thread.worktrees),
                diff_stats: thread.diff_stats,
                is_title_generating: thread.is_title_generating,
                notified: self.contents.is_thread_notified(&thread.metadata.thread_id),
                timestamp: format_history_entry_timestamp(Self::thread_display_time(
                    &thread.metadata,
                ))
                .into(),
            }));
        }
        entries.sort_by(|a, b| self.switcher_entry_cmp(a, b));

        entries
    }

    fn dismiss_thread_switcher(&mut self, cx: &mut Context<Self>) {
        self.thread_switcher = None;
        self._thread_switcher_subscriptions.clear();
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(None, cx);
            });
        }
    }

    fn on_toggle_thread_switcher(
        &mut self,
        action: &ToggleThreadSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(action.select_last, window, cx);
    }

    fn preview_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata.thread_id,
                        session_id: metadata.session_id.clone(),
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    Self::load_agent_thread_in_workspace(workspace, metadata, false, window, cx);
                }
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Terminal {
                        terminal_id: metadata.terminal_id,
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    Self::load_agent_terminal_in_workspace(workspace, metadata, false, window, cx);
                }
            }
        }
    }

    fn confirm_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace: ThreadEntryWorkspace::Open(workspace),
            } => {
                if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                    multi_workspace.update(cx, |multi_workspace, cx| {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        multi_workspace.retain_active_workspace(cx);
                    });
                }
                self.record_thread_access(&metadata.thread_id);
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.update_entries(cx);
                self.dismiss_thread_switcher(cx);
                Self::load_agent_thread_in_workspace(workspace, metadata, true, window, cx);
            }
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace:
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    },
            } => {
                self.record_thread_access(&metadata.thread_id);
                self.dismiss_thread_switcher(cx);
                self.open_workspace_and_activate_thread(
                    metadata.clone(),
                    folder_paths.clone(),
                    project_group_key,
                    window,
                    cx,
                );
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                self.dismiss_thread_switcher(cx);
                self.activate_terminal_entry(metadata.clone(), workspace.clone(), true, window, cx);
            }
        }
    }

    fn toggle_thread_switcher_impl(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_switcher) = &self.thread_switcher {
            thread_switcher.update(cx, |switcher, cx| {
                if select_last {
                    switcher.select_previous(&SelectPrevious, window, cx);
                } else {
                    switcher.select_next(&SelectNext, window, cx);
                }
            });
            return;
        }

        let entries = self.mru_entries_for_switcher(cx);
        if entries.len() < 2 {
            return;
        }

        let weak_multi_workspace = self.multi_workspace.clone();

        // Snapshot the active entry (thread or terminal) so dismissal can
        // restore it.
        let original_active_entry = self.active_entry.clone();
        let original_metadata = match &original_active_entry {
            Some(ActiveEntry::Thread { thread_id, .. }) => {
                entries.iter().find_map(|entry| match entry {
                    ThreadSwitcherEntry::Thread(entry)
                        if *thread_id == entry.metadata.thread_id =>
                    {
                        Some(entry.metadata.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let original_workspace = self
            .multi_workspace
            .upgrade()
            .map(|mw| mw.read(cx).workspace().clone());

        let thread_switcher = cx.new(|cx| ThreadSwitcher::new(entries, select_last, window, cx));

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(&thread_switcher, window, {
            let thread_switcher = thread_switcher.clone();
            move |this, _emitter, event: &ThreadSwitcherEvent, window, cx| match event {
                ThreadSwitcherEvent::Preview(selection) => {
                    this.preview_switcher_selection(selection, window, cx);
                    let focus = thread_switcher.focus_handle(cx);
                    window.focus(&focus, cx);
                }
                ThreadSwitcherEvent::Confirmed(selection) => {
                    this.confirm_switcher_selection(selection, window, cx);
                }
                ThreadSwitcherEvent::Dismissed => {
                    if let Some(mw) = weak_multi_workspace.upgrade() {
                        if let Some(original_ws) = &original_workspace {
                            mw.update(cx, |mw, cx| {
                                mw.activate(original_ws.clone(), None, window, cx);
                            });
                        }
                    }
                    match &original_active_entry {
                        Some(ActiveEntry::Thread { .. }) => {
                            if let (Some(metadata), Some(original_ws)) =
                                (&original_metadata, &original_workspace)
                            {
                                this.active_entry = Some(ActiveEntry::Thread {
                                    thread_id: metadata.thread_id,
                                    session_id: metadata.session_id.clone(),
                                    workspace: original_ws.clone(),
                                });
                                this.update_entries(cx);
                                Self::load_agent_thread_in_workspace(
                                    original_ws,
                                    metadata,
                                    false,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Some(ActiveEntry::Terminal {
                            terminal_id,
                            workspace,
                        }) => {
                            let terminal_id = *terminal_id;
                            let workspace = workspace.clone();
                            this.active_entry = Some(ActiveEntry::Terminal {
                                terminal_id,
                                workspace: workspace.clone(),
                            });
                            this.update_entries(cx);
                            workspace.update(cx, |workspace, cx| {
                                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                    panel.update(cx, |panel, cx| {
                                        panel.activate_terminal(terminal_id, false, window, cx);
                                    });
                                }
                            });
                        }
                        None => {}
                    }
                    this.dismiss_thread_switcher(cx);
                }
            }
        }));

        subscriptions.push(cx.subscribe_in(
            &thread_switcher,
            window,
            |this, _emitter, _event: &gpui::DismissEvent, _window, cx| {
                this.dismiss_thread_switcher(cx);
            },
        ));

        let focus = thread_switcher.focus_handle(cx);
        let overlay_view = gpui::AnyView::from(thread_switcher.clone());

        // Replay the initial preview that was emitted during construction
        // before subscriptions were wired up.
        let initial_preview = thread_switcher
            .read(cx)
            .selected_entry()
            .map(ThreadSwitcherEntry::selection);

        self.thread_switcher = Some(thread_switcher);
        self._thread_switcher_subscriptions = subscriptions;
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(Some(overlay_view), cx);
            });
        }

        if let Some(selection) = initial_preview {
            self.preview_switcher_selection(&selection, window, cx);
        }

        window.focus(&focus, cx);
    }

    fn render_rename_title_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h_full()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.finish_entry_rename(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                this.finish_entry_rename(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    if matches!(this.rename_target, Some(RenameTarget::Project(_))) {
                        this.rename_target = None;
                        this.focus_handle.focus(window, cx);
                        this.update_entries(cx);
                        return;
                    }
                    this.finish_entry_rename(window, cx);
                }),
            )
            .child(self.rename_editor.clone())
            .into_any_element()
    }

    fn render_thread(
        &self,
        ix: usize,
        thread: &ThreadEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_notification = self.contents.is_thread_notified(&thread.metadata.thread_id);

        let title: SharedString = thread.metadata.display_title();
        let metadata = thread.metadata.clone();
        let thread_workspace = thread.workspace.clone();

        let is_hovered = self.hovered_thread_index == Some(ix);
        let is_selected = is_active;
        let is_draft = thread.draft.is_some();
        let is_empty_draft = thread.draft == Some(DraftKind::Empty);
        let can_request_stop = is_busy(thread.status);
        let is_renaming =
            self.rename_target == Some(RenameTarget::Thread(thread.metadata.thread_id));

        let thread_id_for_actions = thread.metadata.thread_id;
        let session_id_for_delete = thread.metadata.session_id.clone();
        let focus_handle = self.focus_handle.clone();
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let id = SharedString::from(format!("thread-entry-{}", ix));

        let color = cx.theme().colors();
        let button_hover_bg = sidebar_action_hover_background(cx);
        let button_active_bg = color.element_active;

        let timestamp: SharedString = if is_empty_draft {
            SharedString::default()
        } else {
            format_history_entry_timestamp(Self::thread_display_time(&thread.metadata)).into()
        };

        let title_generating = thread.is_title_generating
            || self
                .regenerating_titles
                .contains_key(&thread.metadata.thread_id);

        let pinned = ix >= self.contents.entries.len();
        let description = pinned.then(|| {
            let project = self
                .contents
                .managed
                .iter()
                .find(|(_, row)| row.metadata.thread_id == thread_id_for_actions)
                .map(|(name, _)| name.to_string())
                .unwrap_or_default();
            let status = coordinators::summary(thread_id_for_actions, cx).unwrap_or_default();
            format!("{project} · {status}")
        });
        let thread_item = ThreadItem::new(id, title.clone())
            .when_some(description, |item, label| item.project_name(label))
            .when(pinned, |item| {
                let mut worktrees = thread.worktrees.clone();
                if let [worktree] = worktrees.as_mut_slice()
                    && worktree.branch_name.is_none()
                    && let Some(branch) = coordinators::worker_branch(thread_id_for_actions, cx)
                {
                    worktree.branch_name = Some(branch.to_owned().into());
                }
                let owner = PullRequestOwner::Worker(thread_id_for_actions);
                item.worktrees(worktrees).when_some(
                    self.pull_request(&owner),
                    |item, pull_request| {
                        item.end_slot(Self::render_pull_request_button(
                            format!("worker-pull-request-{ix}").into(),
                            owner,
                            pull_request.state,
                            cx,
                        ))
                    },
                )
            })
            .left_padding(px(
                if thread.metadata.is_projectless()
                    || pinned && coordinators::is_coordinator(thread_id_for_actions, cx)
                {
                    SECTION_THREAD_LEFT_PADDING
                } else {
                    THREAD_LEFT_PADDING
                },
            ))
            .icon(thread.icon)
            .status(thread.status)
            .when_some(thread.icon_from_external_svg.clone(), |this, svg| {
                this.custom_icon_from_external_svg(svg)
            })
            .timestamp(timestamp)
            .timestamp_in_title_row(true)
            .highlight_positions(thread.highlight_positions.to_vec())
            .title_generating(title_generating)
            .notified(has_notification)
            .selected(is_selected)
            .focused(is_focused)
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.title_slot(title_editor)
            })
            .when(
                pinned && !is_renaming && coordinators::is_coordinator(thread_id_for_actions, cx),
                |this| {
                    this.title_end_slot(self.render_coordinator_disclosure(
                        ix,
                        thread_id_for_actions,
                        cx,
                    ))
                },
            )
            .when(is_hovered && !is_renaming, |this| {
                let rename_button = IconButton::new(("rename-thread", ix), IconName::Pencil)
                    .hover_background(button_hover_bg)
                    .active_background(button_active_bg)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus_handle = focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                "Rename Thread",
                                &RenameSelectedThread,
                                &focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click({
                        let title = title.clone();
                        cx.listener(move |this, _, window, cx| {
                            this.start_renaming_entry(
                                ix,
                                RenameTarget::Thread(thread_id_for_actions),
                                title.clone(),
                                window,
                                cx,
                            );
                        })
                    });

                let contextual_action: Option<AnyElement> = if can_request_stop {
                    Some(
                        IconButton::new("stop-thread", IconName::Stop)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Error)
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .tooltip(Tooltip::text(
                                if thread.status == AgentThreadStatus::Unconfirmed {
                                    "Request Stop (Activity Unconfirmed)"
                                } else {
                                    "Stop Generation"
                                },
                            ))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.stop_thread(&thread_id_for_actions, cx);
                            }))
                            .into_any_element(),
                    )
                } else {
                    match thread.draft {
                        Some(_) => Some(
                            IconButton::new("discard_thread", IconName::Close)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Discard Draft"))
                                .on_click({
                                    let thread_workspace = thread_workspace.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        this.remove_draft(
                                            thread_id_for_actions,
                                            &thread_workspace,
                                            window,
                                            cx,
                                        );
                                    })
                                })
                                .into_any_element(),
                        ),
                        None => Some(
                            IconButton::new("archive-thread", IconName::Archive)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip({
                                    let focus_handle = focus_handle.clone();
                                    move |_window, cx| {
                                        Tooltip::for_action_in(
                                            "Archive Thread",
                                            &ArchiveSelectedThread,
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click({
                                    let session_id = session_id_for_delete.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        if let Some(ref session_id) = session_id {
                                            this.archive_thread(session_id, window, cx);
                                        }
                                    })
                                })
                                .into_any_element(),
                        ),
                    }
                };

                this.action_slot(
                    h_flex()
                        .gap_0p5()
                        .child(rename_button)
                        .when_some(contextual_action, |this, action| this.child(action)),
                )
            })
            .on_click({
                let thread_workspace = thread_workspace.clone();
                cx.listener(move |this, _, window, cx| {
                    this.selection = None;
                    match &thread_workspace {
                        ThreadEntryWorkspace::Open(workspace) => {
                            this.activate_thread(metadata.clone(), workspace, false, window, cx);
                        }
                        ThreadEntryWorkspace::Closed {
                            folder_paths,
                            project_group_key,
                        } => {
                            this.open_workspace_and_activate_thread(
                                metadata.clone(),
                                folder_paths.clone(),
                                project_group_key,
                                window,
                                cx,
                            );
                        }
                    }
                })
            });

        if is_draft || thread.metadata.session_id.is_none() {
            return thread_item.into_any_element();
        }

        let Some(session_id) = thread.metadata.session_id.clone() else {
            return thread_item.into_any_element();
        };

        let context_menu_id = SharedString::from(format!("thread-context-menu-{}", ix));
        let sidebar = cx.weak_entity();

        let active_workspace = self.active_workspace(cx);
        let project_group_key = match &thread_workspace {
            ThreadEntryWorkspace::Open(workspace) => workspace.read(cx).project_group_key(cx),
            ThreadEntryWorkspace::Closed {
                project_group_key, ..
            } => project_group_key.clone(),
        };
        let thread_workspace = match &thread_workspace {
            ThreadEntryWorkspace::Open(workspace) => Some(workspace.clone()),
            ThreadEntryWorkspace::Closed { .. } => None,
        };

        let is_zed_thread = thread.metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref();
        let can_open_as_markdown = thread.is_live || is_zed_thread;
        let folder_paths = thread.metadata.folder_paths().clone();

        right_click_menu(context_menu_id)
            .trigger(move |_, _, _| thread_item)
            .menu({
                let thread_id = thread.metadata.thread_id;
                let markdown_title = Some(thread.metadata.display_title());
                let rename_title = title;
                move |_window, cx| {
                    let session_id = session_id.clone();
                    let sidebar = sidebar.clone();
                    let active_workspace = active_workspace.clone();
                    let thread_workspace = thread_workspace.clone();
                    let markdown_title = markdown_title.clone();
                    let rename_title = rename_title.clone();
                    let folder_paths = folder_paths.clone();
                    let git = sidebar
                        .read_with(cx, |sidebar, cx| {
                            sidebar.can_create_worktree(&project_group_key, cx)
                        })
                        .unwrap_or(false);
                    ContextMenu::build(_window, cx, move |mut menu, _window, _cx| {
                        menu = coordinators::menu(menu, thread_id, git, _cx);
                        menu = menu.entry("Rename Title", None, {
                            let sidebar = sidebar.clone();
                            let rename_title = rename_title.clone();
                            move |window, cx| {
                                sidebar
                                    .update(cx, |sidebar, cx| {
                                        sidebar.start_renaming_entry(
                                            ix,
                                            RenameTarget::Thread(thread_id),
                                            rename_title.clone(),
                                            window,
                                            cx,
                                        );
                                    })
                                    .ok();
                            }
                        });

                        if is_zed_thread {
                            menu = menu.entry("Regenerate Thread Title", None, {
                                let session_id = session_id.clone();
                                let sidebar = sidebar.clone();
                                let thread_workspace = thread_workspace.clone();
                                let folder_paths = folder_paths.clone();
                                move |_window, cx| {
                                    sidebar
                                        .update(cx, |sidebar, cx| {
                                            sidebar.regenerate_thread_title(
                                                &session_id,
                                                thread_id,
                                                folder_paths.clone(),
                                                thread_workspace.clone(),
                                                cx,
                                            );
                                        })
                                        .ok();
                                }
                            });
                        }

                        if can_open_as_markdown {
                            menu = menu.entry("Open Thread as Markdown", None, {
                                let session_id = session_id.clone();
                                let markdown_title = markdown_title.clone();
                                let thread_workspace = thread_workspace.clone();
                                move |window, cx| {
                                    if let Some(thread_workspace) = thread_workspace.as_ref()
                                        && let Some(panel) =
                                            thread_workspace.read(cx).panel::<AgentPanel>(cx)
                                    {
                                        let opened = panel.update(cx, |panel, cx| {
                                            panel.open_thread_as_markdown(
                                                thread_id,
                                                thread_workspace.clone(),
                                                window,
                                                cx,
                                            )
                                        });
                                        if opened {
                                            return;
                                        }
                                    }

                                    if is_zed_thread
                                        && let Some(active_workspace) = &active_workspace
                                    {
                                        Self::open_closed_native_thread_as_markdown(
                                            &session_id,
                                            markdown_title.clone(),
                                            active_workspace,
                                            window,
                                            cx,
                                        );
                                    }
                                }
                            });
                        }

                        menu.separator().entry("Archive Thread", None, {
                            let session_id = session_id.clone();
                            move |window, cx| {
                                sidebar
                                    .update(cx, |sidebar, cx| {
                                        sidebar.archive_thread(&session_id, window, cx);
                                    })
                                    .ok();
                            }
                        })
                    })
                }
            })
            .into_any_element()
    }

    fn render_terminal(
        &self,
        ix: usize,
        terminal: &TerminalEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = ElementId::from(format!("terminal-{}", terminal.metadata.terminal_id));
        let timestamp = format_history_entry_timestamp(terminal.metadata.created_at);
        let is_hovered = self.hovered_thread_index == Some(ix);
        let color = cx.theme().colors();
        let button_hover_bg = sidebar_action_hover_background(cx);
        let button_active_bg = color.element_active;
        let metadata = terminal.metadata.clone();
        let workspace = terminal.workspace.clone();
        let focus_handle = self.focus_handle.clone();
        let is_renaming =
            self.rename_target == Some(RenameTarget::Terminal(terminal.metadata.terminal_id));
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let display_title = terminal.metadata.display_title();
        let (icon_char, title, highlight_positions) =
            match split_leading_icon_char(&display_title, &terminal.highlight_positions) {
                Some((icon_char, title, positions)) => (Some(icon_char), title, positions),
                None => (None, display_title, terminal.highlight_positions.clone()),
            };

        let terminal_item = ThreadItem::new(id, title)
            .when(self.worktree_group_id_for_entry(ix).is_some(), |this| {
                this.left_padding(px(THREAD_LEFT_PADDING))
            })
            .icon(IconName::Terminal)
            .when_some(icon_char, |this, icon_char| this.icon_char(icon_char))
            .timestamp(timestamp)
            .timestamp_in_title_row(true)
            .notified(terminal.has_notification)
            .highlight_positions(highlight_positions)
            .selected(is_active)
            .focused(is_focused)
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.title_slot(title_editor)
            })
            .when(is_hovered && !is_renaming, |this| {
                this.action_slot(
                    IconButton::new("close-terminal", IconName::Close)
                        .hover_background(button_hover_bg)
                        .active_background(button_active_bg)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip({
                            let focus_handle = focus_handle.clone();
                            move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Close Terminal",
                                    &ArchiveSelectedThread,
                                    &focus_handle,
                                    cx,
                                )
                            }
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_terminal(&metadata, &workspace, window, cx);
                        })),
                )
            })
            .on_click(cx.listener({
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                move |this, _, window, cx| {
                    this.selection = None;
                    this.activate_terminal_entry(
                        metadata.clone(),
                        workspace.clone(),
                        false,
                        window,
                        cx,
                    );
                }
            }));

        let context_menu_id = SharedString::from(format!("terminal-context-menu-{ix}"));
        let terminal_id = terminal.metadata.terminal_id;
        let rename_title = terminal.metadata.editable_title();
        let sidebar = cx.weak_entity();

        right_click_menu(context_menu_id)
            .trigger(move |_, _, _| terminal_item)
            .menu(move |window, cx| {
                let sidebar = sidebar.clone();
                let rename_title = rename_title.clone();
                ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    menu.entry("Rename Title", None, move |window, cx| {
                        sidebar
                            .update(cx, |sidebar, cx| {
                                sidebar.start_renaming_entry(
                                    ix,
                                    RenameTarget::Terminal(terminal_id),
                                    rename_title.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                })
            })
            .into_any_element()
    }

    fn render_filter_input(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.editor_confirm(window, cx);
                }),
            )
            .child(self.filter_editor.clone())
    }

    fn render_recent_projects_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace = self.multi_workspace.upgrade();

        let workspace = multi_workspace
            .as_ref()
            .map(|mw| mw.read(cx).workspace().downgrade());

        let focus_handle = workspace
            .as_ref()
            .and_then(|ws| ws.upgrade())
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let window_project_groups: Vec<ProjectGroupKey> = multi_workspace
            .as_ref()
            .map(|multi_workspace| multi_workspace.read(cx).project_group_keys(cx))
            .unwrap_or_default();

        let popover_handle = self.recent_projects_popover_handle.clone();

        PopoverMenu::new("sidebar-recent-projects-menu")
            .with_handle(popover_handle)
            .menu(move |window, cx| {
                workspace.as_ref().map(|ws| {
                    SidebarRecentProjects::popover(
                        ws.clone(),
                        window_project_groups.clone(),
                        focus_handle.clone(),
                        window,
                        cx,
                    )
                })
            })
            .trigger_with_tooltip(
                IconButton::new("open-project", IconName::FolderAdd)
                    .icon_size(IconSize::Small)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent)),
                |_window, cx| Tooltip::for_action("Add Project", &OpenRecent::default(), cx),
            )
            .offset(gpui::Point {
                x: px(-2.0),
                y: px(-2.0),
            })
            .anchor(gpui::Anchor::BottomRight)
    }

    fn set_projectless_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.projectless_collapsed != collapsed {
            self.projectless_collapsed = collapsed;
            self.serialize(cx);
            self.update_entries(cx);
        }
    }

    fn new_projectless_thread(
        &mut self,
        _: &NewProjectlessThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_projectless_collapsed(false, cx);
        let key = ProjectGroupKey::new(None, PathList::default());
        self.open_workspace_and_create_entry(
            &key,
            PathList::default(),
            NewEntryTarget::LastCreatedKind,
            window,
            cx,
        );
    }

    fn new_thread_in_group(
        &mut self,
        _: &NewThreadInGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.projectless_thread_selected() {
            self.new_projectless_thread(&NewProjectlessThread, window, cx);
            return;
        }
        if let Some(ix) = self.selection
            && self.new_entry_in_worktree_group(ix, NewEntryTarget::LastCreatedKind, window, cx)
        {
            return;
        }

        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_entry(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(
                    &key,
                    key.path_list().clone(),
                    NewEntryTarget::LastCreatedKind,
                    window,
                    cx,
                );
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_entry(&workspace, window, cx);
        }
    }

    fn new_terminal_thread(
        &mut self,
        _: &NewTerminalThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();

        if self.projectless_thread_selected() {
            return;
        }

        if let Some(ix) = self.selection
            && self.new_entry_in_worktree_group(ix, NewEntryTarget::Terminal, window, cx)
        {
            return;
        }

        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_terminal(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(
                    &key,
                    key.path_list().clone(),
                    NewEntryTarget::Terminal,
                    window,
                    cx,
                );
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_terminal(&workspace, window, cx);
        }
    }

    fn remove_draft(
        &mut self,
        draft_id: ThreadId,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(workspace, ThreadEntryWorkspace::Closed { .. })
            && let Some(metadata) = ThreadMetadataStore::global(cx).read(cx).entry(draft_id)
            && metadata.is_projectless()
            && let Some((target, owner)) = self.find_open_workspace_for_thread(metadata, cx)
            && target.window_id() != window.window_handle().window_id()
        {
            target
                .update(cx, |_, window, cx| {
                    if let Some(panel) = owner.read(cx).panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.remove_thread_without_activating_draft(draft_id, window, cx)
                        });
                    }
                })
                .log_err();
            return;
        }
        let was_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| entry.is_active_thread(&draft_id));

        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id
                )
            })
            .and_then(|position| self.top_entry_after_removal(position));
        self.remove_draft_entry(
            draft_id,
            workspace,
            was_active,
            neighbor.as_ref(),
            window,
            cx,
        );
    }

    fn remove_draft_entry(
        &mut self,
        draft_id: ThreadId,
        workspace: &ThreadEntryWorkspace,
        was_active: bool,
        neighbor: Option<&ListEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut was_shown = false;
        let removed_from_panel = if let ThreadEntryWorkspace::Open(workspace) = workspace {
            workspace.update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    // Activating a fresh draft would put an identical row straight back.
                    panel.update(cx, |panel, cx| {
                        was_shown = panel.active_thread_id(cx) == Some(draft_id);
                        panel.remove_thread_without_activating_draft(draft_id, window, cx);
                    });
                    true
                } else {
                    false
                }
            })
        } else {
            false
        };

        if !removed_from_panel {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.delete(draft_id, cx);
            });
        }

        if was_active {
            self.activate_after_removal(neighbor, window, cx);
        }
        if was_shown {
            Self::close_empty_agent_panel(workspace, window, cx);
        }
        self.update_entries(cx);
    }

    fn workspace_has_nothing_open(workspace: &Entity<Workspace>, cx: &App) -> bool {
        let workspace = workspace.read(cx);
        workspace.items(cx).next().is_none()
            && workspace.panel::<AgentPanel>(cx).is_none_or(|panel| {
                let panel = panel.read(cx);
                panel.active_thread_id(cx).is_none() && panel.active_terminal_id().is_none()
            })
    }

    /// Deleting the worktree on screen shows another workspace of its project, reopening the
    /// project's folders when none is open. One with nothing open is only a blank screen, so
    /// the next entry is opened instead: the top one in the project, else in the whole list.
    fn leave_empty_workspace_for_next_entry(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(shown) = self.active_workspace(cx) else {
            return;
        };
        if !Self::workspace_has_nothing_open(&shown, cx) {
            return;
        }
        self.update_entries(cx);
        let entries = &self.contents.entries;
        let is_row =
            |entry: &&ListEntry| matches!(entry, ListEntry::Thread(_) | ListEntry::Terminal(_));
        let in_project = entries
            .iter()
            .skip_while(|entry| !matches!(entry, ListEntry::ProjectHeader { key: entry_key, .. } if entry_key == key))
            .skip(1)
            .take_while(|entry| !matches!(entry, ListEntry::ProjectHeader { .. }))
            .find(is_row);
        let Some(next) = in_project.or_else(|| entries.iter().find(is_row)).cloned() else {
            return;
        };
        self.empty_workspace_to_close = Some(shown.downgrade());
        self.activate_after_removal(Some(&next), window, cx);
        self.close_left_empty_workspace(window, cx);
    }

    fn close_left_empty_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.empty_workspace_to_close.take() else {
            return;
        };
        let Some(workspace) = workspace.upgrade() else {
            return;
        };
        if self.is_active_workspace(&workspace, cx) {
            self.empty_workspace_to_close = Some(workspace.downgrade());
            return;
        }
        if !Self::workspace_has_nothing_open(&workspace, cx) {
            return;
        }
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace
                .update(cx, |multi_workspace, cx| {
                    multi_workspace.remove([workspace], RemovalIntent::KeepProject, window, cx)
                })
                .detach_and_log_err(cx);
        }
    }

    fn activate_after_removal(
        &mut self,
        neighbor: Option<&ListEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_entry = None;
        let opened = match neighbor {
            Some(ListEntry::Thread(thread))
                if let ThreadEntryWorkspace::Closed {
                    folder_paths,
                    project_group_key,
                } = &thread.workspace =>
            {
                self.open_workspace_and_activate_thread(
                    thread.metadata.clone(),
                    folder_paths.clone(),
                    project_group_key,
                    window,
                    cx,
                );
                true
            }
            Some(ListEntry::Thread(thread))
                if let ThreadEntryWorkspace::Open(workspace) = &thread.workspace =>
            {
                self.activate_thread(thread.metadata.clone(), workspace, false, window, cx);
                true
            }
            Some(entry) => ActivatableEntry::from_list_entry(entry)
                .is_some_and(|entry| self.activate_entry(&entry, window, cx)),
            None => false,
        };
        if !opened {
            self.sync_active_entry_from_active_workspace(cx);
        }
    }

    /// Closes the agent panel of a workspace whose last entry was removed, so that
    /// it doesn't sit there blank. Reopening it starts a new draft.
    fn close_empty_agent_panel(
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut App,
    ) {
        let ThreadEntryWorkspace::Open(workspace) = workspace else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                return;
            };
            let is_empty = {
                let panel = panel.read(cx);
                panel.active_thread_id(cx).is_none() && panel.active_terminal_id().is_none()
            };
            if !is_empty {
                return;
            }
            let panel_id = panel.entity_id();
            for dock in workspace.all_docks() {
                dock.update(cx, |dock, cx| {
                    if dock
                        .visible_panel()
                        .is_some_and(|visible| visible.panel_id() == panel_id)
                    {
                        dock.set_open(false, window, cx);
                    }
                });
            }
        });
    }

    fn create_new_entry(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).is_empty()
            && !workspace.read(cx).project().read(cx).is_local()
        {
            return;
        }

        if self.should_create_terminal_for_workspace(workspace, cx) {
            self.create_new_terminal(workspace, window, cx);
        } else {
            self.create_new_thread(workspace, window, cx);
        }
    }

    fn should_create_terminal_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|panel| panel.read(cx).should_create_terminal_for_new_entry(cx))
    }

    fn create_new_thread(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).is_empty()
            && !workspace.read(cx).project().read(cx).is_local()
        {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        self.expand_worktree_groups_for(workspace, cx);

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        let draft_id = workspace.update(cx, |workspace, cx| {
            let panel = workspace.panel::<AgentPanel>(cx)?;
            let draft_id = panel.update(cx, |panel, cx| {
                panel.activate_new_thread(true, AgentThreadSource::Sidebar, window, cx);
                panel.active_thread_id(cx)
            });
            workspace.focus_panel::<AgentPanel>(window, cx);
            draft_id
        });

        if let Some(draft_id) = draft_id {
            self.active_entry = Some(ActiveEntry::Thread {
                thread_id: draft_id,
                session_id: None,
                workspace: workspace.clone(),
            });
        }
    }

    fn create_new_terminal(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        self.expand_worktree_groups_for(workspace, cx);

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                panel.update(cx, |panel, cx| {
                    panel.new_terminal(Some(workspace), AgentThreadSource::Sidebar, window, cx);
                });
            }
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
    }

    fn projectless_thread_selected(&self) -> bool {
        matches!(self.selection.and_then(|ix| self.contents.entries.get(ix)),
            Some(ListEntry::Thread(thread)) if thread.metadata.is_projectless())
    }

    fn selected_group_key(&self) -> Option<ProjectGroupKey> {
        let ix = self.selection?;
        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
            Some(
                ListEntry::Thread(_) | ListEntry::Terminal(_) | ListEntry::WorktreeHeader { .. },
            ) => (0..ix)
                .rev()
                .find_map(|i| match self.contents.entries.get(i) {
                    Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
                    _ => None,
                }),
            _ => None,
        }
    }

    /// Return the active workspace when it belongs to the group
    /// Otherwise, return the workspace for project path.
    fn workspace_for_group(&self, key: &ProjectGroupKey, cx: &App) -> Option<Entity<Workspace>> {
        let mw = self.multi_workspace.upgrade()?;
        let mw = mw.read(cx);
        let active = mw.workspace().clone();
        let active_key = active.read(cx).project_group_key(cx);
        if active_key == *key {
            Some(active)
        } else {
            mw.workspace_for_paths(key.path_list(), key.host(), cx)
        }
    }

    /// Activates or opens a workspace for the group, preferring its last active one.
    pub(crate) fn activate_or_open_workspace_for_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self
            .multi_workspace
            .upgrade()
            .and_then(|mw| mw.read(cx).last_active_workspace_for_group(key, cx))
            .or_else(|| self.workspace_for_group(key, cx));
        if let Some(workspace) = workspace {
            if self.is_active_workspace(&workspace, cx) {
                return;
            }
            self.activate_workspace(&workspace, window, cx);
        } else {
            self.open_workspace_for_group(key, key.path_list().clone(), window, cx);
        }
        self.selection = None;
        self.active_entry = None;
    }

    fn active_project_group_key(&self, cx: &App) -> Option<ProjectGroupKey> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let multi_workspace = multi_workspace.read(cx);
        Some(multi_workspace.project_group_key_for_workspace(multi_workspace.workspace(), cx))
    }

    fn active_project_header_position(&self, cx: &App) -> Option<usize> {
        let active_key = self.active_project_group_key(cx)?;
        self.contents
            .project_header_indices
            .iter()
            .position(|&entry_ix| {
                matches!(
                    &self.contents.entries[entry_ix],
                    ListEntry::ProjectHeader { key, .. } if *key == active_key
                )
            })
    }

    fn cycle_project_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let header_count = self.contents.project_header_indices.len();
        if header_count == 0 {
            return;
        }

        let current_pos = self.active_project_header_position(cx);

        let next_pos = match current_pos {
            Some(pos) => {
                if forward {
                    (pos + 1) % header_count
                } else {
                    (pos + header_count - 1) % header_count
                }
            }
            None => 0,
        };

        let header_entry_ix = self.contents.project_header_indices[next_pos];
        let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_entry_ix)
        else {
            return;
        };
        let key = key.clone();

        // Uncollapse the target group so that threads become visible.
        self.set_group_expanded(&key, true, cx);

        if let Some(workspace) = self.multi_workspace.upgrade().and_then(|mw| {
            mw.read(cx)
                .workspace_for_paths(key.path_list(), key.host(), cx)
        }) {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.activate(workspace, None, window, cx);
                multi_workspace.retain_active_workspace(cx);
            });
        } else {
            self.open_workspace_for_group(&key, key.path_list().clone(), window, cx);
        }
    }

    fn on_next_project(&mut self, _: &NextProject, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(true, window, cx);
    }

    fn on_previous_project(
        &mut self,
        _: &PreviousProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_project_impl(false, window, cx);
    }

    fn cycle_thread_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let thread_indices: Vec<usize> = self
            .contents
            .entries
            .iter()
            .enumerate()
            .filter_map(|(ix, entry)| match entry {
                ListEntry::Thread(_) | ListEntry::Terminal(_) => Some(ix),
                _ => None,
            })
            .collect();

        if thread_indices.is_empty() {
            return;
        }

        let current_thread_pos = self.active_entry.as_ref().and_then(|active| {
            thread_indices
                .iter()
                .position(|&ix| active.matches_entry(&self.contents.entries[ix]))
        });

        let next_pos = match current_thread_pos {
            Some(pos) => {
                let count = thread_indices.len();
                if forward {
                    (pos + 1) % count
                } else {
                    (pos + count - 1) % count
                }
            }
            None => 0,
        };

        let entry_ix = thread_indices[next_pos];
        match &self.contents.entries[entry_ix] {
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, true, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, true, window, cx);
            }
            ListEntry::ProjectHeader { .. } | ListEntry::WorktreeHeader { .. } => {}
        }
    }

    fn on_next_thread(&mut self, _: &NextThread, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(true, window, cx);
    }

    fn on_previous_thread(
        &mut self,
        _: &PreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_thread_impl(false, window, cx);
    }

    fn render_no_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let message = if has_query {
            "No threads match your search."
        } else {
            "No threads yet"
        };

        v_flex()
            .id("sidebar-no-results")
            .p_4()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }

    fn initial_scan_pending(&self, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        multi_workspace.read(cx).workspaces().any(|workspace| {
            let project = workspace.read(cx).project().read(cx);
            !project.is_via_collab() && !project.worktree_store().read(cx).initial_scan_completed()
        })
    }

    fn render_loading_state(&self) -> impl IntoElement {
        v_flex().flex_1().items_center().justify_center().child(
            Label::new("Loading…").color(Color::Muted).with_animation(
                "loading-sidebar-label",
                gpui::Animation::new(std::time::Duration::from_secs(2))
                    .repeat()
                    .with_easing(gpui::pulsating_between(0.3, 0.7)),
                |label, delta| label.alpha(delta),
            ),
        )
    }

    fn projectless_divider(cx: &App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let border = colors
            .background
            .blend(colors.panel_background)
            .blend(colors.border);
        div()
            .debug_selector(|| "projectless-divider".into())
            .w_full()
            .flex_none()
            .h(px(2.))
            .bg(cx.theme().darken(border, 0.06, 0.025))
    }

    fn render_projectless_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_filter = self.has_filter_query(cx);
        Self::section_header(
            "projectless-header",
            "No Project".into(),
            (!has_filter).then_some(self.projectless_collapsed),
            Vec::new(),
            IconButton::new("new-projectless-thread", IconName::Plus)
                .aria_label("New Thread")
                .tooltip(|_, cx| Tooltip::for_action("New Thread", &NewProjectlessThread, cx))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.new_projectless_thread(&NewProjectlessThread, window, cx)
                })),
            cx,
        )
        .when(!has_filter, |header| {
            header.on_click(cx.listener(|this, _, _, cx| {
                this.set_projectless_collapsed(!this.projectless_collapsed, cx);
            }))
        })
    }

    fn section_header(
        group: &'static str,
        label: SharedString,
        collapsed: Option<bool>,
        status: Vec<AnyElement>,
        button: IconButton,
        cx: &App,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = cx.theme().colors();
        Self::project_header_row(cx)
            .id(group)
            .group(group)
            .relative()
            .debug_selector(|| group.into())
            .when_some(collapsed, |header, collapsed| {
                header
                    .tab_index(0)
                    .aria_expanded(!collapsed)
                    .focus_visible(|style| style.border_color(colors.panel_focused_border))
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.ghost_element_hover))
                    .group_active(group, |style| style.bg(colors.ghost_element_active))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1()
                    .child(Label::new(label).truncate())
                    .when(!status.is_empty(), |labels| {
                        labels.child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .debug_selector(|| format!("{group}-status"))
                                .children(status),
                        )
                    })
                    .when_some(collapsed, |labels, collapsed| {
                        let icon = if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        };
                        labels.child(Self::header_disclosure(icon, group.into(), false, cx))
                    }),
            )
            .child(
                div()
                    .id("section-actions")
                    .flex_none()
                    .absolute()
                    .right_1p5()
                    .group_hover(group, |style| style.relative().right_0())
                    .child(
                        button
                            .visible_on_hover(group)
                            .hover_background(sidebar_action_hover_background(cx))
                            .active_background(colors.element_active)
                            .icon_size(IconSize::Small),
                    ),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        ProjectEmptyState::new(
            "Threads Sidebar",
            self.focus_handle(cx),
            KeyBinding::for_action(&workspace::Open::default(), cx),
        )
        .on_open_project(|_, window, cx| {
            let side = match AgentSettings::get_global(cx).sidebar_side() {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            };
            telemetry::event!("Sidebar Add Project Clicked", side = side);
            window.dispatch_action(
                Open {
                    create_new_window: Some(false),
                }
                .boxed_clone(),
                cx,
            );
        })
        .on_clone_repo(|_, window, cx| {
            window.dispatch_action(git::Clone.boxed_clone(), cx);
        })
    }

    fn render_sidebar_header(
        &self,
        no_open_projects: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let SidebarWindowControls {
            traffic_lights,
            left: left_window_controls,
            right: right_window_controls,
        } = SidebarWindowControls::new(self.side(cx), window, cx);
        let title_bar_visible = TitleBarSettings::is_title_bar_visible(window, cx);
        let header_height = if title_bar_visible {
            platform_title_bar_height(window)
        } else {
            Tab::container_height(cx)
        };

        h_flex()
            .debug_selector(|| "sidebar-header".into())
            .h(header_height)
            .map(|header| {
                if !title_bar_visible {
                    return header.mt_px();
                }
                match window.window_decorations() {
                    // Without projects there's no bottom border to match the title bar's.
                    Decorations::Client { .. } => apply_title_bar_insets(
                        header,
                        left_window_controls,
                        right_window_controls,
                        no_open_projects,
                    ),
                    Decorations::Server => header.mt_px().pb_px(),
                }
            })
            .when(left_window_controls, |this| {
                this.children(Self::render_left_window_controls(window, cx))
            })
            .map(|this| {
                if traffic_lights {
                    this.pl(px(ui::utils::TRAFFIC_LIGHT_PADDING))
                } else if !left_window_controls {
                    this.pl_1p5()
                } else {
                    this
                }
            })
            .when(!right_window_controls, |this| this.pr_1p5())
            .gap_1()
            .when(!no_open_projects, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border)
                    .when(traffic_lights, |this| {
                        this.child(Divider::vertical().color(ui::DividerColor::Border))
                    })
                    .child(
                        div()
                            .debug_selector(|| "sidebar-header-search".into())
                            .ml_1()
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(self.render_filter_input(cx))
                    .child(
                        h_flex()
                            .gap_1()
                            .when(
                                self.selection.is_some()
                                    && !self.filter_editor.focus_handle(cx).is_focused(window),
                                |this| this.child(KeyBinding::for_action(&FocusSidebarFilter, cx)),
                            )
                            .when(has_query, |this| {
                                this.child(
                                    IconButton::new("clear_filter", IconName::Close)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text("Clear Search"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_filter_editor_text(window, cx);
                                            this.update_entries(cx);
                                        })),
                                )
                            }),
                    )
            })
            .when(right_window_controls, |this| {
                this
                    // Without projects, nothing flex-grows to push right-side window controls
                    // to the edge.
                    .when(no_open_projects, |this| this.justify_end())
                    .children(Self::render_right_window_controls(window, cx))
            })
    }

    fn render_left_window_controls(window: &Window, cx: &mut App) -> Option<AnyElement> {
        platform_title_bar::render_left_window_controls(
            cx.button_layout(),
            Box::new(CloseWindow),
            window,
        )
    }

    fn render_right_window_controls(window: &Window, cx: &mut App) -> Option<AnyElement> {
        platform_title_bar::render_right_window_controls(
            cx.button_layout(),
            Box::new(CloseWindow),
            window,
        )
    }

    fn render_sidebar_toggle_button(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let on_right = AgentSettings::get_global(_cx).sidebar_side() == SidebarSide::Right;

        sidebar_side_context_menu("sidebar-toggle-menu", _cx)
            .anchor(if on_right {
                gpui::Anchor::BottomRight
            } else {
                gpui::Anchor::BottomLeft
            })
            .attach(if on_right {
                gpui::Anchor::TopRight
            } else {
                gpui::Anchor::TopLeft
            })
            .trigger(move |_is_active, _window, _cx| {
                let icon = if on_right {
                    IconName::ThreadsSidebarRightOpen
                } else {
                    IconName::ThreadsSidebarLeftOpen
                };
                IconButton::new("sidebar-close-toggle", icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::element(move |_window, cx| {
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .justify_between()
                                    .child(Label::new("Toggle Sidebar"))
                                    .child(KeyBinding::for_action(&ToggleWorkspaceSidebar, cx)),
                            )
                            .child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .justify_between()
                                    .child(Label::new("Focus Sidebar"))
                                    .child(KeyBinding::for_action(&FocusWorkspaceSidebar, cx)),
                            )
                            .into_any_element()
                    }))
                    .on_click(|_, window, cx| {
                        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
                            multi_workspace.update(cx, |multi_workspace, cx| {
                                multi_workspace.close_sidebar(window, cx);
                            });
                        }
                    })
            })
    }

    fn automation_project_labels(&self, cx: &App) -> HashMap<String, SharedString> {
        let mut project_labels: HashMap<String, SharedString> = HashMap::default();
        if let Some(owner) = self.multi_workspace.upgrade() {
            let owner = owner.read(cx);
            let keys = owner.project_group_keys(cx);
            let details = ProjectGroupKey::path_detail_map(&keys);
            for key in &keys {
                let label = owner
                    .group_state_by_key(key, cx)
                    .and_then(|state| state.custom_name.clone())
                    .unwrap_or_else(|| key.display_name(&details));
                let label = key
                    .host()
                    .map(|host| format!("{label} ({})", host.display_name()).into())
                    .unwrap_or(label);
                if let Some(id) = automations::project_key(key).log_err() {
                    project_labels.insert(id, label);
                }
            }
        }
        project_labels
    }

    fn coordinator_workers(&self, id: ThreadId, cx: &App) -> Vec<Arc<ThreadEntry>> {
        self.contents
            .managed
            .iter()
            .filter(|(_, thread)| coordinators::owner(thread.metadata.thread_id, cx) == Some(id))
            .map(|(_, thread)| thread.clone())
            .collect()
    }

    fn collapsed_threads_status(
        &self,
        waiting_indicator_id: impl Into<gpui::ElementId>,
        threads: &[Arc<ThreadEntry>],
    ) -> Vec<AnyElement> {
        collapsed_group_status(
            waiting_indicator_id,
            threads
                .iter()
                .any(|thread| thread.status == AgentThreadStatus::Running),
            threads
                .iter()
                .filter(|thread| thread.status == AgentThreadStatus::WaitingForConfirmation)
                .count(),
            threads
                .iter()
                .any(|thread| self.contents.is_thread_notified(&thread.metadata.thread_id)),
        )
    }

    fn set_coordinator_collapsed(&mut self, id: ThreadId, collapsed: bool, cx: &mut Context<Self>) {
        if collapsed {
            self.collapsed_coordinators.insert(id);
        } else {
            self.collapsed_coordinators.remove(&id);
        }
        self.collapsed_coordinators
            .retain(|id| coordinators::is_coordinator(*id, cx));
        self.serialize(cx);
        cx.notify();
    }

    fn render_coordinator_disclosure(
        &self,
        ix: usize,
        id: ThreadId,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.collapsed_coordinators.contains(&id);
        let icon = if collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        h_flex()
            .flex_none()
            .gap_1()
            .when(collapsed, |this| {
                this.children(self.collapsed_threads_status(
                    ("coordinator-waiting-indicator", ix),
                    &self.coordinator_workers(id, cx),
                ))
            })
            .child(
                Self::header_disclosure(icon, "thread-item".into(), false, cx).on_click(
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_coordinator_collapsed(id, !collapsed, cx);
                    }),
                ),
            )
    }

    fn render_coordinators(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = &self.contents.managed;
        let parents = rows
            .iter()
            .filter(|(_, thread)| coordinators::is_coordinator(thread.metadata.thread_id, cx))
            .map(|(_, thread)| thread.clone())
            .collect::<Vec<_>>();
        let status = if self.coordinators_collapsed {
            // Workers without a listed coordinator show under their project instead.
            let mut threads = parents.clone();
            for parent in &parents {
                threads.extend(self.coordinator_workers(parent.metadata.thread_id, cx));
            }
            self.collapsed_threads_status("coordinators-waiting-indicator", &threads)
        } else {
            Vec::new()
        };
        let header = Self::section_header(
            "coordinators-header",
            format!("Coordinators ({})", parents.len()).into(),
            Some(self.coordinators_collapsed),
            status,
            IconButton::new("add-coordinator", IconName::Plus)
                .debug_selector("add-coordinator")
                .aria_label("New Coordinator")
                .tab_index(0_isize)
                .tooltip(Tooltip::text("New Coordinator"))
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    new_thread_modal::open_modal(false, true, window, cx)
                }),
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.coordinators_collapsed = !this.coordinators_collapsed;
            this.serialize(cx);
            cx.notify();
        }));
        let section = v_flex()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(header);
        // Searching lists coordinators under their projects, so none here doesn't mean none exist.
        if self.coordinators_collapsed || parents.is_empty() && self.has_filter_query(cx) {
            return section;
        }
        if parents.is_empty() {
            return section.child(
                Self::empty_section_row("No coordinators yet", WORKTREE_HEADER_LEFT_PADDING, cx)
                    .debug_selector(|| "coordinators-empty".into()),
            );
        }
        let mut list = v_flex()
            .id("coordinator-list")
            .debug_selector(|| "coordinator-list".into())
            .track_scroll(&self.coordinator_scroll)
            .max_h(rems(18.))
            .overflow_y_scroll();
        let mut index = self.contents.entries.len();
        for parent in parents {
            let parent_id = parent.metadata.thread_id;
            let workers = self.coordinator_workers(parent_id, cx);
            let collapsed = self.collapsed_coordinators.contains(&parent_id);
            let show_empty_row = !collapsed && workers.is_empty();
            let mut threads = vec![parent];
            if !collapsed {
                threads.extend(workers);
            }
            for thread in threads {
                let id = thread.metadata.thread_id;
                let active = self
                    .active_entry
                    .as_ref()
                    .is_some_and(|entry| entry.is_active_thread(&id));
                let item = self.render_thread(index, &thread, active, false, cx);
                let metadata = thread.metadata.clone();
                let destination = thread.workspace.clone();
                list = list.child(
                    h_flex()
                        .id(("coordinator-row", index))
                        .flex_shrink_0()
                        .tab_index(0_isize)
                        .child(div().flex_1().min_w_0().child(item))
                        .when(id == parent_id, |row| {
                            row.on_action(cx.listener(move |this, _: &SelectParent, _, cx| {
                                this.set_coordinator_collapsed(parent_id, true, cx);
                            }))
                            .on_action(cx.listener(
                                move |this, _: &SelectChild, _, cx| {
                                    this.set_coordinator_collapsed(parent_id, false, cx);
                                },
                            ))
                        })
                        .on_key_down(cx.listener(
                            move |this, event: &gpui::KeyDownEvent, window, cx| {
                                if event.keystroke.key == "enter" {
                                    match &destination {
                                        ThreadEntryWorkspace::Open(workspace) => this
                                            .activate_thread(
                                                metadata.clone(),
                                                workspace,
                                                false,
                                                window,
                                                cx,
                                            ),
                                        ThreadEntryWorkspace::Closed {
                                            folder_paths,
                                            project_group_key,
                                        } => this.open_workspace_and_activate_thread(
                                            metadata.clone(),
                                            folder_paths.clone(),
                                            project_group_key,
                                            window,
                                            cx,
                                        ),
                                    }
                                    cx.stop_propagation();
                                }
                            },
                        )),
                );
                index += 1;
            }
            if show_empty_row {
                list = list.child(
                    Self::empty_section_row("No workers yet", THREAD_LEFT_PADDING + 1., cx)
                        .flex_shrink_0()
                        .debug_selector(|| "coordinator-workers-empty".into()),
                );
            }
        }
        section.child(div().relative().child(list).vertical_scrollbar_for(
            &self.coordinator_scroll,
            window,
            cx,
        ))
    }

    fn render_automations(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_color = cx.theme().colors().ghost_element_selected;
        let rows = cx
            .try_global::<automations::Automations>()
            .map(|store| store.rows.as_slice())
            .unwrap_or_default();
        let header = Self::section_header(
            "automations-header",
            format!("Automations ({})", rows.len()).into(),
            Some(self.automations_collapsed),
            Vec::new(),
            IconButton::new("add-automation", IconName::Plus)
                .debug_selector("add-automation")
                .aria_label("New Automation")
                .tab_index(0_isize)
                .tooltip(|_, cx| {
                    Tooltip::for_action("New Automation", &agent_ui::NewAutomation, cx)
                })
                .on_click(|_, window, cx| {
                    cx.stop_propagation();
                    open_new_automation_modal(false, window, cx)
                }),
            cx,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.automations_collapsed = !this.automations_collapsed;
            this.serialize(cx);
            cx.notify();
        }));
        let section = v_flex()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(header);
        if self.automations_collapsed {
            return section;
        }
        if rows.is_empty() {
            return section.child(
                Self::empty_section_row("No automations yet", WORKTREE_HEADER_LEFT_PADDING, cx)
                    .debug_selector(|| "automations-empty".into()),
            );
        }
        let project_labels = self.automation_project_labels(cx);
        let workspace = self.active_workspace(cx);
        let agent_store = workspace.as_ref().map(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .agent_server_store()
                .read(cx)
        });
        let list = v_flex()
            .id("automation-list")
            .debug_selector(|| "automation-list".into())
            .track_scroll(&self.automation_scroll)
            .max_h(rems(18.))
            .overflow_y_scroll()
            .children(rows.iter().map(|automation| {
                let id = automation.id.clone();
                let keyboard_id = id.clone();
                let edit_id = id.clone();
                let sidebar = cx.entity();
                let hover_id = id.clone();
                let (icon, svg) = match &automation.agent {
                    Some(Agent::Custom { id }) => (
                        IconName::Terminal,
                        agent_store.and_then(|store| store.agent_icon(id)),
                    ),
                    Some(_) => (IconName::ZedAgent, None),
                    None => (IconName::Clock, None),
                };
                let item = ThreadItem::new(
                    SharedString::from(format!("automation-{id}")),
                    automation.title.clone(),
                )
                .left_padding(px(SECTION_THREAD_LEFT_PADDING))
                .icon(icon)
                .when_some(svg, |item, svg| item.custom_icon_from_external_svg(svg))
                .project_name(
                    project_labels
                        .get(&automation.project_key)
                        .cloned()
                        .unwrap_or_else(|| automation.project.clone().into()),
                )
                .timestamp(automation.recurrence.clone())
                .hovered(self.hovered_automation.as_ref() == Some(&id))
                .on_hover(cx.listener(move |this, hovered, _, cx| {
                    if *hovered {
                        this.hovered_automation = Some(hover_id.clone());
                    } else if this.hovered_automation.as_ref() == Some(&hover_id) {
                        this.hovered_automation = None;
                    } else {
                        return;
                    }
                    cx.notify();
                }))
                .action_slot(
                    IconButton::new("delete-automation", IconName::Trash)
                        .aria_label(format!("Delete {}", automation.title))
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .hover_background(sidebar_action_hover_background(cx))
                        .tab_index(0_isize)
                        .tooltip(Tooltip::text("Delete Automation"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_automation(id.clone(), cx)
                        })),
                );
                v_flex()
                    .id(SharedString::from(format!("automation-row-{keyboard_id}")))
                    .flex_shrink_0()
                    .debug_selector(|| "automation-row".into())
                    .tab_index(0)
                    .focus_visible(|style| style.bg(focus_color))
                    .on_click(move |_, window, cx| {
                        automation_modal::edit_automation(&edit_id, window, cx)
                    })
                    .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                        if event.is_held {
                            return;
                        }
                        match event.keystroke.key.as_str() {
                            "enter" => automation_modal::edit_automation(&keyboard_id, window, cx),
                            "delete" | "backspace" => sidebar.update(cx, |this, cx| {
                                this.delete_automation(keyboard_id.clone(), cx)
                            }),
                            _ => return,
                        }
                        cx.stop_propagation();
                    })
                    .child(item)
            }));
        section.child(div().relative().child(list).vertical_scrollbar_for(
            &self.automation_scroll,
            window,
            cx,
        ))
    }

    fn delete_automation(&self, id: String, cx: &mut Context<Self>) {
        let db = automations::AutomationDb::global(cx);
        let workspace = self.active_workspace(cx);
        cx.spawn(async move |_, cx| {
            let result = db
                .write(move |conn| conn.exec_bound("DELETE FROM automations WHERE id=?")?(id))
                .await;
            let result = match result {
                Ok(()) => cx.update(automations::refresh).await,
                error => error,
            };
            cx.update(|cx| {
                if let Err(error) = result {
                    if let Some(workspace) = workspace {
                        show_error_toast(workspace, "delete automation", error, cx);
                    } else {
                        log::error!("Failed to delete automation: {error:#}");
                    }
                }
            })
        })
        .detach();
    }

    fn render_sidebar_bottom_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_archive = matches!(self.view, SidebarView::Archive(..));
        let on_right = self.side(cx) == SidebarSide::Right;

        h_flex()
            .p_1()
            .gap_1()
            .when(on_right, |this| this.flex_row_reverse())
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(self.render_sidebar_toggle_button(cx))
            .child(
                IconButton::new("history", IconName::Clock)
                    .icon_size(IconSize::Small)
                    .toggle_state(is_archive)
                    .tooltip(move |_, cx| {
                        let label = if is_archive {
                            "Hide Thread History"
                        } else {
                            "Show Thread History"
                        };
                        Tooltip::for_action(label, &ToggleThreadHistory, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_archive(&ToggleThreadHistory, window, cx);
                    })),
            )
            .child(div().flex_1())
            .child(self.render_recent_projects_button(cx))
    }

    fn active_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        self.multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
    }

    fn show_thread_import_modal(
        &mut self,
        source: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        telemetry::event!(
            "Agent Threads Import Clicked",
            source = source,
            side = match self.side(cx) {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            }
        );

        let Some(active_workspace) = self.active_workspace(cx) else {
            return;
        };

        let Some(agent_registry_store) = AgentRegistryStore::try_global(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .clone();

        let workspace_handle = active_workspace.downgrade();
        let multi_workspace = self.multi_workspace.clone();

        active_workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                ThreadImportModal::new(
                    agent_server_store,
                    agent_registry_store,
                    workspace_handle.clone(),
                    multi_workspace.clone(),
                    window,
                    cx,
                )
            });
        });
    }

    fn should_render_acp_import_onboarding(&self, cx: &App) -> bool {
        let has_external_agents = self
            .active_workspace(cx)
            .map(|ws| {
                ws.read(cx)
                    .project()
                    .read(cx)
                    .agent_server_store()
                    .read(cx)
                    .has_external_agents()
            })
            .unwrap_or(false);

        has_external_agents && !AcpThreadImportOnboarding::dismissed(cx)
    }

    fn render_acp_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on_import = cx.listener(|this, _, window, cx| {
            this.show_archive(window, cx);
            this.show_thread_import_modal("external_agent_onboarding", window, cx);
        });
        render_import_onboarding_banner(
            "acp",
            "Looking for threads from external agents?",
            "Import threads from agents like Claude Agent, Codex, and more, whether started in Zed or another client.",
            if verbose_labels {
                "Import Threads from External Agents"
            } else {
                "Import Threads"
            },
            |_, _window, cx| AcpThreadImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn should_render_cross_channel_import_onboarding(&self, cx: &App) -> bool {
        !CrossChannelImportOnboarding::dismissed(cx)
            && !self.cross_channel_import_channels.is_empty()
    }

    fn render_cross_channel_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let channel_names = self
            .cross_channel_import_channels
            .iter()
            .map(SharedString::as_str)
            .join(" and ");

        let description = format!(
            "Import threads from {} to continue where you left off.",
            channel_names
        );

        let on_import = cx.listener(|this, _, _window, cx| {
            telemetry::event!(
                "Agent Threads Import Clicked",
                source = "cross_channel_onboarding",
                side = match this.side(cx) {
                    SidebarSide::Left => "left",
                    SidebarSide::Right => "right",
                }
            );
            CrossChannelImportOnboarding::dismiss(cx);
            if let Some(workspace) = this.active_workspace(cx) {
                workspace.update(cx, |workspace, cx| {
                    import_threads_from_other_channels(workspace, cx);
                });
            }
        });
        render_import_onboarding_banner(
            "channel",
            "Threads found from other channels",
            description,
            if verbose_labels {
                "Import Threads from Other Channels"
            } else {
                "Import Threads"
            },
            |_, _window, cx| CrossChannelImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn toggle_archive(
        &mut self,
        _: &ToggleThreadHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.view {
            SidebarView::ThreadList => {
                self.show_archive(window, cx);
            }
            SidebarView::Archive(_) => self.show_thread_list(window, cx),
        }
    }

    fn show_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = match self.side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Thread History Viewed", side = side);

        let Some(active_workspace) = self
            .multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
        else {
            return;
        };
        let Some(agent_panel) = active_workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .downgrade();

        let agent_connection_store = agent_panel.read(cx).connection_store().downgrade();

        let archive_view = cx.new(|cx| {
            ThreadsArchiveView::new(
                active_workspace.downgrade(),
                agent_connection_store.clone(),
                agent_server_store.clone(),
                window,
                cx,
            )
        });

        let subscription = cx.subscribe_in(
            &archive_view,
            window,
            |this, _, event: &ThreadsArchiveViewEvent, window, cx| match event {
                ThreadsArchiveViewEvent::Close => {
                    this.show_thread_list(window, cx);
                }
                ThreadsArchiveViewEvent::Activate { thread } => {
                    this.open_thread_from_archive(thread.clone(), window, cx);
                }
                ThreadsArchiveViewEvent::CancelRestore { thread_id } => {
                    this.restoring_tasks.remove(thread_id);
                }
                ThreadsArchiveViewEvent::Import => {
                    this.show_thread_import_modal("thread_history", window, cx);
                }
                ThreadsArchiveViewEvent::NewThread => {
                    this.show_thread_list(window, cx);
                    if let Some(workspace) = this.active_workspace(cx) {
                        this.create_new_entry(&workspace, window, cx);
                    }
                }
            },
        );

        self._subscriptions.push(subscription);
        self.view = SidebarView::Archive(archive_view.clone());
        archive_view.update(cx, |view, cx| view.focus_filter_editor(window, cx));
        self.serialize(cx);
        cx.notify();
    }

    fn show_thread_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view = SidebarView::ThreadList;
        self._subscriptions.clear();
        let handle = self.filter_editor.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        self.serialize(cx);
        cx.notify();
    }
}

fn render_import_onboarding_banner(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    button_label: impl Into<SharedString>,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_import: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let bg = cx.theme().colors().text_accent;

    v_flex()
        .min_w_0()
        .w_full()
        .p_2()
        .border_t_1()
        .border_color(cx.theme().colors().border)
        .bg(linear_gradient(
            360.,
            linear_color_stop(bg.opacity(0.), 0.),
            linear_color_stop(bg.opacity(0.06), 1.),
        ))
        .child(
            h_flex()
                .min_w_0()
                .w_full()
                .gap_1()
                .items_start()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(Label::new(title).size(LabelSize::Small)),
                )
                .child(
                    IconButton::new(
                        SharedString::from(format!("close-{id}-onboarding")),
                        IconName::Close,
                    )
                    .icon_size(IconSize::Small)
                    .on_click(on_dismiss),
                ),
        )
        .child(
            Label::new(description)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .mb_2(),
        )
        .child(
            Button::new(SharedString::from(format!("import-{id}")), button_label)
                .full_width()
                .style(ButtonStyle::OutlinedCustom(cx.theme().colors().border))
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(IconName::Download)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(on_import),
        )
}

impl WorkspaceSidebar for Sidebar {
    fn width(&self, _cx: &App) -> Pixels {
        self.width
    }

    fn saved_worktree_groups(&self, key: &ProjectGroupKey) -> Vec<WorktreePaths> {
        self.multi_root_worktree_groups
            .iter()
            .filter(|(group, _)| group.matches_identity(key))
            .map(|(_, paths)| paths.clone())
            .collect()
    }

    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool {
        let thread_store = ThreadMetadataStore::global(cx).read(cx);
        let terminal_store = TerminalThreadMetadataStore::global(cx).read(cx);
        let git_paths = |worktree_paths: &WorktreePaths| {
            legacy_delta_main_paths(worktree_paths)
                .unwrap_or_else(|| worktree_paths.main_worktree_path_list().clone())
        };
        let old_group_paths = old_worktree_paths.main_worktree_path_list();
        let old_folder_paths = old_worktree_paths.folder_path_list();
        let old_git_paths = old_folder_paths
            .ordered_paths()
            .map(|old_folder_path| {
                new_git_worktree_paths
                    .ordered_pairs()
                    .find(|(_, folder_path)| *folder_path == old_folder_path)
                    .map(|(git_main_path, _)| git_main_path.clone())
            })
            .collect::<Option<Vec<_>>>()
            .map(|git_main_paths| PathList::new(&git_main_paths))
            .unwrap_or_else(|| git_paths(old_worktree_paths));
        let repository_changed = old_git_paths != *new_git_worktree_paths.main_worktree_path_list();
        let stays_in_old_group = |worktree_paths: &WorktreePaths| {
            worktree_paths.folder_path_list() != old_folder_paths
                && (!repository_changed || git_paths(worktree_paths) != old_git_paths)
        };
        thread_store
            .entries_for_main_worktree_path(old_group_paths, None)
            .any(|thread| stays_in_old_group(&thread.worktree_paths))
            || terminal_store
                .entries_for_main_worktree_path(old_group_paths, None)
                .any(|terminal| stays_in_old_group(&terminal.worktree_paths))
    }

    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) {
        // `None` is the reset gesture, which hands the width back to the setting.
        self.width_set_by_user = width.is_some();
        self.width = width
            .unwrap_or_else(|| AgentSettings::get_global(cx).threads_sidebar.default_width)
            .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
        cx.notify();
    }

    fn has_notifications(&self, _cx: &App) -> bool {
        !self.contents.notified_threads.is_empty() || !self.contents.notified_terminals.is_empty()
    }

    fn is_threads_list_view_active(&self) -> bool {
        matches!(self.view, SidebarView::ThreadList)
    }

    fn side(&self, cx: &App) -> SidebarSide {
        AgentSettings::get_global(cx).sidebar_side()
    }

    fn prepare_for_focus(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.selection = None;
        cx.notify();
    }

    fn toggle_thread_switcher(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(select_last, window, cx);
    }

    fn cycle_project(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(forward, window, cx);
    }

    fn cycle_thread(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(forward, window, cx);
    }

    fn import_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An open switcher may be previewing another workspace, and its
        // focus-loss handler would switch back once the modal takes focus,
        // hiding the modal. Dismiss it first so it restores the original
        // workspace and focus, then open the modal there.
        if let Some(thread_switcher) = self.thread_switcher.clone() {
            thread_switcher.update(cx, |thread_switcher, cx| thread_switcher.dismiss(cx));
            cx.defer_in(window, |this, window, cx| {
                this.show_thread_import_modal("action", window, cx);
            });
            return;
        }
        self.show_thread_import_modal("action", window, cx);
    }

    fn serialized_state(&self, _cx: &App) -> Option<String> {
        let serialized = SerializedSidebar {
            width: self.width_set_by_user.then(|| f32::from(self.width)),
            width_set_by_user: self.width_set_by_user,
            active_view: match self.view {
                SidebarView::ThreadList => SerializedSidebarView::ThreadList,
                SidebarView::Archive(_) => SerializedSidebarView::History,
            },
            worktree_group_order: self
                .worktree_group_order
                .iter()
                .map(ToString::to_string)
                .collect(),
            projectless_collapsed: self.projectless_collapsed,
            coordinators_collapsed: self.coordinators_collapsed,
            collapsed_coordinators: self.collapsed_coordinators.clone(),
            automations_collapsed: self.automations_collapsed,
            collapsed_worktree_groups: self
                .collapsed_worktree_groups
                .iter()
                .map(ToString::to_string)
                .collect(),
            multi_root_worktree_groups: self
                .multi_root_worktree_groups
                .iter()
                .filter(|(key, _)| {
                    matches!(key.host(), None | Some(RemoteConnectionOptions::Ssh(_)))
                })
                .map(|(key, paths)| {
                    let (main_paths, folder_paths) = paths
                        .ordered_pairs()
                        .map(|(main_path, folder_path)| (main_path.clone(), folder_path.clone()))
                        .unzip();
                    SerializedWorktreeGroup {
                        host: key.host().map(|options| options.identity().into_owned()),
                        main_paths,
                        folder_paths,
                    }
                })
                .collect(),
            ssh_worktrees: self
                .closed_group_worktrees
                .iter()
                .filter(|(key, _)| matches!(key.host, Some(RemoteConnectionIdentity::Ssh { .. })))
                .map(|(key, listing)| (key.clone(), listing.clone()))
                .collect(),
        };
        serde_json::to_string(&serialized).ok()
    }

    fn restore_serialized_state(
        &mut self,
        state: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(serialized) = serde_json::from_str::<SerializedSidebar>(state).log_err() {
            // Legacy widths other than the old 300-pixel default imply a manual resize
            if let Some(width) = serialized
                .width
                .filter(|width| serialized.width_set_by_user || *width != 300.0)
            {
                self.width = px(width).clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
                self.width_set_by_user = true;
            }
            self.worktree_group_order = serialized
                .worktree_group_order
                .into_iter()
                .map(SharedString::from)
                .collect();
            self.projectless_collapsed = serialized.projectless_collapsed;
            self.coordinators_collapsed = serialized.coordinators_collapsed;
            self.collapsed_coordinators = serialized.collapsed_coordinators;
            self.automations_collapsed = serialized.automations_collapsed;
            self.collapsed_worktree_groups = serialized
                .collapsed_worktree_groups
                .into_iter()
                .map(SharedString::from)
                .collect();
            for (location, worktrees) in serialized.ssh_worktrees {
                if matches!(location.host, Some(RemoteConnectionIdentity::Ssh { .. })) {
                    self.closed_group_worktrees
                        .entry(location)
                        .or_insert(worktrees);
                }
            }
            self.multi_root_worktree_groups = serialized
                .multi_root_worktree_groups
                .into_iter()
                .filter_map(|group| {
                    let paths = WorktreePaths::from_path_lists(
                        PathList::new(&group.main_paths),
                        PathList::new(&group.folder_paths),
                    )
                    .log_err()?;
                    let host = match group.host {
                        Some(RemoteConnectionIdentity::Ssh {
                            host,
                            username,
                            port,
                        }) => Some(RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
                            host: host.into_owned().into(),
                            username: username.map(|user| user.into_owned()),
                            port,
                            ..Default::default()
                        })),
                        None => None,
                        _ => return None,
                    };
                    Some((ProjectGroupKey::from_worktree_paths(&paths, host), paths))
                })
                .collect();
            self.multi_root_worktree_groups_unchecked = true;
            if serialized.active_view == SerializedSidebarView::History {
                cx.defer_in(window, |this, window, cx| {
                    this.show_archive(window, cx);
                });
            }
            // The caller may be updating the `MultiWorkspace`, which a rebuild reads.
            self.schedule_update_entries(false, cx);
        }
        cx.notify();
    }
}

impl gpui::EventEmitter<workspace::SidebarEvent> for Sidebar {}

impl Focusable for Sidebar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _titlebar_height = ui::utils::platform_title_bar_height(window);
        let ui_font = theme_settings::setup_ui_font(window, cx);
        // A drag that ends without a drop here leaves the target behind.
        if !cx.has_active_drag() {
            self.project_drop_target = None;
            self.worktree_drop_target = None;
        }
        let sticky_header = self.render_sticky_header(window, cx);

        let color = cx.theme().colors();
        let bg = color.background.blend(color.panel_background);

        let no_open_projects = !self.contents.has_open_projects;
        let no_search_results = self.contents.entries.is_empty();
        let has_query = self.has_filter_query(cx);
        let show_project_empty_state = no_open_projects
            && no_search_results
            && !self.contents.has_projectless_threads
            && !has_query;
        let fixed_count = self.contents.visible_projectless_thread_count();
        let show_projectless_header = !has_query || fixed_count > 0;
        let initial_scan_pending = !self.initial_scan_shown && self.initial_scan_pending(cx);
        // Only the first scan gates the list; projects opened later appear in place.
        if !initial_scan_pending && !no_open_projects {
            self.initial_scan_shown = true;
        }

        v_flex()
            .id("workspace-sidebar")
            .key_context(self.dispatch_context(window, cx))
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(|this, _: &MoveProjectUp, _window, cx| {
                if !this.move_selected_worktree_group(-1, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &MoveProjectDown, _window, cx| {
                if !this.move_selected_worktree_group(1, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(Self::editor_move_down))
            .on_action(cx.listener(Self::editor_move_up))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(Self::toggle_selected_fold))
            .on_action(cx.listener(Self::fold_all))
            .on_action(cx.listener(Self::unfold_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::archive_selected_thread))
            .on_action(cx.listener(Self::rename_selected_thread))
            .on_action(cx.listener(Self::new_thread_in_group))
            .on_action(cx.listener(Self::new_projectless_thread))
            .on_action(cx.listener(Self::new_terminal_thread))
            .on_action(cx.listener(Self::toggle_archive))
            .on_action(cx.listener(Self::focus_sidebar_filter))
            .on_action(cx.listener(Self::on_toggle_thread_switcher))
            .on_action(cx.listener(Self::on_next_project))
            .on_action(cx.listener(Self::on_previous_project))
            .on_action(cx.listener(Self::on_next_thread))
            .on_action(cx.listener(Self::on_previous_thread))
            .on_action(cx.listener(|this, _: &OpenRecent, window, cx| {
                this.recent_projects_popover_handle.toggle(window, cx);
            }))
            .font(ui_font)
            .map(|el| {
                let on_left = self.side(cx) == SidebarSide::Left;
                match window.window_decorations() {
                    Decorations::Server => el.h_full().w(self.width),
                    // With client-side decorations the sidebar owns the window
                    // corners on its side, so round them like the title bar and
                    // status bar do. The sidebar is stretched 1px outwards over
                    // the window border on untiled edges (with compensating
                    // padding) so its rounded background lines up exactly with
                    // the window shape, avoiding a transparent gap in the
                    // rounded corners.
                    Decorations::Client { tiling, .. } => el
                        .absolute()
                        .top(if tiling.top { px(0.) } else { px(-1.) })
                        .bottom(if tiling.bottom { px(0.) } else { px(-1.) })
                        .when(!tiling.top, |el| el.pt_px())
                        .when(!tiling.bottom, |el| el.pb_px())
                        .map(|el| {
                            if on_left {
                                el.right(px(0.))
                                    .left(if tiling.left { px(0.) } else { px(-1.) })
                                    .when(!tiling.left, |el| el.pl(px(1.)))
                            } else {
                                el.left(px(0.))
                                    .right(if tiling.right { px(0.) } else { px(-1.) })
                                    .when(!tiling.right, |el| el.pr(px(1.)))
                            }
                        })
                        .when(on_left && !(tiling.top || tiling.left), |el| {
                            el.rounded_tl(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(on_left && !(tiling.bottom || tiling.left), |el| {
                            el.rounded_bl(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(!on_left && !(tiling.top || tiling.right), |el| {
                            el.rounded_tr(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(!on_left && !(tiling.bottom || tiling.right), |el| {
                            el.rounded_br(CLIENT_SIDE_DECORATION_ROUNDING)
                        }),
                }
            })
            .bg(bg)
            .when(self.side(cx) == SidebarSide::Left, |el| el.border_r_1())
            .when(self.side(cx) == SidebarSide::Right, |el| el.border_l_1())
            .border_color(color.border)
            .map(|this| match &self.view {
                SidebarView::ThreadList => this
                    .child(self.render_sidebar_header(show_project_empty_state, window, cx))
                    .when(show_projectless_header, |this| {
                        this.child(self.render_projectless_header(cx))
                            .children(
                                (0..fixed_count).map(|ix| self.render_list_entry(ix, window, cx)),
                            )
                            .when(
                                !self.projectless_collapsed
                                    && !self.contents.has_projectless_threads,
                                |section| {
                                    section.child(
                                        Self::empty_section_row(
                                            "No threads yet",
                                            WORKTREE_HEADER_LEFT_PADDING,
                                            cx,
                                        )
                                        .debug_selector(|| "projectless-empty".into()),
                                    )
                                },
                            )
                            .child(Self::projectless_divider(cx))
                    })
                    .map(|this| {
                        if initial_scan_pending {
                            this.child(self.render_loading_state())
                        } else if show_project_empty_state {
                            this.child(self.render_empty_state(cx))
                        } else {
                            this.child(
                                v_flex()
                                    .relative()
                                    .flex_1()
                                    .overflow_hidden()
                                    .on_drag_move(cx.listener(
                                        |this,
                                         event: &DragMoveEvent<DraggedProjectHeader>,
                                         _window,
                                         cx| {
                                            let dragged_key = event.drag(cx).key.clone();
                                            let position = event.event.position;
                                            this.update_project_drop_target(
                                                &dragged_key,
                                                event
                                                    .bounds
                                                    .contains(&position)
                                                    .then_some(position),
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_drag_move(cx.listener(
                                        |this,
                                         event: &DragMoveEvent<DraggedWorktreeHeader>,
                                         _window,
                                         cx| {
                                            let dragged_id = event.drag(cx).id.clone();
                                            let position = event.event.position;
                                            this.update_worktree_drop_target(
                                                &dragged_id,
                                                event
                                                    .bounds
                                                    .contains(&position)
                                                    .then_some(position),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child(
                                        list(
                                            self.list_state.clone(),
                                            cx.processor(move |this, ix: usize, window, cx| {
                                                this.render_list_entry(fixed_count + ix, window, cx)
                                            }),
                                        )
                                        .flex_1()
                                        .size_full(),
                                    )
                                    .when(has_query && no_search_results, |this| {
                                        this.child(self.render_no_results(cx))
                                    })
                                    .when_some(sticky_header, |this, header| this.child(header))
                                    .custom_scrollbars(
                                        Scrollbars::new(ScrollAxes::Vertical)
                                            .tracked_scroll_handle(&self.list_state),
                                        window,
                                        cx,
                                    ),
                            )
                        }
                    }),
                SidebarView::Archive(archive_view) => this.child(archive_view.clone()),
            })
            .map(|this| {
                let show_acp = self.should_render_acp_import_onboarding(cx);
                let show_cross_channel = self.should_render_cross_channel_import_onboarding(cx);

                let verbose = *self
                    .import_banners_use_verbose_labels
                    .get_or_insert(show_acp && show_cross_channel);

                this.when(show_acp, |this| {
                    this.child(self.render_acp_import_onboarding(verbose, cx))
                })
                .when(show_cross_channel, |this| {
                    this.child(self.render_cross_channel_import_onboarding(verbose, cx))
                })
            })
            .when(matches!(self.view, SidebarView::ThreadList), |sidebar| {
                sidebar
                    .child(self.render_coordinators(window, cx))
                    .child(self.render_automations(window, cx))
            })
            .child(self.render_sidebar_bottom_bar(cx))
    }
}

fn is_busy(status: AgentThreadStatus) -> bool {
    matches!(
        status,
        AgentThreadStatus::Running
            | AgentThreadStatus::WaitingForConfirmation
            | AgentThreadStatus::Unconfirmed
    )
}

fn all_thread_infos_for_workspace(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = ActiveThreadInfo> {
    let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
        return None.into_iter().flatten();
    };
    let agent_panel = agent_panel.read(cx);
    let threads = agent_panel
        .conversation_views()
        .into_iter()
        .filter_map(|conversation_view| {
            let is_waiting_for_input = conversation_view
                .read(cx)
                .root_thread_is_waiting_for_input(cx);
            let conversation_thread_id = conversation_view.read(cx).parent_id();
            let thread_view = conversation_view.read(cx).root_thread_view()?;
            let thread_view_ref = thread_view.read(cx);
            let thread = thread_view_ref.thread.read(cx);

            let icon = thread_view_ref.agent_icon;
            let icon_from_external_svg = thread_view_ref.agent_icon_from_external_svg.clone();
            let is_title_generating = thread_view_ref
                .as_native_thread(cx)
                .is_some_and(|native_thread| native_thread.read(cx).is_generating_title());
            let is_background = agent_panel.is_retained_thread(&conversation_thread_id);

            let status = if is_waiting_for_input {
                AgentThreadStatus::WaitingForConfirmation
            } else if thread.had_error() {
                AgentThreadStatus::Error
            } else {
                match thread.status() {
                    ThreadStatus::Unconfirmed => AgentThreadStatus::Unconfirmed,
                    ThreadStatus::Generating => AgentThreadStatus::Running,
                    ThreadStatus::Idle => AgentThreadStatus::Completed,
                }
            };

            let diff_stats = thread.action_log().read(cx).diff_stats(cx);

            Some(ActiveThreadInfo {
                thread_id: conversation_thread_id,
                status,
                icon,
                icon_from_external_svg,
                is_background,
                is_title_generating,
                diff_stats,
            })
        });

    Some(threads).into_iter().flatten()
}

pub fn dump_workspace_info(
    workspace: &mut Workspace,
    _: &DumpWorkspaceInfo,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<Workspace>,
) {
    use std::fmt::Write;

    let mut output = String::new();
    let this_entity = cx.entity();

    let multi_workspace = workspace.multi_workspace().and_then(|weak| weak.upgrade());
    let workspaces: Vec<gpui::Entity<Workspace>> = match &multi_workspace {
        Some(mw) => mw.read(cx).workspaces().cloned().collect(),
        None => vec![this_entity.clone()],
    };
    let active_workspace = multi_workspace
        .as_ref()
        .map(|mw| mw.read(cx).workspace().clone());

    writeln!(output, "MultiWorkspace: {} workspace(s)", workspaces.len()).ok();

    if let Some(multi_workspace) = &multi_workspace {
        let keys: Vec<_> = multi_workspace.read(cx).project_group_keys(cx);
        writeln!(output, "Project group keys ({}):", keys.len()).ok();
        for key in keys {
            writeln!(output, "  - {key:?}").ok();
        }
    }

    writeln!(output).ok();

    for (index, ws) in workspaces.iter().enumerate() {
        let is_active = active_workspace.as_ref() == Some(ws);
        writeln!(
            output,
            "--- Workspace {index}{} ---",
            if is_active { " (active)" } else { "" }
        )
        .ok();

        // project_group_key_for_workspace internally reads the workspace,
        // so we can only call it for workspaces other than this_entity
        // (which is already being updated).
        if let Some(mw) = &multi_workspace {
            if *ws == this_entity {
                let workspace_key = workspace.project_group_key(cx);
                writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
            } else {
                let effective_key = mw.read(cx).project_group_key_for_workspace(ws, cx);
                let workspace_key = ws.read(cx).project_group_key(cx);
                if effective_key != workspace_key {
                    writeln!(
                        output,
                        "ProjectGroupKey (multi_workspace): {effective_key:?}"
                    )
                    .ok();
                    writeln!(
                        output,
                        "ProjectGroupKey (workspace, DISAGREES): {workspace_key:?}"
                    )
                    .ok();
                } else {
                    writeln!(output, "ProjectGroupKey: {effective_key:?}").ok();
                }
            }
        } else {
            let workspace_key = workspace.project_group_key(cx);
            writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
        }

        // The action handler is already inside an update on `this_entity`,
        // so we must avoid a nested read/update on that same entity.
        if *ws == this_entity {
            dump_single_workspace(workspace, &mut output, cx);
        } else {
            ws.read_with(cx, |ws, cx| {
                dump_single_workspace(ws, &mut output, cx);
            });
        }
    }

    let project = workspace.project().clone();
    cx.spawn_in(window, async move |_this, cx| {
        let buffer = project
            .update(cx, |project, cx| project.create_buffer(None, false, cx))
            .await?;

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(output, cx);
        });

        let buffer = cx.new(|cx| {
            editor::MultiBuffer::singleton(buffer, cx).with_title("Workspace Info".into())
        });

        _this.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(cx.new(|cx| {
                    let mut editor =
                        editor::Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                    editor.set_read_only(true);
                    editor.set_should_serialize(false, cx);
                    editor.set_breadcrumb_header("Workspace Info".into());
                    editor
                })),
                None,
                true,
                window,
                cx,
            );
        })
    })
    .detach_and_log_err(cx);
}

fn dump_single_workspace(workspace: &Workspace, output: &mut String, cx: &gpui::App) {
    use std::fmt::Write;

    let workspace_db_id = workspace.database_id();
    match workspace_db_id {
        Some(id) => writeln!(output, "Workspace DB ID: {id:?}").ok(),
        None => writeln!(output, "Workspace DB ID: (none)").ok(),
    };

    let project = workspace.project().read(cx);

    let repos: Vec<_> = project
        .repositories(cx)
        .values()
        .map(|repo| repo.read(cx).snapshot())
        .collect();

    writeln!(output, "Worktrees:").ok();
    for worktree in project.worktrees(cx) {
        let worktree = worktree.read(cx);
        let abs_path = worktree.abs_path();
        let visible = worktree.is_visible();

        let repo_info = repos
            .iter()
            .find(|snapshot| abs_path.starts_with(&*snapshot.work_directory_abs_path));

        let is_linked = repo_info.map(|s| s.is_linked_worktree()).unwrap_or(false);
        let main_worktree_path = repo_info.and_then(|s| s.main_worktree_abs_path());
        let branch = repo_info.and_then(|s| s.branch.as_ref().map(|b| b.ref_name.clone()));

        write!(output, "  - {}", abs_path.display()).ok();
        if !visible {
            write!(output, " (hidden)").ok();
        }
        if let Some(branch) = &branch {
            write!(output, " [branch: {branch}]").ok();
        }
        if is_linked {
            if let Some(main_worktree_path) = main_worktree_path {
                write!(
                    output,
                    " [linked worktree -> {}]",
                    main_worktree_path.display()
                )
                .ok();
            } else {
                write!(output, " [linked worktree]").ok();
            }
        }
        writeln!(output).ok();
    }

    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
        let panel = panel.read(cx);

        let panel_workspace_id = panel.workspace_id();
        if panel_workspace_id != workspace_db_id {
            writeln!(
                output,
                "  \u{26a0} workspace ID mismatch! panel has {panel_workspace_id:?}, workspace has {workspace_db_id:?}"
            )
            .ok();
        }

        if let Some(thread) = panel.active_agent_thread(cx) {
            let thread = thread.read(cx);
            let title = panel
                .active_thread_view(cx)
                .and_then(|view| view.read(cx).title(cx))
                .unwrap_or_else(|| "(untitled)".into());
            let session_id = thread.session_id();
            let status = match thread.status() {
                ThreadStatus::Unconfirmed => "unconfirmed",
                ThreadStatus::Idle => "idle",
                ThreadStatus::Generating => "generating",
            };
            let entry_count = thread.entries().len();
            write!(output, "Active thread: {title} (session: {session_id})").ok();
            write!(output, " [{status}, {entry_count} entries").ok();
            if panel
                .active_conversation_view()
                .is_some_and(|conversation_view| {
                    conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                })
            {
                write!(output, ", awaiting confirmation").ok();
            }
            writeln!(output, "]").ok();
        } else {
            writeln!(output, "Active thread: (none)").ok();
        }

        let background_threads = panel.retained_threads();
        if !background_threads.is_empty() {
            writeln!(
                output,
                "Background threads ({}): ",
                background_threads.len()
            )
            .ok();
            for (session_id, conversation_view) in background_threads {
                if let Some(thread_view) = conversation_view.read(cx).root_thread_view() {
                    let thread = thread_view.read(cx).thread.read(cx);
                    let title = thread_view
                        .read(cx)
                        .title(cx)
                        .unwrap_or_else(|| "(untitled)".into());
                    let status = match thread.status() {
                        ThreadStatus::Unconfirmed => "unconfirmed",
                        ThreadStatus::Idle => "idle",
                        ThreadStatus::Generating => "generating",
                    };
                    let entry_count = thread.entries().len();
                    write!(output, "  - {title} (thread: {session_id:?})").ok();
                    write!(output, " [{status}, {entry_count} entries").ok();
                    if conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                    {
                        write!(output, ", awaiting confirmation").ok();
                    }
                    writeln!(output, "]").ok();
                } else {
                    writeln!(output, "  - (not connected) (thread: {session_id:?})").ok();
                }
            }
        }
    } else {
        writeln!(output, "Agent panel: not loaded").ok();
    }

    writeln!(output).ok();
}
