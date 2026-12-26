//! Screen state and key handling. It does no I/O: keys that need I/O return an `Action`.

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Text;
use ratatui::widgets::ListState;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::cache::{Commits, PrCache, Stamp};
use crate::editor::{Editor, Outcome};
use crate::file_tree::{self, FileRow};
use crate::github::{OrgDirectory, RepoLabel, ReviewerIds};
use crate::line_cursor::LineCursor;
use crate::line_diff::{DiffRow, RowKind};
use crate::markdown::TextRow;
use crate::quiet::QuietChange;
use crate::repo::{GrepHit, LocalRepo, MAX_GREP_HITS};
use crate::stack::{Link, RepoStack, StackIndex};

use crate::config::{EditorConfig, GroupConfig, ViewPrefs};
use crate::model::{
    ChangedFile, Group, HunkLine, Lifecycle, MergeMethod, MergeRequest, PendingReviewSnapshot,
    PrActivity, PrDetail, PrHunks, PrRef, PrSummary, Reviewer, ReviewerKind, Revision, Side,
    Verdict, ViewedState, parse_pr_ref,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Header(usize),
    /// Group index, then the PR index inside that group.
    Pr(usize, usize),
    /// Two or more PRs of one stack in a group, folded into one row. Named by the group
    /// and the PR index of the stack's newest PR there, which is where the row sits.
    Stack(usize, usize),
}

/// A repo's open PRs, fetched to link its stacks. A repo with no entry has not
/// answered yet.
#[derive(Debug, Clone)]
pub enum LinksState {
    Loaded {
        links: Vec<Link>,
        complete: bool,
    },
    /// The error went to the footer; the stacks link from the inbox rows alone.
    Failed,
}

#[derive(Debug, Clone)]
pub enum Action {
    Quit,
    Refresh,
    FetchDetail(PrRef),
    OpenBrowser(String),
    /// Suspend the app and run the editor on a file in the clone.
    OpenEditor(EditorTarget),
    /// Open the config file in the editor, from Settings.
    OpenConfig,
    /// The names a line of a file uses, for D to offer.
    LineNames {
        pr: PrRef,
        dir: PathBuf,
        commit: String,
        path: String,
        line: usize,
    },
    /// Where a name is defined at the PR head, the changed files first.
    FindDefinition {
        pr: PrRef,
        dir: PathBuf,
        head: String,
        name: String,
        changed: Vec<String>,
    },
    RunDiff(PrRef),
    /// Fetch an image, or draw a diagram, for the gallery.
    LoadImage(crate::markdown::Visual),
    /// The words of the PR's changed lines, for the find prompt to complete.
    FindWords {
        pr: PrRef,
        dir: PathBuf,
        base: String,
        head: String,
    },
    /// The GitHub repo of each clone in the workspace folders, for the filter to complete.
    CloneRepos,
    /// Which changed files hold the find text.
    FindFiles {
        pr: PrRef,
        dir: PathBuf,
        base: String,
        head: String,
        query: String,
    },
    /// A file at the PR head with syntax colors, the `line` marked (0 for none).
    ShowFile {
        pr: PrRef,
        dir: PathBuf,
        commit: String,
        path: String,
        line: usize,
    },
    /// A changed file in full, drawn by the diff renderer with its changes marked.
    SetWorkspace(String),
    /// Apply a built-in theme and save it to the config.
    SetTheme(&'static str),
    /// Save how many days back the inbox looks, and reload it.
    /// None looks back without a limit.
    SetUpdatedWithin(Option<u32>),
    /// Save the editor o runs, None for $VISUAL or $EDITOR, then open `open` in it: the
    /// file o was opening when it asked for the editor the first time.
    SetEditor {
        editor: Option<EditorConfig>,
        open: Option<EditorTarget>,
    },
    /// Put text on the system clipboard.
    Copy(String),
    /// Look for agents to hand the message to, and list them.
    PickAgent {
        message: String,
        values: crate::handoff::Values,
    },
    /// Hand the message to the agent picked.
    HandOff {
        target: crate::handoff::Target,
        message: String,
        values: crate::handoff::Values,
    },
    /// Send a review, or submit the pending one, with a verdict.
    SubmitReview {
        pr: PrRef,
        pull_request_id: String,
        head_oid: String,
        /// The pending review the user confirmed when the box opened, if any.
        pending: Option<PendingReviewSnapshot>,
        verdict: Verdict,
        body: String,
    },
    /// Add a line comment to the pending review, starting one when there is none.
    AddComment {
        pr: PrRef,
        pull_request_id: String,
        head_oid: String,
        target: LineTarget,
        body: String,
    },
    /// Merge the PR, or turn auto-merge on or off.
    Merge {
        pr: PrRef,
        pull_request_id: String,
        head_oid: String,
        request: MergeRequest,
    },
    /// Switch the PR to draft, or out of draft, ready for review.
    SetDraft {
        pr: PrRef,
        pull_request_id: String,
        draft: bool,
    },
    /// Change the text of a comment in your pending review.
    EditDraft {
        pr: PrRef,
        comment: String,
        body: String,
    },
    /// Delete one comment from your pending review.
    DeleteDraft {
        pr: PrRef,
        comment: String,
    },
    /// Delete the exact pending review the user confirmed, with its line comments.
    DiscardReview {
        pr: PrRef,
        review_id: String,
        expected: Option<PendingReviewSnapshot>,
    },
    /// Reply to a review thread. `pending_review`: the pending review the reply was
    /// confirmed to join; None means post at once.
    ReplyToThread {
        pr: PrRef,
        pull_request_id: String,
        thread: String,
        body: String,
        pending_review: Option<String>,
    },
    /// Resolve a review thread, or open it again.
    ResolveThread {
        pr: PrRef,
        thread: String,
        resolved: bool,
    },
    /// Read one file's plain diff for select lines.
    LineDiff(DiffJob),
    /// Load the repo's labels for the label menu.
    FetchLabels {
        pr: PrRef,
    },
    /// Add and remove labels on a PR, by label id.
    SetLabels {
        pr: PrRef,
        pull_request_id: String,
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// Apply the reviewer checklist ticks: replace the pending request set.
    UpdateReviewers {
        pr: PrRef,
        pull_request_id: String,
        requested: ReviewerIds,
    },
    /// Ask a reviewer who already reviewed to review again.
    RerequestReview {
        pr: PrRef,
        pull_request_id: String,
        ids: ReviewerIds,
    },
    /// Dismiss a submitted review with a message.
    DismissReview {
        pr: PrRef,
        review_id: String,
        message: String,
    },
    CloneRepo {
        pr: PrRef,
        dir: PathBuf,
    },
    /// One file, or every file under a folder, in one request.
    SetViewed {
        pr: PrRef,
        pull_request_id: String,
        head_oid: String,
        paths: Vec<String>,
        viewed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Commits,
    Checks,
    Files,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Overview, Tab::Commits, Tab::Checks, Tab::Files];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Commits => "Commits",
            Tab::Checks => "Checks",
            Tab::Files => "Files changed",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    fn shifted(self, step: isize) -> Tab {
        let count = Self::ALL.len() as isize;
        Self::ALL[(self.index() as isize + step).rem_euclid(count) as usize]
    }
}

/// The user's local clone for the open PR, which the diff panes need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoState {
    /// Not looked for yet; the main loop picks this up.
    Unknown,
    /// Looking, cloning, fetching, or waiting on the user. The text says which.
    Busy(String),
    Ready(LocalRepo),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiffTarget {
    File(String),
    Commit(String),
}

/// Where the last find landed: the diff it ran in, the line, and its place among the
/// lines that match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindHit {
    pub key: DiffKey,
    pub line: usize,
    pub ordinal: usize,
    pub total: usize,
}

/// Lines a find keeps above the match, so the match does not sit on the pane's edge.
const FIND_CONTEXT: usize = 3;

/// Rendered diffs kept for fast return, bounding memory after many resizes.
const MAX_RENDERED_DIFFS: usize = 32;

/// One rendered diff: a target drawn by one renderer at one pane width.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DiffKey {
    pub target: DiffTarget,
    pub renderer: usize,
    pub width: u16,
}

pub enum DiffOutput {
    Pending,
    Done(Result<Text<'static>, String>),
}

/// A screen region the last draw put something clickable in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClickTarget {
    pub area: ratatui::layout::Rect,
    pub click: Click,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// An item of the list on screen: inbox rows, files, commits, checks or search hits.
    Row(usize),
    Tab(Tab),
    /// The Overview page; `first` is the page row at the top of the area.
    Page {
        first: usize,
    },
    /// A review thread in select lines, by its place among the file's threads.
    Thread(usize),
}

/// What the main loop needs to render one diff off the UI thread.
#[derive(Debug, Clone)]
pub struct DiffJob {
    pub pr: PrRef,
    pub key: DiffKey,
    pub request: u64,
    pub dir: PathBuf,
    pub base: String,
    pub head: String,
    /// One path, or the old and new path of a rename. Empty for a whole commit.
    pub paths: Vec<String>,
}

/// A file-list request, tied to the view load and the commits it must describe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesJob {
    pub pr: PrRef,
    pub load: u64,
    pub revision: Revision,
}

/// What the main loop needs to find or fetch the PR's commits in a local clone.
pub struct RepoJob {
    pub pr: PrRef,
    pub request: u64,
    pub base_ref: String,
    pub base_oid: String,
    pub head_oid: String,
}

/// What a worker needs to find the files whose code did not change.
pub struct QuietJob {
    pub pr: PrRef,
    pub dir: PathBuf,
    pub base: String,
    pub head: String,
    pub paths: Vec<String>,
}

/// A view over the tab, read from the clone at the PR's head. Esc goes back one level.
pub enum Overlay {
    File {
        path: String,
        /// The file with the renderer's or bat's colors.
        lines: Option<Result<Text<'static>, String>>,
        scroll: u16,
        /// The line it opened at, marked.
        line: Option<usize>,
    },
}

/// The definitions D found for a name, and the one the file view shows.
#[derive(Debug, Clone)]
pub struct DefWalk {
    pub name: String,
    pub hits: Vec<GrepHit>,
    pub at: usize,
    /// git found the name in more files than revu reads.
    pub capped: bool,
}

/// Where o opens the file in view: its page on GitHub, or the clone's copy in the editor.
#[derive(Debug)]
pub struct OpenMenu {
    pub file: String,
    pub github: String,
    /// What the GitHub page shows, for the menu to say.
    pub github_note: String,
    /// The clone's copy, or why the editor cannot open it.
    pub editor: Result<EditorTarget, String>,
    /// The editor's name, for the menu; App fills it in.
    pub editor_name: String,
    /// 0 for the editor, 1 for GitHub. It starts on the editor when the editor can open the file.
    pub selected: usize,
}

/// A file in the clone's working tree, for the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorTarget {
    pub dir: PathBuf,
    pub path: String,
    pub line: Option<u64>,
    /// Without a line, the editor opens at the file's first change between these commits.
    pub changes: Option<(String, String)>,
    /// The branch or commit the clone has checked out, when it is not the PR's head.
    /// Then the file opens in a worktree at the PR's head instead of the clone.
    pub elsewhere: Option<String>,
    pub pr: PrRef,
    pub head: String,
}

/// A path for a GitHub URL, with the characters that would end or break it escaped.
fn url_path(path: &str) -> String {
    path.chars()
        .map(|character| match character {
            '%' => "%25".to_string(),
            ' ' => "%20".to_string(),
            '#' => "%23".to_string(),
            '?' => "%3F".to_string(),
            other => other.to_string(),
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct ViewedSync {
    confirmed: ViewedState,
    pending: u32,
}

/// How far a movement key moves a list or a page.
fn step(key: KeyCode) -> Option<i16> {
    match key {
        KeyCode::Char('j') | KeyCode::Down => Some(1),
        KeyCode::Char('k') | KeyCode::Up => Some(-1),
        KeyCode::Char(' ') | KeyCode::PageDown => Some(20),
        KeyCode::Char('b') | KeyCode::PageUp => Some(-20),
        KeyCode::Char('g') | KeyCode::Home => Some(i16::MIN),
        KeyCode::Char('G') | KeyCode::End => Some(i16::MAX),
        _ => None,
    }
}

pub struct OverviewLayout {
    pub width: usize,
    pub rows: Vec<TextRow>,
    /// Every image the Overview shows, in order, for the gallery.
    pub images: Vec<crate::markdown::Visual>,
}

pub struct DetailView {
    pub pr: PrRef,
    /// The latest load of the detail and activity. A result from an earlier load, which
    /// can finish after a later one, is dropped.
    pub load: u64,
    /// What came from the cache, so the first load skips fetching it.
    preloaded: Preloaded,
    /// When the latest load started, which stamps the activity it brings.
    load_started: DateTime<Utc>,
    /// The stamp of the activity shown, which the code under its threads keeps.
    activity_stamp: Option<Stamp>,
    /// The inbox row the PR was opened from, which draws the header until the detail
    /// arrives. None for a PR opened by link.
    pub summary: Option<PrSummary>,
    /// A background fetch of the inbox found this PR newer on GitHub. The PR does not
    /// reload under you; the footer says so until r.
    pub outdated: Option<&'static str>,
    /// `None` while the request runs.
    pub detail: Option<Result<PrDetail, String>>,
    /// Checks, commits and the conversation, which arrive separately.
    pub activity: Option<Result<PrActivity, String>>,
    pub tab: Tab,
    /// The Overview's cursor row and its first visible row.
    pub cursor: usize,
    pub scroll: usize,
    /// Folds the user opened or closed, away from their default state.
    pub toggled_folds: HashSet<crate::markdown::FoldId>,
    pub comments: crate::overview::CommentView,
    /// The stack this PR sits in, for the Stack card and `{` / `}`.
    pub stack: Option<RepoStack>,
    /// The Stack card lists every PR, not only the ones around this one.
    pub stack_full: bool,
    /// A PR of the stack that Enter or a click on the card asked to open.
    open_request: Option<u64>,
    /// The Overview laid out at the last drawn width. Cleared when its content changes.
    pub overview: Option<OverviewLayout>,
    /// The Overview's visible height at the last draw, for paging.
    pub page: usize,
    pub commits: ListState,
    pub checks: ListState,
    /// `None` until the Files tab is first shown and its request returns.
    pub files: Option<Result<Vec<ChangedFile>, String>>,
    files_requested: bool,
    /// While the file list loads: the files fetched so far and the PR's total.
    pub files_progress: Option<(usize, usize)>,
    /// Indexes into the visible files, not into `files`.
    pub file_state: ListState,
    pub hide_viewed: bool,
    /// Files changed lists folders as a tree, like GitHub, or flat paths.
    pub tree_view: bool,
    /// Tree folders the user folded, by path.
    pub folded_dirs: HashSet<String>,
    /// Files changed hides its list so the diff gets the full width.
    pub file_list_hidden: bool,
    /// The list's top row while the wheel scrolls it apart from the selection, so the
    /// diff does not reload on every wheel step. None: the list follows the selection.
    pub file_list_top: Option<usize>,
    /// The rows the file list showed at the last draw.
    pub file_list_height: usize,
    pub repo: RepoState,
    /// The clone the lookup found, kept while the PR is fetched into it. The handoff
    /// offers its agents before `repo` is ready.
    pub clone_dir: Option<PathBuf>,
    /// The active repository lookup or fetch, so an old result cannot mark this view ready.
    repo_request: Option<u64>,
    /// Consecutive revision-mismatch retries in this view, bounding automatic reloads.
    revision_retries: u8,
    pub renderer: usize,
    pub diff_scroll: u16,
    /// Long diff lines wrap. Off, they run past the edge and `h`/`l` scroll sideways.
    pub diff_wrap: bool,
    /// The columns the diff is scrolled sideways, when it does not wrap.
    pub diff_shift: u16,
    /// The diff pane's height at the last draw.
    pub diff_height: u16,
    /// The width under the tabs at the last draw; the whole-file view renders to it.
    pub body_width: u16,
    /// What a mouse click can hit, from the last draw.
    pub clicks: Vec<ClickTarget>,
    /// The diff pane's width at the last draw; diffs render to fit it.
    pub diff_width: u16,
    /// When the width last changed, so resize renders wait for it to settle.
    pub width_changed_at: Option<std::time::Instant>,
    /// The diff pane's left column at the last draw. The mouse wheel scrolls the diff to
    /// the right of it and the list to the left.
    pub diff_left: u16,
    pub diffs: HashMap<DiffKey, DiffOutput>,
    /// The request each pending diff result must carry; cleared when results are dropped.
    diff_requests: HashMap<DiffKey, u64>,
    pub overlays: Vec<Overlay>,
    /// The lowercased text that `n` and `N` look for in the diff.
    pub find: Option<String>,
    pub find_hit: Option<FindHit>,
    /// Cached match line indexes for one rendered diff and query.
    find_match_cache: Option<(DiffKey, String, Vec<usize>)>,
    /// On Files changed, the files that hold the find text and how many lines in each,
    /// in the list's order; None while git looks.
    pub find_files: Option<Result<Vec<(String, usize)>, String>>,
    /// The find text's matches in every file at the PR head, which n reaches after the
    /// diff's last match; None while git looks.
    pub find_repo: Option<Result<Vec<GrepHit>, String>>,
    /// git stopped at its limit, so the repo holds more matches than n reaches.
    pub find_repo_capped: bool,
    /// The repo match the file view shows, while n and N walk them.
    pub repo_hit: Option<usize>,
    /// The PR's changed words for the find prompt to complete; None until git returns.
    pub find_words: Option<Vec<String>>,
    find_words_requested: bool,
    /// Select lines on Files changed: a line cursor over the file's plain diff.
    pub line_mode: Option<LineMode>,
    /// t opened every review thread in select lines.
    pub threads_open: bool,
    /// The threads a click flipped from what t set, by ID.
    pub flipped_threads: HashSet<String>,
    /// The thread last clicked: r and u act on it when a line holds several.
    pub chosen_thread: Option<String>,
    /// The select-lines cursor the scroll last brought into view. While it stays there,
    /// J, K, space and b scroll freely, so a thread taller than the pane can be read.
    pub line_followed: Option<usize>,
    /// Each parsed file's definitions, by commit and path; None for a language revu
    /// does not parse.
    pub outlines: HashMap<(String, String), Option<crate::syntax::Outline>>,
    /// Each changed file's hunks by their first changed line, once git returns them.
    pub hunk_firsts: HashMap<String, Vec<crate::line_diff::LineAt>>,
    /// The files where only comments or docs changed, once a worker compared them.
    pub quiet: HashMap<String, QuietChange>,
    quiet_requested: bool,
    /// The files whose structure was asked for, so each is read once.
    structure_asked: HashSet<String>,
    /// D's definitions, walked with n and N in the file view.
    pub def_walk: Option<DefWalk>,
    /// The repo's labels, loaded the first time the label menu opens on this PR.
    pub repo_labels: Option<Vec<RepoLabel>>,
    /// n or N moved to another file; the find runs there once its diff is drawn. True
    /// goes to its first match, false to its last.
    find_pending: Option<bool>,
}

impl DetailView {
    /// A saved renderer that is not installed gives way to the first one that is; the
    /// saved choice stays, for when it is installed later.
    fn new(
        pr: PrRef,
        prefs: &ViewPrefs,
        renderer_names: &[String],
        missing: &HashSet<usize>,
    ) -> Self {
        let saved = prefs
            .renderer
            .as_ref()
            .and_then(|name| renderer_names.iter().position(|known| known == name))
            .unwrap_or(0);
        let renderer = match missing.contains(&saved) {
            false => saved,
            true => (0..renderer_names.len())
                .find(|index| !missing.contains(index))
                .unwrap_or(saved),
        };
        Self {
            pr,
            load: 0,
            preloaded: Preloaded::default(),
            load_started: Utc::now(),
            activity_stamp: None,
            summary: None,
            outdated: None,
            detail: None,
            activity: None,
            tab: Tab::Overview,
            cursor: 0,
            scroll: 0,
            toggled_folds: HashSet::new(),
            comments: crate::overview::CommentView {
                newest_first: prefs.newest_first,
                no_bots: prefs.no_bots,
                ..Default::default()
            },
            stack: None,
            stack_full: false,
            open_request: None,
            overview: None,
            page: 20,
            commits: ListState::default().with_selected(Some(0)),
            checks: ListState::default().with_selected(Some(0)),
            files: None,
            files_requested: false,
            files_progress: None,
            file_state: ListState::default().with_selected(Some(0)),
            tree_view: prefs.tree_view,
            folded_dirs: HashSet::new(),
            file_list_hidden: prefs.file_list_hidden,
            file_list_top: None,
            file_list_height: 0,
            hide_viewed: prefs.hide_viewed,
            repo: RepoState::Unknown,
            clone_dir: None,
            repo_request: None,
            revision_retries: 0,
            renderer,
            diff_scroll: 0,
            diff_wrap: prefs.diff_wrap,
            diff_shift: 0,
            diff_width: 0,
            width_changed_at: None,
            diff_left: 0,
            diff_height: 0,
            body_width: 0,
            clicks: Vec::new(),
            diffs: HashMap::new(),
            diff_requests: HashMap::new(),
            overlays: Vec::new(),
            find: None,
            find_hit: None,
            find_match_cache: None,
            find_files: None,
            find_repo: None,
            find_repo_capped: false,
            repo_hit: None,
            find_pending: None,
            find_words: None,
            find_words_requested: false,
            line_mode: None,
            outlines: HashMap::new(),
            hunk_firsts: HashMap::new(),
            quiet: HashMap::new(),
            quiet_requested: false,
            structure_asked: HashSet::new(),
            threads_open: false,
            flipped_threads: HashSet::new(),
            chosen_thread: None,
            line_followed: None,
            def_walk: None,
            repo_labels: None,
        }
    }

    /// The diff the pane should show now, or `None` when no diff pane is showing.
    pub fn current_diff_key(&self) -> Option<DiffKey> {
        if self.diff_width == 0 {
            return None;
        }
        let target = match self.tab {
            Tab::Files => DiffTarget::File(
                self.loaded_files()?
                    .get(self.selected_file()?)?
                    .path
                    .clone(),
            ),
            Tab::Commits => {
                let index = self.commits.selected()?;
                DiffTarget::Commit(self.loaded_activity()?.commits.get(index)?.oid.clone())
            }
            Tab::Overview | Tab::Checks => return None,
        };
        Some(DiffKey {
            target,
            renderer: self.renderer,
            width: self.diff_width,
        })
    }

    fn scroll_diff(&mut self, delta: i16) {
        self.diff_scroll = self.diff_scroll.saturating_add_signed(delta);
    }

    /// One wheel tick over a diff: to the next or previous hunk, or a third of the pane
    /// when that hunk is more than a pane away, so a long hunk can still be read.
    /// Scrolls the file list three rows and leaves the selection, and so the diff, alone.
    fn wheel_file_list(&mut self, delta: isize) {
        let last_top = self.file_rows().len().saturating_sub(self.file_list_height);
        let top = self.file_list_top.unwrap_or(self.file_state.offset());
        self.file_list_top = Some(top.saturating_add_signed(delta * 3).min(last_top));
    }

    fn wheel_diff(&mut self, forward: bool) {
        let chunk = (self.diff_height / 3).max(3);
        let current = self.diff_scroll as usize;
        let starts = self.hunk_starts();
        let target = if forward {
            starts.into_iter().find(|start| *start > current)
        } else {
            starts.into_iter().rev().find(|start| *start < current)
        };
        match target {
            Some(target) if target.abs_diff(current) <= self.diff_height as usize => {
                self.diff_scroll = target as u16;
            }
            _ if forward => self.scroll_diff(chunk as i16),
            _ => self.scroll_diff(-(chunk as i16)),
        }
        // The wheel stops at the last screen of the diff instead of scrolling into blank rows.
        if let Some(DiffOutput::Done(Ok(text))) =
            self.current_diff_key().and_then(|key| self.diffs.get(&key))
        {
            let last_screen = text.lines.len().saturating_sub(self.diff_height as usize);
            self.diff_scroll = self.diff_scroll.min(last_screen as u16);
        }
    }

    /// The lines where a hunk starts in the shown diff, in the shapes the default
    /// renderers print. A custom renderer without them scrolls by chunks.
    fn hunk_starts(&self) -> Vec<usize> {
        let Some(DiffOutput::Done(Ok(text))) =
            self.current_diff_key().and_then(|key| self.diffs.get(&key))
        else {
            return Vec::new();
        };
        text.lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let plain: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                is_hunk_start(&plain)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Whether the drawn hunks are difftastic's, read from the first hunk's header.
    fn drawn_by_difftastic(&self, starts: &[usize]) -> bool {
        let Some(DiffOutput::Done(Ok(text))) =
            self.current_diff_key().and_then(|key| self.diffs.get(&key))
        else {
            return false;
        };
        starts
            .first()
            .and_then(|start| text.lines.get(*start))
            .is_some_and(|line| {
                let plain: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                is_difftastic_hunk(plain.trim_end())
            })
    }

    /// The clone folder and the PR's head commit, once the clone is ready.
    /// S on Files changed: select lines in the selected file.
    fn start_line_mode(&mut self) -> Result<Action, String> {
        let RepoState::Ready(repo) = &self.repo else {
            return Err(self.clone_not_ready("the local clone is not ready yet"));
        };
        let detail = self.loaded().ok_or("the pull request is still loading")?;
        let key = self.current_diff_key().ok_or("select a file first")?;
        let DiffTarget::File(path) = key.target.clone() else {
            return Err("comments go on the files in Files changed".to_string());
        };
        let job = diff_job(&self.pr, repo, detail, key);
        self.threads_open = false;
        self.flipped_threads.clear();
        self.chosen_thread = None;
        self.line_followed = None;
        self.line_mode = Some(LineMode {
            path,
            rows: None,
            cursor: 0,
            anchor: None,
            scroll: 0,
        });
        Ok(Action::LineDiff(job))
    }

    /// Why the clone cannot be used: the lookup's own error when it failed, git missing
    /// before it ever ran, or else `waiting`.
    fn clone_not_ready(&self, waiting: &str) -> String {
        match &self.repo {
            RepoState::Failed(error) => error.clone(),
            _ if !crate::repo::on_path("git") => format!(
                "git is not installed, so diffs, find and search cannot run. To add it: {}",
                crate::repo::GIT_INSTALL
            ),
            _ => waiting.to_string(),
        }
    }

    /// What o offers while a file is in view: a repo match's file, a whole diff, or the
    /// selected changed file. None elsewhere, where o opens the browser at once.
    fn open_menu(&self) -> Option<OpenMenu> {
        if let Some(Overlay::File {
            path,
            line: Some(line),
            ..
        }) = self.overlays.last()
        {
            let head = &self.loaded()?.head_oid;
            let repo = &self.pr.repo;
            return Some(OpenMenu {
                file: path.clone(),
                github: format!(
                    "https://github.com/{repo}/blob/{head}/{}#L{line}",
                    url_path(path)
                ),
                github_note: format!("the file at the PR head, line {line}"),
                editor: self.editor_target(path, Some(*line as u64)),
                editor_name: String::new(),
                selected: 0,
            });
        }
        if self.tab != Tab::Files {
            return None;
        }
        let path = match self.overlays.last() {
            Some(Overlay::File { path, .. }) => path.clone(),
            _ => {
                let files = self.loaded_files()?;
                files.get(self.selected_file()?)?.path.clone()
            }
        };
        let line = self
            .line_mode
            .as_ref()
            .filter(|mode| mode.path == path)
            .and_then(LineMode::editor_line);
        Some(OpenMenu {
            github: self.files_link(),
            github_note: "the file in the PR's Files changed".to_string(),
            editor: self.editor_target(&path, line),
            editor_name: String::new(),
            file: path,
            selected: 0,
        })
    }

    /// The file at the PR's head: in the clone when it has the head checked out, else
    /// in a worktree that `main` prepares before the editor starts.
    fn editor_target(&self, path: &str, line: Option<u64>) -> Result<EditorTarget, String> {
        let RepoState::Ready(repo) = &self.repo else {
            return Err(self.clone_not_ready("the local clone is not ready yet"));
        };
        let Some(detail) = self.loaded() else {
            return Err("the pull request is still loading".to_string());
        };
        let elsewhere = crate::repo::checked_out_elsewhere(&repo.dir, &detail.head_oid);
        // A worktree is checked for the file once it is at the head.
        if elsewhere.is_none() && !repo.dir.join(path).is_file() {
            return Err("the PR's head has no such file".to_string());
        }
        let changes = match line {
            Some(_) => None,
            None => Some((repo.merge_base.clone(), detail.head_oid.clone())),
        };
        Ok(EditorTarget {
            dir: repo.dir.clone(),
            path: path.to_string(),
            line,
            changes,
            elsewhere,
            pr: self.pr.clone(),
            head: detail.head_oid.clone(),
        })
    }

    /// The blocks around select lines' cursor, "BaseApp > on_mount": in the head's
    /// version for an added or kept line, in the base's for a removed one.
    pub fn line_place(&self) -> Option<String> {
        let mode = self.line_mode.as_ref()?;
        let Some(Ok(rows)) = &mode.rows else {
            return None;
        };
        let row = rows.get(mode.cursor)?;
        let detail = self.loaded()?;
        let RepoState::Ready(repo) = &self.repo else {
            return None;
        };
        let (commit, path, line) = match (row.new, row.old) {
            (Some(line), _) => (&detail.head_oid, mode.path.clone(), line),
            (None, Some(line)) => (&repo.merge_base, self.base_path(&mode.path), line),
            (None, None) => return None,
        };
        let outline = self.outlines.get(&(commit.clone(), path))?.as_ref()?;
        outline.place(usize::try_from(line).ok()?)
    }

    /// The block the diff pane's top hunk changes, "BaseApp > on_mount". Only when the
    /// drawn hunks match git's one for one; difftastic and whole files show none.
    pub fn hunk_place(&self) -> Option<String> {
        if self.tab != Tab::Files {
            return None;
        }
        let key = self.current_diff_key()?;
        let DiffTarget::File(path) = &key.target else {
            return None;
        };
        let firsts = self.hunk_firsts.get(path)?;
        let starts = self.hunk_starts();
        if starts.len() != firsts.len() || self.drawn_by_difftastic(&starts) {
            return None;
        }
        let top = usize::from(self.diff_scroll);
        let shown = starts.iter().filter(|start| **start <= top).count();
        let first = firsts.get(shown.saturating_sub(1))?;
        let detail = self.loaded()?;
        let RepoState::Ready(repo) = &self.repo else {
            return None;
        };
        let (commit, path, line) = match *first {
            crate::line_diff::LineAt::New(line) => (&detail.head_oid, path.clone(), line),
            crate::line_diff::LineAt::Old(line) => (&repo.merge_base, self.base_path(path), line),
        };
        let outline = self.outlines.get(&(commit.clone(), path))?.as_ref()?;
        outline.place(usize::try_from(line).ok()?)
    }

    /// D: asks for the names on select lines' cursor line, in the version of the file
    /// that line belongs to.
    fn line_names_request(&self) -> Result<Action, String> {
        let RepoState::Ready(repo) = &self.repo else {
            return Err(self.clone_not_ready("the local clone is not ready yet"));
        };
        let mode = self.line_mode.as_ref().ok_or("select lines first")?;
        let Some(Ok(rows)) = &mode.rows else {
            return Err("the diff is still loading".to_string());
        };
        let row = rows.get(mode.cursor).ok_or("no line here")?;
        let detail = self.loaded().ok_or("the pull request is still loading")?;
        let (commit, path, line) = match (row.new, row.old) {
            (Some(line), _) => (&detail.head_oid, mode.path.clone(), line),
            (None, Some(line)) => (&repo.merge_base, self.base_path(&mode.path), line),
            (None, None) => return Err("move to a line of code".to_string()),
        };
        Ok(Action::LineNames {
            pr: self.pr.clone(),
            dir: repo.dir.clone(),
            commit: commit.clone(),
            path,
            line: usize::try_from(line).unwrap_or(usize::MAX),
        })
    }

    /// Looks for where `name` is defined at the PR head.
    fn find_definition(&mut self, name: &str) -> Result<Option<Action>, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("type a name to look up".to_string());
        }
        let (dir, head, _) = self.head_in_clone()?;
        let changed = self
            .loaded_files()
            .map(|files| files.iter().map(|file| file.path.clone()).collect())
            .unwrap_or_default();
        Ok(Some(Action::FindDefinition {
            pr: self.pr.clone(),
            dir,
            head,
            name: name.to_string(),
            changed,
        }))
    }

    /// Opens a definition in the file view, in place of the one shown.
    fn show_definition(&mut self, at: usize) -> Result<Action, String> {
        let walk = self.def_walk.as_mut().ok_or("no definitions to show")?;
        let hit = walk.hits.get(at).ok_or("no such definition")?.clone();
        walk.at = at;
        if matches!(self.overlays.last(), Some(Overlay::File { .. })) {
            self.overlays.pop();
        }
        self.open_file(hit.path, hit.line)
    }

    /// n and N in a definition's file view; past either end they wrap around.
    fn next_definition(&mut self, forward: bool) -> Result<Option<Action>, String> {
        let walk = self.def_walk.as_ref().ok_or("no definitions to walk")?;
        let count = walk.hits.len();
        let at = match forward {
            true => (walk.at + 1) % count,
            false => (walk.at + count - 1) % count,
        };
        self.show_definition(at).map(Some)
    }

    /// The block around the line the file view opened at, "Haystack > path".
    pub fn file_view_place(&self) -> Option<String> {
        let Some(Overlay::File {
            path,
            line: Some(line),
            ..
        }) = self.overlays.last()
        else {
            return None;
        };
        let head = &self.loaded()?.head_oid;
        let outline = self.outlines.get(&(head.clone(), path.clone()))?.as_ref()?;
        outline.place(*line)
    }

    /// How many lines of the changed files hold the find text; None while git looks.
    pub fn diff_match_count(&self) -> Option<usize> {
        let Some(Ok(files)) = &self.find_files else {
            return None;
        };
        Some(files.iter().map(|(_, count)| count).sum())
    }

    /// t in select lines: opens or closes every review thread in the file.
    fn toggle_threads(&mut self) -> Result<(), String> {
        let mode = self.line_mode.as_ref().ok_or("select lines first")?;
        let Some(Ok(activity)) = &self.activity else {
            return Err("the review threads are still loading".to_string());
        };
        if activity.threads_on(&mode.path).next().is_none() {
            return Err("this file has no review threads".to_string());
        }
        self.threads_open = !self.threads_open;
        self.flipped_threads.clear();
        self.chosen_thread = None;
        self.line_followed = None;
        Ok(())
    }

    /// Whether a review thread shows every comment in select lines.
    pub fn thread_open(&self, id: &str) -> bool {
        self.threads_open != self.flipped_threads.contains(id)
    }

    /// A click on a thread in select lines opens or closes that one thread. `index` is
    /// its place among the file's threads.
    fn flip_thread(&mut self, index: usize) {
        let (Some(mode), Some(Ok(activity))) = (&self.line_mode, &self.activity) else {
            return;
        };
        let Some(thread) = activity.threads_on(&mode.path).nth(index) else {
            return;
        };
        let id = thread.id.clone();
        self.chosen_thread = Some(id.clone());
        if !self.flipped_threads.remove(&id) {
            self.flipped_threads.insert(id);
        }
    }

    /// The comment of your pending review that Enter edits and x deletes: the first one
    /// on the cursor's line.
    pub fn draft_here(&self) -> Result<&crate::model::Draft, String> {
        let mode = self.line_mode.as_ref().ok_or("select lines first")?;
        let Some(Ok(rows)) = &mode.rows else {
            return Err("the diff is still loading".to_string());
        };
        let Some(Ok(activity)) = &self.activity else {
            return Err("the review threads are still loading".to_string());
        };
        let here = rows.get(mode.cursor).and_then(DiffRow::target);
        let on_line = |draft: &&crate::model::Draft| {
            let lines = draft.start_line.unwrap_or(draft.line)..=draft.line;
            let covers = |(side, line)| side == draft.side && lines.contains(&line);
            draft.path == mode.path && here.is_some_and(covers)
        };
        let found = activity.drafts.iter().find(on_line);
        found.ok_or_else(|| "no pending comment of yours on this line".to_string())
    }

    /// Whether r and u have a thread to act on, for the footer.
    pub fn thread_on_cursor(&self) -> bool {
        self.thread_here().is_ok()
    }

    /// The review thread r and u act on: the one on the cursor's line, an outdated one
    /// with the cursor on the first row, or the one clicked when there are several.
    fn thread_here(&self) -> Result<&crate::model::ThreadLine, String> {
        let mode = self.line_mode.as_ref().ok_or("select lines first")?;
        let Some(Ok(rows)) = &mode.rows else {
            return Err("the diff is still loading".to_string());
        };
        let Some(Ok(activity)) = &self.activity else {
            return Err("the review threads are still loading".to_string());
        };
        let row = rows.get(mode.cursor).ok_or("no line here")?;
        let mut here = self.threads_on_row(&mode.path, row);
        if here.is_empty() && mode.cursor == 0 {
            here = activity
                .threads_on(&mode.path)
                .filter(|thread| {
                    !thread
                        .at
                        .is_some_and(|at| rows.iter().any(|row| row_holds(row, at)))
                })
                .collect();
        }
        if let [thread] = here[..] {
            return Ok(thread);
        }
        if here.is_empty() {
            return Err("no review thread on this line; ] goes to the next".to_string());
        }
        let chosen = self.chosen_thread.as_deref();
        here.into_iter()
            .find(|thread| Some(thread.id.as_str()) == chosen)
            .ok_or_else(|| "several threads here; click the one you mean".to_string())
    }

    /// u in select lines: resolves the thread here, or opens it again.
    fn resolve_thread(&self) -> Result<Option<Action>, String> {
        let thread = self.thread_here()?;
        Ok(Some(Action::ResolveThread {
            pr: self.pr.clone(),
            thread: thread.id.clone(),
            resolved: !thread.resolved,
        }))
    }

    /// ] and [ in select lines: the cursor goes to the next or previous line that holds a
    /// review thread.
    fn jump_to_thread(&mut self, forward: bool) -> Result<(), String> {
        let mode = self.line_mode.as_ref().ok_or("select lines first")?;
        let Some(Ok(rows)) = &mode.rows else {
            return Err("the diff is still loading".to_string());
        };
        let holds = |index: &usize| !self.threads_on_row(&mode.path, &rows[*index]).is_empty();
        let found = match forward {
            true => (mode.cursor + 1..rows.len()).find(holds),
            false => (0..mode.cursor).rev().find(holds),
        };
        let outdated = !forward && found.is_none() && self.has_outdated_threads();
        let direction = if forward { "below" } else { "above" };
        let index = match outdated {
            true => 0,
            false => found.ok_or(format!("no review thread {direction}"))?,
        };
        if let Some(mode) = &mut self.line_mode {
            mode.cursor = index;
            // The outdated threads sit above the first row: the top of the pane shows
            // them, even when they are taller than the pane.
            if outdated {
                mode.scroll = 0;
                self.line_followed = Some(0);
            }
        }
        Ok(())
    }

    /// Whether select lines lists threads above the diff, as their lines are gone from it.
    fn has_outdated_threads(&self) -> bool {
        let (Some(mode), Some(Ok(activity))) = (&self.line_mode, &self.activity) else {
            return false;
        };
        let Some(Ok(rows)) = &mode.rows else {
            return false;
        };
        activity.threads_on(&mode.path).any(|thread| {
            !thread
                .at
                .is_some_and(|at| rows.iter().any(|row| row_holds(row, at)))
        })
    }

    /// The review threads on a row of a file's diff.
    pub fn threads_on_row<'a>(
        &'a self,
        path: &'a str,
        row: &DiffRow,
    ) -> Vec<&'a crate::model::ThreadLine> {
        let Some(Ok(activity)) = &self.activity else {
            return Vec::new();
        };
        activity
            .threads_on(path)
            .filter(|thread| thread.at.is_some_and(|at| row_holds(row, at)))
            .collect()
    }

    /// The file's name at the base: its old name when the PR renamed it.
    fn base_path(&self, path: &str) -> String {
        match &self.repo {
            RepoState::Ready(repo) => repo.renames.get(path).cloned(),
            _ => None,
        }
        .unwrap_or_else(|| path.to_string())
    }

    /// Whether this view's detail and clone describe the given base and head commits.
    fn matches_revision(&self, base: &str, head: &str) -> bool {
        let Some(detail) = self.loaded() else {
            return false;
        };
        if detail.head_oid != head {
            return false;
        }
        match &self.repo {
            RepoState::Ready(repo) => repo.merge_base == base,
            _ => detail.base_oid == base,
        }
    }

    fn matches_head(&self, commit: &str) -> bool {
        self.loaded()
            .is_some_and(|detail| detail.head_oid == commit)
    }

    fn matches_commit(&self, commit: &str) -> bool {
        let Some(detail) = self.loaded() else {
            return false;
        };
        if detail.head_oid == commit {
            return true;
        }
        match &self.repo {
            RepoState::Ready(repo) => repo.merge_base == commit,
            _ => detail.base_oid == commit,
        }
    }

    fn head_in_clone(&self) -> Result<(PathBuf, String, String), String> {
        let RepoState::Ready(repo) = &self.repo else {
            return Err(
                self.clone_not_ready("the local clone is not ready; open Files changed first")
            );
        };
        let detail = self.loaded().ok_or("the pull request is still loading")?;
        Ok((
            repo.dir.clone(),
            detail.head_oid.clone(),
            repo.merge_base.clone(),
        ))
    }

    fn open_file(&mut self, path: String, line: usize) -> Result<Action, String> {
        let (dir, commit, _) = self.head_in_clone()?;
        // Show a few lines of context above the marked line.
        let scroll = u16::try_from(line.saturating_sub(6)).unwrap_or(u16::MAX);
        self.overlays.push(Overlay::File {
            path: path.clone(),
            lines: None,
            scroll,
            line: Some(line),
        });
        Ok(Action::ShowFile {
            pr: self.pr.clone(),
            dir,
            commit,
            path,
            line,
        })
    }

    fn overlay_key(&mut self, key: KeyCode) -> Result<Option<Action>, String> {
        let Some(overlay) = self.overlays.last_mut() else {
            return Ok(None);
        };
        match (overlay, key) {
            (_, KeyCode::Esc | KeyCode::Char('q' | 'h') | KeyCode::Left) => {
                self.overlays.pop();
                self.repo_hit = None;
                self.def_walk = None;
            }
            (Overlay::File { .. }, KeyCode::Char('n')) if self.def_walk.is_some() => {
                return self.next_definition(true);
            }
            (Overlay::File { .. }, KeyCode::Char('N')) if self.def_walk.is_some() => {
                return self.next_definition(false);
            }
            // n and N go on through the repo's matches while one is on screen.
            (Overlay::File { .. }, KeyCode::Char('n')) if self.repo_hit.is_some() => {
                return self.find_next(true);
            }
            (Overlay::File { .. }, KeyCode::Char('N')) if self.repo_hit.is_some() => {
                return self.find_next(false);
            }
            (
                Overlay::File {
                    lines: Some(Ok(lines)),
                    scroll,
                    ..
                },
                code,
            ) => {
                if let Some(delta) = step(code) {
                    let last =
                        u16::try_from(lines.lines.len().saturating_sub(1)).unwrap_or(u16::MAX);
                    *scroll = scroll.saturating_add_signed(delta).min(last);
                }
            }
            _ => {}
        }
        Ok(None)
    }

    /// Finds the text in the diff on screen. On Files changed it also asks git which
    /// other files hold it, so n and N can go on to them.
    fn start_find(&mut self, query: &str) -> Result<Option<Action>, String> {
        if query.trim().is_empty() {
            return Err("type some text to find".to_string());
        }
        if self.tab == Tab::Files
            && let Some(file) = self.changed_file_named(query.trim())
        {
            return self.select_changed_file(file).map(|()| None);
        }
        self.find = Some(query.to_string());
        self.find_hit = None;
        self.find_files = None;
        self.find_repo = None;
        self.leave_repo_hits();
        self.find_pending = None;
        let here = self.find_in_diff(true, false);
        if self.tab != Tab::Files {
            return here.map(|()| None);
        }
        let (dir, head, base) = self.head_in_clone()?;
        Ok(Some(Action::FindFiles {
            pr: self.pr.clone(),
            dir,
            base,
            head,
            query: query.to_string(),
        }))
    }

    /// The changed file the text names: its exact path, or a file name only one changed
    /// file has. The find prompt completes both.
    fn changed_file_named(&self, text: &str) -> Option<usize> {
        let files = self.loaded_files()?;
        if let Some(exact) = files.iter().position(|file| file.path == text) {
            return Some(exact);
        }
        let named = |file: &&ChangedFile| file.path.rsplit('/').next() == Some(text);
        match files.iter().filter(named).count() {
            1 => files.iter().position(|file| named(&file)),
            _ => None,
        }
    }

    /// Selects a changed file and shows its diff, opening its folders, in place of a find.
    fn select_changed_file(&mut self, file: usize) -> Result<(), String> {
        let files = self
            .loaded_files()
            .ok_or("the file list is still loading")?;
        let path = files[file].path.clone();
        if !self.visible_files().contains(&file) {
            return Err(format!(
                "{path} is viewed, and viewed files are hidden; V shows them"
            ));
        }
        self.clear_find();
        self.folded_dirs
            .retain(|dir| !path.starts_with(&format!("{dir}/")));
        self.file_list_top = None;
        self.select_file_row(Some(file));
        self.reset_diff_position();
        Ok(())
    }

    /// Esc: ends the find, its marks and its counts.
    fn clear_find(&mut self) {
        self.find = None;
        self.find_hit = None;
        self.find_match_cache = None;
        self.find_files = None;
        self.find_repo = None;
        self.find_repo_capped = false;
        self.find_pending = None;
        self.leave_repo_hits();
    }

    /// Asks git once for the words the find prompt completes.
    fn words_request(&mut self) -> Option<Action> {
        if self.find_words_requested {
            return None;
        }
        let (dir, head, base) = self.head_in_clone().ok()?;
        self.find_words_requested = true;
        Some(Action::FindWords {
            pr: self.pr.clone(),
            dir,
            base,
            head,
        })
    }

    /// n and N: the next or previous match. On Files changed, past this file's last match
    /// (or with none here) it goes on to the next file that holds the text. Past the last
    /// file it goes on to the matches in the rest of the repo at the PR head, then back.
    fn find_next(&mut self, forward: bool) -> Result<Option<Action>, String> {
        if let Some(hit) = self.repo_hit {
            return self.next_repo_hit(hit, forward);
        }
        let in_file = self.tab == Tab::Files && matches!(self.find_files, Some(Ok(_)));
        if !in_file {
            return self.find_in_diff(forward, true).map(|()| None);
        }
        let wraps = match self.current_find_hit() {
            Some(hit) if forward => hit.ordinal == hit.total,
            Some(hit) => hit.ordinal == 1,
            None => true,
        };
        if !wraps {
            return self.find_in_diff(forward, true).map(|()| None);
        }
        let hits = self.repo_hit_count();
        if hits > 0 && self.at_last_find_file(forward) {
            let first = if forward { 0 } else { hits - 1 };
            return self.show_repo_hit(first).map(Some);
        }
        self.next_find_file(forward).map(|()| None)
    }

    /// The number of repo matches n can walk; none while git looks or after it failed.
    fn repo_hit_count(&self) -> usize {
        match &self.find_repo {
            Some(Ok(hits)) => hits.len(),
            _ => 0,
        }
    }

    /// The selected file is the last (or, going back, the first) of the files that hold
    /// the find text, or none of them does.
    fn at_last_find_file(&self, forward: bool) -> bool {
        let order = self.find_order();
        let current = self.selected_file();
        let edge = if forward { order.last() } else { order.first() };
        order.is_empty() || (current.is_some() && edge == current.as_ref())
    }

    /// Moves along the repo's matches. Past either end it goes back to the diff: n to its
    /// first matching file, N to its last.
    fn next_repo_hit(&mut self, hit: usize, forward: bool) -> Result<Option<Action>, String> {
        let next = if forward {
            hit.checked_add(1)
                .filter(|next| *next < self.repo_hit_count())
        } else {
            hit.checked_sub(1)
        };
        if let Some(next) = next {
            return self.show_repo_hit(next).map(Some);
        }
        self.leave_repo_hits();
        if self.find_order().is_empty() {
            let query = self.find.clone().unwrap_or_default();
            return Err(format!(
                "\"{query}\" is in no changed file; n goes on through the repo"
            ));
        }
        self.select_file_row(None);
        self.next_find_file(forward).map(|()| None)
    }

    /// Opens the file of a repo match at the PR head, at its line.
    fn show_repo_hit(&mut self, index: usize) -> Result<Action, String> {
        let Some(Ok(hits)) = &self.find_repo else {
            return Err("the repo search has not finished".to_string());
        };
        let hit = hits.get(index).ok_or("no such repo match")?.clone();
        self.leave_repo_hits();
        let action = self.open_file(hit.path, hit.line)?;
        self.repo_hit = Some(index);
        Ok(action)
    }

    /// Closes the file view of a repo match, if one is open.
    fn leave_repo_hits(&mut self) {
        if self.repo_hit.take().is_some() {
            self.overlays.pop();
        }
    }

    /// Selects the next (or previous) file that holds the find text, opening folders on the
    /// way, and finds in it once its diff is drawn.
    fn next_find_file(&mut self, forward: bool) -> Result<(), String> {
        let order = self.find_order();
        let files = self
            .loaded_files()
            .ok_or("the file list is still loading")?;
        let query = self.find.clone().unwrap_or_default();
        if order.is_empty() {
            return Err(format!("\"{query}\" is in no shown file"));
        }
        let current = self.selected_file();
        let at = current.and_then(|file| order.iter().position(|index| *index == file));
        let next = match (at, forward) {
            (Some(at), true) => order[(at + 1) % order.len()],
            (Some(at), false) => order[(at + order.len() - 1) % order.len()],
            (None, true) => order[0],
            (None, false) => order[order.len() - 1],
        };
        let path = files[next].path.clone();
        self.folded_dirs
            .retain(|dir| !path.starts_with(&format!("{dir}/")));
        self.file_list_top = None;
        self.select_file_row(Some(next));
        self.reset_diff_position();
        self.find_hit = None;
        self.find_pending = Some(forward);
        self.settle_find();
        Ok(())
    }

    /// Runs a find that waited for its file's diff, once the diff is drawn.
    pub fn settle_find(&mut self) {
        let Some(forward) = self.find_pending else {
            self.follow_redraw();
            return;
        };
        let ready = self
            .current_diff_key()
            .is_some_and(|key| matches!(self.diffs.get(&key), Some(DiffOutput::Done(_))));
        if !ready {
            return;
        }
        self.find_pending = None;
        // A failed or empty diff has no match; the title says so.
        let _ = self.find_in_diff(forward, false);
    }

    /// Scrolls the diff to the next (or previous) line holding the find text, a few lines
    /// below the top. It goes on from the last match in this diff, else from the top line,
    /// and wraps around the end. It searches only the diff on screen.
    fn find_in_diff(&mut self, forward: bool, skip_current: bool) -> Result<(), String> {
        let query = self
            .find
            .clone()
            .ok_or("press / to find text in the diff")?;
        let (key, matches) = self.find_matches(&query)?;
        if matches.is_empty() {
            self.find_hit = None;
            return Err(format!("\"{query}\" is not in this file's diff"));
        }
        let (from, skip) = match &self.find_hit {
            Some(hit) if hit.key == key && skip_current => (hit.line, true),
            _ => (self.diff_scroll as usize, false),
        };
        let position = if forward {
            let after = |line: &usize| *line > from || (!skip && *line == from);
            matches.iter().position(after).unwrap_or(0)
        } else {
            let before = matches.iter().rposition(|line| *line < from);
            before.unwrap_or(matches.len() - 1)
        };
        self.land_on(key, &matches, position);
        Ok(())
    }

    /// The lines of the diff on screen that hold the text, with the diff's key.
    fn find_matches(&mut self, query: &str) -> Result<(DiffKey, Vec<usize>), String> {
        let key = self.current_diff_key().ok_or("no diff here")?;
        if let Some((cached_key, cached_query, matches)) = &self.find_match_cache
            && *cached_key == key
            && cached_query == query
        {
            return Ok((key, matches.clone()));
        }
        let Some(DiffOutput::Done(Ok(text))) = self.diffs.get(&key) else {
            return Err("the diff is not ready".to_string());
        };
        let pattern = crate::find::Pattern::parse(query);
        let matches: Vec<usize> = text
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| pattern.matches_drawn(line))
            .map(|(index, _)| index)
            .collect();
        self.find_match_cache = Some((key.clone(), query.to_string(), matches.clone()));
        Ok((key, matches))
    }

    fn land_on(&mut self, key: DiffKey, matches: &[usize], position: usize) {
        let line = matches[position];
        self.diff_scroll = u16::try_from(line.saturating_sub(FIND_CONTEXT)).unwrap_or(u16::MAX);
        self.find_hit = Some(FindHit {
            key,
            line,
            ordinal: position + 1,
            total: matches.len(),
        });
    }

    /// A resize or another renderer draws the same file again under a new key; the find
    /// stays on the same match there, by its number.
    fn follow_redraw(&mut self) {
        let (Some(query), Some(hit), Some(key)) = (
            self.find.clone(),
            self.find_hit.as_ref(),
            self.current_diff_key(),
        ) else {
            return;
        };
        if hit.key == key || hit.key.target != key.target {
            return;
        }
        let ordinal = hit.ordinal;
        let Ok((key, matches)) = self.find_matches(&query) else {
            return;
        };
        if matches.is_empty() {
            self.find_hit = None;
            return;
        }
        self.land_on(key, &matches, ordinal.min(matches.len()) - 1);
    }

    /// Files changed: the files that hold the find text, in the list's order, folders open.
    fn find_order(&self) -> Vec<usize> {
        let (Some(Ok(found)), Some(files)) = (&self.find_files, self.loaded_files()) else {
            return Vec::new();
        };
        let wanted: HashSet<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
        file_tree::rows(
            files,
            &self.visible_files(),
            self.tree_view,
            &HashSet::new(),
        )
        .into_iter()
        .filter_map(|row| match row {
            FileRow::File { index, .. } => Some(index),
            FileRow::Dir { .. } => None,
        })
        .filter(|index| wanted.contains(files[*index].path.as_str()))
        .collect()
    }

    /// The selected file's place among the files that hold the find text, from 1, and
    /// their count. The place is None when this file does not hold it.
    pub fn find_file_place(&self) -> Option<(Option<usize>, usize)> {
        let order = self.find_order();
        if !matches!(self.find_files, Some(Ok(_))) {
            return None;
        }
        let file = self.selected_file();
        let place = order
            .iter()
            .position(|index| Some(*index) == file)
            .map(|at| at + 1);
        Some((place, order.len()))
    }

    /// The find's hit in the diff on screen, if the last find ran in it.
    pub fn current_find_hit(&self) -> Option<&FindHit> {
        let hit = self.find_hit.as_ref()?;
        (Some(&hit.key) == self.current_diff_key().as_ref()).then_some(hit)
    }

    pub fn loaded_activity(&self) -> Option<&PrActivity> {
        self.activity.as_ref()?.as_ref().ok()
    }

    fn loaded(&self) -> Option<&PrDetail> {
        self.detail.as_ref()?.as_ref().ok()
    }

    /// The fetched detail's summary, else the inbox row the PR was opened from.
    fn newest_summary(&self) -> Option<&PrSummary> {
        self.loaded()
            .map(|detail| &detail.summary)
            .or(self.summary.as_ref())
    }

    fn trim_diff_cache(&mut self, keep: &DiffKey) {
        if self.diffs.len() < MAX_RENDERED_DIFFS {
            return;
        }
        let done: Vec<DiffKey> = self
            .diffs
            .iter()
            .filter(|(key, output)| *key != keep && matches!(output, DiffOutput::Done(_)))
            .map(|(key, _)| key.clone())
            .collect();
        for key in done {
            if self.diffs.len() < MAX_RENDERED_DIFFS {
                break;
            }
            self.diffs.remove(&key);
            self.diff_requests.remove(&key);
        }
        while self.diffs.len() >= MAX_RENDERED_DIFFS {
            let Some(victim) = self.diffs.keys().find(|key| *key != keep).cloned() else {
                break;
            };
            self.diffs.remove(&victim);
            self.diff_requests.remove(&victim);
        }
    }

    pub fn loaded_files(&self) -> Option<&Vec<ChangedFile>> {
        self.files.as_ref()?.as_ref().ok()
    }

    /// Indexes of the files the list shows, in GitHub's order.
    pub fn visible_files(&self) -> Vec<usize> {
        let Some(files) = self.loaded_files() else {
            return Vec::new();
        };
        let shown = |file: &ChangedFile| !(self.hide_viewed && file.viewed == ViewedState::Viewed);
        let visible = files.iter().enumerate().filter(|(_, file)| shown(file));
        visible.map(|(index, _)| index).collect()
    }

    /// The Files changed list as shown: folder and file rows in tree view, files in flat.
    pub fn file_rows(&self) -> Vec<FileRow> {
        let Some(files) = self.loaded_files() else {
            return Vec::new();
        };
        file_tree::rows(
            files,
            &self.visible_files(),
            self.tree_view,
            &self.folded_dirs,
        )
    }

    /// The file under the list cursor. None on a folder row.
    pub fn selected_file(&self) -> Option<usize> {
        match self.file_rows().get(self.file_state.selected()?)? {
            FileRow::File { index, .. } => Some(*index),
            FileRow::Dir { .. } => None,
        }
    }

    /// Puts the list cursor on the given file, or on the first file when it is not listed.
    fn select_file_row(&mut self, file: Option<usize>) {
        let rows = self.file_rows();
        let is_file = |row: &FileRow| matches!(row, FileRow::File { .. });
        let target = rows
            .iter()
            .position(|row| matches!(row, FileRow::File { index, .. } if Some(*index) == file))
            .or_else(|| rows.iter().position(is_file));
        self.file_state.select(Some(target.unwrap_or(0)));
    }

    /// Enter on a folder row folds or opens it. Returns false on a file row.
    fn toggle_folder(&mut self) -> bool {
        let rows = self.file_rows();
        let Some(FileRow::Dir { path, .. }) =
            self.file_state.selected().and_then(|row| rows.get(row))
        else {
            return false;
        };
        if !self.folded_dirs.remove(path) {
            self.folded_dirs.insert(path.clone());
        }
        true
    }

    fn show_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.reset_diff_position();
    }

    /// Flips the selected file's Viewed state at once; the caller syncs it to GitHub.
    /// Marking a file viewed moves on to the next file, as GitHub's web view does.
    /// v on a file flips it; on a folder, marks every file under it viewed, or unmarks
    /// them all when every one is viewed already.
    fn toggle_viewed(&mut self, sync: &mut HashMap<(PrRef, String), ViewedSync>) -> Option<Action> {
        let row = self.file_rows().get(self.file_state.selected()?)?.clone();
        match row {
            FileRow::File { index, .. } => self.toggle_file_viewed(index, sync),
            FileRow::Dir { path, .. } => self.toggle_folder_viewed(&path, sync),
        }
    }

    fn toggle_folder_viewed(
        &mut self,
        folder: &str,
        sync: &mut HashMap<(PrRef, String), ViewedSync>,
    ) -> Option<Action> {
        let detail = self.loaded()?;
        let (pull_request_id, head_oid) = (detail.id.clone(), detail.head_oid.clone());
        let pr = self.pr.clone();
        let prefix = format!("{folder}/");
        let files = self.files.as_mut()?.as_mut().ok()?;
        let mut under: Vec<_> = files
            .iter_mut()
            .filter(|file| file.path.starts_with(&prefix))
            .collect();
        let viewed = under.iter().any(|file| file.viewed != ViewedState::Viewed);
        let target = if viewed {
            ViewedState::Viewed
        } else {
            ViewedState::Unviewed
        };
        let mut paths = Vec::new();
        for file in under.iter_mut().filter(|file| file.viewed != target) {
            note_viewed_write(sync, &pr, &file.path, file.viewed);
            file.viewed = target;
            paths.push(file.path.clone());
        }
        self.clamp_file_selection();
        (!paths.is_empty()).then_some(Action::SetViewed {
            pr,
            pull_request_id,
            head_oid,
            paths,
            viewed,
        })
    }

    fn toggle_file_viewed(
        &mut self,
        index: usize,
        sync: &mut HashMap<(PrRef, String), ViewedSync>,
    ) -> Option<Action> {
        let detail = self.loaded()?;
        let (pull_request_id, head_oid) = (detail.id.clone(), detail.head_oid.clone());
        let pr = self.pr.clone();
        let file = self.files.as_mut()?.as_mut().ok()?.get_mut(index)?;
        let viewed = file.viewed != ViewedState::Viewed;
        note_viewed_write(sync, &pr, &file.path, file.viewed);
        file.viewed = if viewed {
            ViewedState::Viewed
        } else {
            ViewedState::Unviewed
        };
        let path = file.path.clone();
        if viewed && !self.hide_viewed {
            self.move_in_tab(1);
        }
        self.clamp_file_selection();
        Some(Action::SetViewed {
            pr,
            pull_request_id,
            head_oid,
            paths: vec![path],
            viewed,
        })
    }

    /// The selected file's path, or the selected folder's with a trailing slash.
    fn selected_row_path(&self) -> Option<String> {
        match self.file_rows().get(self.file_state.selected()?)? {
            FileRow::File { index, .. } => Some(self.loaded_files()?.get(*index)?.path.clone()),
            FileRow::Dir { path, .. } => Some(format!("{path}/")),
        }
    }

    fn clamp_file_selection(&mut self) {
        let last = self.file_rows().len().saturating_sub(1);
        let current = self.file_state.selected().unwrap_or(0);
        self.file_state.select(Some(current.min(last)));
    }

    /// The page `o` and `Enter` open: the selected commit or check, else the PR.
    fn link(&self) -> String {
        let selected = |state: &ListState| state.selected().unwrap_or(0);
        let item_url = self.loaded_activity().and_then(|activity| match self.tab {
            Tab::Overview => None,
            Tab::Commits => activity
                .commits
                .get(selected(&self.commits))
                .map(|commit| commit.url.clone()),
            Tab::Checks => activity
                .checks
                .get(selected(&self.checks))
                .and_then(|check| check.url.clone()),
            Tab::Files => Some(self.files_link()),
        });
        item_url.unwrap_or_else(|| self.pr.url())
    }

    /// The PR's Files changed page, at the selected file, and at the cursor's line in
    /// select lines. GitHub names each file's anchor by the SHA-256 of its path, and a
    /// line by L (old side) or R (new side) and its number.
    fn files_link(&self) -> String {
        let page = format!("{}/files", self.pr.url());
        let file = self
            .loaded_files()
            .zip(self.selected_file())
            .and_then(|(files, index)| files.get(index));
        let Some(file) = file else {
            return page;
        };
        let anchor = format!("{page}#diff-{}", crate::sha256::hex(file.path.as_bytes()));
        let line = self
            .line_mode
            .as_ref()
            .filter(|mode| mode.path == file.path)
            .and_then(|mode| match &mode.rows {
                Some(Ok(rows)) => rows.get(mode.cursor)?.target(),
                _ => None,
            });
        match line {
            Some((Side::Left, number)) => format!("{anchor}L{number}"),
            Some((Side::Right, number)) => format!("{anchor}R{number}"),
            None => anchor,
        }
    }

    fn list_len(&self) -> usize {
        let activity = self.loaded_activity();
        match self.tab {
            Tab::Overview => 0,
            Tab::Commits => activity.map_or(0, |activity| activity.commits.len()),
            Tab::Checks => activity.map_or(0, |activity| activity.checks.len()),
            Tab::Files => self.file_rows().len(),
        }
    }

    /// Opens or closes the `<details>` block under the Overview cursor.
    /// Enter or a click on an Overview row: run the row's action, or open or close its
    /// fold.
    fn press_row(&mut self) {
        let row = self
            .overview
            .as_ref()
            .and_then(|layout| layout.rows.get(self.cursor));
        match row.and_then(|row| row.action) {
            Some(crate::markdown::RowAction::ChecksTab) => self.show_tab(Tab::Checks),
            Some(crate::markdown::RowAction::OpenPr(number)) => self.open_request = Some(number),
            Some(crate::markdown::RowAction::FullStack) => {
                self.stack_full = !self.stack_full;
                self.overview = None;
            }
            Some(crate::markdown::RowAction::UnresolvedComments) => {
                let filter = crate::overview::CommentFilter::Unresolved;
                self.set_comments(crate::overview::CommentView {
                    filter,
                    ..self.comments
                });
            }
            None => self.toggle_fold(),
        }
    }

    fn toggle_fold(&mut self) {
        let row = self
            .overview
            .as_ref()
            .and_then(|layout| layout.rows.get(self.cursor));
        let Some(id) = row.and_then(|row| row.fold) else {
            return;
        };
        if !self.toggled_folds.remove(&id) {
            self.toggled_folds.insert(id);
        }
        self.overview = None;
    }

    /// The PR right above or below this one in its stack.
    pub fn stack_neighbor(&self, above: bool) -> Option<u64> {
        let members = &self.stack.as_ref()?.stack.members;
        let index = members
            .iter()
            .position(|member| member.number == self.pr.number)?;
        let target = if above {
            index + 1
        } else {
            index.checked_sub(1)?
        };
        members.get(target).map(|member| member.number)
    }

    /// Moves the Overview cursor to the next or previous card or fold.
    fn jump_anchor(&mut self, forward: bool) {
        if let Some(target) = self.anchor_target(forward) {
            self.cursor = target;
            // A jump lands a third of the way down, with the text after it in view.
            self.scroll = self.clamp_scroll(target.saturating_sub(self.page / 3));
        }
    }

    fn click(&mut self, target: ClickTarget, row: u16) -> Result<Option<Action>, String> {
        match target.click {
            Click::Tab(tab) => self.show_tab(tab),
            Click::Page { first } => {
                let last = self
                    .overview
                    .as_ref()
                    .map_or(0, |layout| layout.rows.len().saturating_sub(1));
                self.cursor = (first + (row - target.area.y) as usize).min(last);
                self.press_row();
            }
            Click::Thread(index) => self.flip_thread(index),
            // A file view over the tab takes no row clicks.
            Click::Row(_) if !self.overlays.is_empty() => return Ok(None),
            Click::Row(index) => {
                let state = match self.tab {
                    Tab::Files => &mut self.file_state,
                    Tab::Commits => &mut self.commits,
                    Tab::Checks => &mut self.checks,
                    Tab::Overview => return Ok(None),
                };
                state.select(Some(index));
                self.reset_diff_position();
                if self.tab == Tab::Files {
                    // The clicked row is on screen, so the list stays where the wheel left it.
                    if let Some(top) = self.file_list_top.take() {
                        *self.file_state.offset_mut() = top;
                    }
                    self.toggle_folder();
                }
            }
        }
        Ok(None)
    }

    /// Moves the cursor and the page together, so the text moves on every press. Only at
    /// the very top or bottom, where the page cannot move, does the cursor move alone.
    fn move_overview(&mut self, delta: isize) {
        let total = self.overview.as_ref().map_or(0, |layout| layout.rows.len());
        let cursor = self
            .cursor
            .saturating_add_signed(delta)
            .min(total.saturating_sub(1));
        let moved = cursor as isize - self.cursor as isize;
        self.cursor = cursor;
        self.scroll = self.clamp_scroll(self.scroll.saturating_add_signed(moved));
    }

    fn clamp_scroll(&self, scroll: usize) -> usize {
        let total = self.overview.as_ref().map_or(0, |layout| layout.rows.len());
        scroll.min(total.saturating_sub(self.page))
    }

    /// One wheel tick or j/k on the Overview: to the next card or fold when its top is on
    /// screen, since everything before it has then been seen; otherwise a third of a
    /// screen, so a long card is read through, not jumped over.
    fn wheel_overview(&mut self, forward: bool) {
        let chunk = (self.page / 3).max(1);
        let on_screen = |row: usize| (self.scroll..self.scroll + self.page).contains(&row);
        let before = self.scroll;
        match self.anchor_target(forward) {
            Some(target) if on_screen(target) => {
                self.jump_anchor(forward);
                // The page only follows the key's direction, never back over read text.
                self.scroll = if forward {
                    self.scroll.max(before)
                } else {
                    self.scroll.min(before)
                };
            }
            _ if forward => self.move_in_tab(chunk as isize),
            _ => self.move_in_tab(-(chunk as isize)),
        }
        self.skip_empty_rows(forward);
    }

    /// A chunk step can land between paragraphs; the cursor goes on to the next row with
    /// text, so it never rests on an empty line.
    fn skip_empty_rows(&mut self, forward: bool) {
        let Some(layout) = &self.overview else {
            return;
        };
        let has_text = |row: &crate::markdown::TextRow| {
            row.line
                .spans
                .iter()
                .any(|span| span.content.chars().any(|char| !" │─╰╯".contains(char)))
        };
        let find = |forward: bool| {
            if forward {
                (self.cursor..layout.rows.len()).find(|index| has_text(&layout.rows[*index]))
            } else {
                (0..=self.cursor)
                    .rev()
                    .find(|index| has_text(&layout.rows[*index]))
            }
        };
        if let Some(target) = find(forward) {
            self.move_overview(target as isize - self.cursor as isize);
        } else if let Some(target) = find(!forward) {
            // At an end of the page there is no text ahead. The cursor steps back to the
            // last text while the page stays put.
            self.cursor = target;
        }
    }

    /// Folds keep their IDs across filters, so what you opened stays open.
    fn set_comments(&mut self, comments: crate::overview::CommentView) {
        self.comments = comments;
        self.overview = None;
    }

    fn anchor_target(&self, forward: bool) -> Option<usize> {
        let layout = self.overview.as_ref()?;
        let mut anchors = layout
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.anchor)
            .map(|(index, _)| index);
        if forward {
            anchors.find(|index| *index > self.cursor)
        } else {
            anchors.rev().find(|index| *index < self.cursor)
        }
    }

    /// Moves to the next or previous file in the list that is not marked Viewed.
    fn jump_unviewed(&mut self, forward: bool) {
        let Some(files) = self.loaded_files() else {
            return;
        };
        let rows = self.file_rows();
        let current = self.file_state.selected().unwrap_or(0);
        let unviewed = |position: &usize| matches!(rows[*position], FileRow::File { index, .. } if files[index].viewed != ViewedState::Viewed);
        let target = if forward {
            (current + 1..rows.len()).find(unviewed)
        } else {
            (0..current).rev().find(unviewed)
        };
        if let Some(target) = target {
            self.file_state.select(Some(target));
            self.reset_diff_position();
        }
    }

    /// How far Space and b move: a screen on the Overview, 20 rows in a list.
    fn page_step(&self) -> isize {
        match self.tab {
            Tab::Overview => self.page.saturating_sub(2).max(1) as isize,
            _ => 20,
        }
    }

    fn move_in_tab(&mut self, delta: isize) {
        let last = self.list_len().saturating_sub(1);
        let state = match self.tab {
            Tab::Overview => return self.move_overview(delta),
            Tab::Commits => &mut self.commits,
            Tab::Checks => &mut self.checks,
            Tab::Files => {
                self.file_list_top = None;
                &mut self.file_state
            }
        };
        let next = state
            .selected()
            .unwrap_or(0)
            .saturating_add_signed(delta)
            .min(last);
        state.select(Some(next));
        self.reset_diff_position();
    }

    /// A new file or commit starts at its top left.
    fn reset_diff_position(&mut self) {
        self.diff_scroll = 0;
        self.diff_shift = 0;
    }

    /// `H` and `L` scroll an unwrapped diff sideways by a quarter of the pane. A wrapped
    /// diff has nothing past the edge, so the render keeps the shift at zero.
    fn shift_diff(&mut self, right: bool) {
        let step = (self.diff_width / 4).max(4);
        self.diff_shift = match right {
            true => self.diff_shift.saturating_add(step),
            false => self.diff_shift.saturating_sub(step),
        };
    }
}

pub enum Screen {
    Inbox,
    Detail(Box<DetailView>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PromptKind {
    #[default]
    OpenLink,
    /// D in select lines: the name to look up, with the line's names to pick from.
    Definition {
        names: Vec<String>,
    },
    Workspace,
    FindInDiff,
    /// `/` in the inbox: the rows narrow as you type.
    FilterInbox,
    UpdatedWithin,
    /// A custom editor command; `open` as in `Action::SetEditor`.
    Editor {
        open: Option<EditorTarget>,
    },
    /// Asks before deleting your pending review and its line comments.
    ConfirmDiscard {
        pr: PrRef,
        review_id: String,
        expected: Option<PendingReviewSnapshot>,
    },
    /// Asks before switching the PR to draft (`draft`) or ready for review.
    ConfirmDraft {
        pr: PrRef,
        pull_request_id: String,
        draft: bool,
        /// Auto-merge is on, and GitHub turns it off on a draft.
        auto_merge: bool,
    },
    /// Asks before deleting one comment of your pending review.
    ConfirmDeleteDraft {
        pr: PrRef,
        comment: String,
        place: String,
    },
    /// Asks before a merge write, which cannot be undone.
    ConfirmMerge {
        pr: PrRef,
        pull_request_id: String,
        head_oid: String,
        request: MergeRequest,
        base: String,
        bypass: bool,
    },
    /// Asks before cloning the PR's repo into this folder.
    ConfirmClone {
        pr: PrRef,
        dir: PathBuf,
    },
}

impl Action {
    /// For a write to GitHub: what the footer says while it runs, and once it succeeds.
    pub fn save_note(&self) -> Option<SaveNote> {
        let (doing, done) = match self {
            Action::SubmitReview { .. } => ("sending your review to GitHub...", "review sent"),
            Action::AddComment { .. } => (
                "adding the comment to your pending review...",
                "comment added to your pending review; R submits it",
            ),
            Action::SetLabels { .. } => ("saving labels to GitHub...", "labels saved"),
            Action::UpdateReviewers { .. } => ("saving reviewers to GitHub...", "reviewers saved"),
            Action::RerequestReview { .. } => (
                "re-requesting a review on GitHub...",
                "review requested again",
            ),
            Action::DismissReview { .. } => {
                ("dismissing the review on GitHub...", "review dismissed")
            }
            Action::Merge { request, .. } => match request {
                MergeRequest::Now(_) => ("merging on GitHub...", "merged"),
                MergeRequest::Auto(_) => (
                    "turning auto-merge on...",
                    "auto-merge on; GitHub merges it once the requirements pass",
                ),
                MergeRequest::ChangeAuto(_) => (
                    "changing the auto-merge method...",
                    "auto-merge method changed",
                ),
                MergeRequest::DisableAuto => ("turning auto-merge off...", "auto-merge off"),
            },
            Action::SetDraft { draft: true, .. } => {
                ("converting the PR to a draft...", "the PR is a draft")
            }
            Action::SetDraft { .. } => (
                "marking the PR ready for review...",
                "the PR is ready for review",
            ),
            Action::EditDraft { .. } => (
                "saving the pending comment...",
                "pending comment saved; R submits the review",
            ),
            Action::DeleteDraft { .. } => {
                ("deleting the pending comment...", "pending comment deleted")
            }
            Action::DiscardReview { .. } => (
                "discarding your pending review...",
                "pending review discarded",
            ),
            Action::ReplyToThread {
                pending_review: Some(_),
                ..
            } => (
                "adding the reply to your pending review...",
                "reply added to your pending review; R submits it",
            ),
            Action::ReplyToThread { .. } => ("posting the reply on GitHub...", "reply posted"),
            Action::ResolveThread { resolved: true, .. } => {
                ("resolving the thread...", "thread resolved")
            }
            Action::ResolveThread { .. } => ("reopening the thread...", "thread reopened"),
            _ => return None,
        };
        // A method change that fails halfway leaves auto-merge off, and a pending
        // comment that fails may be gone from GitHub already.
        let reload_on_error = matches!(
            self,
            Action::SubmitReview { .. }
                | Action::ReplyToThread { .. }
                | Action::SetLabels { .. }
                | Action::DiscardReview { .. }
                | Action::EditDraft { .. }
                | Action::DeleteDraft { .. }
                | Action::Merge {
                    request: MergeRequest::ChangeAuto(_),
                    ..
                }
        );
        let keeps_composer = matches!(
            self,
            Action::UpdateReviewers { .. }
                | Action::RerequestReview { .. }
                | Action::DismissReview { .. }
        );
        Some(SaveNote {
            doing,
            done,
            reload_on_error,
            keeps_composer,
        })
    }

    /// The PR a GitHub write belongs to.
    pub fn write_pr(&self) -> Option<&PrRef> {
        match self {
            Action::SubmitReview { pr, .. }
            | Action::AddComment { pr, .. }
            | Action::SetLabels { pr, .. }
            | Action::UpdateReviewers { pr, .. }
            | Action::RerequestReview { pr, .. }
            | Action::DismissReview { pr, .. }
            | Action::Merge { pr, .. }
            | Action::SetDraft { pr, .. }
            | Action::EditDraft { pr, .. }
            | Action::DeleteDraft { pr, .. }
            | Action::DiscardReview { pr, .. }
            | Action::ReplyToThread { pr, .. }
            | Action::ResolveThread { pr, .. } => Some(pr),
            _ => None,
        }
    }

    /// A write that came from the open text box or the reviewer menu over it.
    fn is_composer_write(&self) -> bool {
        matches!(
            self,
            Action::SubmitReview { .. }
                | Action::AddComment { .. }
                | Action::EditDraft { .. }
                | Action::ReplyToThread { .. }
                | Action::UpdateReviewers { .. }
                | Action::RerequestReview { .. }
                | Action::DismissReview { .. }
        )
    }
}

/// The footer's words for a write in progress and for its success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveNote {
    pub doing: &'static str,
    pub done: &'static str,
    /// A failure may still have changed GitHub, so the PR loads again to show it.
    pub reload_on_error: bool,
    /// The open box stays when the write succeeds, as reviewer writes from the R box.
    pub keeps_composer: bool,
}

/// A GitHub write in flight, so its completion updates only its own operation and box.
#[derive(Debug)]
struct PendingWrite {
    pr: PrRef,
    note: SaveNote,
    composer: bool,
    own_comments: u64,
}

/// A question that only y answers: what did not happen when it closes without one, and
/// what y does, for the warning on any other answer.
fn y_question(kind: &PromptKind) -> Option<(&'static str, &'static str)> {
    let words = match kind {
        PromptKind::ConfirmMerge { .. } => ("merge not sent", "merge"),
        PromptKind::ConfirmDiscard { .. } => ("review not discarded", "discard it"),
        PromptKind::ConfirmDraft { draft: true, .. } => {
            ("the PR stays ready for review", "convert it to a draft")
        }
        PromptKind::ConfirmDraft { .. } => ("the PR stays a draft", "mark it ready for review"),
        PromptKind::ConfirmDeleteDraft { .. } => ("comment not deleted", "delete it"),
        PromptKind::ConfirmClone { .. } => ("not cloned", "clone it"),
        _ => return None,
    };
    Some(words)
}

/// The label checklist: the repo's labels, ticked for the ones the PR will have.
#[derive(Debug)]
pub struct LabelMenu {
    pub pr: PrRef,
    pub pull_request_id: String,
    /// `None` while the repo's labels load.
    pub labels: Option<Result<Vec<RepoLabel>, String>>,
    /// The PR's labels when the menu opened.
    pub current: HashSet<String>,
    /// The labels the PR will have after enter.
    pub chosen: HashSet<String>,
    /// Typed text; only labels holding it show.
    pub filter: String,
    pub filter_cursor: LineCursor,
    /// The cursor, among the shown labels.
    pub selected: usize,
    /// Esc was pressed once over ticks not applied yet; a second esc drops them.
    pub cancel_asked: bool,
}

impl LabelMenu {
    /// The labels holding the filter, ignoring case.
    pub fn shown(&self) -> Vec<&RepoLabel> {
        let Some(Ok(labels)) = &self.labels else {
            return Vec::new();
        };
        let filter = self.filter.to_lowercase();
        let holds = |label: &&RepoLabel| label.name.to_lowercase().contains(&filter);
        labels.iter().filter(holds).collect()
    }

    fn toggle(&mut self) {
        let Some(name) = self
            .shown()
            .get(self.selected)
            .map(|label| label.name.clone())
        else {
            return;
        };
        if !self.chosen.remove(&name) {
            self.chosen.insert(name);
        }
    }

    /// The adds and removes, by label id; nothing when the ticks match the PR.
    /// Some tick differs from the PR's labels, so closing would drop a change.
    pub fn changed(&self) -> bool {
        self.chosen != self.current
    }

    fn change(self) -> Option<Action> {
        let Some(Ok(labels)) = &self.labels else {
            return None;
        };
        let ids = |names: Vec<&String>| -> Vec<String> {
            let id_of = |name: &&String| labels.iter().find(|label| &&label.name == name);
            names
                .iter()
                .filter_map(id_of)
                .map(|label| label.id.clone())
                .collect()
        };
        let add = ids(self.chosen.difference(&self.current).collect());
        let remove = ids(self.current.difference(&self.chosen).collect());
        if add.is_empty() && remove.is_empty() {
            return None;
        }
        Some(Action::SetLabels {
            pr: self.pr,
            pull_request_id: self.pull_request_id,
            add,
            remove,
        })
    }
}

/// One row of the reviewer menu: a reviewer on the PR, or an organization member or team
/// the PR does not request yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerRow {
    pub name: String,
    /// GitHub's review state in lower case, or "requested" for a pending request.
    pub state: String,
    pub code_owner: bool,
    pub team: Option<String>,
    pub kind: ReviewerKind,
    pub id: Option<String>,
    pub review_id: Option<String>,
    /// False for an organization candidate not on the PR yet.
    pub on_pr: bool,
}

impl ReviewerRow {
    fn from_reviewer(reviewer: &Reviewer) -> Self {
        Self {
            name: reviewer.name.clone(),
            state: reviewer.state.clone(),
            code_owner: reviewer.code_owner,
            team: reviewer.team.clone(),
            kind: reviewer.kind,
            id: reviewer.id.clone(),
            review_id: reviewer.review_id.clone(),
            on_pr: true,
        }
    }

    fn candidate(id: String, name: String, kind: ReviewerKind) -> Self {
        Self {
            name,
            state: String::new(),
            code_owner: false,
            team: None,
            kind,
            id: Some(id),
            review_id: None,
            on_pr: false,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.on_pr && self.state == "requested"
    }

    pub fn can_dismiss(&self) -> bool {
        self.on_pr && self.state != "requested" && self.state != "dismissed"
    }
}

/// The reviewer checklist over the review box: pending requests start ticked, and
/// organization members and teams start unticked. Ticking a submitted reviewer asks
/// them again.
#[derive(Debug)]
pub struct ReviewerMenu {
    pub pr: PrRef,
    pub pull_request_id: String,
    pub rows: Vec<ReviewerRow>,
    /// The pending requests when the menu opened.
    pub current: HashSet<usize>,
    /// The ticks Enter will apply.
    pub chosen: HashSet<usize>,
    /// Typed text; only reviewers holding it show.
    pub filter: String,
    pub filter_cursor: LineCursor,
    /// The cursor, among the shown reviewers.
    pub selected: usize,
    /// The organization directory is still loading.
    pub loading: bool,
    /// Why the organization directory failed to load.
    pub directory_error: Option<String>,
    /// GitHub returned only some of the pending review requests.
    pub incomplete: bool,
    /// Esc was pressed once over ticks not applied yet; a second esc drops them.
    pub cancel_asked: bool,
    /// The dismissal message, when ctrl+d was pressed.
    pub dismiss: Option<DismissInput>,
    /// Why the last key did nothing.
    pub note: Option<String>,
}

/// A dismissal message being typed in the reviewer menu.
#[derive(Debug)]
pub struct DismissInput {
    pub review_id: String,
    pub name: String,
    pub message: String,
    pub cursor: LineCursor,
    pub error: Option<String>,
}

impl ReviewerMenu {
    fn new(
        pr: PrRef,
        pull_request_id: String,
        reviewers: &[Reviewer],
        directory: Option<&Result<OrgDirectory, String>>,
        incomplete: bool,
    ) -> Self {
        let rows: Vec<ReviewerRow> = reviewers.iter().map(ReviewerRow::from_reviewer).collect();
        let current: HashSet<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.is_pending())
            .map(|(index, _)| index)
            .collect();
        let mut menu = Self {
            pr,
            pull_request_id,
            rows,
            chosen: current.clone(),
            current,
            filter: String::new(),
            filter_cursor: LineCursor::default(),
            selected: 0,
            loading: directory.is_none(),
            directory_error: None,
            incomplete,
            cancel_asked: false,
            dismiss: None,
            note: incomplete.then(|| {
                "GitHub returned only some pending review requests; press r before changing them"
                    .to_string()
            }),
        };
        if let Some(result) = directory {
            menu.set_directory(result);
        }
        menu
    }

    fn set_directory(&mut self, result: &Result<OrgDirectory, String>) {
        self.loading = false;
        match result {
            Ok(directory) => self.add_candidates(directory),
            Err(error) => self.directory_error = Some(error.clone()),
        }
    }

    fn add_candidates(&mut self, directory: &OrgDirectory) {
        for member in &directory.members {
            let taken = self
                .rows
                .iter()
                .any(|row| row.name.eq_ignore_ascii_case(&member.login));
            if !taken {
                self.rows.push(ReviewerRow::candidate(
                    member.id.clone(),
                    member.login.clone(),
                    ReviewerKind::User,
                ));
            }
        }
        for team in &directory.teams {
            let taken = self
                .rows
                .iter()
                .any(|row| row.name.eq_ignore_ascii_case(&team.name));
            if !taken {
                self.rows.push(ReviewerRow::candidate(
                    team.id.clone(),
                    team.name.clone(),
                    ReviewerKind::Team,
                ));
            }
        }
    }

    /// The reviewers holding the filter, ignoring case, with their row index.
    pub fn shown(&self) -> Vec<(usize, &ReviewerRow)> {
        let filter = self.filter.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.name.to_lowercase().contains(&filter))
            .collect()
    }

    fn selected_index(&self) -> Option<usize> {
        let filter = self.filter.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.name.to_lowercase().contains(&filter))
            .nth(self.selected)
            .map(|(index, _)| index)
    }

    fn no_selection(&self) -> String {
        match self.filter.is_empty() {
            true => "no reviewer to pick".to_string(),
            false => "no reviewer holds that text".to_string(),
        }
    }

    fn toggle(&mut self) {
        let Some(index) = self.selected_index() else {
            return;
        };
        let row = &self.rows[index];
        if row.on_pr && !row.is_pending() {
            self.note = Some("space ticks pending requests and candidates only".to_string());
            return;
        }
        if !self.chosen.remove(&index) {
            self.chosen.insert(index);
        }
    }

    /// Some tick differs from the request state GitHub has.
    pub fn changed(&self) -> bool {
        self.chosen != self.current
    }

    /// The pending set Enter sends, or none without a change. The pending set keeps the
    /// ticked pending requests and adds the ticked candidates.
    fn apply_action(&mut self) -> Result<Option<Action>, String> {
        if !self.changed() {
            return Ok(None);
        }
        if self.incomplete {
            return Err(
                "only some pending review requests loaded; press r before changing them"
                    .to_string(),
            );
        }
        let mut requested = ReviewerIds::default();
        let mut request_needed = false;
        for (index, row) in self.rows.iter().enumerate() {
            let ticked = self.chosen.contains(&index);
            if row.is_pending() {
                if !ticked {
                    request_needed = true;
                } else {
                    push_reviewer_ids(&mut requested, row)?;
                }
            } else if !row.on_pr && ticked {
                push_reviewer_ids(&mut requested, row)?;
                request_needed = true;
            }
        }
        if !request_needed {
            return Ok(None);
        }
        Ok(Some(Action::UpdateReviewers {
            pr: self.pr.clone(),
            pull_request_id: self.pull_request_id.clone(),
            requested,
        }))
    }

    fn open_rerequest(&mut self) -> Result<Action, String> {
        if self.changed() {
            return Err("enter applies the reviewer ticks first".to_string());
        }
        let index = self.selected_index().ok_or_else(|| self.no_selection())?;
        let row = &self.rows[index];
        if !row.on_pr || row.is_pending() {
            return Err("only a submitted reviewer can be re-requested".to_string());
        }
        let mut ids = ReviewerIds::default();
        push_reviewer_ids(&mut ids, row)?;
        Ok(Action::RerequestReview {
            pr: self.pr.clone(),
            pull_request_id: self.pull_request_id.clone(),
            ids,
        })
    }

    fn open_dismiss(&mut self) -> Result<(), String> {
        if self.changed() {
            return Err("enter applies the reviewer ticks first".to_string());
        }
        let index = self.selected_index().ok_or_else(|| self.no_selection())?;
        let row = &self.rows[index];
        if !row.can_dismiss() {
            let note = match (row.on_pr, row.state.as_str()) {
                (false, _) => "this reviewer has no review to dismiss",
                (true, "dismissed") => "this review is already dismissed",
                _ => "this reviewer has no submitted review to dismiss",
            };
            return Err(note.to_string());
        }
        let review_id = row
            .review_id
            .clone()
            .ok_or_else(|| "this reviewer has no submitted review to dismiss".to_string())?;
        self.dismiss = Some(DismissInput {
            review_id,
            name: row.name.clone(),
            message: String::new(),
            cursor: LineCursor::default(),
            error: None,
        });
        Ok(())
    }
}

fn push_reviewer_ids(ids: &mut ReviewerIds, row: &ReviewerRow) -> Result<(), String> {
    let id = row.id.as_deref().ok_or_else(|| {
        "GitHub did not give this reviewer an id; press r and try again".to_string()
    })?;
    ids.push(row.kind, id);
    Ok(())
}

/// The next renderer whose command is installed, or the next one when none is known to
/// be.
fn next_renderer(current: usize, count: usize, missing: &HashSet<usize>) -> usize {
    (1..=count)
        .map(|step| (current + step) % count)
        .find(|index| !missing.contains(index))
        .unwrap_or((current + 1) % count)
}

/// Why a review can only be a Comment: GitHub refuses your Approve and Request changes
/// on your own PR, and a verdict means nothing once the PR is merged or closed.
fn comment_only_reason(detail: &PrDetail) -> Option<&'static str> {
    match detail.lifecycle {
        Lifecycle::Merged { .. } => Some("the PR is merged, so only Comment applies"),
        Lifecycle::Closed { .. } => Some("the PR is closed, so only Comment applies"),
        _ if detail.viewer_is_author => Some("GitHub takes only Comment on your own PR"),
        _ => None,
    }
}

/// Counts a Viewed write for the file; the first one out keeps the state GitHub had.
fn note_viewed_write(
    sync: &mut HashMap<(PrRef, String), ViewedSync>,
    pr: &PrRef,
    path: &str,
    before: ViewedState,
) {
    let entry = sync
        .entry((pr.clone(), path.to_string()))
        .or_insert(ViewedSync {
            confirmed: before,
            pending: 0,
        });
    entry.pending += 1;
}

/// A row of the merge menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeItem {
    /// Merge now with this method.
    Method(MergeMethod),
    /// Merge now with this method, past the branch's requirements, for whoever GitHub
    /// lets bypass them.
    BypassMerge(MergeMethod),
    /// Turn auto-merge on with this method.
    EnableAuto(MergeMethod),
    /// Auto-merge is on with another method; this one replaces it.
    ChangeAuto(MergeMethod),
    DisableAuto,
    ReadyForReview,
    ConvertToDraft,
}

/// A panel of the merge menu; Tab goes to the next. Merge holds auto-merge too, as
/// GitHub's merge box does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePanel {
    Merge,
    Draft,
}

impl MergePanel {
    pub const ALL: [MergePanel; 2] = [MergePanel::Merge, MergePanel::Draft];

    pub fn title(self) -> &'static str {
        match self {
            MergePanel::Merge => "Merge",
            MergePanel::Draft => "Draft",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// What Enter on a row of the merge menu asks to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuChoice {
    /// The request, and whether it bypasses the requirements.
    Merge(MergeRequest, bool),
    /// Switch to draft (true) or ready for review (false).
    Draft(bool),
}

/// The merge menu: merging and auto-merge in one panel, the draft switch in another.
#[derive(Debug)]
pub struct MergeMenu {
    pub pr: PrRef,
    pub pull_request_id: String,
    pub head_oid: String,
    pub base: String,
    pub commit_count: u64,
    pub default_method: Option<MergeMethod>,
    /// The PR can merge now.
    pub ready: bool,
    pub can_auto_merge: bool,
    /// The method auto-merge uses, when it is on.
    pub auto_merge: Option<MergeMethod>,
    /// Each panel's rows, in `MergePanel::ALL` order, or why it has none.
    pub panels: [Result<Vec<MergeItem>, String>; 2],
    pub panel: MergePanel,
    /// The cursor, in the panel shown.
    pub selected: usize,
    /// Why Enter did nothing.
    pub note: Option<String>,
}

impl MergeMenu {
    /// The menu for the PR, or why no panel can do anything.
    pub fn new(pr: &PrRef, detail: &PrDetail) -> Result<MergeMenu, String> {
        let panels = [merge_panel(detail), draft_panel(detail)];
        if panels.iter().all(Result::is_err) {
            return Err(panels[0].clone().unwrap_err());
        }
        let panel = match detail.lifecycle {
            Lifecycle::Draft => MergePanel::Draft,
            _ => MergePanel::Merge,
        };
        let mut menu = MergeMenu {
            pr: pr.clone(),
            pull_request_id: detail.id.clone(),
            head_oid: detail.head_oid.clone(),
            base: detail.base.clone(),
            commit_count: detail.commit_count,
            default_method: detail.merge.default_method,
            ready: merges_now(detail),
            can_auto_merge: detail.merge.can_enable_auto_merge,
            auto_merge: detail.merge.auto_merge.as_ref().map(|auto| auto.method),
            panels,
            panel,
            selected: 0,
            note: None,
        };
        menu.show(panel);
        Ok(menu)
    }

    /// The rows of the panel shown; none when it says why it has none.
    pub fn items(&self) -> &[MergeItem] {
        self.panels[self.panel.index()]
            .as_deref()
            .unwrap_or_default()
    }

    /// Shows a panel, with the cursor on your usual method when the panel has it. The
    /// cursor starts on a bypass row only when the panel has nothing else, so a quick
    /// enter never merges past the requirements.
    fn show(&mut self, panel: MergePanel) {
        self.panel = panel;
        self.note = None;
        let usual = |item: &MergeItem| match (item, self.default_method) {
            (
                MergeItem::Method(method)
                | MergeItem::EnableAuto(method)
                | MergeItem::BypassMerge(method),
                Some(usual),
            ) => *method == usual,
            _ => false,
        };
        let bypass = |item: &MergeItem| matches!(item, MergeItem::BypassMerge(_));
        let items = self.items();
        let only_bypass = items.iter().all(bypass);
        let start = items
            .iter()
            .position(|item| usual(item) && (only_bypass || !bypass(item)));
        self.selected = start.unwrap_or(0);
    }

    /// Tab and shift+tab: the next or previous panel, round.
    fn step(&mut self, forward: bool) {
        let shift = if forward {
            1
        } else {
            MergePanel::ALL.len() - 1
        };
        let next = (self.panel.index() + shift) % MergePanel::ALL.len();
        self.show(MergePanel::ALL[next]);
    }

    /// What Enter on the selected row asks to send, if anything.
    fn request(&self) -> Result<MenuChoice, &'static str> {
        let Some(item) = self.items().get(self.selected) else {
            return Err("nothing to pick here; tab shows the other panels");
        };
        let merge = |request| Ok(MenuChoice::Merge(request, false));
        match *item {
            MergeItem::Method(method) => merge(MergeRequest::Now(method)),
            MergeItem::BypassMerge(method) => {
                Ok(MenuChoice::Merge(MergeRequest::Now(method), true))
            }
            MergeItem::EnableAuto(method) => merge(MergeRequest::Auto(method)),
            MergeItem::ChangeAuto(method) => merge(MergeRequest::ChangeAuto(method)),
            MergeItem::DisableAuto => merge(MergeRequest::DisableAuto),
            MergeItem::ReadyForReview => Ok(MenuChoice::Draft(false)),
            MergeItem::ConvertToDraft => Ok(MenuChoice::Draft(true)),
        }
    }
}

/// The question that confirms a choice of the merge menu.
fn choice_question(menu: &MergeMenu, choice: MenuChoice) -> PromptKind {
    match choice {
        MenuChoice::Merge(request, bypass) => PromptKind::ConfirmMerge {
            pr: menu.pr.clone(),
            pull_request_id: menu.pull_request_id.clone(),
            head_oid: menu.head_oid.clone(),
            request,
            base: menu.base.clone(),
            bypass,
        },
        MenuChoice::Draft(draft) => PromptKind::ConfirmDraft {
            pr: menu.pr.clone(),
            pull_request_id: menu.pull_request_id.clone(),
            draft,
            auto_merge: menu.auto_merge.is_some(),
        },
    }
}

/// Whether GitHub would merge the PR now, as its green merge button says.
fn merges_now(detail: &PrDetail) -> bool {
    matches!(
        detail.merge_state.as_str(),
        "CLEAN" | "HAS_HOOKS" | "UNSTABLE"
    )
}

/// Why nothing applies to a PR that is not open, or None for an open one.
fn finished(detail: &PrDetail) -> Option<String> {
    match detail.lifecycle {
        Lifecycle::Merged { .. } => Some("the PR is merged already".to_string()),
        Lifecycle::Closed { .. } => Some("the PR is closed".to_string()),
        _ => None,
    }
}

/// Merging and auto-merge, as GitHub's merge box offers them: the methods merge now,
/// or turn auto-merge on while GitHub blocks the merge, with Bypass requirements for an
/// admin; when auto-merge is on, the other methods switch it and Disable turns it off.
/// Or why none of it applies.
fn merge_panel(detail: &PrDetail) -> Result<Vec<MergeItem>, String> {
    let merge = &detail.merge;
    if let Some(why) = finished(detail) {
        return Err(why);
    }
    if detail.lifecycle == Lifecycle::Draft {
        return Err("the PR is a draft; the Draft tab marks it ready for review".to_string());
    }
    if let Some(auto) = &merge.auto_merge {
        return auto_merge_rows(detail, auto.method);
    }
    if !merge.can_write && !merge.can_bypass {
        return Err("you cannot merge in this repo".to_string());
    }
    // GitHub checks again after every push to either branch, and its merge button
    // waits until it knows.
    if matches!(detail.merge_state.as_str(), "UNKNOWN" | "") {
        return Err(
            "GitHub is still checking whether it can merge; r fetches it again".to_string(),
        );
    }
    if detail.merge_state == "DIRTY" {
        return Err("the branch has conflicts; resolve them before it can merge".to_string());
    }
    if merge.methods.is_empty() {
        return Err("GitHub reports no merge method for this repo".to_string());
    }
    let ready = merges_now(detail);
    let methods = merge.methods.iter().copied();
    // GitHub refuses auto-merge on a PR that can merge now: "Pull request is in clean status".
    let mut items: Vec<MergeItem> = match (ready, merge.can_enable_auto_merge) {
        (true, _) => methods.map(MergeItem::Method).collect(),
        (false, true) => methods.map(MergeItem::EnableAuto).collect(),
        (false, false) if merge.can_bypass => Vec::new(),
        (false, false) => {
            return Err("GitHub blocks the merge, and auto-merge is off for this repo".to_string());
        }
    };
    if !ready && merge.can_bypass {
        items.extend(merge.methods.iter().copied().map(MergeItem::BypassMerge));
    }
    Ok(items)
}

/// With auto-merge on: the other methods, which switch it, and Disable auto-merge.
/// An admin also gets the bypass rows, as GitHub's merge box offers them while
/// auto-merge waits.
fn auto_merge_rows(detail: &PrDetail, on: MergeMethod) -> Result<Vec<MergeItem>, String> {
    let merge = &detail.merge;
    let mut items: Vec<MergeItem> = Vec::new();
    if merge.can_disable_auto_merge {
        let others = merge.methods.iter().filter(|method| **method != on);
        items.extend(others.copied().map(MergeItem::ChangeAuto));
        items.push(MergeItem::DisableAuto);
    }
    if !merges_now(detail) && merge.can_bypass {
        items.extend(merge.methods.iter().copied().map(MergeItem::BypassMerge));
    }
    match items.is_empty() {
        true => Err("auto-merge is on; GitHub merges it once the requirements pass".to_string()),
        false => Ok(items),
    }
}

/// The draft switch, for whoever can edit the PR.
fn draft_panel(detail: &PrDetail) -> Result<Vec<MergeItem>, String> {
    if let Some(why) = finished(detail) {
        return Err(why);
    }
    if !detail.merge.can_update {
        return Err("you cannot edit this PR, so you cannot switch its draft state".to_string());
    }
    match detail.lifecycle {
        Lifecycle::Draft => Ok(vec![MergeItem::ReadyForReview]),
        _ => Ok(vec![MergeItem::ConvertToDraft]),
    }
}

/// Select lines' state: the file's numbered rows, the cursor, and a range's other end.
#[derive(Debug)]
pub struct LineMode {
    pub path: String,
    /// `None` while git runs.
    pub rows: Option<Result<Vec<DiffRow>, String>>,
    pub cursor: usize,
    /// V marked this row; the range runs from here to the cursor.
    pub anchor: Option<usize>,
    /// The first screen row drawn, counting wrapped code and thread rows.
    pub scroll: usize,
}

impl LineMode {
    /// The new file's line at the cursor. A removed line or a hunk header has none, so
    /// the next line that has one, else the one before.
    fn editor_line(&self) -> Option<u64> {
        let Some(Ok(rows)) = &self.rows else {
            return None;
        };
        let after = rows.get(self.cursor..)?.iter().find_map(|row| row.new);
        after.or_else(|| {
            rows.get(..self.cursor)?
                .iter()
                .rev()
                .find_map(|row| row.new)
        })
    }

    /// Moves the cursor by `delta` rows, within the diff.
    pub fn move_cursor(&mut self, delta: isize) {
        let last = match &self.rows {
            Some(Ok(rows)) => rows.len().saturating_sub(1),
            _ => 0,
        };
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    /// The rows the cursor and the range cover, first to last.
    pub fn marked(&self) -> (usize, usize) {
        let anchor = self.anchor.unwrap_or(self.cursor);
        (anchor.min(self.cursor), anchor.max(self.cursor))
    }

    /// Where a comment on the marked rows goes. GitHub takes a range on one side only.
    fn target(&self) -> Result<LineTarget, String> {
        let Some(Ok(rows)) = &self.rows else {
            return Err("the diff is still loading".to_string());
        };
        let (first, last) = self.marked();
        // A binary file's diff has no rows at all.
        let Some(selected) = rows.get(first..=last) else {
            return Err("this file has no lines to comment on".to_string());
        };
        let targets: Vec<(Side, u64)> = selected.iter().filter_map(DiffRow::target).collect();
        let (Some(&(side, start)), Some(&(end_side, end))) = (targets.first(), targets.last())
        else {
            return Err("a hunk header takes no comment; move to a line".to_string());
        };
        if targets.iter().any(|(row_side, _)| *row_side != side) || end_side != side {
            return Err(
                "a range must stay on one side: only removed lines, or only new and unchanged ones"
                    .to_string(),
            );
        }
        Ok(LineTarget {
            path: self.path.clone(),
            side,
            line: end,
            start_line: (start != end).then_some(start),
        })
    }
}

/// Where a line comment goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineTarget {
    pub path: String,
    pub side: Side,
    pub line: u64,
    /// The first line of a range; None for one line.
    pub start_line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeKind {
    /// `comment_only`: why only Comment applies, on your own PR or a finished one.
    Review {
        verdict: Verdict,
        comment_only: Option<&'static str>,
        drafts: usize,
    },
    LineComment(LineTarget),
    /// A reply to a review thread: its ID, and who started it and where, for the title.
    Reply {
        thread: String,
        author: String,
        place: String,
    },
    /// An edit to a comment in your pending review: its ID, and where it is, for the title.
    EditDraft {
        comment: String,
        place: String,
    },
    /// A request to a coding agent, with the context revu attaches.
    Handoff(crate::handoff::Context),
}

/// The text box for a review or a line comment, and what it sends.
#[derive(Debug)]
pub struct Composer {
    pub pr: PrRef,
    pub pull_request_id: String,
    /// The head commit the diff showed. A review revu creates is pinned to it, so it
    /// covers what you saw, not commits pushed since.
    pub head_oid: String,
    pub pending_review: Option<String>,
    pending_state: Option<PendingReviewSnapshot>,
    pub kind: ComposeKind,
    pub editor: Editor,
    pub error: Option<String>,
    /// ctrl+s was pressed; y sends.
    pub confirming: bool,
    /// The write ID this box is waiting on; keys wait for it.
    pub sending: Option<u64>,
    /// esc was pressed on text; a second esc throws it away.
    pub cancel_asked: bool,
    /// The diff's words, which Tab completes the word at the cursor to. Handoff only.
    pub words: Vec<String>,
    /// The logins of the repository owner's organization, which Tab completes an
    /// `@` mention to. Comment boxes only.
    pub members: Vec<String>,
    /// The organization directory is still loading.
    pub mention_loading: bool,
    /// Why organization mentions are unavailable.
    pub mention_error: Option<String>,
}

/// What Tab completes at the cursor: how many bytes of typed text it replaces, the
/// whole text that goes there, and its rest after the typed part, drawn dim.
struct Completion {
    typed_len: usize,
    word: String,
    rest: String,
}

impl Composer {
    pub fn new(pr: PrRef, detail: &PrDetail, activity: &PrActivity, kind: ComposeKind) -> Self {
        Composer {
            pr,
            pull_request_id: detail.id.clone(),
            head_oid: detail.head_oid.clone(),
            pending_review: activity.pending_review.clone(),
            pending_state: activity.pending_review_state.clone().or_else(|| {
                activity
                    .pending_review
                    .as_ref()
                    .map(|id| PendingReviewSnapshot {
                        id: id.clone(),
                        ..Default::default()
                    })
            }),
            kind,
            editor: Editor::default(),
            error: None,
            confirming: false,
            sending: None,
            cancel_asked: false,
            words: Vec::new(),
            members: Vec::new(),
            mention_loading: false,
            mention_error: None,
        }
    }

    /// The box for a request to an agent. It writes nothing to GitHub, so it needs
    /// no review state.
    pub fn handoff(pr: PrRef, detail: &PrDetail, context: crate::handoff::Context) -> Self {
        Composer {
            pr,
            pull_request_id: detail.id.clone(),
            head_oid: detail.head_oid.clone(),
            pending_review: None,
            pending_state: None,
            kind: ComposeKind::Handoff(context),
            editor: Editor::default(),
            error: None,
            confirming: false,
            sending: None,
            cancel_asked: false,
            words: Vec::new(),
            members: Vec::new(),
            mention_loading: false,
            mention_error: None,
        }
    }

    /// Takes the pending review state from a fresh activity load, keeping the typed text.
    fn refresh_pending(&mut self, activity: &PrActivity) {
        self.pending_review = activity.pending_review.clone();
        self.pending_state = activity.pending_review_state.clone().or_else(|| {
            activity
                .pending_review
                .as_ref()
                .map(|id| PendingReviewSnapshot {
                    id: id.clone(),
                    ..Default::default()
                })
        });
        if let ComposeKind::Review { drafts, .. } = &mut self.kind {
            *drafts = activity.drafts.len();
        }
    }

    /// Whether the cursor is at the end of an `@` mention prefix.
    pub fn at_mention(&self) -> bool {
        if self.editor.anchor.is_some() || matches!(self.kind, ComposeKind::Handoff(_)) {
            return false;
        }
        let (before, after) = self.editor.text.split_at(self.editor.cursor);
        mention_prefix(before, after).is_some()
    }

    /// The rest of what Tab completes at the cursor: a word from the diff's words in a
    /// handoff, or an organization login after `@` in a comment. None with a selection,
    /// inside a word or mention, or after a space in a handoff.
    pub fn suggestion(&self) -> Option<String> {
        self.completion().map(|completion| completion.rest)
    }

    fn completion(&self) -> Option<Completion> {
        if self.editor.anchor.is_some() {
            return None;
        }
        let (before, after) = self.editor.text.split_at(self.editor.cursor);
        match &self.kind {
            ComposeKind::Handoff(_) => {
                if after.starts_with(|next: char| !next.is_whitespace()) {
                    return None;
                }
                let typed = before.rsplit(char::is_whitespace).next().unwrap_or("");
                completion_from(&self.words, typed)
            }
            _ => completion_from(&self.members, mention_prefix(before, after)?),
        }
    }

    /// Tab: replaces the typed start with the whole word, spelled as in the diff or in
    /// the organization.
    fn accept_suggestion(&mut self) -> bool {
        let Some(completion) = self.completion() else {
            return false;
        };
        self.editor.anchor = Some(self.editor.cursor - completion.typed_len);
        self.editor.insert(&completion.word);
        true
    }

    /// Tab: Comment, Approve, Request changes, in turn, unless only Comment applies.
    fn next_verdict(&mut self) {
        if let ComposeKind::Review {
            verdict,
            comment_only: None,
            ..
        } = &mut self.kind
        {
            *verdict = match verdict {
                Verdict::Comment => Verdict::Approve,
                Verdict::Approve => Verdict::RequestChanges,
                Verdict::RequestChanges => Verdict::Comment,
            };
        }
    }

    /// What GitHub would refuse, caught before sending. `request_optional` is set
    /// when a configured target takes the context alone.
    fn check(&self, request_optional: bool) -> Result<(), String> {
        let empty = self.editor.text.trim().is_empty();
        match &self.kind {
            ComposeKind::Review {
                verdict: Verdict::RequestChanges,
                ..
            } if empty => Err("Request changes needs a comment saying what to change".to_string()),
            ComposeKind::Review {
                verdict: Verdict::Comment,
                drafts: 0,
                ..
            } if empty => Err("write a comment, or add line comments first".to_string()),
            ComposeKind::LineComment(_) if empty => Err("write the comment first".to_string()),
            ComposeKind::Reply { .. } if empty => Err("write the reply first".to_string()),
            ComposeKind::EditDraft { .. } if empty => {
                Err("a comment needs text; x in select lines deletes it".to_string())
            }
            ComposeKind::Handoff(_) if empty && !request_optional => {
                Err("write what you want the agent to do".to_string())
            }
            _ => Ok(()),
        }
    }

    /// The question ctrl+s asks before sending.
    pub fn confirm_text(&self) -> String {
        match &self.kind {
            ComposeKind::Review {
                verdict, drafts, ..
            } => {
                let drafts = match drafts {
                    0 => String::new(),
                    1 => " with 1 line comment".to_string(),
                    count => format!(" with {count} line comments"),
                };
                format!(
                    "send {}{drafts} to GitHub? y sends, any other key goes back",
                    verdict.label()
                )
            }
            ComposeKind::LineComment(_) => {
                "add this to your pending review on GitHub? y adds it, any other key goes back"
                    .to_string()
            }
            ComposeKind::Reply { .. } if self.pending_review.is_some() => {
                "add this reply to your pending review on GitHub? y adds it, any other key goes back"
                    .to_string()
            }
            ComposeKind::Reply { .. } => {
                "post this reply on GitHub? y posts it, any other key goes back".to_string()
            }
            ComposeKind::EditDraft { .. } => {
                "save the edit to your pending comment? y saves it, any other key goes back"
                    .to_string()
            }
            // ctrl+s opens the agent list, which is the confirm step.
            ComposeKind::Handoff(_) => String::new(),
        }
    }

    fn action(&self) -> Action {
        let body = self.editor.text.trim_end().to_string();
        let (pr, pull_request_id, pending_review) = (
            self.pr.clone(),
            self.pull_request_id.clone(),
            self.pending_review.clone(),
        );
        let head_oid = self.head_oid.clone();
        match &self.kind {
            ComposeKind::Review { verdict, .. } => Action::SubmitReview {
                pr,
                pull_request_id,
                head_oid,
                pending: self.pending_state.clone(),
                verdict: *verdict,
                body,
            },
            ComposeKind::LineComment(target) => Action::AddComment {
                pr,
                pull_request_id,
                head_oid,
                target: target.clone(),
                body,
            },
            ComposeKind::Reply { thread, .. } => Action::ReplyToThread {
                pr,
                pull_request_id,
                thread: thread.clone(),
                body,
                pending_review: pending_review.clone(),
            },
            ComposeKind::EditDraft { comment, .. } => Action::EditDraft {
                pr,
                comment: comment.clone(),
                body,
            },
            ComposeKind::Handoff(context) => Action::PickAgent {
                message: crate::handoff::message(context, &body),
                values: context.values.clone(),
            },
        }
    }
}

/// The agents a handoff can go to, running sessions first, and the message it sends.
#[derive(Debug)]
pub struct AgentMenu {
    pub targets: Vec<crate::handoff::Target>,
    pub selected: usize,
    pub message: String,
    pub values: crate::handoff::Values,
}

/// A row of the settings panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Theme,
    Workspace,
    UpdatedWithin,
    Editor,
}

pub const SETTINGS: [Setting; 4] = [
    Setting::Theme,
    Setting::Workspace,
    Setting::UpdatedWithin,
    Setting::Editor,
];

/// A row of the editor list in settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorChoice {
    /// No editor key: $VISUAL, then $EDITOR, then vi.
    Shell,
    Known {
        label: &'static str,
        program: &'static str,
    },
    /// A command the user types.
    Custom,
}

/// The editor list: the shell's editor, the known editors on PATH, then a custom command.
#[derive(Debug)]
pub struct EditorMenu {
    /// The shell's editor, which the first row names.
    pub shell: String,
    /// The file to open once the user picks, when o asked for the editor.
    pub open: Option<EditorTarget>,
    pub choices: Vec<EditorChoice>,
    /// The choice the config has now, marked in the list.
    pub current: usize,
    pub selected: usize,
}

impl EditorMenu {
    pub fn new(
        shell_program: &str,
        config: Option<&EditorConfig>,
        installed: impl Fn(&str) -> bool,
    ) -> Self {
        let known = crate::editor_command::KNOWN_EDITORS
            .iter()
            .filter(|(_, program)| *program != shell_program && installed(program))
            .map(|&(label, program)| EditorChoice::Known { label, program });
        let choices: Vec<EditorChoice> = std::iter::once(EditorChoice::Shell)
            .chain(known)
            .chain(std::iter::once(EditorChoice::Custom))
            .collect();
        let wanted = match config {
            None => EditorChoice::Shell,
            Some(config) => choices
                .iter()
                .copied()
                .find(|choice| match choice {
                    EditorChoice::Known { program, .. } => {
                        crate::editor_command::config_for(program) == *config
                    }
                    _ => false,
                })
                .unwrap_or(EditorChoice::Custom),
        };
        let current = choices
            .iter()
            .position(|choice| *choice == wanted)
            .unwrap_or(0);
        Self {
            shell: shell_program.to_string(),
            open: None,
            choices,
            current,
            selected: current,
        }
    }
}

impl Setting {
    pub fn label(self) -> &'static str {
        match self {
            Setting::Theme => "Theme",
            Setting::Workspace => "Workspace folders",
            Setting::UpdatedWithin => "Updated within",
            Setting::Editor => "Editor",
        }
    }
}

/// A one-line input box over the current screen.
#[derive(Debug, Default)]
pub struct Prompt {
    pub kind: PromptKind,
    pub text: String,
    pub error: Option<String>,
    /// Words that Tab completes the text to, the most likely first.
    pub words: Vec<String>,
    pub cursor: LineCursor,
}

impl Prompt {
    /// The rest of the first word that starts with the typed text, ignoring case. Only
    /// with the cursor at the end, where the completion would go.
    pub fn suggestion(&self) -> Option<String> {
        if self.text.contains(char::is_whitespace) || !self.cursor.at_end() {
            return None;
        }
        complete(&self.words, &self.text)
    }
}

/// The rest of the first word longer than `typed` that starts with it, ignoring case.
fn complete(words: &[String], typed: &str) -> Option<String> {
    matching_word(words, typed).map(|(_, rest)| rest.to_string())
}

/// The login typed after an `@` that ends at the cursor, or None outside a mention,
/// inside one, or after a word character as in an email address.
fn mention_prefix<'a>(before: &'a str, after: &str) -> Option<&'a str> {
    if after.starts_with(mention_char) {
        return None;
    }
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, character)| mention_char(*character))
        .last()
        .map_or(before.len(), |(index, _)| index);
    let mut before_at = before[..start].chars();
    if before_at.next_back()? != '@' {
        return None;
    }
    if before_at
        .next_back()
        .is_some_and(|character| character.is_alphanumeric() || character == '_')
    {
        return None;
    }
    Some(&before[start..])
}

/// A character a GitHub login can hold, after the `@`.
fn mention_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '-'
}

/// The completion of `typed` from `words`, as the whole word and its rest.
fn completion_from(words: &[String], typed: &str) -> Option<Completion> {
    let (word, rest) = matching_word(words, typed)?;
    Some(Completion {
        typed_len: typed.len(),
        word: word.to_string(),
        rest: rest.to_string(),
    })
}

/// The owner in `owner/name`.
fn repo_owner(repo: &str) -> &str {
    repo.split_once('/').map_or(repo, |(owner, _)| owner)
}

/// The first word longer than `typed` that starts with it, ignoring case, and the part
/// of it after the typed text. The split is found on the word itself, as lowercasing
/// can change how many characters a letter takes.
fn matching_word<'a>(words: &'a [String], typed: &str) -> Option<(&'a str, &'a str)> {
    if typed.is_empty() {
        return None;
    }
    let typed = typed.to_lowercase();
    words.iter().find_map(|word| {
        let split = word
            .char_indices()
            .map(|(index, _)| index)
            .skip(1)
            .find(|&index| word[..index].to_lowercase() == typed)?;
        Some((word.as_str(), &word[split..]))
    })
}

pub struct App {
    pub groups: Vec<Group>,
    /// Each repo's open PRs, by repo. A refresh of the inbox fetches them again.
    pub open_links: HashMap<String, LinksState>,
    /// The inbox fetch each repo's open PRs were last asked for. The last answer stays
    /// until the next one arrives, as a group keeps its rows.
    links_asked: HashMap<String, LinksAsked>,
    /// The fetch number of the last inbox fetch you asked for with r, or at start.
    manual_generation: u64,
    /// The running or waiting background fetch of the inbox.
    background: Option<Background>,
    /// Your last key, click or wheel tick.
    last_input: Option<std::time::Instant>,
    /// The stacks the user unfolded, by group title, repo and bottom PR. One stack
    /// can show in several groups, and each folds on its own. A stack starts folded.
    unfolded_stacks: HashSet<(String, String, u64)>,
    pub list_state: ListState,
    pub screen: Screen,
    pub prompt: Option<Prompt>,
    pub loading: bool,
    pub error: Option<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    /// The full key list shows over the screen; any key closes it.
    pub show_help: bool,
    /// The help's first visible line; j/k scroll it.
    pub help_scroll: u16,
    /// What a mouse click can hit on the inbox, from the last draw.
    pub inbox_clicks: Vec<ClickTarget>,
    /// GitHub's API budget after the latest call.
    pub rate_limit: Option<crate::model::RateLimit>,
    /// The theme menu is open, with this entry of `THEME_NAMES` selected.
    pub theme_menu: Option<usize>,
    /// The text box for a review or a line comment, while it is open.
    pub composer: Option<Composer>,
    /// The label checklist, while it is open.
    pub label_menu: Option<LabelMenu>,
    /// The reviewer menu over the review box, while it is open.
    pub reviewer_menu: Option<ReviewerMenu>,
    /// The merge menu, while it is open.
    pub merge_menu: Option<MergeMenu>,
    /// o's choice of GitHub or the editor, while it is open.
    pub open_menu: Option<OpenMenu>,
    /// An action a reply from a worker started, for the main loop to run.
    pub queued: Option<Action>,
    /// The number of the latest detail load, across every PR opened.
    next_load: u64,
    /// Request IDs for diff and repository jobs.
    next_request: u64,
    /// The clone lookup's answer, for the main loop to act on.
    pub clone_lookup: Option<(RepoJob, Result<crate::repo::CloneLookup, String>)>,
    /// Renderers whose command is not installed; m skips them.
    pub missing_renderers: HashSet<usize>,
    /// A configured target takes the context alone, so the request may be empty.
    pub handoff_request_optional: bool,
    /// The handoff asked for the clone before the diff did, so look for it now and
    /// do not offer to clone a missing one.
    pub handoff_clone_requested: bool,
    /// A warning for the diff footer, such as a renderer that is not installed.
    pub notice: Option<String>,
    /// The notice was drawn; the next key clears it.
    pub notice_seen: bool,
    /// gh is missing or logged out; the whole screen says how to fix it.
    pub gh_problem: Option<crate::github::GhProblem>,
    /// When gh was last found broken, so r shows that it checked again.
    pub gh_checked_at: Option<DateTime<Utc>>,
    /// Each group's error from the latest fetch.
    group_errors: Vec<Option<String>>,
    /// A write to GitHub is running; the footer says what it saves.
    pub saving: Option<SaveNote>,
    /// Viewed writes queued or in flight, including ones from other screens.
    pending_viewed: u32,
    /// Viewed state per PR and path, kept across navigation so late results settle
    /// the right view or cache.
    viewed_sync: HashMap<(PrRef, String), ViewedSync>,
    /// Writes in flight, by operation ID.
    writes: HashMap<u64, PendingWrite>,
    next_write: u64,
    last_saved_write: u64,
    /// The last write succeeded; the footer says so until the next key.
    pub saved: Option<String>,
    /// PRs whose writes succeeded, so they load again to show the change.
    pub reload_after_write: Vec<PrRef>,
    /// The settings panel's selected row, while it is open.
    pub settings_menu: Option<usize>,
    /// The config values the settings panel shows.
    pub workspace_dirs: Vec<String>,
    pub updated_within_days: Option<u32>,
    /// The theme in use, so the menu opens on it.
    pub theme_name: &'static str,
    /// One flag per group: true while its search is running.
    pub group_loading: Vec<bool>,
    inbox_generation: u64,
    /// Names of the configured diff renderers, in order; `m` cycles through them.
    pub renderer_names: Vec<String>,
    /// The renderer configurations the cached diffs were rendered with.
    renderers: Vec<crate::config::Renderer>,
    /// The editor o offers, for the menu to name it.
    pub editor_name: String,
    /// The config's editor key, for the settings panel.
    pub editor_config: Option<EditorConfig>,
    /// The editor list from settings, while it is open.
    pub editor_menu: Option<EditorMenu>,
    /// The agents a handoff can go to, while the list is open.
    pub agent_menu: Option<AgentMenu>,
    /// The agent lookup in flight, so a late or cancelled lookup cannot open a menu.
    agent_request: Option<u64>,
    /// The view toggles a newly opened PR starts with; they follow the open PR.
    pub prefs: ViewPrefs,
    /// The image gallery, while it is open.
    pub gallery: Option<crate::gallery::Gallery>,
    /// How this terminal draws images, found when the first image loads.
    pub picker: Option<ratatui_image::picker::Picker>,
    /// Each PR's head and comment count when you last left it.
    pub seen: crate::seen::Seen,
    /// PRs you wrote to, with the comments the write itself added: the next inbox row
    /// counts as seen only when it shows no other change.
    wrote: HashMap<PrRef, u64>,
    /// The inbox shows only PRs whose repo, number, author or title contains this, ignoring case.
    pub inbox_filter: String,
    /// The repos cloned in the workspace folders, `owner/name`; the filter completes them.
    clone_repos: Vec<String>,
    clone_repos_requested: bool,
    /// The inbox is wide enough for the preview pane, as of the last draw.
    pub preview_shown: bool,
    pub previews: Previews,
    /// Every PR's fetched detail, activity and files, shared by every view.
    pub cache: PrCache,
    /// The members and teams of each repository owner's organization, by owner login.
    /// Loaded once per organization for mention completion and the reviewer menu.
    org_directories: HashMap<String, Result<OrgDirectory, String>>,
    /// The organizations whose directory is being fetched.
    org_directories_requested: HashSet<String>,
}

/// How long the selection must rest on a row before the preview fetches it, so holding
/// j sends no request per row.
const PREVIEW_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

pub use crate::cache::Preview;

/// When the preview pane fetches: after the selection rests, once per PR at a time.
/// The fetched details live in `App::cache`.
#[derive(Default)]
pub struct Previews {
    /// The row the selection rests on, and since when.
    resting: Option<(PrRef, std::time::Instant)>,
    fetching: HashSet<PrRef>,
}

/// How long after your last input the inbox counts as in use. A background fetch
/// that lands sooner waits, so no row moves under you.
const IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// How many background fetches reuse a repo's open PRs while none of its inbox rows
/// moves. A PR outside the inbox can join a stack too, so they go stale in the end.
const LINKS_REUSE_TICKS: u64 = 3;

/// When a repo's open PRs were last asked for, and what its inbox rows were then.
struct LinksAsked {
    generation: u64,
    rows: u64,
}

/// A fetch of the inbox that no keypress asked for. Its groups wait here, and show
/// at once only when you are not using the inbox.
struct Background {
    generation: u64,
    groups: Vec<Option<Result<Group, String>>>,
    fetched_at: DateTime<Utc>,
    /// It landed while you used the inbox or read a PR, so it waits for r or for
    /// the next screen change.
    held: bool,
}

impl Background {
    fn complete(&self) -> bool {
        self.groups.iter().all(Option::is_some)
    }

    /// The fetched rows, from the groups that loaded.
    fn rows(&self) -> impl Iterator<Item = &PrSummary> {
        self.groups
            .iter()
            .flatten()
            .flat_map(|result| result.iter())
            .flat_map(|group| &group.prs)
    }
}

/// Which parts of the open PR came from the cache, so its first load skips them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Preloaded {
    pub detail: bool,
    pub activity: bool,
}

/// Ctrl+L everywhere; Cmd+L only where the terminal reports the Super modifier.
fn is_open_link_shortcut(key: &KeyEvent) -> bool {
    let modifier = key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
    modifier && matches!(key.code, KeyCode::Char('l' | 'L'))
}

impl App {
    pub fn new() -> Self {
        Self {
            groups: Vec::new(),
            list_state: ListState::default().with_selected(Some(0)),
            screen: Screen::Inbox,
            prompt: None,
            loading: false,
            error: None,
            fetched_at: None,
            show_help: false,
            help_scroll: 0,
            inbox_clicks: Vec::new(),
            rate_limit: None,
            theme_menu: None,
            composer: None,
            label_menu: None,
            reviewer_menu: None,
            merge_menu: None,
            open_menu: None,
            queued: None,
            next_load: 0,
            next_request: 0,
            clone_lookup: None,
            missing_renderers: HashSet::new(),
            handoff_request_optional: false,
            handoff_clone_requested: false,
            notice: None,
            notice_seen: false,
            gh_problem: None,
            gh_checked_at: None,
            group_errors: Vec::new(),
            saving: None,
            pending_viewed: 0,
            viewed_sync: HashMap::new(),
            writes: HashMap::new(),
            next_write: 0,
            last_saved_write: 0,
            saved: None,
            reload_after_write: Vec::new(),
            settings_menu: None,
            workspace_dirs: Vec::new(),
            updated_within_days: None,
            theme_name: crate::theme::THEME_NAMES[0],
            group_loading: Vec::new(),
            inbox_generation: 0,
            renderer_names: Vec::new(),
            renderers: Vec::new(),
            editor_name: crate::editor_command::editor_name(
                None,
                &crate::editor_command::shell_editor(),
            ),
            editor_config: None,
            editor_menu: None,
            agent_menu: None,
            agent_request: None,
            prefs: ViewPrefs::default(),
            gallery: None,
            picker: None,
            seen: crate::seen::Seen::default(),
            wrote: HashMap::new(),
            open_links: HashMap::new(),
            links_asked: HashMap::new(),
            manual_generation: 0,
            background: None,
            last_input: None,
            unfolded_stacks: HashSet::new(),
            inbox_filter: String::new(),
            clone_repos: Vec::new(),
            clone_repos_requested: false,
            preview_shown: false,
            previews: Previews::default(),
            cache: PrCache::default(),
            org_directories: HashMap::new(),
            org_directories_requested: HashSet::new(),
        }
    }

    /// The renderer to save. While the saved one is not installed, the view shows a
    /// stand-in, and the saved choice stays for when it is installed.
    fn kept_renderer(&self, shown: usize) -> Option<String> {
        let saved_is_missing = self.prefs.renderer.as_ref().is_some_and(|name| {
            let index = self.renderer_names.iter().position(|known| known == name);
            index.is_some_and(|index| self.missing_renderers.contains(&index))
        });
        match saved_is_missing {
            true => self.prefs.renderer.clone(),
            false => self.renderer_names.get(shown).cloned(),
        }
    }

    /// Takes the open PR's view toggles as the ones to keep. Returns true when they
    /// changed, so the caller saves them.
    pub fn sync_prefs(&mut self) -> bool {
        let Screen::Detail(view) = &self.screen else {
            return false;
        };
        let prefs = ViewPrefs {
            newest_first: view.comments.newest_first,
            no_bots: view.comments.no_bots,
            diff_wrap: view.diff_wrap,
            renderer: self.kept_renderer(view.renderer),
            tree_view: view.tree_view,
            hide_viewed: view.hide_viewed,
            file_list_hidden: view.file_list_hidden,
            editor_picked: self.prefs.editor_picked,
        };
        if prefs == self.prefs {
            return false;
        }
        self.prefs = prefs;
        true
    }

    fn open_view(&mut self) -> Option<&mut DetailView> {
        match &mut self.screen {
            Screen::Detail(view) => Some(view),
            Screen::Inbox => None,
        }
    }

    /// The open PR, when its Files tab shows and its file list was never requested.
    pub fn take_files_request(&mut self) -> Option<FilesJob> {
        let (pr, load, revision) = {
            let view = self.open_view()?;
            if view.tab != Tab::Files || view.files_requested {
                return None;
            }
            let revision = view.loaded()?.revision();
            view.files_requested = true;
            (view.pr.clone(), view.load, revision)
        };
        let commits = Commits {
            base: revision.base_oid.clone(),
            head: revision.head_oid.clone(),
        };
        let Some(files) = self.cache.files(&pr, &commits) else {
            return Some(FilesJob { pr, load, revision });
        };
        self.set_files(&pr, Ok(files));
        None
    }

    /// The open PR, when a diff pane needs a local clone that nobody has looked for yet.
    pub fn take_repo_request(&mut self) -> Option<RepoJob> {
        if self.prompt.is_some() {
            return None;
        }
        // A handoff needs the clone to offer the agents that run in it, and it may
        // never visit the tabs that ask for a diff.
        let wanted = self.handoff_clone_requested;
        let (pr, base_ref, base_oid, head_oid) = {
            let view = self.open_view()?;
            if view.repo != RepoState::Unknown {
                return None;
            }
            if !matches!(view.tab, Tab::Files | Tab::Commits) && !wanted {
                return None;
            }
            let detail = view.loaded()?;
            (
                view.pr.clone(),
                detail.base.clone(),
                detail.base_oid.clone(),
                detail.head_oid.clone(),
            )
        };
        self.next_request += 1;
        let request = self.next_request;
        if let Some(view) = self.open_view() {
            view.repo_request = Some(request);
            view.repo = RepoState::Busy("looking for a local clone".to_string());
        }
        Some(RepoJob {
            pr,
            request,
            base_ref,
            base_oid,
            head_oid,
        })
    }

    /// Asks once per load for the code files whose code did not change. An added, deleted or
    /// renamed file is left out: its whole text or its path is news.
    pub fn take_quiet_request(&mut self) -> Option<QuietJob> {
        let view = self.open_view()?;
        if view.tab != Tab::Files || view.quiet_requested {
            return None;
        }
        let paths: Vec<String> = view
            .loaded_files()?
            .iter()
            .filter(|file| file.change == "modified" && crate::syntax::is_code(&file.path))
            .map(|file| file.path.clone())
            .collect();
        let (dir, head, base) = view.head_in_clone().ok()?;
        view.quiet_requested = true;
        if paths.is_empty() {
            return None;
        }
        Some(QuietJob {
            pr: view.pr.clone(),
            dir,
            base,
            head,
            paths,
        })
    }

    pub fn set_quiet(&mut self, job: &QuietJob, quiet: HashMap<String, QuietChange>) {
        if let Some(view) = self.view_for(&job.pr)
            && view.matches_revision(&job.base, &job.head)
        {
            view.quiet = quiet;
        }
    }

    /// The diff the pane shows, when it is neither rendered nor being rendered.
    pub fn take_diff_request(&mut self) -> Option<DiffJob> {
        let key = {
            let view = self.open_view()?;
            let RepoState::Ready(_) = &view.repo else {
                return None;
            };
            if view
                .width_changed_at
                .is_some_and(|changed| changed.elapsed() < std::time::Duration::from_millis(80))
            {
                return None;
            }
            view.width_changed_at = None;
            let key = view.current_diff_key()?;
            if view.diffs.contains_key(&key) {
                return None;
            }
            key
        };
        self.next_request += 1;
        let request = self.next_request;
        let view = self.open_view()?;
        let RepoState::Ready(repo) = &view.repo else {
            return None;
        };
        let mut job = diff_job(&view.pr, repo, view.loaded()?, key.clone());
        job.request = request;
        view.trim_diff_cache(&key);
        view.diffs.insert(key.clone(), DiffOutput::Pending);
        view.diff_requests.insert(key, request);
        Some(job)
    }

    pub fn accepts_repo_job(&self, job: &RepoJob) -> bool {
        let Screen::Detail(view) = &self.screen else {
            return false;
        };
        view.pr == job.pr && view.repo_request == Some(job.request)
    }

    pub fn set_repo(&mut self, pr: &PrRef, result: Result<LocalRepo, String>) {
        if let Some(view) = self.view_for(pr) {
            view.repo = match result {
                Ok(repo) => RepoState::Ready(repo),
                Err(error) => RepoState::Failed(error),
            };
            view.repo_request = None;
        }
    }

    pub fn set_repo_result(&mut self, pr: &PrRef, request: u64, result: Result<LocalRepo, String>) {
        let accepted = self
            .view_for(pr)
            .is_some_and(|view| view.repo_request == Some(request));
        if accepted {
            self.set_repo(pr, result);
        }
    }

    /// Shows progress or a problem with the clone in the open PR's diff pane.
    pub fn set_repo_state(&mut self, state: RepoState) {
        if let Some(view) = self.open_view() {
            view.repo = state;
        }
    }

    /// Keeps the clone the lookup found, so a handoff can reach it before the fetch
    /// that fills `repo` completes. An open handoff box points at it too.
    pub fn set_clone_dir(&mut self, dir: Option<PathBuf>) {
        if let Some(view) = self.open_view() {
            view.clone_dir = dir.clone();
        }
        let Some(dir) = dir else {
            return;
        };
        let Some(composer) = self.composer.as_mut() else {
            return;
        };
        if let ComposeKind::Handoff(context) = &mut composer.kind {
            crate::handoff::retarget_clone(context, &dir);
        }
    }

    /// Converts the renderer's ANSI colors into styled text once, when it arrives.
    pub fn set_diff(&mut self, pr: &PrRef, key: DiffKey, result: Result<Text<'static>, String>) {
        if let Err(error) = &result
            && error.contains(crate::repo::NOT_INSTALLED)
        {
            self.missing_renderers.insert(key.renderer);
        }
        let Some(view) = self.view_for(pr) else {
            return;
        };
        view.trim_diff_cache(&key);
        view.find_match_cache = None;
        view.diffs.insert(key, DiffOutput::Done(result));
    }

    /// Applies a rendered diff only when its request is still the current one.
    pub fn set_diff_result(
        &mut self,
        pr: &PrRef,
        key: DiffKey,
        request: u64,
        result: Result<Text<'static>, String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.diff_requests.get(&key) == Some(&request));
        if !current {
            return;
        }
        if let Some(view) = self.view_for(pr) {
            view.diff_requests.remove(&key);
        }
        self.set_diff(pr, key, result);
    }

    /// Fills the search results that are still waiting for this query.
    /// Keeps the files that hold the find text, unless a newer find replaced it.
    pub fn set_find_files(
        &mut self,
        pr: &PrRef,
        query: &str,
        result: Result<Vec<(String, usize)>, String>,
    ) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        if view.find.as_deref() == Some(query) {
            view.find_files = Some(result);
        }
    }

    pub fn set_loaded_find_files(
        &mut self,
        pr: &PrRef,
        base: &str,
        head: &str,
        query: &str,
        result: Result<Vec<(String, usize)>, String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_revision(base, head));
        if current {
            self.set_find_files(pr, query, result);
        }
    }

    /// Opens a comment box, with the organization members already loaded for its
    /// mentions.
    fn set_composer(&mut self, mut composer: Composer) {
        if !matches!(composer.kind, ComposeKind::Handoff(_)) {
            let owner = repo_owner(&composer.pr.repo);
            match self.org_directories.get(owner) {
                Some(Ok(directory)) => composer.members = directory.logins(),
                Some(Err(error)) => composer.mention_error = Some(error.clone()),
                None => composer.mention_loading = true,
            }
        }
        self.composer = Some(composer);
    }

    /// The PR whose owner organization a comment box needs a directory for, once per
    /// organization.
    pub fn take_org_directory_request(&mut self) -> Option<PrRef> {
        let composer = self.composer.as_ref()?;
        if matches!(composer.kind, ComposeKind::Handoff(_)) {
            return None;
        }
        let owner = repo_owner(&composer.pr.repo).to_string();
        if self.org_directories.contains_key(&owner) {
            return None;
        }
        self.org_directories_requested
            .insert(owner)
            .then(|| composer.pr.clone())
    }

    /// Keeps an organization's directory for later comment boxes and the reviewer menu,
    /// and fills the open ones when they belong to that organization.
    pub fn set_org_directory(&mut self, pr: &PrRef, result: Result<OrgDirectory, String>) {
        let owner = repo_owner(&pr.repo).to_string();
        self.org_directories_requested.remove(&owner);
        if let Some(composer) = self.composer.as_mut()
            && repo_owner(&composer.pr.repo) == owner
            && !matches!(composer.kind, ComposeKind::Handoff(_))
        {
            composer.mention_loading = false;
            match &result {
                Ok(directory) => {
                    composer.members = directory.logins();
                    composer.mention_error = None;
                }
                Err(error) => composer.mention_error = Some(error.clone()),
            }
        }
        if let Some(menu) = self.reviewer_menu.as_mut()
            && repo_owner(&menu.pr.repo) == owner
            && menu.loading
        {
            menu.set_directory(&result);
        }
        self.org_directories.insert(owner, result);
    }

    pub fn set_loaded_find_words(
        &mut self,
        pr: &PrRef,
        base: &str,
        head: &str,
        words: Vec<String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_revision(base, head));
        if current {
            self.set_find_words(pr, words);
        }
    }

    /// Keeps the words, and hands them to the find prompt if it is open.
    pub fn set_find_words(&mut self, pr: &PrRef, words: Vec<String>) {
        if let Some(prompt) = &mut self.prompt
            && prompt.kind == PromptKind::FindInDiff
        {
            prompt.words = words.clone();
        }
        if let Some(composer) = &mut self.composer
            && composer.pr == *pr
            && matches!(composer.kind, ComposeKind::Handoff(_))
        {
            composer.words = words.clone();
        }
        if let Some(view) = self.view_for(pr) {
            view.find_words = Some(words);
        }
    }

    /// Runs a find that waited for a diff, now that messages may have brought it.
    pub fn settle_find(&mut self) {
        if let Some(view) = self.open_view() {
            view.settle_find();
        }
    }

    pub fn set_loaded_find_repo(
        &mut self,
        pr: &PrRef,
        base: &str,
        head: &str,
        query: &str,
        result: Result<Vec<GrepHit>, String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_revision(base, head));
        if current {
            self.set_find_repo(pr, query, result);
        }
    }

    /// The repo's matches for a find, unless a newer find replaced it. Matches in the
    /// changed files are dropped: n already reaches them in the diff.
    pub fn set_find_repo(&mut self, pr: &PrRef, query: &str, result: Result<Vec<GrepHit>, String>) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        if view.find.as_deref() != Some(query) {
            return;
        }
        let changed: HashSet<String> = view
            .loaded_files()
            .map(|files| files.iter().map(|file| file.path.clone()).collect())
            .unwrap_or_default();
        view.find_repo_capped = matches!(&result, Ok(hits) if hits.len() == MAX_GREP_HITS);
        let result = result.map(|hits| {
            hits.into_iter()
                .filter(|hit| !changed.contains(&hit.path))
                .collect()
        });
        view.find_repo = Some(result);
    }

    /// Fills the file views that are still waiting for this path.
    pub fn set_file(&mut self, pr: &PrRef, path: &str, lines: Result<Text<'static>, String>) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        let width = usize::from(view.body_width);
        for overlay in &mut view.overlays {
            match overlay {
                Overlay::File {
                    path: shown,
                    lines: slot @ None,
                    scroll,
                    line,
                } if shown == path => {
                    if let (Ok(text), Some(line)) = (&lines, line) {
                        *scroll = context_scroll(text, line.saturating_sub(1), width);
                    }
                    *slot = Some(lines);
                    return;
                }
                _ => {}
            }
        }
    }

    pub fn set_loaded_file(
        &mut self,
        pr: &PrRef,
        commit: &str,
        path: &str,
        lines: Result<Text<'static>, String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_head(commit));
        if current {
            self.set_file(pr, path, lines);
        } else if let Some(view) = self.view_for(pr) {
            for overlay in &mut view.overlays {
                if let Overlay::File {
                    path: shown,
                    lines: slot @ None,
                    ..
                } = overlay
                    && shown == path
                {
                    *slot = Some(Err(
                        "the PR changed while the file loaded; press esc and o again".to_string(),
                    ));
                    break;
                }
            }
        }
    }

    pub fn ask(&mut self, kind: PromptKind, text: &str) {
        self.prompt = Some(Prompt {
            kind,
            text: text.to_string(),
            error: None,
            words: Vec::new(),
            cursor: LineCursor::default(),
        });
    }

    pub fn set_prompt_error(&mut self, kind: PromptKind, text: &str, error: String) {
        self.prompt = Some(Prompt {
            kind,
            text: text.to_string(),
            error: Some(error),
            words: Vec::new(),
            cursor: LineCursor::default(),
        });
    }

    pub fn rows(&self) -> Vec<Row> {
        let index = self.stack_index();
        let mut rows = Vec::new();
        for (group_index, group) in self.groups.iter().enumerate() {
            rows.push(Row::Header(group_index));
            if !group.collapsed {
                rows.extend(self.group_rows(group_index, &index));
            }
        }
        rows
    }

    /// A group's rows. Two or more PRs of one stack fold into a stack row at the place
    /// of the newest one, and unfold in stack order, bottom first.
    fn group_rows(&self, group_index: usize, index: &StackIndex) -> Vec<Row> {
        let group = &self.groups[group_index];
        let shown: Vec<usize> = self.shown_prs(group).collect();
        let place = |pr_index: usize| {
            let pr = &group.prs[pr_index];
            index.place(&pr.repo, pr.number)
        };
        let mut members: HashMap<usize, Vec<usize>> = HashMap::new();
        for &pr_index in &shown {
            if let Some(found) = place(pr_index) {
                members.entry(found.stack).or_default().push(pr_index);
            }
        }
        let mut rows = Vec::new();
        let mut placed = HashSet::new();
        for &pr_index in &shown {
            let stack = place(pr_index)
                .map(|found| found.stack)
                .filter(|stack| members[stack].len() > 1);
            let Some(stack) = stack else {
                rows.push(Row::Pr(group_index, pr_index));
                continue;
            };
            if !placed.insert(stack) {
                continue;
            }
            rows.push(Row::Stack(group_index, pr_index));
            if self.stack_unfolded_in(group_index, &index.stacks[stack]) {
                let mut stacked = members[&stack].clone();
                stacked.sort_by_key(|member| place(*member).map(|found| found.position));
                rows.extend(
                    stacked
                        .into_iter()
                        .map(|member| Row::Pr(group_index, member)),
                );
            }
        }
        rows
    }

    /// The group shows every PR of the stack, so its rails can draw the true shape.
    /// With one missing, a rail would run from a PR into one that does not sit on it.
    pub fn stack_whole_in(&self, group_index: usize, found: &RepoStack) -> bool {
        let group = &self.groups[group_index];
        let shown: HashSet<u64> = self
            .shown_prs(group)
            .map(|pr_index| &group.prs[pr_index])
            .filter(|pr| pr.repo == found.repo)
            .map(|pr| pr.number)
            .collect();
        found
            .stack
            .members
            .iter()
            .all(|member| shown.contains(&member.number))
    }

    /// Whether the stack shows unfolded in this group. A filter unfolds every stack, so
    /// a match never hides inside a folded one.
    pub fn stack_unfolded_in(&self, group_index: usize, found: &RepoStack) -> bool {
        !self.filter().is_empty()
            || self
                .unfolded_stacks
                .contains(&self.fold_key(group_index, found))
    }

    /// The stack's identity in a group across refreshes, for its fold state.
    fn fold_key(&self, group_index: usize, found: &RepoStack) -> (String, String, u64) {
        let (repo, bottom) = found.key();
        (self.groups[group_index].title.clone(), repo, bottom)
    }

    /// The stacks of every repo the inbox or the open PR shows. A repo whose open PRs
    /// have arrived links from all of them; any other links from the rows loaded so far.
    pub fn stack_index(&self) -> StackIndex {
        let mut loaded: HashMap<&str, Vec<Link>> = HashMap::new();
        let mut numbers = HashSet::new();
        for pr in self.groups.iter().flat_map(|group| &group.prs) {
            if numbers.insert((pr.repo.as_str(), pr.number)) {
                loaded
                    .entry(&pr.repo)
                    .or_default()
                    .push(Link::from_summary(pr));
            }
        }
        let mut index = StackIndex::default();
        let mut repos: Vec<&str> = loaded.keys().copied().collect();
        repos.extend(self.open_links.keys().map(String::as_str));
        repos.sort_unstable();
        repos.dedup();
        for repo in repos {
            match self.open_links.get(repo) {
                Some(LinksState::Loaded { links, complete }) => {
                    index.add_repo(repo, links, *complete)
                }
                _ => index.add_repo(repo, loaded.get(repo).map_or(&[], Vec::as_slice), false),
            }
        }
        index
    }

    /// The repos whose open PRs to fetch now: one with an inbox row based on a branch
    /// other than the default, and the open PR's repo. Each goes once per refresh.
    pub fn take_links_requests(&mut self) -> Vec<String> {
        let mut repos: Vec<String> = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .filter(|pr| !pr.cross_repo && !pr.default_branch.is_empty())
            .filter(|pr| pr.base != pr.default_branch)
            .map(|pr| pr.repo.clone())
            .collect();
        if let Some(view) = self.open_view() {
            repos.push(view.pr.repo.clone());
        }
        repos.sort_unstable();
        repos.dedup();
        let generation = self.inbox_generation;
        let current: Vec<(String, u64)> = repos
            .into_iter()
            .map(|repo| {
                let rows = self.repo_rows(&repo);
                (repo, rows)
            })
            .collect();
        // Within one fetch the digest moves as each group lands. The repo's open PRs do
        // not depend on which group brought its rows, so the digest only catches up.
        for (repo, rows) in &current {
            if let Some(last) = self.links_asked.get_mut(repo)
                && last.generation == generation
            {
                last.rows = *rows;
            }
        }
        let asked: Vec<(String, u64)> = current
            .into_iter()
            .filter(|(repo, rows)| match self.links_asked.get(repo) {
                None => true,
                Some(last) if last.generation == generation => false,
                Some(last) => {
                    last.generation < self.manual_generation
                        || last.rows != *rows
                        || generation - last.generation >= LINKS_REUSE_TICKS
                }
            })
            .collect();
        for (repo, rows) in &asked {
            let last = LinksAsked {
                generation,
                rows: *rows,
            };
            self.links_asked.insert(repo.clone(), last);
        }
        asked.into_iter().map(|(repo, _)| repo).collect()
    }

    /// A digest of the branches of a repo's inbox rows. It changes when a row of the
    /// repo comes, goes or moves to another base.
    fn repo_rows(&self, repo: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut branches: Vec<(u64, &str, &str)> = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .filter(|row| row.repo == repo)
            .map(|row| (row.number, row.base.as_str(), row.head.as_str()))
            .collect();
        branches.sort_unstable();
        branches.dedup();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        branches.hash(&mut hasher);
        hasher.finish()
    }

    /// Gives the open PR the stack it sits in, and draws its Overview again when the
    /// stack changed.
    fn sync_view_stack(&mut self) {
        let index = self.stack_index();
        let Screen::Detail(view) = &mut self.screen else {
            return;
        };
        let stack = index
            .place(&view.pr.repo, view.pr.number)
            .map(|place| index.stacks[place.stack].clone());
        if stack != view.stack {
            view.stack = stack;
            view.overview = None;
        }
    }

    /// Opens a PR of the open PR's stack, with its inbox row when the inbox has it.
    fn open_stack_member(&mut self, number: u64) -> Action {
        let repo = match &self.screen {
            Screen::Detail(view) => view.pr.repo.clone(),
            _ => String::new(),
        };
        let pr = PrRef { repo, number };
        let summary = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .find(|row| row.reference() == pr)
            .cloned();
        self.open_pr(pr, summary)
    }

    #[cfg(test)]
    pub fn set_open_links(&mut self, repo: String, result: Result<Vec<Link>, String>) {
        self.set_open_links_result(
            repo,
            result.map(|links| crate::stack::OpenLinks {
                links,
                complete: true,
            }),
        );
    }

    pub fn set_open_links_result(
        &mut self,
        repo: String,
        result: Result<crate::stack::OpenLinks, String>,
    ) {
        let selected = self.selected_pr().map(PrSummary::reference);
        match result {
            Ok(links) => {
                self.open_links.insert(
                    repo,
                    LinksState::Loaded {
                        links: links.links,
                        complete: links.complete,
                    },
                );
            }
            Err(error) => {
                self.error = Some(format!("linking the stacks of {repo}: {error}"));
                // An earlier answer still links better than the inbox rows alone.
                self.open_links.entry(repo).or_insert(LinksState::Failed);
            }
        }
        self.reselect(selected);
        self.sync_view_stack();
    }

    /// Folds or unfolds the stack on the selected row, or the one the selected PR sits
    /// in, and selects the stack's row. False when the row is in no stack row.
    fn toggle_selected_stack(&mut self) -> bool {
        let (group_index, pr_index) = match self.selected_row() {
            Some(Row::Stack(group, pr) | Row::Pr(group, pr)) => (group, pr),
            _ => return false,
        };
        let index = self.stack_index();
        let pr = &self.groups[group_index].prs[pr_index];
        let Some(place) = index.place(&pr.repo, pr.number) else {
            return false;
        };
        let rows = self.rows();
        let stack_row = rows.iter().position(|row| match row {
            Row::Stack(group, anchor) if *group == group_index => {
                let anchor = &self.groups[*group].prs[*anchor];
                index
                    .place(&anchor.repo, anchor.number)
                    .map(|found| found.stack)
                    == Some(place.stack)
            }
            _ => false,
        });
        let Some(stack_row) = stack_row else {
            return false;
        };
        let Row::Stack(_, anchor) = rows[stack_row] else {
            return false;
        };
        let key = self.fold_key(group_index, &index.stacks[place.stack]);
        if !self.unfolded_stacks.remove(&key) {
            self.unfolded_stacks.insert(key);
        }
        let anchor_row = self
            .rows()
            .iter()
            .position(|row| *row == Row::Stack(group_index, anchor));
        self.list_state.select(anchor_row);
        true
    }

    /// The PR the preview pane should fetch now: the selected row, once the selection
    /// has rested on it for `PREVIEW_DELAY`.
    pub fn take_preview_request(&mut self, now: std::time::Instant) -> Option<PrRef> {
        if !self.preview_shown || !matches!(self.screen, Screen::Inbox) {
            return None;
        }
        let row = self.selected_pr()?;
        let reference = row.reference();
        if self.previews.fetching.contains(&reference) || !self.cache.needs_detail(row) {
            // A later return to a row that needs a fetch starts its wait over.
            self.previews.resting = None;
            return None;
        }
        let previews = &mut self.previews;
        match &previews.resting {
            Some((resting, since)) if *resting == reference => {
                if now.duration_since(*since) < PREVIEW_DELAY {
                    return None;
                }
            }
            _ => {
                previews.resting = Some((reference, now));
                return None;
            }
        }
        previews.resting = None;
        previews.fetching.insert(reference.clone());
        Some(reference)
    }

    pub fn set_preview(&mut self, pr: PrRef, result: Preview) {
        self.previews.fetching.remove(&pr);
        if let Ok(detail) = &result {
            self.adopt_summary(&detail.summary);
        }
        self.cache.put_detail(pr, result);
    }

    /// A fetch brought a newer summary of a PR than its inbox rows hold, so the rows
    /// take it. The rows keep their places.
    fn adopt_summary(&mut self, fresh: &PrSummary) {
        let selected = self.selected_pr().map(PrSummary::reference);
        let rows = self
            .groups
            .iter_mut()
            .flat_map(|group| group.prs.iter_mut());
        for row in rows.filter(|row| row.reference() == fresh.reference()) {
            if fresh.updated_at >= row.updated_at {
                *row = fresh.clone();
            }
        }
        // A new base can fold the row into a stack, or out of one.
        self.reselect(selected);
    }

    /// The selected PR's preview, while the selection is on a PR.
    pub fn selected_preview(&self) -> Option<(&PrSummary, Option<&Preview>)> {
        let row = self.selected_pr()?;
        Some((row, self.cache.detail(&row.reference())))
    }

    /// The filter in use: the prompt's text while you type it, else the kept one.
    pub fn filter(&self) -> &str {
        match &self.prompt {
            Some(prompt) if prompt.kind == PromptKind::FilterInbox => prompt.text.trim(),
            _ => &self.inbox_filter,
        }
    }

    /// Asks once for the repos in the workspace folders, which Ctrl+L completes: at
    /// start, or at the first Ctrl+L when no folder was set then.
    pub fn clone_repos_request(&mut self) -> Option<Action> {
        if self.clone_repos_requested || self.workspace_dirs.is_empty() {
            return None;
        }
        self.clone_repos_requested = true;
        Some(Action::CloneRepos)
    }

    /// Keeps the clones' repos, and hands them to the Ctrl+L box if it is open.
    pub fn set_clone_repos(&mut self, repos: Vec<String>) {
        self.clone_repos = repos;
        let words = self.pr_words(&self.clone_repos);
        if let Some(prompt) = &mut self.prompt
            && prompt.kind == PromptKind::OpenLink
        {
            prompt.words = words;
        }
    }

    /// The inbox's repos, then the other repos given, `owner/name`, each once.
    fn repos_with(&self, others: &[String]) -> Vec<String> {
        let listed = self.groups.iter().flat_map(|group| &group.prs);
        let mut repos: Vec<String> = Vec::new();
        for repo in listed.map(|pr| &pr.repo).chain(others) {
            if !repos.iter().any(|known| known.eq_ignore_ascii_case(repo)) {
                repos.push(repo.clone());
            }
        }
        repos
    }

    /// What Tab completes: repo names, the inbox's first, then the inbox's
    /// `repo#number`s. Each comes without its owner first, as you type a repo by its name.
    fn pr_words(&self, others: &[String]) -> Vec<String> {
        let name = |repo: &str| {
            repo.split_once('/')
                .map_or(repo, |(_, name)| name)
                .to_string()
        };
        let repos = self.repos_with(others);
        let names = repos.iter().flat_map(|repo| [name(repo), repo.clone()]);
        let prs = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .flat_map(|pr| {
                let short = format!("{}#{}", name(&pr.repo), pr.number);
                [short, format!("{}#{}", pr.repo, pr.number)]
            });
        names.chain(prs).collect()
    }

    /// The PR a link, `owner/repo#123`, or `name#123` names. A bare name needs exactly
    /// one repo of that name in the inbox or the clones.
    fn pr_of_text(&self, text: &str) -> Result<PrRef, String> {
        if let Some(pr) = parse_pr_ref(text) {
            return Ok(pr);
        }
        let unknown = || "not a pull request link, owner/repo#number or repo#number".to_string();
        let (name, number) = text.trim().split_once('#').ok_or_else(unknown)?;
        let repos = self.repos_with(&self.clone_repos);
        let owners: Vec<&String> = repos
            .iter()
            .filter(|repo| {
                repo.split_once('/')
                    .is_some_and(|(_, repo_name)| repo_name.eq_ignore_ascii_case(name))
            })
            .collect();
        match owners.as_slice() {
            [repo] => parse_pr_ref(&format!("{repo}#{number}")).ok_or_else(unknown),
            [] => Err(format!(
                "no repo named {name} in the inbox or your clones; type owner/{name}#number"
            )),
            many => Err(format!(
                "more than one repo is named {name}: {}. type owner/{name}#number",
                many.iter()
                    .map(|repo| repo.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// The indexes of the group's PRs that pass the filter.
    pub fn shown_prs<'a>(&'a self, group: &'a Group) -> impl Iterator<Item = usize> + 'a {
        let filter = self.filter().to_lowercase();
        group.prs.iter().enumerate().filter_map(move |(index, pr)| {
            let text = format!("{}#{} {} {}", pr.repo, pr.number, pr.author, pr.title);
            text.to_lowercase().contains(&filter).then_some(index)
        })
    }

    pub fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.list_state.selected()?).copied()
    }

    fn selected_pr(&self) -> Option<&PrSummary> {
        match self.selected_row()? {
            Row::Pr(group_index, pr_index) => self.groups[group_index].prs.get(pr_index),
            Row::Header(_) | Row::Stack(..) => None,
        }
    }

    /// Starts a new fetch of every group. A group keeps its old rows until its new
    /// ones arrive. Returns the fetch's number, which `set_group` checks.
    pub fn start_inbox(&mut self, configs: &[GroupConfig]) -> u64 {
        let groups = configs.iter().map(|config| {
            let old = self.groups.iter().find(|group| group.title == config.title);
            old.cloned().unwrap_or_else(|| Group {
                title: config.title.clone(),
                total: 0,
                prs: Vec::new(),
                collapsed: config.collapsed,
            })
        });
        self.groups = groups.collect();
        self.group_loading = vec![true; configs.len()];
        self.group_errors = vec![None; configs.len()];
        self.loading = !configs.is_empty();
        self.error = None;
        self.clamp_selection();
        self.inbox_generation += 1;
        self.manual_generation = self.inbox_generation;
        self.background = None;
        self.inbox_generation
    }

    /// Starts a fetch of every group that leaves the screen as it is: the rows, the
    /// errors and the loading marks. Returns the fetch's number, which `set_group`
    /// checks.
    pub fn start_background(&mut self) -> u64 {
        self.inbox_generation += 1;
        self.background = Some(Background {
            generation: self.inbox_generation,
            groups: vec![None; self.groups.len()],
            fetched_at: Utc::now(),
            held: false,
        });
        self.inbox_generation
    }

    /// A background fetch still waits on a group. One that finished and waits for
    /// you does not count: a newer fetch replaces it.
    pub fn background_running(&self) -> bool {
        self.background
            .as_ref()
            .is_some_and(|background| !background.complete())
    }

    pub fn note_input(&mut self, now: std::time::Instant) {
        self.last_input = Some(now);
    }

    /// You are reading or typing: a PR is open, a box or menu is open, a filter is
    /// set, or your last input was moments ago.
    fn in_use(&self, now: std::time::Instant) -> bool {
        let recent = self
            .last_input
            .is_some_and(|last| now.duration_since(last) < IDLE_AFTER);
        let overlay = self.prompt.is_some()
            || self.composer.is_some()
            || self.show_help
            || self.theme_menu.is_some()
            || self.settings_menu.is_some()
            || self.label_menu.is_some()
            || self.merge_menu.is_some()
            || self.open_menu.is_some()
            || self.editor_menu.is_some()
            || self.agent_menu.is_some();
        recent || overlay || !self.filter().is_empty() || matches!(self.screen, Screen::Detail(_))
    }

    /// A finished background fetch shows when you are not using the inbox; else it
    /// waits for r or the next screen change.
    pub fn settle_background(&mut self, now: std::time::Instant) {
        let in_use = self.in_use(now);
        let Some(background) = self.background.as_mut() else {
            return;
        };
        if !background.complete() || background.held {
            return;
        }
        if in_use {
            background.held = true;
        } else {
            self.show_background();
        }
    }

    /// Puts a finished background fetch on screen. A failed group keeps its rows; the
    /// next fetch tries it again.
    fn show_background(&mut self) {
        let Some(background) = self.background.take_if(|background| background.complete()) else {
            return;
        };
        let selected = self.selected_pr().map(PrSummary::reference);
        for (index, result) in background.groups.into_iter().enumerate() {
            match result {
                Some(Ok(group)) if index < self.groups.len() => self.fill_group(index, group),
                Some(Err(error)) => {
                    let title = self.groups.get(index).map_or("", |group| &group.title);
                    // A message you are reading stays.
                    self.error.get_or_insert(format!("{title}: {error}"));
                }
                _ => {}
            }
        }
        self.fetched_at = Some(background.fetched_at);
        self.reselect(selected);
    }

    /// How many PRs a held background fetch changes: new, gone or moved rows.
    pub fn staged_changes(&self) -> Option<usize> {
        let background = self
            .background
            .as_ref()
            .filter(|background| background.held)?;
        let shown: HashMap<PrRef, &PrSummary> = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .map(|row| (row.reference(), row))
            .collect();
        let fetched: HashMap<PrRef, &PrSummary> = background
            .rows()
            .map(|row| (row.reference(), row))
            .collect();
        let moved = fetched
            .iter()
            .filter(|(reference, row)| {
                shown.get(*reference).is_none_or(|before| {
                    before.updated_at != row.updated_at
                        || before.head_oid != row.head_oid
                        || before.checks != row.checks
                        || before.merge_state != row.merge_state
                })
            })
            .count();
        let gone = shown
            .keys()
            .filter(|reference| !fetched.contains_key(*reference))
            .count();
        Some(moved + gone)
    }

    /// The open PR learns from a background fetch that GitHub has a newer one.
    fn flag_open_pr(&mut self) {
        let fresh = match (&self.background, &self.screen) {
            (Some(background), Screen::Detail(view)) => background
                .rows()
                .find(|row| row.reference() == view.pr)
                .cloned(),
            _ => None,
        };
        let Some(fresh) = fresh else {
            return;
        };
        let Screen::Detail(view) = &mut self.screen else {
            return;
        };
        let Some(shown) = view.newest_summary() else {
            return;
        };
        let outdated = if fresh.head_oid != shown.head_oid {
            Some("new commits on GitHub, r reloads")
        } else if fresh.comments > shown.comments {
            Some("new comments on GitHub, r reloads")
        } else if fresh.updated_at > shown.updated_at || fresh.checks != shown.checks {
            Some("this PR changed on GitHub, r reloads")
        } else {
            None
        };
        if outdated.is_some() {
            view.outdated = outdated;
        }
    }

    /// The errors, without repeats, when every group failed and none has rows from
    /// before; an inbox of empty groups would read as nothing to review.
    pub fn inbox_failure(&self) -> Option<Vec<String>> {
        let all_failed = !self.loading
            && !self.group_errors.is_empty()
            && self.group_errors.iter().all(Option::is_some)
            && self.groups.iter().all(|group| group.prs.is_empty());
        if !all_failed {
            return None;
        }
        let mut errors: Vec<String> = Vec::new();
        for error in self.group_errors.iter().flatten() {
            if !errors.contains(error) {
                errors.push(error.clone());
            }
        }
        Some(errors)
    }

    /// Fills one group. A result from an older fetch is dropped. The selection stays
    /// on the same PR when rows above it change.
    pub fn set_group(
        &mut self,
        generation: u64,
        index: usize,
        result: Result<Group, String>,
        fetched_at: DateTime<Utc>,
    ) {
        if let Some(background) = self
            .background
            .as_mut()
            .filter(|background| background.generation == generation)
        {
            if let Some(slot) = background.groups.get_mut(index) {
                *slot = Some(result);
            }
            background.fetched_at = fetched_at;
            if background.complete() {
                self.flag_open_pr();
            }
            return;
        }
        if generation != self.inbox_generation || index >= self.groups.len() {
            return;
        }
        let selected = self.selected_pr().map(PrSummary::reference);
        self.group_loading[index] = false;
        match result {
            Ok(group) => self.fill_group(index, group),
            Err(error) => {
                self.error = Some(format!("{}: {error}", self.groups[index].title));
                self.group_errors[index] = Some(error);
            }
        }
        if !self.group_loading.contains(&true) {
            self.loading = false;
            self.fetched_at = Some(fetched_at);
        }
        self.reselect(selected);
    }

    /// Reconciles a row with your own write. Only the expected own comment delta is
    /// marked seen; a push or extra comment from someone else stays new.
    fn apply_own_write(&mut self, row: &PrSummary) {
        let Some(delta) = self.wrote.get(&row.reference()).copied() else {
            return;
        };
        let pr = row.reference();
        let Some(base) = self.seen.mark(&row.repo, row.number).cloned() else {
            self.wrote.remove(&pr);
            self.seen.record(row);
            return;
        };
        let expected = base.comments.saturating_add(delta);
        if row.head_oid == base.head && row.comments == expected {
            self.seen.record_mark(row, &base.head, expected);
            self.wrote.remove(&pr);
        } else if row.head_oid == base.head && row.comments < expected {
            // A stale row before the write landed: keep the expectation for the next fetch.
        } else {
            // A head move or extra comments: someone else changed the PR too.
            self.wrote.remove(&pr);
        }
    }

    /// A fetched group takes the place of the shown one, keeping the fold you chose.
    /// A shown row newer than the fetched one stays: a fetch that waited while you
    /// read can be older than the detail your own comment brought.
    fn fill_group(&mut self, index: usize, mut group: Group) {
        group.collapsed = self.groups[index].collapsed;
        let shown: HashMap<PrRef, &PrSummary> = self
            .groups
            .iter()
            .flat_map(|group| &group.prs)
            .map(|row| (row.reference(), row))
            .collect();
        for row in &mut group.prs {
            if let Some(newer) = shown
                .get(&row.reference())
                .filter(|shown| shown.updated_at > row.updated_at)
            {
                *row = (*newer).clone();
            }
        }
        for row in &group.prs {
            self.apply_own_write(row);
        }
        self.groups[index] = group;
    }

    fn reselect(&mut self, pr: Option<PrRef>) {
        let rows = self.rows();
        let is_pr = |row: &Row, pr: &PrRef| match row {
            Row::Pr(group, index) => self.groups[*group].prs[*index].reference() == *pr,
            Row::Header(_) | Row::Stack(..) => false,
        };
        // A PR that a stack now folds keeps the selection on its stack's row.
        let stack_of = |pr: &PrRef| {
            let index = self.stack_index();
            let stack = index.place(&pr.repo, pr.number)?.stack;
            rows.iter().position(|row| match row {
                Row::Stack(group, anchor) => {
                    let anchor = &self.groups[*group].prs[*anchor];
                    index
                        .place(&anchor.repo, anchor.number)
                        .map(|found| found.stack)
                        == Some(stack)
                }
                _ => false,
            })
        };
        let position = pr.and_then(|pr| {
            rows.iter()
                .position(|row| is_pr(row, &pr))
                .or_else(|| stack_of(&pr))
        });
        if let Some(position) = position {
            self.list_state.select(Some(position));
        }
        self.clamp_selection();
    }

    pub fn set_inbox_error(&mut self, message: String) {
        self.loading = false;
        self.error = Some(message);
    }

    /// The open PR's view, unless the user has already left that PR.
    /// Drops everything drawn in the old theme's colors: the diffs, the Overview and an
    /// open file view. The next draw builds them again in the new colors.
    pub fn forget_colors(&mut self) {
        if let Screen::Detail(view) = &mut self.screen {
            view.diffs.clear();
            view.diff_requests.clear();
            view.overview = None;
            view.overlays
                .retain(|overlay| !matches!(overlay, Overlay::File { .. }));
        }
    }

    /// Drops rendered diffs when the renderer configuration changed, even if the names
    /// stayed the same, so an old command's result cannot be shown as the new one.
    pub fn set_renderers(&mut self, renderers: Vec<crate::config::Renderer>) {
        if self.renderers == renderers {
            return;
        }
        self.renderers = renderers;
        if let Screen::Detail(view) = &mut self.screen {
            view.diffs.clear();
            view.diff_requests.clear();
        }
    }

    fn view_for(&mut self, pr: &PrRef) -> Option<&mut DetailView> {
        match &mut self.screen {
            Screen::Detail(view) if view.pr == *pr => Some(view),
            _ => None,
        }
    }

    /// Starts a load of the open PR's detail and activity, and returns its number.
    pub fn start_load(&mut self, pr: &PrRef) -> Option<u64> {
        self.next_load += 1;
        let load = self.next_load;
        let view = self.view_for(pr)?;
        view.load = load;
        view.load_started = Utc::now();
        Some(load)
    }

    /// Whether a result belongs to the latest load of the open PR.
    fn is_latest_load(&mut self, pr: &PrRef, load: u64) -> bool {
        self.view_for(pr).is_some_and(|view| view.load == load)
    }

    pub fn set_loaded_detail(&mut self, pr: &PrRef, load: u64, result: Result<PrDetail, String>) {
        if self.is_latest_load(pr, load) {
            self.set_detail(pr, result);
        }
    }

    fn revision_mismatch(&mut self, pr: &PrRef, message: &'static str) {
        let retry = match self.view_for(pr) {
            Some(view) => {
                view.revision_retries = view.revision_retries.saturating_add(1);
                view.outdated = Some(message);
                view.revision_retries == 1
            }
            None => false,
        };
        if retry {
            self.request_reload(pr);
        }
    }

    pub fn set_loaded_activity(
        &mut self,
        pr: &PrRef,
        load: u64,
        result: Result<PrActivity, String>,
    ) {
        if !self.is_latest_load(pr, load) {
            return;
        }
        if let Ok(activity) = &result {
            let detail_revision = self
                .view_for(pr)
                .and_then(|view| view.detail.as_ref())
                .and_then(|result| result.as_ref().ok())
                .map(PrDetail::revision);
            if let Some(revision) = detail_revision.as_ref()
                && revision != &activity.revision
            {
                if let Some(view) = self.view_for(pr) {
                    view.activity = None;
                }
                self.revision_mismatch(
                    pr,
                    "GitHub changed while loading the PR; press r to reload",
                );
                return;
            }
            if detail_revision.is_some() {
                let stamp = self.view_for(pr).and_then(|view| {
                    let detail = view.detail.as_ref()?.as_ref().ok()?;
                    Some(Stamp {
                        started: view.load_started,
                        head_oid: activity.revision.head_oid.clone(),
                        checks: detail.summary.checks.clone(),
                    })
                });
                if let Some(stamp) = stamp {
                    if let Some(view) = self.view_for(pr) {
                        view.activity_stamp = Some(stamp.clone());
                        view.revision_retries = 0;
                    }
                    self.cache.put_activity(pr.clone(), stamp, activity.clone());
                }
            }
        }
        self.set_activity(pr, result);
    }

    pub fn set_loaded_hunks(&mut self, pr: &PrRef, load: u64, hunks: PrHunks) {
        if !self.is_latest_load(pr, load) {
            return;
        }
        let matches = self
            .view_for(pr)
            .and_then(|view| view.detail.as_ref())
            .and_then(|result| result.as_ref().ok())
            .is_some_and(|detail| detail.revision() == hunks.revision);
        if !matches {
            self.revision_mismatch(pr, "GitHub changed while loading the PR; press r to reload");
            return;
        }
        self.set_hunks(pr, hunks.hunks);
        // The kept activity takes the code too, with the stamp of its own fetch.
        let kept = self.view_for(pr).and_then(|view| {
            let stamp = view.activity_stamp.clone()?;
            let activity = view.activity.as_ref()?.as_ref().ok()?.clone();
            Some((stamp, activity))
        });
        if let Some((stamp, activity)) = kept {
            self.cache.put_activity(pr.clone(), stamp, activity);
        }
    }

    pub fn set_detail(&mut self, pr: &PrRef, result: Result<PrDetail, String>) {
        let (prefs, renderer_names) = (self.prefs.clone(), self.renderer_names.clone());
        let Some(view) = self.view_for(pr) else {
            return;
        };
        let commits = |detail: &PrDetail| (detail.base_oid.clone(), detail.head_oid.clone());
        let before = match &view.detail {
            Some(Ok(detail)) => Some(commits(detail)),
            _ => None,
        };
        let after = result.as_ref().ok().map(commits);
        let new_revision = result.as_ref().ok().map(PrDetail::revision);
        // New commits make the files, the clone's refs and every drawn diff stale, as
        // r would; only an activity of the same revision is kept.
        let commits_changed = before.is_some() && after.is_some() && before != after;
        if commits_changed {
            let activity = view
                .activity
                .take()
                .filter(|result| match (result, &new_revision) {
                    (Ok(activity), Some(revision)) => &activity.revision == revision,
                    _ => false,
                });
            let (load, started, stamp) = (view.load, view.load_started, view.activity_stamp.take());
            Self::reload(view, &prefs, &renderer_names);
            view.activity = activity;
            view.load = load;
            view.load_started = started;
            view.activity_stamp = stamp;
        }
        if commits_changed {
            self.viewed_sync.retain(|(pr_key, _), _| pr_key != pr);
        }
        if let Ok(detail) = &result {
            let detail = detail.clone();
            self.adopt_summary(&detail.summary);
            self.cache.put_detail(pr.clone(), Ok(Box::new(detail)));
        }
        let Some(view) = self.view_for(pr) else {
            return;
        };
        view.detail = Some(result);
        view.overview = None;
        self.sync_view_stack();

        let mismatch = match self.view_for(pr) {
            Some(view) => match (&view.detail, &view.activity) {
                (Some(Ok(detail)), Some(Ok(activity))) => detail.revision() != activity.revision,
                _ => false,
            },
            None => false,
        };
        if mismatch {
            if let Some(view) = self.view_for(pr) {
                view.activity = None;
            }
            self.revision_mismatch(pr, "GitHub changed while loading the PR; press r to reload");
            return;
        }
        let matched = self.view_for(pr).and_then(|view| {
            let detail = view.detail.as_ref()?.as_ref().ok()?;
            let activity = view.activity.as_ref()?.as_ref().ok()?;
            let stamp = Stamp {
                started: view.load_started,
                head_oid: activity.revision.head_oid.clone(),
                checks: detail.summary.checks.clone(),
            };
            Some((stamp, activity.clone()))
        });
        if let Some((stamp, activity)) = matched {
            if let Some(view) = self.view_for(pr) {
                view.activity_stamp = Some(stamp.clone());
                view.revision_retries = 0;
            }
            self.cache.put_activity(pr.clone(), stamp, activity);
        }
    }

    pub fn set_activity(&mut self, pr: &PrRef, result: Result<PrActivity, String>) {
        if let Ok(activity) = &result
            && let Some(composer) = self.composer.as_mut()
            && composer.pr == *pr
            && composer.sending.is_none()
            && !composer.confirming
        {
            composer.refresh_pending(activity);
        }
        if let Some(view) = self.view_for(pr) {
            view.activity = Some(result);
            view.overview = None;
        }
    }

    /// The code under each thread, which arrives after the comments.
    pub fn set_hunks(&mut self, pr: &PrRef, hunks: HashMap<String, Vec<HunkLine>>) {
        if let Some(view) = self.view_for(pr)
            && let Some(Ok(activity)) = &mut view.activity
        {
            activity.set_code(&hunks);
            view.overview = None;
        }
    }

    pub fn set_files_progress(&mut self, pr: &PrRef, load: u64, loaded: usize, total: usize) {
        if let Some(view) = self.view_for(pr)
            && view.load == load
        {
            view.files_progress = Some((loaded, total));
        }
    }

    pub fn set_files(&mut self, pr: &PrRef, result: Result<Vec<ChangedFile>, String>) {
        if let Some(view) = self.view_for(pr) {
            view.files = Some(result);
            // The tree starts on a folder row; the cursor goes to the first file.
            view.select_file_row(None);
        }
    }

    /// Applies a file list only when it belongs to the current view load and revision.
    pub fn set_loaded_files(
        &mut self,
        pr: &PrRef,
        load: u64,
        revision: Revision,
        result: Result<Vec<ChangedFile>, String>,
    ) {
        let state = self.view_for(pr).map(|view| {
            let current = view.load == load;
            let matches = view
                .detail
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .is_some_and(|detail| detail.revision() == revision);
            (current, matches)
        });
        match state {
            Some((true, true)) => {
                if result.is_ok()
                    && let Some(view) = self.view_for(pr)
                {
                    view.revision_retries = 0;
                }
                self.set_files(pr, result);
            }
            Some((true, false)) => self.revision_mismatch(
                pr,
                "GitHub changed while loading the files; press r to reload",
            ),
            _ => {}
        }
    }

    fn settle_viewed(
        &mut self,
        pr: &PrRef,
        head_oid: &str,
        paths: &[String],
        viewed: bool,
        saved: bool,
    ) {
        let mut restore = Vec::new();
        for path in paths {
            let key = (pr.clone(), path.clone());
            let Some(sync) = self.viewed_sync.get_mut(&key) else {
                continue;
            };
            sync.pending = sync.pending.saturating_sub(1);
            if saved {
                sync.confirmed = match viewed {
                    true => ViewedState::Viewed,
                    false => ViewedState::Unviewed,
                };
            }
            if sync.pending > 0 {
                continue;
            }
            if !saved {
                restore.push((path.clone(), sync.confirmed));
            }
            self.viewed_sync.remove(&key);
        }
        let Some(view) = self.view_for(pr) else {
            return;
        };
        if !view.matches_head(head_oid) {
            return;
        }
        let Some(Ok(files)) = view.files.as_mut() else {
            return;
        };
        for (path, state) in restore {
            if let Some(file) = files.iter_mut().find(|file| file.path == path) {
                file.viewed = state;
            }
        }
    }

    /// A failed sync puts the checkbox back, so the screen never claims a state GitHub lacks.
    pub fn set_viewed_result(
        &mut self,
        pr: &PrRef,
        head_oid: &str,
        paths: &[String],
        viewed: bool,
        result: Result<(), String>,
    ) {
        self.pending_viewed = self.pending_viewed.saturating_sub(1);
        if result.is_err() {
            self.cache.forget_files(pr);
        }
        self.settle_viewed(pr, head_oid, paths, viewed, result.is_ok());
        let Err(error) = result else {
            return;
        };
        let what = match paths {
            [path] => path.clone(),
            _ => format!("{} files", paths.len()),
        };
        self.error = Some(format!("Viewed not saved for {what}: {error}"));
    }

    /// A mouse wheel tick at `column`: positive scrolls down. It moves what the pointer is
    /// over, so the wheel over a diff scrolls the diff, not the list beside it.
    pub fn handle_scroll(&mut self, column: u16, delta: isize) {
        if self.prompt.is_some() || self.show_help {
            return;
        }
        let Screen::Detail(view) = &mut self.screen else {
            self.move_selection(delta);
            return;
        };
        let diff_pane = matches!(view.tab, Tab::Files | Tab::Commits);
        if !view.overlays.is_empty() {
            let key = if delta > 0 {
                KeyCode::Down
            } else {
                KeyCode::Up
            };
            for _ in 0..3 {
                self.error = view.overlay_key(key).err();
            }
        } else if let Some(mode) = view.line_mode.as_mut().filter(|_| column >= view.diff_left) {
            // The mode keeps its rows on the cursor, so the wheel moves the cursor.
            mode.move_cursor(delta * 3);
        } else if diff_pane && column >= view.diff_left {
            view.wheel_diff(delta > 0);
        } else if view.tab == Tab::Overview {
            view.wheel_overview(delta > 0);
        } else if view.tab == Tab::Files {
            view.wheel_file_list(delta);
        } else {
            view.move_in_tab(delta);
        }
    }

    /// A left click at a screen cell. It does what the keys would do on that item: open a
    /// pull request, switch a tab, select a row, or open or close a fold.
    pub fn handle_click(&mut self, column: u16, row: u16) -> Option<Action> {
        if self.prompt.is_some() || self.agent_menu.is_some() {
            return None;
        }
        if self.show_help {
            self.show_help = false;
            return None;
        }
        let hit = |targets: &[ClickTarget]| {
            let position = ratatui::layout::Position::new(column, row);
            targets
                .iter()
                .rev()
                .find(|target| target.area.contains(position))
                .copied()
        };
        let Screen::Detail(view) = &mut self.screen else {
            let target = hit(&self.inbox_clicks)?;
            let Click::Row(index) = target.click else {
                return None;
            };
            self.list_state.select(Some(index));
            return self.open_selected();
        };
        let target = hit(&view.clicks)?;
        let result = view.click(target, row);
        if let Some(number) = view.open_request.take() {
            return Some(self.open_stack_member(number));
        }
        let on_image = view.tab == Tab::Overview
            && matches!(target.click, Click::Page { .. })
            && view
                .overview
                .as_ref()
                .and_then(|layout| layout.rows.get(view.cursor))
                .is_some_and(|row| row.image.is_some());
        if on_image {
            return self.open_gallery();
        }
        self.report(result)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        self.saved = None;
        if self.notice_seen {
            self.notice = None;
        }
        if self.gh_problem.is_some() {
            return match key.code {
                KeyCode::Char('q') => Some(Action::Quit),
                KeyCode::Char('r') => {
                    self.gh_problem = None;
                    Some(Action::Refresh)
                }
                _ => None,
            };
        }
        // The agent list opens over the handoff box, so it takes keys first.
        if self.agent_menu.is_some() {
            return self.agent_menu_key(key.code);
        }
        // The reviewer menu opens over the review box, so it takes keys first.
        if self.reviewer_menu.is_some() {
            return self.reviewer_menu_key(key);
        }
        if self.composer.is_some() {
            return self.composer_key(key);
        }
        if self.gallery.is_some() {
            return self.gallery_key(key.code);
        }
        if self.label_menu.is_some() {
            return self.label_menu_key(key);
        }
        if self.merge_menu.is_some() {
            self.merge_menu_key(key.code);
            return None;
        }
        if self.open_menu.is_some() {
            return self.open_menu_key(key.code);
        }
        if self.prompt.is_some() {
            return self.prompt_key(key);
        }
        if self.show_help {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.help_scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::Char(' ') | KeyCode::PageDown => self.help_scroll += 10,
                KeyCode::Char('b') | KeyCode::PageUp => {
                    self.help_scroll = self.help_scroll.saturating_sub(10)
                }
                _ => self.show_help = false,
            }
            return None;
        }
        if self.theme_menu.is_some() {
            return self.theme_menu_key(key.code);
        }
        if self.editor_menu.is_some() {
            return self.editor_menu_key(key.code);
        }
        if self.settings_menu.is_some() {
            return self.settings_key(key.code);
        }
        if key.code == KeyCode::Char(',') {
            self.settings_menu = Some(0);
            return None;
        }
        if key.code == KeyCode::Char('?') {
            self.show_help = true;
            self.help_scroll = 0;
            return None;
        }
        if is_open_link_shortcut(&key) {
            self.prompt = Some(Prompt {
                words: self.pr_words(&self.clone_repos),
                cursor: LineCursor::default(),
                ..Prompt::default()
            });
            return self.clone_repos_request();
        }
        match self.screen {
            Screen::Inbox => self.inbox_key(key.code),
            Screen::Detail(_) => self.detail_key(key.code),
        }
    }

    /// The settings panel: j/k move, Enter edits the row, e opens the config, esc closes.
    fn settings_key(&mut self, key: KeyCode) -> Option<Action> {
        let selected = self.settings_menu?;
        let rows = SETTINGS.len();
        match key {
            KeyCode::Char('j') | KeyCode::Down => self.settings_menu = Some((selected + 1) % rows),
            KeyCode::Char('k') | KeyCode::Up => {
                self.settings_menu = Some((selected + rows - 1) % rows)
            }
            KeyCode::Enter => {
                self.settings_menu = None;
                return self.edit_setting(SETTINGS[selected]);
            }
            KeyCode::Char('e') => {
                self.settings_menu = None;
                return Some(Action::OpenConfig);
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char(',') => self.settings_menu = None,
            _ => {}
        }
        None
    }

    /// Opens the theme menu, or a box filled with the current value; a yes or no flips.
    fn edit_setting(&mut self, setting: Setting) -> Option<Action> {
        match setting {
            Setting::Theme => {
                let names = crate::theme::THEME_NAMES;
                self.theme_menu = names
                    .iter()
                    .position(|name| *name == self.theme_name)
                    .or(Some(0));
            }
            Setting::Workspace => {
                let current = self.workspace_dirs.join(", ");
                self.ask(PromptKind::Workspace, &current);
            }
            Setting::UpdatedWithin => {
                let current = self.updated_within_days.map(|days| days.to_string());
                self.ask(PromptKind::UpdatedWithin, &current.unwrap_or_default());
            }
            Setting::Editor => self.editor_menu = Some(self.editor_list()),
        }
        None
    }

    /// The editor list on this machine, on the editor the config has now.
    fn editor_list(&self) -> EditorMenu {
        let shell =
            crate::editor_command::editor_name(None, &crate::editor_command::shell_editor());
        EditorMenu::new(&shell, self.editor_config.as_ref(), crate::repo::on_path)
    }

    /// The editor list: j/k move, Enter saves the pick or asks for a custom command.
    fn editor_menu_key(&mut self, key: KeyCode) -> Option<Action> {
        let menu = self.editor_menu.as_mut()?;
        let count = menu.choices.len();
        match key {
            KeyCode::Char('j') | KeyCode::Down => menu.selected = (menu.selected + 1) % count,
            KeyCode::Char('k') | KeyCode::Up => menu.selected = (menu.selected + count - 1) % count,
            KeyCode::Esc | KeyCode::Char('q') => self.editor_menu = None,
            KeyCode::Enter => {
                let choice = menu.choices[menu.selected];
                let open = menu.open.take();
                self.editor_menu = None;
                return match choice {
                    EditorChoice::Shell => Some(Action::SetEditor { editor: None, open }),
                    EditorChoice::Known { program, .. } => Some(Action::SetEditor {
                        editor: Some(crate::editor_command::config_for(program)),
                        open,
                    }),
                    EditorChoice::Custom => {
                        let current = self
                            .editor_config
                            .as_ref()
                            .filter(|editor| crate::editor_command::known_label(editor).is_none())
                            .map(|editor| editor.command.clone());
                        self.ask(PromptKind::Editor { open }, &current.unwrap_or_default());
                        None
                    }
                };
            }
            _ => {}
        }
        None
    }

    /// The settings panel's value for a row.
    pub fn setting_value(&self, setting: Setting) -> String {
        match setting {
            Setting::Theme => self.theme_name.to_string(),
            Setting::Workspace if self.workspace_dirs.is_empty() => "not set".to_string(),
            Setting::Workspace => self.workspace_dirs.join(", "),
            Setting::UpdatedWithin => match self.updated_within_days {
                Some(days) => format!("{days} days"),
                None => "no limit".to_string(),
            },
            Setting::Editor => match &self.editor_config {
                None => format!("{} (from your shell)", self.editor_name),
                Some(editor) => crate::editor_command::known_label(editor)
                    .map_or_else(|| editor.command.clone(), str::to_string),
            },
        }
    }

    /// An empty command goes back to the shell's editor. A new command waits unless revu
    /// knows it opens a window; `wait` in config.yaml changes that.
    fn submit_editor(&mut self, text: &str, open: Option<EditorTarget>) -> Option<Action> {
        let command = text.trim();
        if command.is_empty() {
            return Some(Action::SetEditor { editor: None, open });
        }
        if !command.contains("{file}") {
            let error = "the command needs {file}, such as zed {file}:{line}".to_string();
            self.set_prompt_error(PromptKind::Editor { open }, text, error);
            return None;
        }
        let editor = EditorConfig {
            command: command.to_string(),
            wait: !crate::editor_command::opens_a_window(command),
        };
        Some(Action::SetEditor {
            editor: Some(editor),
            open,
        })
    }

    fn submit_updated_within(&mut self, text: &str) -> Option<Action> {
        if text.trim().is_empty() {
            return Some(Action::SetUpdatedWithin(None));
        }
        match text.trim().parse::<u32>() {
            Ok(days) if days > 0 => Some(Action::SetUpdatedWithin(Some(days))),
            _ => {
                let error =
                    "type a number of days, such as 30, or nothing for no limit".to_string();
                self.set_prompt_error(PromptKind::UpdatedWithin, text, error);
                None
            }
        }
    }

    fn theme_menu_key(&mut self, key: KeyCode) -> Option<Action> {
        let names = crate::theme::THEME_NAMES;
        let selected = self.theme_menu?;
        match key {
            KeyCode::Char('j') | KeyCode::Down => {
                self.theme_menu = Some((selected + 1) % names.len())
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.theme_menu = Some((selected + names.len() - 1) % names.len());
            }
            KeyCode::Enter => {
                self.theme_menu = None;
                return Some(Action::SetTheme(names[selected]));
            }
            KeyCode::Esc | KeyCode::Char('q') => self.theme_menu = None,
            _ => {}
        }
        None
    }

    /// A paste goes into the open box, or opens the link box when none is open.
    pub fn handle_paste(&mut self, text: &str) {
        // The list holds the message built before it opened; a paste would not reach it.
        if self.agent_menu.is_some() {
            return;
        }
        if let Some(menu) = self.reviewer_menu.as_mut() {
            if let Some(dismiss) = menu.dismiss.as_mut() {
                dismiss.cursor.insert(&mut dismiss.message, text.trim());
                dismiss.error = None;
            } else {
                menu.filter_cursor.insert(&mut menu.filter, text.trim());
                menu.selected = 0;
                menu.note = None;
            }
            return;
        }
        if let Some(composer) = self.composer.as_mut() {
            if composer.sending.is_some() {
                return;
            }
            if composer.confirming {
                composer.confirming = false;
                return;
            }
            composer.editor.insert(text);
            return;
        }
        if let Some(menu) = self.label_menu.as_mut() {
            menu.filter_cursor.insert(&mut menu.filter, text.trim());
            menu.selected = 0;
            return;
        }
        let prompt = self.prompt.get_or_insert_with(Prompt::default);
        prompt.cursor.insert(&mut prompt.text, text.trim());
        prompt.error = None;
    }

    fn prompt_key(&mut self, event: KeyEvent) -> Option<Action> {
        let selected = self.selected_pr().map(PrSummary::reference);
        let prompt = self.prompt.as_mut()?;
        match event.code {
            // Escaping a clone question is the same as answering no.
            KeyCode::Esc if matches!(prompt.kind, PromptKind::ConfirmClone { .. }) => {
                prompt.text.clear();
                prompt.cursor = LineCursor::default();
                return self.submit_prompt();
            }
            // On first run, no folder means no diff; from the settings it changes nothing.
            KeyCode::Esc
                if prompt.kind == PromptKind::Workspace && self.workspace_dirs.is_empty() =>
            {
                self.prompt = None;
                let message = "no workspace folder, so no diff here. r asks again.";
                self.set_repo_state(RepoState::Failed(message.to_string()));
            }
            KeyCode::Esc if prompt.kind == PromptKind::FilterInbox => {
                self.prompt = None;
                self.inbox_filter.clear();
            }
            KeyCode::Enter if prompt.kind == PromptKind::FilterInbox => {
                self.inbox_filter = prompt.text.trim().to_string();
                self.prompt = None;
            }
            // A y-question sends nothing on esc, and says so.
            KeyCode::Esc => {
                let question = y_question(&prompt.kind);
                self.prompt = None;
                if let Some((not_done, _)) = question {
                    self.error = Some(not_done.to_string());
                }
            }
            // Only y does it; any other answer asks again rather than counting as no.
            KeyCode::Enter if !prompt.text.trim().eq_ignore_ascii_case("y") => {
                let Some((not_done, verb)) = y_question(&prompt.kind) else {
                    return self.submit_prompt();
                };
                prompt.text.clear();
                prompt.cursor = LineCursor::default();
                prompt.error = Some(format!(
                    "{not_done}: type y, then enter, to {verb}; esc cancels"
                ));
            }
            KeyCode::Tab => {
                if let Some(rest) = prompt.suggestion() {
                    prompt.text.push_str(&rest);
                }
            }
            KeyCode::Enter => return self.submit_prompt(),
            _ => {
                prompt.cursor.key(&mut prompt.text, event);
            }
        }
        // The filter changes the rows; the cursor stays on its PR while it shows.
        self.reselect(selected);
        None
    }

    fn submit_prompt(&mut self) -> Option<Action> {
        let prompt = self.prompt.take()?;
        match prompt.kind {
            PromptKind::OpenLink => self.submit_link(prompt),
            PromptKind::Workspace => Some(Action::SetWorkspace(prompt.text.trim().to_string())),
            PromptKind::ConfirmClone { pr, dir } => self.submit_clone(pr, dir, &prompt.text),
            PromptKind::FindInDiff => self.in_view(|view| view.start_find(&prompt.text)),
            // prompt_key keeps the filter itself, before the prompt closes.
            PromptKind::FilterInbox => None,
            PromptKind::Definition { .. } => {
                self.in_view(|view| view.find_definition(&prompt.text))
            }
            PromptKind::UpdatedWithin => self.submit_updated_within(&prompt.text),
            PromptKind::Editor { open } => self.submit_editor(&prompt.text, open),
            // prompt_key lets only y through to the questions below.
            PromptKind::ConfirmDiscard {
                pr,
                review_id,
                expected,
            } => Some(Action::DiscardReview {
                pr,
                review_id,
                expected,
            }),
            PromptKind::ConfirmDraft {
                pr,
                pull_request_id,
                draft,
                ..
            } => Some(Action::SetDraft {
                pr,
                pull_request_id,
                draft,
            }),
            PromptKind::ConfirmDeleteDraft { pr, comment, .. } => {
                Some(Action::DeleteDraft { pr, comment })
            }
            PromptKind::ConfirmMerge {
                pr,
                pull_request_id,
                head_oid,
                request,
                ..
            } => Some(Action::Merge {
                pr,
                pull_request_id,
                head_oid,
                request,
            }),
        }
    }

    /// Shows a failed step's error in the footer.
    fn report(&mut self, result: Result<Option<Action>, String>) -> Option<Action> {
        result.unwrap_or_else(|error| {
            self.error = Some(error);
            None
        })
    }

    /// Runs a step on the open PR, and shows its error in the footer.
    fn in_view(
        &mut self,
        step: impl FnOnce(&mut DetailView) -> Result<Option<Action>, String>,
    ) -> Option<Action> {
        let view = self.open_view()?;
        let result = step(view);
        self.report(result)
    }

    /// The review and comment box: text keys go to the editor, Tab picks the verdict,
    /// ctrl+s asks to confirm, and y sends. ctrl+r opens the reviewer menu in a review.
    fn composer_key(&mut self, key: KeyEvent) -> Option<Action> {
        {
            let composer = self.composer.as_mut()?;
            if composer.sending.is_some() {
                return None;
            }
            if composer.confirming {
                composer.confirming = false;
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    return Some(composer.action());
                }
                return None;
            }
        }
        let is_review = self
            .composer
            .as_ref()
            .is_some_and(|composer| matches!(composer.kind, ComposeKind::Review { .. }));
        if is_review
            && key.code == KeyCode::Char('r')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            if let Err(error) = self.open_reviewer_menu()
                && let Some(composer) = self.composer.as_mut()
            {
                composer.error = Some(error);
            }
            return None;
        }
        let composer = self.composer.as_mut()?;
        if key.code == KeyCode::Tab {
            if !composer.accept_suggestion()
                && !(composer.at_mention()
                    && (composer.mention_loading || composer.mention_error.is_some()))
            {
                composer.next_verdict();
            }
            return None;
        }
        let outcome = composer.editor.key(key);
        let cancel_asked = std::mem::take(&mut composer.cancel_asked);
        composer.error = None;
        match outcome {
            Outcome::Handled => None,
            Outcome::Copy(text) => Some(Action::Copy(text)),
            Outcome::Submit => {
                match composer.check(self.handoff_request_optional) {
                    Ok(()) if matches!(composer.kind, ComposeKind::Handoff(_)) => {
                        return Some(composer.action());
                    }
                    Ok(()) => composer.confirming = true,
                    Err(error) => composer.error = Some(error),
                }
                None
            }
            Outcome::Cancel if cancel_asked || composer.editor.text.trim().is_empty() => {
                self.composer = None;
                None
            }
            Outcome::Cancel => {
                composer.cancel_asked = true;
                None
            }
        }
    }

    /// Keys in the reviewer menu: typing filters, Up/Down move, Space ticks, Enter
    /// applies, ctrl+r re-requests a submitted reviewer, ctrl+d opens a dismissal
    /// message, and Esc goes back to the review box.
    fn reviewer_menu_key(&mut self, event: KeyEvent) -> Option<Action> {
        if self
            .reviewer_menu
            .as_ref()
            .is_some_and(|menu| menu.dismiss.is_some())
        {
            return self.dismiss_input_key(event);
        }
        let mut close = false;
        let mut not_changed = false;
        let mut chosen = None;
        {
            let menu = self.reviewer_menu.as_mut()?;
            menu.note = None;
            let cancel_asked = std::mem::take(&mut menu.cancel_asked);
            match event.code {
                KeyCode::Esc if menu.changed() && !cancel_asked => menu.cancel_asked = true,
                KeyCode::Esc => {
                    not_changed = menu.changed();
                    close = true;
                }
                KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
                KeyCode::Down => {
                    let shown = menu.shown().len();
                    menu.selected = (menu.selected + 1).min(shown.saturating_sub(1));
                }
                KeyCode::Char(' ') => menu.toggle(),
                KeyCode::Enter => match menu.apply_action() {
                    Ok(Some(action)) => chosen = Some(action),
                    Ok(None) => close = true,
                    Err(note) => menu.note = Some(note),
                },
                KeyCode::Char('d') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Err(note) = menu.open_dismiss() {
                        menu.note = Some(note);
                    }
                }
                KeyCode::Char('r') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    match menu.open_rerequest() {
                        Ok(action) => chosen = Some(action),
                        Err(note) => menu.note = Some(note),
                    }
                }
                _ => {
                    if event.modifiers.contains(KeyModifiers::CONTROL)
                        && crate::line_cursor::text_key(&event).is_none()
                    {
                        return None;
                    }
                    let before = menu.filter.clone();
                    menu.filter_cursor.key(&mut menu.filter, event);
                    if menu.filter != before {
                        menu.selected = 0;
                    }
                }
            }
        }
        if close || chosen.is_some() {
            self.reviewer_menu = None;
        }
        if not_changed {
            self.error = Some("reviewers not changed".to_string());
        }
        chosen
    }

    /// Keys in the dismissal message line: Enter sends, Esc goes back to the menu.
    fn dismiss_input_key(&mut self, event: KeyEvent) -> Option<Action> {
        let action = {
            let menu = self.reviewer_menu.as_mut()?;
            if event.code == KeyCode::Esc {
                menu.dismiss = None;
                return None;
            }
            let pr = menu.pr.clone();
            let dismiss = menu.dismiss.as_mut()?;
            if event.code != KeyCode::Enter {
                if event.modifiers.contains(KeyModifiers::CONTROL)
                    && crate::line_cursor::text_key(&event).is_none()
                {
                    return None;
                }
                dismiss.cursor.key(&mut dismiss.message, event);
                dismiss.error = None;
                return None;
            }
            let message = dismiss.message.trim().to_string();
            if message.is_empty() {
                dismiss.error = Some("write a message for the dismissal".to_string());
                return None;
            }
            Some(Action::DismissReview {
                pr,
                review_id: dismiss.review_id.clone(),
                message,
            })
        };
        self.reviewer_menu = None;
        action
    }

    /// ctrl+r in the review box: the reviewer menu, over the box.
    fn open_reviewer_menu(&mut self) -> Result<(), String> {
        let Some(composer) = self.composer.as_ref() else {
            return Ok(());
        };
        let (pr, pull_request_id) = (composer.pr.clone(), composer.pull_request_id.clone());
        let (reviewers, review_requests_total) =
            match self.view_for(&pr).and_then(|view| view.detail.as_ref()) {
                Some(Ok(detail)) => (detail.reviewers.clone(), detail.review_requests_total),
                Some(Err(error)) => return Err(error.clone()),
                None => {
                    return Err("wait for the PR to load before managing reviewers".to_string());
                }
            };
        let pending = reviewers
            .iter()
            .filter(|reviewer| reviewer.state == "requested")
            .count() as u64;
        let owner = repo_owner(&pr.repo).to_string();
        let directory = self.org_directories.get(&owner).cloned();
        let menu = ReviewerMenu::new(
            pr,
            pull_request_id,
            &reviewers,
            directory.as_ref(),
            review_requests_total > pending,
        );
        self.reviewer_menu = Some(menu);
        Ok(())
    }

    /// Select lines: j/k move, V starts or ends a range, enter writes the comment, and
    /// esc or c goes back to the diff.
    fn line_mode_key(&mut self, key: KeyCode) -> Option<Action> {
        let Screen::Detail(view) = &mut self.screen else {
            return None;
        };
        let mode = view.line_mode.as_mut()?;
        match key {
            KeyCode::Char('j') | KeyCode::Down => mode.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => mode.move_cursor(-1),
            KeyCode::Char('g') => mode.cursor = 0,
            KeyCode::Char('G') => mode.move_cursor(isize::MAX),
            KeyCode::Char('V') => {
                mode.anchor = match mode.anchor {
                    Some(_) => None,
                    None => Some(mode.cursor),
                }
            }
            KeyCode::Esc
            | KeyCode::Char('S')
            | KeyCode::Char('q')
            | KeyCode::Char('h')
            | KeyCode::Left => view.line_mode = None,
            KeyCode::Char('w') => {
                view.diff_wrap = !view.diff_wrap;
                view.diff_shift = 0;
            }
            KeyCode::Char('y') => {
                let Some(Ok(rows)) = &mode.rows else {
                    return None;
                };
                let (first, last) = mode.marked();
                let picked = rows.get(first..=last)?;
                let lines = picked.iter().filter(|row| row.target().is_some()).count();
                let unit = if lines == 1 { "line" } else { "lines" };
                let place = crate::line_diff::place(&mode.path, picked);
                self.saved = Some(format!("copied {place} ({lines} {unit})"));
                return Some(Action::Copy(crate::line_diff::snippet(&mode.path, picked)));
            }
            KeyCode::Enter => {
                let marked = mode.anchor.is_some();
                let result = match !marked && view.draft_here().is_ok() {
                    true => self.open_draft_edit(),
                    false => self.open_line_comment(),
                };
                self.error = result.err();
            }
            KeyCode::Char('x') => {
                let result = self.ask_delete_draft();
                self.error = result.err();
            }
            KeyCode::Char('R') => {
                let result = self.open_review();
                self.error = result.err();
            }
            KeyCode::Char('a') => {
                let result = self.open_handoff();
                return self.report(result);
            }
            KeyCode::Char('D') => {
                let result = view.line_names_request().map(Some);
                return self.report(result);
            }
            KeyCode::Char('t') => {
                let result = view.toggle_threads();
                self.error = result.err();
            }
            KeyCode::Char('r') => {
                let result = self.open_reply();
                self.error = result.err();
            }
            KeyCode::Char('u') => {
                let result = view.resolve_thread();
                return self.report(result);
            }
            KeyCode::Char('J') => mode.scroll = mode.scroll.saturating_add(3),
            KeyCode::Char('K') => mode.scroll = mode.scroll.saturating_sub(3),
            KeyCode::Char(' ') | KeyCode::PageDown => mode.scroll = mode.scroll.saturating_add(20),
            KeyCode::Char('b') | KeyCode::PageUp => mode.scroll = mode.scroll.saturating_sub(20),
            KeyCode::Char(']') | KeyCode::Char('[') => {
                let result = view.jump_to_thread(key == KeyCode::Char(']'));
                self.error = result.err();
            }
            _ => {}
        }
        None
    }

    /// r in select lines: a box for a reply to the thread on the cursor's line.
    fn open_reply(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let thread = view.thread_here()?;
        let (Some(Ok(detail)), Some(Ok(activity))) = (&view.detail, &view.activity) else {
            return Err("wait for the PR to load before replying".to_string());
        };
        let author = thread
            .comments
            .first()
            .map_or_else(String::new, |comment| comment.author.login.clone());
        let kind = ComposeKind::Reply {
            thread: thread.id.clone(),
            author,
            place: format!("{} {}", thread.path, thread.lines),
        };
        let composer = Composer::new(view.pr.clone(), detail, activity, kind);
        self.set_composer(composer);
        Ok(())
    }

    /// a: a box for a request to a coding agent. In select lines it attaches the marked
    /// lines and the thread on the cursor's line; in Files changed, the selected file.
    fn open_handoff(&mut self) -> Result<Option<Action>, String> {
        let Screen::Detail(view) = &mut self.screen else {
            return Ok(None);
        };
        // The find prompt's words, loaded once per PR; Tab completes from them.
        let words_request = match view.find_words {
            Some(_) => None,
            None => view.words_request(),
        };
        let view = &*view;
        let detail = view
            .loaded()
            .ok_or("wait for the PR to load before handing it off")?;
        let mut spot = crate::handoff::Spot::default();
        match &view.line_mode {
            Some(mode) => {
                if let Some(Ok(rows)) = &mode.rows {
                    let (first, last) = mode.marked();
                    if let Some(picked) = rows.get(first..=last) {
                        spot.lines = Some((
                            crate::line_diff::place(&mode.path, picked),
                            crate::line_diff::snippet(&mode.path, picked),
                        ));
                    }
                }
                spot.thread = view.thread_here().ok();
            }
            None if view.tab == Tab::Files => spot.file = view.selected_row_path(),
            None => {}
        }
        // The fetch into the clone can still be running. The lookup's folder is
        // already known, and that is all the agents need.
        let dir = match &view.repo {
            RepoState::Ready(repo) => Some(repo.dir.as_path()),
            _ => view.clone_dir.as_deref(),
        };
        let elsewhere =
            dir.and_then(|dir| crate::repo::checked_out_elsewhere(dir, &detail.head_oid));
        let checkout = dir.map(|dir| crate::handoff::Checkout {
            dir,
            elsewhere: elsewhere.as_deref(),
        });
        let context = crate::handoff::context(&view.pr, detail, checkout, spot);
        let want_clone = dir.is_none() && view.repo == RepoState::Unknown;
        let mut composer = Composer::handoff(view.pr.clone(), detail, context);
        composer.words = view.find_words.clone().unwrap_or_default();
        self.composer = Some(composer);
        self.handoff_clone_requested = want_clone;
        Ok(words_request)
    }

    /// The clone the open PR's diff would use, once the lookup has it.
    pub fn open_clone_dir(&self) -> Option<PathBuf> {
        let Screen::Detail(view) = &self.screen else {
            return None;
        };
        match &view.repo {
            RepoState::Ready(repo) => Some(repo.dir.clone()),
            _ => view.clone_dir.clone(),
        }
    }

    /// The agent list: j/k move, Enter hands the message off, esc goes back to the box.
    fn agent_menu_key(&mut self, key: KeyCode) -> Option<Action> {
        let menu = self.agent_menu.as_mut()?;
        let count = menu.targets.len().max(1);
        match key {
            KeyCode::Char('j') | KeyCode::Down => menu.selected = (menu.selected + 1) % count,
            KeyCode::Char('k') | KeyCode::Up => menu.selected = (menu.selected + count - 1) % count,
            KeyCode::Esc | KeyCode::Char('q') => self.agent_menu = None,
            KeyCode::Enter => {
                let menu = self.agent_menu.take()?;
                let target = menu.targets.get(menu.selected)?.clone();
                return Some(Action::HandOff {
                    target,
                    message: menu.message,
                    values: menu.values,
                });
            }
            _ => {}
        }
        None
    }

    /// The handoff reached its agent, or failed and went to the clipboard instead.
    pub fn handed_off(&mut self, result: Result<String, String>) {
        self.composer = None;
        match result {
            Ok(note) => self.saved = Some(note),
            Err(error) => self.error = Some(error),
        }
    }

    /// Enter on a line with a pending comment of yours: a box holding its text.
    fn open_draft_edit(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let draft = view.draft_here()?;
        let (Some(Ok(detail)), Some(Ok(activity))) = (&view.detail, &view.activity) else {
            return Err("wait for the PR to load before editing".to_string());
        };
        let kind = ComposeKind::EditDraft {
            comment: draft.id.clone(),
            place: draft.place(),
        };
        let mut composer = Composer::new(view.pr.clone(), detail, activity, kind);
        composer.editor.text = draft.body.clone();
        composer.editor.cursor = draft.body.len();
        self.set_composer(composer);
        Ok(())
    }

    /// x in select lines: asks before deleting the pending comment on the cursor's line.
    fn ask_delete_draft(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let draft = view.draft_here()?;
        let kind = PromptKind::ConfirmDeleteDraft {
            pr: view.pr.clone(),
            comment: draft.id.clone(),
            place: draft.place(),
        };
        self.ask(kind, "");
        Ok(())
    }

    /// Enter in select lines: a box for the line, or the range V marked.
    fn open_line_comment(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let mode = view.line_mode.as_ref().ok_or("not selecting lines")?;
        let target = mode.target()?;
        let (Some(Ok(detail)), Some(Ok(activity))) = (&view.detail, &view.activity) else {
            return Err("wait for the PR to load before commenting".to_string());
        };
        let kind = ComposeKind::LineComment(target);
        let composer = Composer::new(view.pr.clone(), detail, activity, kind);
        self.set_composer(composer);
        Ok(())
    }

    pub fn set_outline(
        &mut self,
        pr: &PrRef,
        commit: String,
        path: String,
        outline: Option<crate::syntax::Outline>,
    ) {
        if let Some(view) = self.view_for(pr) {
            view.outlines.insert((commit, path), outline);
        }
    }

    /// The names on the line D asked about: one is looked up at once, several are
    /// offered in a prompt, the calls first.
    pub fn set_line_names(&mut self, pr: &PrRef, names: Vec<String>) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        match names.as_slice() {
            [] => self.error = Some("no names on this line to look up".to_string()),
            [name] => {
                let result = view.find_definition(name);
                self.queued = self.report(result);
            }
            [first, ..] => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::Definition {
                        names: names.clone(),
                    },
                    text: first.clone(),
                    error: None,
                    words: names,
                    cursor: LineCursor::default(),
                });
            }
        }
    }

    /// D's answer: the first definition opens, and n and N walk the others.
    pub fn set_definitions(
        &mut self,
        pr: &PrRef,
        name: String,
        result: Result<(Vec<GrepHit>, bool), String>,
    ) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        let (hits, capped) = match result {
            Ok(found) => found,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        if hits.is_empty() {
            let searched = match capped {
                true => "in the files revu read",
                false => "at the PR head",
            };
            self.error = Some(format!(
                "no definition of {name} {searched}; it may come from a library"
            ));
            return;
        }
        view.def_walk = Some(DefWalk {
            name,
            hits,
            at: 0,
            capped,
        });
        let result = view.show_definition(0).map(Some);
        self.queued = self.report(result);
    }

    /// Whether this diff job's file still needs its structure read; asking marks it.
    /// Commits and whole-commit diffs have none.
    /// Whether a file at a commit is parsed already, so a worker need not parse it again.
    pub fn knows_outline(&self, pr: &PrRef, commit: &str, path: &str) -> bool {
        let Screen::Detail(view) = &self.screen else {
            return false;
        };
        view.pr == *pr
            && view
                .outlines
                .contains_key(&(commit.to_string(), path.to_string()))
    }

    pub fn wants_structure(&mut self, job: &DiffJob) -> bool {
        let Some(view) = self.view_for(&job.pr) else {
            return false;
        };
        let DiffTarget::File(path) = &job.key.target else {
            return false;
        };
        view.tab == Tab::Files && view.structure_asked.insert(path.clone())
    }

    pub fn set_hunk_firsts(
        &mut self,
        pr: &PrRef,
        path: String,
        firsts: Vec<crate::line_diff::LineAt>,
    ) {
        if let Some(view) = self.view_for(pr) {
            view.hunk_firsts.insert(path, firsts);
        }
    }

    pub fn set_loaded_hunk_firsts(
        &mut self,
        pr: &PrRef,
        base: &str,
        head: &str,
        path: String,
        firsts: Vec<crate::line_diff::LineAt>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_revision(base, head));
        if current {
            self.set_hunk_firsts(pr, path, firsts);
        } else if let Some(view) = self.view_for(pr) {
            view.structure_asked.remove(&path);
        }
    }

    pub fn set_line_rows(&mut self, pr: &PrRef, path: &str, result: Result<String, String>) {
        let Some(view) = self.view_for(pr) else {
            return;
        };
        let Some(mode) = view.line_mode.as_mut().filter(|mode| mode.path == path) else {
            return;
        };
        let rows = result.map(|diff| crate::line_diff::parse(&diff));
        // Start on the first changed line, where a comment usually goes.
        let changed = |row: &DiffRow| matches!(row.kind, RowKind::Added | RowKind::Removed);
        mode.cursor = rows
            .as_ref()
            .ok()
            .and_then(|rows| rows.iter().position(changed))
            .unwrap_or(0);
        mode.rows = Some(rows);
    }

    pub fn set_loaded_line_rows(
        &mut self,
        pr: &PrRef,
        base: &str,
        head: &str,
        path: &str,
        result: Result<String, String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_revision(base, head));
        if current {
            self.set_line_rows(pr, path, result);
        } else if let Some(view) = self.view_for(pr)
            && let Some(mode) = view.line_mode.as_mut().filter(|mode| mode.path == path)
        {
            mode.rows = Some(Err(
                "the PR changed while select lines loaded; press S again".to_string(),
            ));
        }
    }

    pub fn set_loaded_line_names(&mut self, pr: &PrRef, commit: &str, names: Vec<String>) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_commit(commit));
        if current {
            self.set_line_names(pr, names);
        }
    }

    pub fn set_loaded_definitions(
        &mut self,
        pr: &PrRef,
        head: &str,
        name: String,
        result: Result<(Vec<GrepHit>, bool), String>,
    ) {
        let current = self
            .view_for(pr)
            .is_some_and(|view| view.matches_head(head));
        if current {
            self.set_definitions(pr, name, result);
        }
    }

    /// e: the label checklist, ticked with the PR's labels; the repo's list loads next.
    fn open_label_menu(&mut self) -> Option<Action> {
        let Screen::Detail(view) = &self.screen else {
            return None;
        };
        let Some(Ok(detail)) = &view.detail else {
            self.error = Some("wait for the PR to load before labeling it".to_string());
            return None;
        };
        let current: HashSet<String> = detail
            .labels
            .iter()
            .map(|label| label.name.clone())
            .collect();
        let cached = view.repo_labels.clone();
        let fetch = cached.is_none().then(|| Action::FetchLabels {
            pr: view.pr.clone(),
        });
        self.label_menu = Some(LabelMenu {
            pr: view.pr.clone(),
            pull_request_id: detail.id.clone(),
            labels: cached.map(Ok),
            chosen: current.clone(),
            current,
            filter: String::new(),
            filter_cursor: LineCursor::default(),
            selected: 0,
            cancel_asked: false,
        });
        fetch
    }

    pub fn set_repo_labels(&mut self, pr: &PrRef, result: Result<Vec<RepoLabel>, String>) {
        if let (Ok(labels), Some(view)) = (&result, self.view_for(pr)) {
            view.repo_labels = Some(labels.clone());
        }
        if let Some(menu) = self.label_menu.as_mut().filter(|menu| &menu.pr == pr) {
            menu.labels = Some(result);
        }
    }

    /// Typing filters, up and down move, space ticks, enter applies, esc closes.
    fn label_menu_key(&mut self, event: KeyEvent) -> Option<Action> {
        let menu = self.label_menu.as_mut()?;
        let shown = menu.shown().len();
        let cancel_asked = std::mem::take(&mut menu.cancel_asked);
        match event.code {
            // Ticks are a write to GitHub not sent yet, so esc asks once before it drops them.
            KeyCode::Esc if menu.changed() && !cancel_asked => menu.cancel_asked = true,
            KeyCode::Esc => {
                if menu.changed() {
                    self.error = Some("labels not changed".to_string());
                }
                self.label_menu = None;
            }
            KeyCode::Down => menu.selected = (menu.selected + 1).min(shown.saturating_sub(1)),
            KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
            KeyCode::Char(' ') => menu.toggle(),
            KeyCode::Enter => {
                let menu = self.label_menu.take()?;
                return menu.change();
            }
            _ => {
                let before = menu.filter.clone();
                menu.filter_cursor.key(&mut menu.filter, event);
                if menu.filter != before {
                    menu.selected = 0;
                }
            }
        }
        None
    }

    /// R: a review of the open PR, carrying the pending line comments.
    fn open_review(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let (Some(Ok(detail)), Some(Ok(activity))) = (&view.detail, &view.activity) else {
            return Err("wait for the PR to load before reviewing it".to_string());
        };
        let kind = ComposeKind::Review {
            verdict: Verdict::Comment,
            comment_only: comment_only_reason(detail),
            drafts: activity.drafts.len(),
        };
        let composer = Composer::new(view.pr.clone(), detail, activity, kind);
        self.set_composer(composer);
        Ok(())
    }

    /// M: opens the merge menu, or says why the PR cannot merge from here.
    fn open_merge_menu(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let Some(Ok(detail)) = &view.detail else {
            return Err("the pull request is still loading".to_string());
        };
        self.merge_menu = Some(MergeMenu::new(&view.pr, detail)?);
        Ok(())
    }

    fn merge_menu_key(&mut self, key: KeyCode) {
        let Some(menu) = self.merge_menu.as_mut() else {
            return;
        };
        let count = menu.items().len().max(1);
        match key {
            KeyCode::Char('j') | KeyCode::Down => menu.selected = (menu.selected + 1) % count,
            KeyCode::Char('k') | KeyCode::Up => menu.selected = (menu.selected + count - 1) % count,
            KeyCode::Tab => menu.step(true),
            KeyCode::BackTab => menu.step(false),
            KeyCode::Esc | KeyCode::Char('q') => self.merge_menu = None,
            KeyCode::Enter => match menu.request() {
                Ok(choice) => {
                    let kind = choice_question(menu, choice);
                    self.merge_menu = None;
                    self.ask(kind, "");
                }
                Err(note) => menu.note = Some(note.to_string()),
            },
            _ => {}
        }
    }

    fn open_menu_key(&mut self, key: KeyCode) -> Option<Action> {
        let menu = self.open_menu.as_mut()?;
        match key {
            KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up | KeyCode::Tab => {
                menu.selected = 1 - menu.selected;
            }
            KeyCode::Esc | KeyCode::Char('q') => self.open_menu = None,
            // The menu shows why the editor cannot open the file; it stays open.
            KeyCode::Enter if menu.selected == 0 && menu.editor.is_err() => {}
            KeyCode::Enter => {
                let menu = self.open_menu.take()?;
                return match (menu.selected, menu.editor) {
                    (0, Ok(target))
                        if self.editor_config.is_none() && !self.prefs.editor_picked =>
                    {
                        self.editor_menu = Some(EditorMenu {
                            open: Some(target),
                            ..self.editor_list()
                        });
                        None
                    }
                    (0, Ok(target)) => Some(Action::OpenEditor(target)),
                    _ => Some(Action::OpenBrowser(menu.github)),
                };
            }
            _ => {}
        }
        None
    }

    /// X: asks before deleting the exact pending review the user saw.
    fn ask_discard(&mut self) -> Result<(), String> {
        let Screen::Detail(view) = &self.screen else {
            return Ok(());
        };
        let pending = match &view.activity {
            Some(Ok(activity)) => activity
                .pending_review
                .clone()
                .map(|id| (id, activity.pending_review_state.clone())),
            _ => None,
        };
        let Some((review_id, expected)) = pending else {
            return Err("you have no pending review on this PR".to_string());
        };
        let kind = PromptKind::ConfirmDiscard {
            pr: view.pr.clone(),
            review_id,
            expected,
        };
        self.ask(kind, "");
        Ok(())
    }

    /// Registers a GitHub write so its completion updates only its own operation.
    pub fn begin_write(&mut self, action: &Action) -> Option<u64> {
        let note = action.save_note()?;
        let pr = action.write_pr()?.clone();
        self.next_write += 1;
        let id = self.next_write;
        let composer = action.is_composer_write();
        let own_comments = match action {
            Action::SubmitReview { body, .. } if !body.trim().is_empty() => 1,
            Action::AddComment { .. } | Action::ReplyToThread { .. } => 1,
            _ => 0,
        };
        self.writes.insert(
            id,
            PendingWrite {
                pr,
                note,
                composer,
                own_comments,
            },
        );
        if composer && let Some(composer) = self.composer.as_mut() {
            composer.error = None;
            composer.sending = Some(id);
        }
        self.sync_saving();
        Some(id)
    }

    pub fn viewed_write_started(&mut self) {
        self.pending_viewed = self.pending_viewed.saturating_add(1);
    }

    pub fn pending_write_count(&self) -> usize {
        self.writes.len() + self.pending_viewed as usize
    }

    pub fn begin_agent_lookup(&mut self) -> u64 {
        self.next_request += 1;
        self.agent_request = Some(self.next_request);
        self.next_request
    }

    pub fn set_agent_targets(
        &mut self,
        request: u64,
        targets: Vec<crate::handoff::Target>,
        message: String,
        values: crate::handoff::Values,
    ) {
        if self.agent_request != Some(request) || self.composer.is_none() {
            return;
        }
        self.agent_request = None;
        self.agent_menu = Some(AgentMenu {
            targets,
            selected: 0,
            message,
            values,
        });
    }

    fn sync_saving(&mut self) {
        self.saving = self
            .writes
            .iter()
            .max_by_key(|(id, _)| **id)
            .map(|(_, write)| write.note);
    }

    fn request_reload(&mut self, pr: &PrRef) {
        if !self.reload_after_write.contains(pr) {
            self.reload_after_write.push(pr.clone());
        }
    }

    /// A write finished: only its own composer or error state is touched.
    pub fn set_written(&mut self, id: u64, pr: &PrRef, result: Result<(), String>) {
        let Some(pending) = self.writes.remove(&id) else {
            return;
        };
        if pending.pr != *pr {
            self.writes.insert(id, pending);
            return;
        }
        let note = pending.note;
        let ok = result.is_ok();
        let failure = result.err();
        self.sync_saving();
        if ok || note.reload_on_error {
            self.request_reload(&pending.pr);
            self.cache.forget_activity(&pending.pr);
        }
        if ok {
            self.wrote.insert(pending.pr.clone(), pending.own_comments);
            if id >= self.last_saved_write {
                self.last_saved_write = id;
                self.saved = Some(note.done.to_string());
            }
        }
        if pending.composer {
            let owns = self
                .composer
                .as_ref()
                .is_some_and(|composer| composer.pr == pending.pr && composer.sending == Some(id));
            if owns {
                if ok {
                    if note.keeps_composer {
                        if let Some(composer) = self.composer.as_mut() {
                            composer.sending = None;
                        }
                    } else {
                        self.composer = None;
                    }
                } else if let Some(composer) = self.composer.as_mut() {
                    composer.sending = None;
                    composer.error = failure;
                }
            } else if let Some(error) = failure {
                self.error = Some(error);
            }
        } else if let Some(error) = failure {
            self.error = Some(error);
        }
    }

    fn submit_clone(&mut self, pr: PrRef, dir: PathBuf, answer: &str) -> Option<Action> {
        if answer.trim().eq_ignore_ascii_case("y") {
            return Some(Action::CloneRepo { pr, dir });
        }
        let declined =
            "no local clone, so no diff here. d still opens the whole diff; r asks again.";
        self.set_repo(&pr, Err(declined.to_string()));
        None
    }

    fn submit_link(&mut self, mut prompt: Prompt) -> Option<Action> {
        match self.pr_of_text(&prompt.text) {
            Ok(pr) => Some(self.open_pr(pr, None)),
            Err(error) => {
                prompt.error = Some(error);
                self.prompt = Some(prompt);
                None
            }
        }
    }

    fn open_pr(&mut self, pr: PrRef, summary: Option<PrSummary>) -> Action {
        // A move from one PR to another, such as { or }, leaves the first one too.
        self.keep_files();
        self.error = None;
        let mut view = DetailView::new(
            pr.clone(),
            &self.prefs,
            &self.renderer_names,
            &self.missing_renderers,
        );
        if let Some(summary) = &summary {
            self.seen.record(summary);
        }
        let detail = summary
            .as_ref()
            .and_then(|row| self.cache.fresh_detail(row));
        let activity = summary
            .as_ref()
            .and_then(|row| self.cache.fresh_activity(row));
        view.preloaded = Preloaded {
            detail: detail.is_some(),
            activity: activity.is_some(),
        };
        view.summary = summary;
        self.screen = Screen::Detail(Box::new(view));
        self.sync_view_stack();
        if let Some(detail) = detail {
            self.set_detail(&pr, Ok(detail));
        }
        if let Some(activity) = activity {
            self.set_activity(&pr, Ok(activity));
        }
        Action::FetchDetail(pr)
    }

    /// What the open PR took from the cache, so its first load fetches only the rest.
    /// Set once per open; a later load fetches everything.
    pub fn take_preloaded(&mut self, pr: &PrRef) -> Preloaded {
        self.view_for(pr)
            .map(|view| std::mem::take(&mut view.preloaded))
            .unwrap_or_default()
    }

    /// The open PR's file list goes to the cache with the Viewed boxes as you left
    /// them, so the next open of the same commits shows it at once.
    fn keep_files(&mut self) {
        let Screen::Detail(view) = &self.screen else {
            return;
        };
        let (Some(detail), Some(files)) = (view.loaded(), view.loaded_files()) else {
            return;
        };
        let (pr, commits, files) = (view.pr.clone(), Commits::of(detail), files.clone());
        self.cache.put_files(pr, commits, files);
    }

    /// Leaving a PR marks it seen as it is now, your own comments included, and puts
    /// its fresh row in the inbox so the stale one does not read as new.
    fn back_to_inbox(&mut self) {
        self.keep_files();
        let fresh = match &self.screen {
            Screen::Detail(view) => view.loaded().map(|detail| detail.summary.clone()),
            Screen::Inbox => None,
        };
        if let Some(fresh) = fresh {
            let pr = fresh.reference();
            if let Some(delta) = self.wrote.get(&pr).copied() {
                if let Some(base) = self.seen.mark(&fresh.repo, fresh.number).cloned() {
                    let expected = base.comments.saturating_add(delta);
                    if fresh.head_oid == base.head && fresh.comments == expected {
                        self.seen.record_mark(&fresh, &base.head, expected);
                        self.wrote.remove(&pr);
                    } else if fresh.head_oid == base.head && fresh.comments < expected {
                        // The detail still predates the write; keep the expectation.
                    } else {
                        // The detail holds someone else's change too; leave it marked new.
                        self.wrote.remove(&pr);
                    }
                } else {
                    self.wrote.remove(&pr);
                    self.seen.record(&fresh);
                }
            } else {
                self.seen.record(&fresh);
            }
            let rows = self
                .groups
                .iter_mut()
                .flat_map(|group| group.prs.iter_mut());
            for row in rows.filter(|row| row.reference() == fresh.reference()) {
                *row = fresh.clone();
            }
        }
        self.screen = Screen::Inbox;
        self.error = None;
        // The screen changes anyway, so the rows that waited move now.
        self.show_background();
    }

    fn inbox_key(&mut self, key: KeyCode) -> Option<Action> {
        match key {
            KeyCode::Char('q') => return Some(Action::Quit),
            KeyCode::Char('r') => return Some(Action::Refresh),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('g') | KeyCode::Home => self.list_state.select(Some(0)),
            KeyCode::Char('G') | KeyCode::End => self.select_last(),
            KeyCode::Char(' ') => {
                if !self.toggle_selected_stack() {
                    self.toggle_selected_group();
                }
            }
            KeyCode::Tab => self.jump_group(true),
            KeyCode::BackTab => self.jump_group(false),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => return self.open_selected(),
            KeyCode::Char('o') => {
                return self
                    .selected_pr()
                    .map(|pr| Action::OpenBrowser(pr.url.clone()));
            }
            KeyCode::Char('d') => {
                return self.selected_pr().map(|pr| Action::RunDiff(pr.reference()));
            }
            KeyCode::Char('/') => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::FilterInbox,
                    text: self.inbox_filter.clone(),
                    words: self.pr_words(&[]),
                    cursor: LineCursor::default(),
                    ..Prompt::default()
                });
            }
            KeyCode::Esc => {
                let selected = self.selected_pr().map(PrSummary::reference);
                self.inbox_filter.clear();
                self.reselect(selected);
            }
            _ => {}
        }
        None
    }

    fn detail_key(&mut self, key: KeyCode) -> Option<Action> {
        let renderer_count = self.renderer_names.len().max(1);
        let Screen::Detail(view) = &mut self.screen else {
            return None;
        };
        let diff_pane = matches!(view.tab, Tab::Files | Tab::Commits);
        // An error stays in the footer until the next key.
        self.error = None;
        if key == KeyCode::Char('o') {
            return match view.open_menu() {
                Some(menu) => {
                    let editor_name = self.editor_name.clone();
                    let selected = if menu.editor.is_ok() { 0 } else { 1 };
                    self.open_menu = Some(OpenMenu {
                        editor_name,
                        selected,
                        ..menu
                    });
                    None
                }
                None => Some(Action::OpenBrowser(view.link())),
            };
        }
        if !view.overlays.is_empty() {
            let result = view.overlay_key(key);
            return self.report(result);
        }
        let find_result = match key {
            KeyCode::Char('n') if diff_pane => Some(view.find_next(true)),
            KeyCode::Char('N') if diff_pane => Some(view.find_next(false)),
            _ => None,
        };
        if let Some(result) = find_result {
            return self.report(result);
        }
        if view.line_mode.is_some() {
            return self.line_mode_key(key);
        }
        let on_image = view
            .overview
            .as_ref()
            .and_then(|layout| layout.rows.get(view.cursor))
            .is_some_and(|row| row.image.is_some());
        let gallery_key = match key {
            KeyCode::Char('i') => true,
            KeyCode::Enter => on_image,
            _ => false,
        };
        if view.tab == Tab::Overview && gallery_key {
            return self.open_gallery();
        }
        match key {
            KeyCode::Char('S') if view.tab == Tab::Files => {
                let result = view.start_line_mode();
                return self.report(result.map(Some));
            }
            KeyCode::Char('R') => {
                let result = self.open_review();
                self.error = result.err();
            }
            KeyCode::Char('a') => {
                let result = self.open_handoff();
                return self.report(result);
            }
            KeyCode::Char('X') => {
                let result = self.ask_discard();
                self.error = result.err();
            }
            KeyCode::Char('M') => {
                let result = self.open_merge_menu();
                self.error = result.err();
            }
            KeyCode::Char('e') if view.tab == Tab::Overview => return self.open_label_menu(),
            KeyCode::Char('/') if diff_pane => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::FindInDiff,
                    words: view.find_words.clone().unwrap_or_default(),
                    cursor: LineCursor::default(),
                    ..Prompt::default()
                });
                return view.words_request();
            }
            KeyCode::Enter if view.tab == Tab::Files && view.toggle_folder() => {
                view.clamp_file_selection()
            }
            KeyCode::Char('t') if view.tab == Tab::Files => {
                let file = view.selected_file();
                view.tree_view = !view.tree_view;
                view.select_file_row(file);
            }
            KeyCode::Char('z') if view.tab == Tab::Files => {
                view.file_list_hidden = !view.file_list_hidden
            }
            KeyCode::Char('w') if diff_pane => {
                view.diff_wrap = !view.diff_wrap;
                view.diff_shift = 0;
            }
            KeyCode::Char('H') if diff_pane => view.shift_diff(false),
            KeyCode::Char('L') if diff_pane => view.shift_diff(true),
            KeyCode::Esc => view.clear_find(),
            KeyCode::Char('q') | KeyCode::Char('h') | KeyCode::Left => self.back_to_inbox(),
            KeyCode::Tab => view.show_tab(view.tab.shifted(1)),
            KeyCode::BackTab => view.show_tab(view.tab.shifted(-1)),
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                view.show_tab(Tab::ALL.get(index).copied().unwrap_or(view.tab));
            }
            KeyCode::Char('m') if diff_pane => {
                let next = next_renderer(view.renderer, renderer_count, &self.missing_renderers);
                if next == view.renderer {
                    self.notice = Some("no other renderer is installed".to_string());
                    self.notice_seen = false;
                    return None;
                }
                view.renderer = next;
                view.diff_scroll = 0;
            }
            KeyCode::Char('J') if diff_pane => view.scroll_diff(3),
            KeyCode::Char('K') if diff_pane => view.scroll_diff(-3),
            KeyCode::Char(' ') | KeyCode::PageDown if diff_pane => view.scroll_diff(20),
            KeyCode::Char('b') | KeyCode::PageUp if diff_pane => view.scroll_diff(-20),
            KeyCode::Char('v') if view.tab == Tab::Files => {
                return view.toggle_viewed(&mut self.viewed_sync);
            }
            KeyCode::Char('y') if view.tab == Tab::Files => {
                let path = view.selected_row_path()?;
                self.saved = Some(format!("copied {path}"));
                return Some(Action::Copy(path));
            }
            KeyCode::Char('V') if view.tab == Tab::Files => {
                view.hide_viewed = !view.hide_viewed;
                view.clamp_file_selection();
            }
            KeyCode::Char('j') | KeyCode::Down if view.tab == Tab::Overview => {
                view.wheel_overview(true)
            }
            KeyCode::Char('k') | KeyCode::Up if view.tab == Tab::Overview => {
                view.wheel_overview(false)
            }
            KeyCode::Char('n') if view.tab == Tab::Overview => {
                let no_bots = !view.comments.no_bots;
                view.set_comments(crate::overview::CommentView {
                    no_bots,
                    ..view.comments
                });
            }
            KeyCode::Char('j') | KeyCode::Down => view.move_in_tab(1),
            KeyCode::Char('k') | KeyCode::Up => view.move_in_tab(-1),
            KeyCode::Char(' ') | KeyCode::PageDown => view.move_in_tab(view.page_step()),
            KeyCode::Char('b') | KeyCode::PageUp => view.move_in_tab(-view.page_step()),
            KeyCode::Char('g') | KeyCode::Home => view.move_in_tab(-1_000_000),
            KeyCode::Char('G') | KeyCode::End => view.move_in_tab(1_000_000),
            KeyCode::Enter if view.tab == Tab::Overview => {
                view.press_row();
                if let Some(number) = view.open_request.take() {
                    return Some(self.open_stack_member(number));
                }
            }
            KeyCode::Char('{') | KeyCode::Char('}') => {
                let above = key == KeyCode::Char('}');
                match view.stack_neighbor(above) {
                    Some(number) => return Some(self.open_stack_member(number)),
                    None => {
                        let side = if above { "above" } else { "below" };
                        self.error = Some(format!("no PR {side} this one in a stack"));
                    }
                }
            }
            KeyCode::Char(']') if view.tab == Tab::Overview => view.jump_anchor(true),
            KeyCode::Char('f') if view.tab == Tab::Overview => {
                let filter = view.comments.filter.next();
                view.set_comments(crate::overview::CommentView {
                    filter,
                    ..view.comments
                });
            }
            KeyCode::Char('F') if view.tab == Tab::Overview => {
                let newest_first = !view.comments.newest_first;
                view.set_comments(crate::overview::CommentView {
                    newest_first,
                    ..view.comments
                });
            }
            KeyCode::Char('[') if view.tab == Tab::Overview => view.jump_anchor(false),
            KeyCode::Char(']') if view.tab == Tab::Files => view.jump_unviewed(true),
            KeyCode::Char('[') if view.tab == Tab::Files => view.jump_unviewed(false),
            KeyCode::Char('o') => return Some(Action::OpenBrowser(view.link())),
            KeyCode::Enter if matches!(view.tab, Tab::Commits | Tab::Checks) => {
                return Some(Action::OpenBrowser(view.link()));
            }
            KeyCode::Char('d') => return Some(Action::RunDiff(view.pr.clone())),
            KeyCode::Char('r') => {
                return Some(Self::reload(view, &self.prefs, &self.renderer_names));
            }
            _ => {}
        }
        None
    }

    /// Opens the gallery at the image on the cursor row, else at the first image on
    /// screen, else at the PR's first image.
    fn open_gallery(&mut self) -> Option<Action> {
        let Screen::Detail(view) = &self.screen else {
            return None;
        };
        let layout = view.overview.as_ref()?;
        let rows = &layout.rows;
        let start = rows
            .get(view.cursor)
            .and_then(|row| row.image.as_ref())
            .or_else(|| {
                rows.iter()
                    .skip(view.scroll)
                    .take(view.page)
                    .find_map(|row| row.image.as_ref())
            });
        let gallery = crate::gallery::Gallery::open(layout.images.clone(), start);
        if gallery.is_none() {
            self.error = Some("this pull request shows no image or diagram".to_string());
        }
        self.gallery = gallery;
        self.gallery_load()
    }

    fn gallery_load(&mut self) -> Option<Action> {
        self.gallery.as_mut()?.start_load().map(Action::LoadImage)
    }

    fn gallery_key(&mut self, key: KeyCode) -> Option<Action> {
        let gallery = self.gallery.as_mut()?;
        match key {
            KeyCode::Esc | KeyCode::Char('q') => self.gallery = None,
            KeyCode::Char('h') | KeyCode::Left => {
                gallery.step(false);
                return self.gallery_load();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                gallery.step(true);
                return self.gallery_load();
            }
            KeyCode::Char('o') => {
                if let crate::markdown::Visual::Image(url) = gallery.current() {
                    return Some(Action::OpenBrowser(url.clone()));
                }
            }
            _ => {}
        }
        None
    }

    /// A loaded image or diagram arrived. It is dropped when its gallery has closed.
    pub fn set_image(
        &mut self,
        item: crate::markdown::Visual,
        result: Result<crate::gallery::Shown, String>,
    ) {
        let Some(gallery) = self.gallery.as_mut() else {
            return;
        };
        if !gallery.loaded.contains_key(&item) {
            return;
        }
        let loaded = match result {
            Ok(shown) => crate::gallery::Loaded::Ready(shown),
            Err(error) => crate::gallery::Loaded::Failed(error),
        };
        gallery.loaded.insert(item, loaded);
    }

    /// Starts the PR over on the same tab. The file list and the clone are looked up
    /// again when a tab needs them.
    fn reload(view: &mut DetailView, prefs: &ViewPrefs, renderer_names: &[String]) -> Action {
        let tab = view.tab;
        let renderer = view.renderer;
        let summary = view.summary.take();
        *view = DetailView::new(view.pr.clone(), prefs, renderer_names, &HashSet::new());
        view.tab = tab;
        view.renderer = renderer;
        view.summary = summary;
        Action::FetchDetail(view.pr.clone())
    }

    /// Moves to the next or previous group header.
    fn jump_group(&mut self, forward: bool) {
        let rows = self.rows();
        let current = self.list_state.selected().unwrap_or(0);
        let headers: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, Row::Header(_)))
            .map(|(index, _)| index)
            .collect();
        // Past the last group it goes round to the first, and back from the first to the last.
        let target = if forward {
            headers
                .iter()
                .find(|index| **index > current)
                .or(headers.first())
        } else {
            headers
                .iter()
                .rev()
                .find(|index| **index < current)
                .or(headers.last())
        };
        if let Some(target) = target {
            self.list_state.select(Some(*target));
        }
    }

    fn open_selected(&mut self) -> Option<Action> {
        match self.selected_row() {
            Some(Row::Header(_)) => {
                self.toggle_selected_group();
                return None;
            }
            Some(Row::Stack(..)) => {
                self.toggle_selected_stack();
                return None;
            }
            _ => {}
        }
        let summary = self.selected_pr()?.clone();
        Some(self.open_pr(summary.reference(), Some(summary)))
    }

    /// On a PR row, folds its group and moves the selection to the group header.
    fn toggle_selected_group(&mut self) {
        let group_index = match self.selected_row() {
            Some(Row::Header(index) | Row::Pr(index, _) | Row::Stack(index, _)) => index,
            None => return,
        };
        self.groups[group_index].collapsed = !self.groups[group_index].collapsed;
        let header = self
            .rows()
            .iter()
            .position(|row| *row == Row::Header(group_index));
        self.list_state.select(header);
    }

    fn move_selection(&mut self, delta: isize) {
        let last = self.rows().len().saturating_sub(1);
        let current = self.list_state.selected().unwrap_or(0);
        let next = current.saturating_add_signed(delta).min(last);
        self.list_state.select(Some(next));
    }

    fn select_last(&mut self) {
        self.list_state
            .select(Some(self.rows().len().saturating_sub(1)));
    }

    fn clamp_selection(&mut self) {
        let last = self.rows().len().saturating_sub(1);
        let current = self.list_state.selected().unwrap_or(0);
        self.list_state.select(Some(current.min(last)));
    }
}

/// What the renderer needs to draw `key`: the clone, the commits and the paths.
fn diff_job(pr: &PrRef, repo: &LocalRepo, detail: &PrDetail, key: DiffKey) -> DiffJob {
    let (base, head, paths) = match &key.target {
        DiffTarget::File(path) => {
            let old = repo.renames.get(path).cloned();
            let paths = old.into_iter().chain([path.clone()]).collect();
            (repo.merge_base.clone(), detail.head_oid.clone(), paths)
        }
        DiffTarget::Commit(oid) => (format!("{oid}~1"), oid.clone(), Vec::new()),
    };
    DiffJob {
        pr: pr.clone(),
        key,
        request: 0,
        dir: repo.dir.clone(),
        base,
        head,
        paths,
    }
}

/// Whether a review thread on `at` belongs under this row. An unchanged line holds a
/// thread on either side.
pub fn row_holds(row: &DiffRow, at: (crate::model::Side, u64)) -> bool {
    let left_of_context = row.kind == RowKind::Context
        && row
            .old
            .is_some_and(|old| at == (crate::model::Side::Left, old));
    row.target() == Some(at) || left_of_context
}

/// The file view's top line, so a few wrapped rows of context show above the line it
/// opened at. A long line above takes several rows, so it leaves room for fewer.
fn context_scroll(text: &Text, line: usize, width: usize) -> u16 {
    const CONTEXT_ROWS: usize = 5;
    // No width yet means the pane was never drawn; count each line as one row.
    let rows = |index: usize| {
        let length: usize = text.lines.get(index).map_or(1, ratatui::text::Line::width);
        match width {
            0 => 1,
            width => length.div_ceil(width).max(1),
        }
    };
    let mut top = line.min(text.lines.len().saturating_sub(1));
    let mut above = 0;
    while top > 0 && above + rows(top - 1) <= CONTEXT_ROWS {
        top -= 1;
        above += rows(top);
    }
    u16::try_from(top).unwrap_or(u16::MAX)
}

/// git's "@@ -1,3 +1,4 @@", delta's box top "─────┐", or difftastic's "a.md --- 2/5 --- Text".
fn is_hunk_start(line: &str) -> bool {
    let line = line.trim_end();
    let delta_box =
        line.ends_with('┐') && line.trim_end_matches('┐').chars().all(|char| char == '─');
    line.starts_with("@@") || delta_box || is_difftastic_hunk(line)
}

/// difftastic's "a.md --- 2/5 --- Text". It groups changes its own way, so its hunks
/// need not be git's even when there are as many.
fn is_difftastic_hunk(line: &str) -> bool {
    line.split(" --- ").nth(1).is_some_and(|part| {
        part.split_once('/')
            .is_some_and(|(at, of)| at.parse::<u32>().is_ok() && of.parse::<u32>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReviewState;
    use crossterm::event::KeyEventKind;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn org_directory(logins: &[&str]) -> OrgDirectory {
        OrgDirectory {
            members: logins
                .iter()
                .map(|login| crate::github::OrgMember {
                    id: format!("U_{login}"),
                    login: login.to_string(),
                })
                .collect(),
            teams: Vec::new(),
        }
    }

    fn finish_write(app: &mut App, pr: &PrRef, result: Result<(), String>) {
        let action = Action::ReplyToThread {
            pr: pr.clone(),
            pull_request_id: "PR_node".to_string(),
            thread: "T_test".to_string(),
            body: "ok".to_string(),
            pending_review: None,
        };
        let id = app.begin_write(&action).expect("test write");
        app.set_written(id, pr, result);
    }

    fn with_modifier(character: char, modifiers: KeyModifiers) -> KeyEvent {
        let mut event = KeyEvent::new(KeyCode::Char(character), modifiers);
        event.kind = KeyEventKind::Press;
        event
    }

    fn pr(number: u64) -> PrSummary {
        PrSummary {
            repo: "acme/app".to_string(),
            number,
            title: format!("PR {number}"),
            url: format!("https://github.com/acme/app/pull/{number}"),
            author: "octo".to_string(),
            updated_at: Utc::now(),
            is_draft: false,
            review: ReviewState::Awaiting,
            checks: None,
            comments: 0,
            additions: 0,
            deletions: 0,
            changed_files: 0,
            head_oid: String::new(),
            turn: None,
            conflicts: false,
            merge_state: String::new(),
            base: "main".to_string(),
            head: format!("branch-{number}"),
            cross_repo: false,
            default_branch: "main".to_string(),
        }
    }

    fn group(title: &str, numbers: &[u64], collapsed: bool) -> Group {
        Group {
            title: title.to_string(),
            total: numbers.len() as u64,
            prs: numbers.iter().copied().map(pr).collect(),
            collapsed,
        }
    }

    fn app_with(groups: Vec<Group>) -> App {
        let mut app = App::new();
        app.groups = groups;
        app
    }

    #[test]
    fn a_pr_opened_from_the_inbox_keeps_its_row_for_the_header() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            view(&app).summary.as_ref().map(|summary| summary.number),
            Some(7)
        );
        app.handle_key(key(KeyCode::Char('r')));
        assert!(view(&app).summary.is_some(), "a reload keeps it");
    }

    /// A PR on `base` whose own branch is `head`.
    fn stacked(number: u64, base: &str, head: &str) -> PrSummary {
        PrSummary {
            base: base.to_string(),
            head: head.to_string(),
            ..pr(number)
        }
    }

    /// Group A, newest first: 3 sits on 2, 2 on 1, and 1 on `feature/x`; 9 stands alone.
    fn stack_group() -> Group {
        Group {
            title: "A".to_string(),
            total: 4,
            prs: vec![
                stacked(2, "a", "b"),
                pr(9),
                stacked(3, "b", "c"),
                stacked(1, "feature/x", "a"),
            ],
            collapsed: false,
        }
    }

    #[test]
    fn a_stack_folds_into_one_row_where_its_newest_pr_was() {
        let app = app_with(vec![stack_group()]);
        assert_eq!(
            app.rows(),
            [Row::Header(0), Row::Stack(0, 0), Row::Pr(0, 1)]
        );
    }

    #[test]
    fn enter_unfolds_a_stack_bottom_first_and_space_folds_it_from_a_member() {
        let mut app = app_with(vec![stack_group()]);
        app.list_state.select(Some(1));
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "Enter on a stack opens no PR"
        );
        assert_eq!(
            app.rows(),
            [
                Row::Header(0),
                Row::Stack(0, 0),
                Row::Pr(0, 3),
                Row::Pr(0, 0),
                Row::Pr(0, 2),
                Row::Pr(0, 1)
            ]
        );
        app.list_state.select(Some(3));
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(
            !app.groups[0].collapsed,
            "Space folds the stack, not the group"
        );
        assert_eq!(app.selected_row(), Some(Row::Stack(0, 0)));
        assert_eq!(app.rows().len(), 3);
    }

    #[test]
    fn rails_need_every_pr_of_the_stack_in_the_group() {
        // 1 forks into 2..3 and 4.
        let forked = || {
            vec![
                stacked(1, "main", "a"),
                stacked(2, "a", "b"),
                stacked(3, "b", "c"),
                stacked(4, "a", "d"),
            ]
        };
        let group = |prs: Vec<PrSummary>| Group {
            title: "A".to_string(),
            total: prs.len() as u64,
            prs,
            collapsed: false,
        };
        let links: Vec<Link> = forked().iter().map(Link::from_summary).collect();
        let whole = |app: &App| {
            let index = app.stack_index();
            app.stack_whole_in(0, &index.stacks[0])
        };

        let mut app = app_with(vec![group(forked())]);
        app.set_open_links("acme/app".to_string(), Ok(links.clone()));
        assert!(whole(&app), "every PR is here");
        app.inbox_filter = "acme/app#4".to_string();
        assert!(!whole(&app), "a filter that hides some is partial");

        let mut partial = forked();
        partial.remove(2);
        let mut app = app_with(vec![group(partial)]);
        app.set_open_links("acme/app".to_string(), Ok(links));
        assert!(!whole(&app), "#3 is in another group or none");
    }

    #[test]
    fn unfolding_a_stack_in_one_group_leaves_it_folded_in_another() {
        let other = Group {
            title: "B".to_string(),
            ..stack_group()
        };
        let mut app = app_with(vec![stack_group(), other]);
        let stack_row = |app: &App, group: usize| {
            app.rows()
                .iter()
                .position(|row| matches!(row, Row::Stack(found, _) if *found == group))
                .unwrap()
        };
        app.list_state.select(Some(stack_row(&app, 0)));
        app.handle_key(key(KeyCode::Char(' ')));
        let unfolded = |app: &App, group: usize| {
            app.rows()
                .iter()
                .any(|row| matches!(row, Row::Pr(found, _) if *found == group))
        };
        assert!(unfolded(&app, 0), "the group you pressed in");
        let loose_rows_in_b = app
            .rows()
            .iter()
            .filter(|row| matches!(row, Row::Pr(1, _)))
            .count();
        assert_eq!(
            loose_rows_in_b, 1,
            "B shows its folded stack and PR 9 alone"
        );
    }

    #[test]
    fn a_stack_stays_unfolded_across_a_refresh() {
        let mut app = app_with(vec![stack_group()]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(stack_group()), Utc::now());
        assert_eq!(app.rows().len(), 6);
    }

    #[test]
    fn a_filter_shows_a_match_inside_a_folded_stack() {
        let mut app = app_with(vec![stack_group()]);
        app.inbox_filter = "PR 3".to_string();
        assert_eq!(app.rows(), [Row::Header(0), Row::Pr(0, 2)]);
        app.inbox_filter = "PR".to_string();
        assert_eq!(app.rows().len(), 6, "a filter unfolds the stack");
    }

    #[test]
    fn a_lone_member_in_a_group_stays_a_plain_row() {
        let mut app = app_with(vec![
            stack_group(),
            Group {
                title: "B".to_string(),
                total: 1,
                prs: vec![stacked(3, "b", "c")],
                collapsed: false,
            },
        ]);
        assert_eq!(app.rows()[3..], [Row::Header(1), Row::Pr(1, 0)]);
        let index = app.stack_index();
        assert_eq!(
            index.place("acme/app", 3).map(|place| place.position),
            Some(3)
        );
        app.list_state.select(Some(4));
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(
            app.groups[1].collapsed,
            "with no stack row, Space folds the group"
        );
    }

    /// A background fetch of the one group, with PR 1 updated and PR 3 new.
    fn tick(app: &mut App) -> u64 {
        let generation = app.start_background();
        let mut moved = app.groups[0].prs[0].clone();
        moved.updated_at += chrono::Duration::minutes(5);
        let group = Group {
            prs: vec![moved, app.groups[0].prs[1].clone(), pr(3)],
            ..app.groups[0].clone()
        };
        app.set_group(generation, 0, Ok(group), Utc::now());
        generation
    }

    fn numbers(app: &App) -> Vec<u64> {
        app.groups[0].prs.iter().map(|row| row.number).collect()
    }

    #[test]
    fn a_tick_on_an_idle_inbox_shows_at_once() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        let now = std::time::Instant::now();
        app.note_input(now);
        tick(&mut app);
        app.settle_background(now + std::time::Duration::from_secs(11));
        assert_eq!(numbers(&app), [1, 2, 3]);
        assert_eq!(app.staged_changes(), None);
    }

    #[test]
    fn a_tick_while_you_use_the_inbox_waits_and_says_how_many_changed() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        let now = std::time::Instant::now();
        app.note_input(now);
        tick(&mut app);
        app.settle_background(now + std::time::Duration::from_secs(2));
        assert_eq!(numbers(&app), [1, 2], "no row moves under you");
        assert_eq!(app.staged_changes(), Some(2), "1 moved and 3 is new");
        app.settle_background(now + std::time::Duration::from_secs(60));
        assert_eq!(
            numbers(&app),
            [1, 2],
            "the rows wait for r or a screen change"
        );

        // r fetches again and drops what waited.
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        app.start_inbox(&configs);
        assert_eq!(app.staged_changes(), None);
    }

    #[test]
    fn a_tick_while_you_read_a_pr_shows_when_you_go_back() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        tick(&mut app);
        app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert_eq!(numbers(&app), [1, 2], "reading a PR holds the inbox");
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(numbers(&app), [1, 2, 3], "the screen change shows them");
        assert_eq!(
            app.selected_pr().map(|row| row.number),
            Some(1),
            "the selection stays"
        );
    }

    #[test]
    fn a_tick_keeps_the_error_you_are_reading() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        app.error = Some("Viewed not saved for a.rs".to_string());
        let generation = app.start_background();
        app.set_group(generation, 0, Err("timeout".to_string()), Utc::now());
        app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert_eq!(app.error.as_deref(), Some("Viewed not saved for a.rs"));
        assert_eq!(numbers(&app), [1, 2], "a failed group keeps its rows");
    }

    #[test]
    fn the_open_pr_says_when_the_inbox_shows_new_commits() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let generation = app.start_background();
        let pushed = PrSummary {
            head_oid: "pushed".to_string(),
            updated_at: pr(1).updated_at + chrono::Duration::minutes(5),
            ..pr(1)
        };
        let group = Group {
            prs: vec![pushed, pr(2)],
            ..app.groups[0].clone()
        };
        app.set_group(generation, 0, Ok(group), Utc::now());
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(view.outdated, Some("new commits on GitHub, r reloads"));
    }

    #[test]
    fn a_tick_after_the_first_fetch_reuses_its_links() {
        let mut app = App::new();
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(stack_group()), Utc::now());
        assert_eq!(app.take_links_requests(), ["acme/app"]);
        let links = stack_group().prs.iter().map(Link::from_summary).collect();
        app.set_open_links("acme/app".to_string(), Ok(links));
        app.start_background();
        assert!(
            app.take_links_requests().is_empty(),
            "the tick just started"
        );
    }

    #[test]
    fn one_fetch_asks_for_a_repo_once_while_its_groups_land() {
        let mut app = app_with(vec![stack_group(), group("B", &[], false)]);
        let configs: Vec<GroupConfig> = ["A", "B"]
            .iter()
            .map(|title| GroupConfig {
                title: title.to_string(),
                query: String::new(),
                collapsed: false,
            })
            .collect();
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(stack_group()), Utc::now());
        assert_eq!(app.take_links_requests(), ["acme/app"]);
        let more = Group {
            title: "B".to_string(),
            total: 1,
            prs: vec![stacked(7, "c", "d")],
            collapsed: false,
        };
        app.set_group(generation, 1, Ok(more), Utc::now());
        assert!(
            app.take_links_requests().is_empty(),
            "a second group of the same fetch asks nothing"
        );
        app.start_background();
        assert!(
            app.take_links_requests().is_empty(),
            "the rows of the whole fetch count, not the first group's"
        );
    }

    #[test]
    fn a_tick_reuses_the_links_of_a_repo_whose_rows_did_not_move() {
        let mut app = app_with(vec![stack_group()]);
        assert_eq!(app.take_links_requests(), ["acme/app"]);
        let links = stack_group().prs.iter().map(Link::from_summary).collect();
        app.set_open_links("acme/app".to_string(), Ok(links));
        let generation = app.start_background();
        app.set_group(generation, 0, Ok(stack_group()), Utc::now());
        app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert!(app.take_links_requests().is_empty(), "nothing moved");

        // A row of the repo on a new base asks again.
        let generation = app.start_background();
        let mut moved = stack_group();
        moved.prs[1] = stacked(9, "c", "d");
        app.set_group(generation, 0, Ok(moved), Utc::now());
        app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert_eq!(app.take_links_requests(), ["acme/app"]);

        // Unchanged rows still ask again after a few ticks, for PRs outside the inbox.
        for _ in 0..LINKS_REUSE_TICKS {
            let generation = app.start_background();
            let mut moved = stack_group();
            moved.prs[1] = stacked(9, "c", "d");
            app.set_group(generation, 0, Ok(moved), Utc::now());
            app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        }
        assert_eq!(app.take_links_requests(), ["acme/app"]);
    }

    #[test]
    fn open_prs_are_fetched_once_for_a_repo_with_a_stacked_row() {
        let mut app = app_with(vec![Group {
            title: "A".to_string(),
            total: 2,
            prs: vec![
                pr(1),
                PrSummary {
                    repo: "acme/lib".to_string(),
                    ..stacked(2, "feature/x", "y")
                },
            ],
            collapsed: false,
        }]);
        assert_eq!(app.take_links_requests(), ["acme/lib"]);
        assert!(
            app.take_links_requests().is_empty(),
            "a fetch in flight goes once"
        );
    }

    #[test]
    fn open_prs_link_a_member_the_inbox_did_not_load() {
        // Only 1 and 3 are in the inbox; 2, between them, comes from the repo's open PRs.
        let mut app = app_with(vec![Group {
            title: "A".to_string(),
            total: 2,
            prs: vec![stacked(3, "b", "c"), stacked(1, "main", "a")],
            collapsed: false,
        }]);
        assert_eq!(app.rows(), [Row::Header(0), Row::Pr(0, 0), Row::Pr(0, 1)]);
        let links = [
            stacked(1, "main", "a"),
            stacked(2, "a", "b"),
            stacked(3, "b", "c"),
        ]
        .iter()
        .map(Link::from_summary)
        .collect();
        app.set_open_links("acme/app".to_string(), Ok(links));
        assert_eq!(app.rows(), [Row::Header(0), Row::Stack(0, 0)]);
        let index = app.stack_index();
        assert_eq!(
            index.place("acme/app", 3).map(|place| place.position),
            Some(3)
        );
    }

    #[test]
    fn a_refresh_asks_again_and_keeps_the_last_links_meanwhile() {
        let mut app = app_with(vec![stack_group()]);
        let complete = |app: &App| app.stack_index().stacks.iter().all(|found| found.complete);
        assert!(!complete(&app), "rows alone may miss a PR in the middle");
        assert_eq!(app.take_links_requests(), ["acme/app"]);
        let links = stack_group().prs.iter().map(Link::from_summary).collect();
        app.set_open_links("acme/app".to_string(), Ok(links));
        assert!(complete(&app));
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(stack_group()), Utc::now());
        assert!(complete(&app), "the last answer stays until the next one");
        assert_eq!(
            app.take_links_requests(),
            ["acme/app"],
            "a refresh asks again"
        );
        app.set_open_links("acme/app".to_string(), Err("timeout".to_string()));
        assert!(complete(&app), "a failed refresh keeps the last answer");
    }

    #[test]
    fn a_failed_fetch_of_open_prs_says_why() {
        let mut app = app_with(vec![stack_group()]);
        app.set_open_links("acme/app".to_string(), Err("rate limited".to_string()));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("rate limited"))
        );
        assert_eq!(
            app.rows().len(),
            3,
            "the stack still links from the inbox rows"
        );
    }

    #[test]
    fn braces_open_the_pr_below_or_above_in_the_stack() {
        let mut app = app_with(vec![stack_group()]);
        let pr = |number| PrRef {
            repo: "acme/app".to_string(),
            number,
        };
        app.open_pr(pr(2), None);
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(
            view.stack.as_ref().map(|found| found.stack.members.len()),
            Some(3)
        );
        let above = app.handle_key(key(KeyCode::Char('}')));
        assert!(matches!(above, Some(Action::FetchDetail(opened)) if opened == pr(3)));
        app.handle_key(key(KeyCode::Char('{')));
        let below = app.handle_key(key(KeyCode::Char('{')));
        assert!(matches!(below, Some(Action::FetchDetail(opened)) if opened == pr(1)));
        assert!(app.handle_key(key(KeyCode::Char('{'))).is_none());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("below"))
        );
    }

    #[test]
    fn collapsed_groups_show_only_their_header() {
        let app = app_with(vec![group("A", &[1, 2], false), group("B", &[3], true)]);
        assert_eq!(
            app.rows(),
            [Row::Header(0), Row::Pr(0, 0), Row::Pr(0, 1), Row::Header(1)]
        );
    }

    #[test]
    fn selection_stops_at_both_ends() {
        let mut app = app_with(vec![group("A", &[1], false)]);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.list_state.selected(), Some(0));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn enter_on_a_header_folds_the_group() {
        let mut app = app_with(vec![group("A", &[1], false)]);
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.groups[0].collapsed);
    }

    #[test]
    fn folding_from_a_pr_row_selects_its_header() {
        let mut app = app_with(vec![group("A", &[1], false), group("B", &[2, 3], false)]);
        app.list_state.select(Some(4)); // B's second PR
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(app.groups[1].collapsed);
        assert_eq!(app.selected_row(), Some(Row::Header(1)));
    }

    #[test]
    fn enter_on_a_pr_opens_detail_and_requests_it() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, Some(Action::FetchDetail(ref pr)) if pr.number == 7));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(view.tab, Tab::Overview);
        assert!(matches!(app.screen, Screen::Detail(_)));
        app.handle_key(key(KeyCode::Char('h')));
        assert!(matches!(app.screen, Screen::Inbox));
    }

    #[test]
    fn opening_a_previewed_pr_uses_the_preview_as_its_detail() {
        let detail = crate::model::tests::sample_detail();
        let reference = detail.summary.reference();
        let mut app = app_with(vec![group("A", &[detail.summary.number], false)]);
        app.groups[0].prs[0] = detail.summary.clone();
        app.set_preview(reference.clone(), Ok(Box::new(detail.clone())));
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert!(
            view.detail.as_ref().is_some_and(Result::is_ok),
            "shown at once"
        );
        assert!(
            app.take_preloaded(&reference).detail,
            "the first load skips the detail"
        );
        assert!(
            !app.take_preloaded(&reference).detail,
            "a later load fetches it"
        );

        // A row newer than the preview opens without it.
        app.handle_key(key(KeyCode::Char('h')));
        app.groups[0].prs[0].updated_at = detail.summary.updated_at + chrono::Duration::minutes(1);
        app.handle_key(key(KeyCode::Enter));
        assert!(
            !app.take_preloaded(&reference).detail,
            "a stale preview is not used"
        );
    }

    /// An inbox with the sample PR, opened from its row with load 1 running.
    fn opened_sample() -> (App, PrRef) {
        let detail = crate::model::tests::sample_detail();
        let reference = detail.summary.reference();
        let mut app = app_with(vec![group("A", &[detail.summary.number], false)]);
        app.groups[0].prs[0] = detail.summary.clone();
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let load = app.start_load(&reference).unwrap();
        app.set_loaded_detail(&reference, load, Ok(detail));
        (app, reference)
    }

    /// Loads the sample activity as if its fetch started an hour after the PR moved.
    fn load_activity(app: &mut App, reference: &PrRef) {
        let load = app.start_load(reference).unwrap();
        let Screen::Detail(view) = &mut app.screen else {
            panic!("expected detail screen")
        };
        view.load_started = app.groups[0].prs[0].updated_at + chrono::Duration::hours(1);
        let activity = crate::model::tests::sample_activity();
        app.set_loaded_activity(reference, load, Ok(activity));
    }

    #[test]
    fn reopening_an_unchanged_pr_shows_its_activity_without_a_fetch() {
        let (mut app, reference) = opened_sample();
        load_activity(&mut app, &reference);
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Enter));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert!(view.activity.as_ref().is_some_and(Result::is_ok), "at once");
        let preloaded = app.take_preloaded(&reference);
        assert!(preloaded.activity && preloaded.detail, "{preloaded:?}");

        // A row that moved since opens without the kept activity.
        app.handle_key(key(KeyCode::Char('h')));
        app.groups[0].prs[0].updated_at += chrono::Duration::hours(2);
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.take_preloaded(&reference).activity);
    }

    #[test]
    fn your_write_drops_the_kept_activity() {
        let (mut app, reference) = opened_sample();
        load_activity(&mut app, &reference);
        finish_write(&mut app, &reference, Ok(()));
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Enter));
        assert!(
            !app.take_preloaded(&reference).activity,
            "your comment may not move the row"
        );
    }

    #[test]
    fn reopening_the_same_commits_shows_the_files_as_you_left_them() {
        let (mut app, reference) = opened_sample();
        let mut file = crate::model::ChangedFile {
            path: "a.rs".to_string(),
            additions: 1,
            deletions: 0,
            change: "modified".to_string(),
            viewed: crate::model::ViewedState::Unviewed,
        };
        app.set_files(&reference, Ok(vec![file.clone()]));
        if let Screen::Detail(view) = &mut app.screen
            && let Some(Ok(files)) = view.files.as_mut()
        {
            files[0].viewed = crate::model::ViewedState::Viewed;
        }
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Enter));
        let load = app.start_load(&reference).unwrap();
        app.set_loaded_detail(&reference, load, Ok(crate::model::tests::sample_detail()));
        if let Screen::Detail(view) = &mut app.screen {
            view.tab = Tab::Files;
        }
        assert_eq!(app.take_files_request(), None, "no fetch");
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        file.viewed = crate::model::ViewedState::Viewed;
        assert_eq!(view.loaded_files(), Some(&vec![file]));
    }

    #[test]
    fn moving_to_another_pr_in_the_stack_keeps_the_files() {
        let (mut app, reference) = opened_sample();
        let file = crate::model::ChangedFile {
            path: "a.rs".to_string(),
            additions: 1,
            deletions: 0,
            change: "modified".to_string(),
            viewed: crate::model::ViewedState::Viewed,
        };
        app.set_files(&reference, Ok(vec![file.clone()]));
        // } opens the next PR up; { comes back.
        app.open_stack_member(reference.number + 1);
        app.open_stack_member(reference.number);
        let load = app.start_load(&reference).unwrap();
        app.set_loaded_detail(&reference, load, Ok(crate::model::tests::sample_detail()));
        if let Screen::Detail(view) = &mut app.screen {
            view.tab = Tab::Files;
        }
        assert_eq!(app.take_files_request(), None, "no fetch");
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(view.loaded_files(), Some(&vec![file]));
    }

    #[test]
    fn a_fetched_detail_updates_its_inbox_rows_in_place() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        let mut detail = crate::model::tests::sample_detail();
        detail.summary = PrSummary {
            title: "renamed".to_string(),
            updated_at: app.groups[0].prs[1].updated_at + chrono::Duration::minutes(1),
            ..app.groups[0].prs[1].clone()
        };
        let reference = detail.summary.reference();
        app.set_preview(reference.clone(), Ok(Box::new(detail.clone())));
        assert_eq!(app.groups[0].prs[1].title, "renamed");
        assert_eq!(app.groups[0].prs[0].number, 1, "rows keep their places");

        // An older fetch never rolls a row back.
        let older = PrSummary {
            title: "old".to_string(),
            updated_at: detail.summary.updated_at - chrono::Duration::hours(1),
            ..detail.summary.clone()
        };
        detail.summary = older;
        app.set_preview(reference, Ok(Box::new(detail)));
        assert_eq!(app.groups[0].prs[1].title, "renamed");
    }

    #[test]
    fn the_preview_fetches_once_the_selection_rests() {
        let mut app = app_with(vec![group("A", &[1, 2], false)]);
        app.preview_shown = true;
        app.list_state.select(Some(1));
        let start = std::time::Instant::now();
        let after = |millis: u64| start + std::time::Duration::from_millis(millis);
        assert_eq!(
            app.take_preview_request(start),
            None,
            "the selection just arrived"
        );
        assert_eq!(app.take_preview_request(after(100)), None);
        let first = app
            .take_preview_request(after(300))
            .expect("rested long enough");
        assert_eq!(first.number, 1);
        assert_eq!(
            app.take_preview_request(after(700)),
            None,
            "already fetching"
        );

        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.take_preview_request(after(800)), None);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(
            app.take_preview_request(after(900)),
            None,
            "back on a PR still fetching"
        );
        app.set_preview(first, Err("boom".to_string()));
        assert_eq!(
            app.take_preview_request(after(1300)),
            None,
            "a failure waits for r"
        );
        app.cache.forget_failures();
        assert_eq!(app.take_preview_request(after(1400)), None);
        assert!(
            app.take_preview_request(after(1800)).is_some(),
            "r retries it"
        );

        // A row with a preview between two visits to one without.
        let second = app.take_preview_request(after(1800)).map(|pr| pr.number);
        assert_eq!(second, None, "PR 1 is fetching, so nothing");
        app.set_preview(app.selected_pr().unwrap().reference(), Err("x".into()));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.take_preview_request(after(1900)), None);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(
            app.take_preview_request(after(5000)),
            None,
            "back on a failed row"
        );

        app.preview_shown = false;
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.take_preview_request(after(2000)), None);
        assert_eq!(
            app.take_preview_request(after(2400)),
            None,
            "a narrow inbox fetches nothing"
        );
    }

    #[test]
    fn slash_filters_the_inbox_by_repo_number_author_or_title_as_you_type() {
        let mut app = app_with(vec![group("A", &[1, 2, 3], false)]);
        app.groups[0].prs[1].repo = "acme/Web".to_string();
        app.groups[0].prs[2].author = "webster".to_string();
        app.list_state.select(Some(3));
        app.handle_key(key(KeyCode::Char('/')));
        for character in "WEB".chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
        let shown = |app: &App| {
            app.rows()
                .into_iter()
                .filter_map(|row| match row {
                    Row::Pr(_, index) => Some(app.groups[0].prs[index].number),
                    Row::Header(_) | Row::Stack(..) => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&app), [2, 3], "a repo or an author, any case");
        assert_eq!(
            app.list_state.selected(),
            Some(2),
            "the cursor stays on a row"
        );
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.inbox_filter, "WEB");
        assert_eq!(shown(&app), [2, 3], "enter keeps it");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(shown(&app), [1, 2, 3], "esc clears it");
        assert_eq!(
            app.selected_pr().map(|pr| pr.number),
            Some(3),
            "on the same PR"
        );
        app.groups[0].prs[0].title = "Fix the Login page".to_string();
        app.inbox_filter = "login".to_string();
        assert_eq!(shown(&app), [1], "a title");
        app.inbox_filter = "#3".to_string();
        assert_eq!(shown(&app), [3], "a number");

        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.prompt.is_none());
        assert_eq!(shown(&app), [1, 2, 3], "esc in the prompt clears it too");
    }

    #[test]
    fn tab_completes_the_inbox_filter_from_the_inbox_only() {
        let mut app = app_with(vec![group("A", &[7, 12], false)]);
        app.workspace_dirs = vec!["~/Work".to_string()];
        app.set_clone_repos(vec!["acme/tools".to_string()]);
        let ghost = |app: &App| app.prompt.as_ref().unwrap().suggestion();
        let action = app.handle_key(key(KeyCode::Char('/')));
        assert!(action.is_none(), "the filter reads no clones");
        type_text(&mut app, "AP");
        assert_eq!(ghost(&app).as_deref(), Some("p"), "the name, not the owner");
        app.handle_key(key(KeyCode::Tab));
        type_text(&mut app, "#1");
        assert_eq!(ghost(&app).as_deref(), Some("2"));
        app.handle_key(key(KeyCode::Esc));
        type_text(&mut app, "/too");
        assert_eq!(ghost(&app), None, "a clone is not in the inbox");
    }

    #[test]
    fn ctrl_l_completes_the_inbox_and_the_clones_and_opens_a_bare_name() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.workspace_dirs = vec!["~/Work".to_string()];
        let ghost = |app: &App| app.prompt.as_ref().unwrap().suggestion();
        let ctrl_l = |app: &mut App| app.handle_key(with_modifier('l', KeyModifiers::CONTROL));
        assert!(matches!(ctrl_l(&mut app), Some(Action::CloneRepos)));
        type_text(&mut app, "app#");
        assert_eq!(ghost(&app).as_deref(), Some("7"), "the inbox's PRs");
        app.set_clone_repos(vec!["acme/tools".to_string(), "other/tools".to_string()]);
        app.prompt.as_mut().unwrap().text = "too".to_string();
        assert_eq!(
            ghost(&app).as_deref(),
            Some("ls"),
            "words reach the open box"
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(ctrl_l(&mut app).is_none(), "the clones are read once");

        app.prompt.as_mut().unwrap().text = "tools#42".to_string();
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let error = app
            .prompt
            .as_ref()
            .unwrap()
            .error
            .clone()
            .unwrap_or_default();
        assert!(error.contains("acme/tools, other/tools"), "{error}");

        app.prompt.as_mut().unwrap().text = "app#42".to_string();
        let action = app.handle_key(key(KeyCode::Enter));
        let opened = PrRef {
            repo: "acme/app".to_string(),
            number: 42,
        };
        assert!(matches!(action, Some(Action::FetchDetail(ref pr)) if *pr == opened));
    }

    #[test]
    fn leaving_a_pr_marks_it_seen_with_its_fresh_row() {
        let mut detail = crate::model::tests::sample_detail();
        let mut app = app_with(vec![group("A", &[detail.summary.number], false)]);
        let reference = detail.summary.reference();
        app.groups[0].prs[0] = PrSummary {
            comments: 1,
            head_oid: "old".to_string(),
            ..detail.summary.clone()
        };
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        // You comment and the PR loads again.
        detail.summary.comments = 2;
        detail.summary.head_oid = "old".to_string();
        app.set_detail(&reference, Ok(detail));
        app.handle_key(key(KeyCode::Char('h')));

        let row = &app.groups[0].prs[0];
        assert_eq!(row.comments, 2, "the inbox shows the fresh row");
        assert!(!app.seen.is_new(row), "your own comment is not news");
        let pushed = PrSummary {
            head_oid: "new".to_string(),
            ..row.clone()
        };
        assert!(app.seen.is_new(&pushed));
    }

    #[test]
    fn your_comment_is_not_news_when_you_leave_before_the_reload() {
        let detail = crate::model::tests::sample_detail();
        let mut app = app_with(vec![group("A", &[detail.summary.number], false)]);
        let reference = detail.summary.reference();
        app.groups[0].prs[0] = detail.summary.clone();
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        app.set_detail(&reference, Ok(detail.clone()));
        // You comment, then leave before the PR loads again.
        finish_write(&mut app, &reference, Ok(()));
        app.handle_key(key(KeyCode::Char('h')));

        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let commented = PrSummary {
            comments: detail.summary.comments + 1,
            ..detail.summary.clone()
        };
        let fetched = |app: &mut App, row: &PrSummary| {
            let generation = app.start_inbox(&configs);
            let mut fresh = group("A", &[row.number], false);
            fresh.prs[0] = row.clone();
            app.set_group(generation, 0, Ok(fresh), Utc::now());
        };
        fetched(&mut app, &commented);
        assert!(!app.seen.is_new(&app.groups[0].prs[0]), "your own comment");

        let replied = PrSummary {
            comments: commented.comments + 1,
            ..commented.clone()
        };
        fetched(&mut app, &replied);
        assert!(
            app.seen.is_new(&app.groups[0].prs[0]),
            "a reply after that is news"
        );
    }

    #[test]
    fn a_held_tick_never_rolls_back_the_row_your_comment_moved() {
        let detail = crate::model::tests::sample_detail();
        let mut app = app_with(vec![group("A", &[detail.summary.number], false)]);
        let reference = detail.summary.reference();
        app.groups[0].prs[0] = detail.summary.clone();
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        app.set_detail(&reference, Ok(detail.clone()));
        // A tick lands while you read, with the PR as it was before your comment.
        let generation = app.start_background();
        let mut before = group("A", &[detail.summary.number], false);
        before.prs[0] = detail.summary.clone();
        app.set_group(generation, 0, Ok(before), Utc::now());
        app.settle_background(std::time::Instant::now());
        // You comment, and the PR reloads with it.
        finish_write(&mut app, &reference, Ok(()));
        let commented = PrSummary {
            comments: detail.summary.comments + 1,
            updated_at: detail.summary.updated_at + chrono::Duration::minutes(1),
            ..detail.summary.clone()
        };
        let load = app.start_load(&reference).unwrap();
        let reloaded = PrDetail {
            summary: commented.clone(),
            ..detail.clone()
        };
        app.set_loaded_detail(&reference, load, Ok(reloaded));
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(
            app.groups[0].prs[0].comments, commented.comments,
            "the older tick row does not replace the newer one"
        );

        // The next fetch brings the same comment: it is yours, so it is not news.
        let generation = app.start_background();
        let mut after = group("A", &[commented.number], false);
        after.prs[0] = commented.clone();
        app.set_group(generation, 0, Ok(after), Utc::now());
        app.settle_background(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert!(!app.seen.is_new(&app.groups[0].prs[0]), "your own comment");
    }

    #[test]
    fn a_late_detail_for_another_pr_is_ignored() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let other = PrRef {
            repo: "acme/app".to_string(),
            number: 8,
        };
        app.set_detail(&other, Err("boom".to_string()));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert!(view.detail.is_none());
    }

    #[test]
    fn refresh_keeps_fold_state_and_clamps_selection() {
        let mut app = app_with(vec![group("A", &[1, 2, 3], true)]);
        app.groups[0].collapsed = false;
        app.list_state.select(Some(3));
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: true,
        }];
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(group("A", &[1], true)), Utc::now());
        assert!(!app.groups[0].collapsed);
        assert_eq!(app.list_state.selected(), Some(1));
    }

    #[test]
    fn groups_fill_in_any_order_and_an_old_fetch_is_dropped() {
        let mut app = App::new();
        let configs: Vec<GroupConfig> = ["A", "B"]
            .iter()
            .map(|title| GroupConfig {
                title: title.to_string(),
                query: String::new(),
                collapsed: false,
            })
            .collect();
        let old = app.start_inbox(&configs);
        let current = app.start_inbox(&configs);
        app.set_group(old, 0, Ok(group("A", &[99], false)), Utc::now());
        assert!(
            app.groups[0].prs.is_empty(),
            "a result from the older fetch was used"
        );
        app.set_group(current, 1, Ok(group("B", &[2], false)), Utc::now());
        assert!(app.loading, "group A is still loading");
        assert_eq!(app.group_loading, [true, false]);
        app.set_group(current, 0, Err("timeout".to_string()), Utc::now());
        assert!(!app.loading);
        assert_eq!(app.error.as_deref(), Some("A: timeout"));
    }

    #[test]
    fn a_group_arriving_above_keeps_the_selected_pr() {
        let mut app = app_with(vec![group("A", &[1], false), group("B", &[5, 6], false)]);
        let configs: Vec<GroupConfig> = ["A", "B"]
            .iter()
            .map(|title| GroupConfig {
                title: title.to_string(),
                query: String::new(),
                collapsed: false,
            })
            .collect();
        app.list_state.select(Some(4));
        assert_eq!(app.selected_pr().unwrap().number, 6);
        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(group("A", &[1, 2, 3], false)), Utc::now());
        assert_eq!(app.selected_pr().unwrap().number, 6);
    }

    #[test]
    fn question_mark_shows_the_key_list_and_any_key_closes_it() {
        let mut app = app_with(vec![group("A", &[1], false)]);
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        assert!(
            app.handle_key(key(KeyCode::Char('q'))).is_none(),
            "q closes the list, it does not quit"
        );
        assert!(!app.show_help);
    }

    #[test]
    fn the_wheel_scrolls_the_pane_under_the_pointer() {
        let files = vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ];
        let (mut app, _) = files_tab(files);
        if let Screen::Detail(view) = &mut app.screen {
            view.diff_left = 40;
        }
        app.handle_scroll(60, 1);
        assert_eq!(
            view(&app).selected_file(),
            Some(0),
            "the wheel over the diff keeps the file"
        );
        assert_eq!(view(&app).diff_scroll, 3);
        let names: Vec<String> = (0..10).map(|index| format!("f{index}.md")).collect();
        let many = names
            .iter()
            .map(|name| file(name, ViewedState::Unviewed))
            .collect();
        let (mut app, _) = files_tab(many);
        if let Screen::Detail(view) = &mut app.screen {
            view.diff_left = 40;
            view.file_list_height = 4;
        }
        app.handle_scroll(10, 1);
        assert_eq!(
            view(&app).selected_file(),
            Some(0),
            "the wheel over the list keeps the file"
        );
        assert_eq!(view(&app).file_list_top, Some(3));
        app.handle_scroll(10, 1);
        app.handle_scroll(10, 1);
        assert_eq!(
            view(&app).file_list_top,
            Some(6),
            "it stops with the last row at the bottom"
        );
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(
            view(&app).file_list_top,
            None,
            "a key brings the list back to the file"
        );
        assert_eq!(view(&app).selected_file(), Some(1));
    }

    #[test]
    fn shift_h_and_l_scroll_the_diff_sideways_and_h_still_goes_back() {
        let (mut app, _) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        if let Screen::Detail(view) = &mut app.screen {
            view.diff_width = 80;
        }
        assert!(view(&app).diff_wrap, "long lines wrap by default");
        app.handle_key(key(KeyCode::Char('w')));
        app.handle_key(key(KeyCode::Char('L')));
        app.handle_key(key(KeyCode::Char('L')));
        assert_eq!(view(&app).diff_shift, 40);
        app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(view(&app).diff_shift, 20);
        assert!(matches!(app.screen, Screen::Detail(_)));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(view(&app).diff_shift, 0);
        app.handle_key(key(KeyCode::Char('h')));
        assert!(matches!(app.screen, Screen::Inbox), "wrapped, h goes back");
    }

    #[test]
    fn the_wheel_on_the_overview_jumps_cards_and_reads_long_ones_by_chunk() {
        use crate::markdown::TextRow;
        let (mut app, _) = files_tab(Vec::new());
        let Screen::Detail(view) = &mut app.screen else {
            unreachable!()
        };
        let mut rows: Vec<TextRow> = (0..120)
            .map(|_| TextRow::plain(ratatui::text::Line::from("text")))
            .collect();
        for anchor in [0, 5, 100] {
            rows[anchor] = TextRow::anchor(ratatui::text::Line::from("card"));
        }
        view.tab = Tab::Overview;
        view.overview = Some(OverviewLayout {
            width: 60,
            rows,
            images: Vec::new(),
        });
        view.page = 30;
        let mut cursors = Vec::new();
        for _ in 0..4 {
            app.handle_scroll(1, 1);
            cursors.push(view_cursor(&app));
        }
        assert_eq!(
            cursors,
            vec![5, 15, 25, 35],
            "a near card is one tick, a long one goes by thirds"
        );
        app.handle_scroll(1, -1);
        assert_eq!(
            view_cursor(&app),
            25,
            "the card top is off screen, so going back reads by thirds too"
        );
    }

    fn overview_with_anchors(app: &mut App, total: usize, anchors: &[usize]) {
        use crate::markdown::TextRow;
        let Screen::Detail(view) = &mut app.screen else {
            unreachable!()
        };
        let mut rows: Vec<TextRow> = (0..total)
            .map(|_| TextRow::plain(ratatui::text::Line::from("text")))
            .collect();
        for anchor in anchors {
            rows[*anchor] = TextRow::anchor(ratatui::text::Line::from("card"));
        }
        view.tab = Tab::Overview;
        view.overview = Some(OverviewLayout {
            width: 60,
            rows,
            images: Vec::new(),
        });
        view.page = 30;
    }

    #[test]
    fn j_never_skips_the_rest_of_a_comment_with_the_cursor_low_on_screen() {
        let (mut app, _) = files_tab(Vec::new());
        overview_with_anchors(&mut app, 200, &[0, 50, 150]);
        let Screen::Detail(detail) = &mut app.screen else {
            unreachable!()
        };
        // As after a click near the bottom: the next card is 25 rows down, off screen.
        (detail.cursor, detail.scroll) = (25, 0);
        app.handle_key(key(KeyCode::Char('j')));
        assert!(
            view(&app).scroll <= 29,
            "rows 30 to 49 must show before the next card; the page starts at {}",
            view(&app).scroll
        );
    }

    #[test]
    fn j_through_the_overview_shows_every_row_and_keeps_some_in_common() {
        let (mut app, _) = files_tab(Vec::new());
        overview_with_anchors(&mut app, 300, &[0, 4, 20, 45, 52, 90, 125, 128, 200, 260]);
        let mut seen = vec![false; 300];
        let mut scroll = 0;
        for _ in 0..80 {
            app.handle_key(key(KeyCode::Char('j')));
            let next = view(&app).scroll;
            assert!(next >= scroll, "j never moves the page back");
            assert!(
                next < scroll + 30,
                "screens at {scroll} and {next} share no row"
            );
            scroll = next;
            seen[scroll..scroll + 30]
                .iter_mut()
                .for_each(|row| *row = true);
        }
        assert!(
            seen.iter().all(|row| *row),
            "every row showed at some point"
        );
    }

    #[test]
    fn hunks_fill_in_the_open_pr_and_redraw_its_overview() {
        let (mut app, pr) = files_tab(Vec::new());
        app.set_activity(
            &pr,
            Ok(crate::model::parse_activity(&crate::model::tests::activity_fixture()).unwrap()),
        );
        let code = |app: &App| match &view(app).activity {
            Some(Ok(activity)) => activity
                .timeline
                .iter()
                .flat_map(|comment| &comment.threads)
                .map(|thread| thread.code.len())
                .sum::<usize>(),
            _ => 0,
        };
        assert_eq!(code(&app), 0);
        let mut hunks = std::collections::HashMap::new();
        let line = crate::model::HunkLine {
            number: 12,
            mark: '+',
            text: "x".to_string(),
        };
        hunks.insert("T2".to_string(), vec![line]);
        app.set_hunks(&pr, hunks);
        assert_eq!(code(&app), 1);
        assert!(
            view(&app).overview.is_none(),
            "the overview is laid out again"
        );
    }

    fn view_cursor(app: &App) -> usize {
        view(app).cursor
    }

    #[test]
    fn every_overview_move_scrolls_the_page_until_an_end() {
        use crate::markdown::TextRow;
        let (mut app, _) = files_tab(Vec::new());
        let Screen::Detail(detail) = &mut app.screen else {
            unreachable!()
        };
        detail.tab = Tab::Overview;
        detail.overview = Some(OverviewLayout {
            width: 60,
            rows: (0..200)
                .map(|_| TextRow::plain(ratatui::text::Line::from("text")))
                .collect(),
            images: Vec::new(),
        });
        detail.page = 30;
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(
            (view(&app).cursor, view(&app).scroll),
            (10, 10),
            "with no card ahead, j reads on by a third"
        );
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!((view(&app).cursor, view(&app).scroll), (199, 170));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(
            (view(&app).cursor, view(&app).scroll),
            (189, 160),
            "the first k after G scrolls"
        );
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!((view(&app).cursor, view(&app).scroll), (0, 0));
    }

    #[test]
    fn hunk_starts_are_found_in_each_default_renderer() {
        assert!(is_hunk_start("@@ -254,10 +254,10 @@ Workflow:"));
        assert!(is_hunk_start("─────────────────┐"));
        assert!(is_hunk_start("prompts/a.md --- 2/5 --- Text"));
        assert!(
            !is_hunk_start("────────────────────"),
            "delta's file rule is not a hunk"
        );
        assert!(!is_hunk_start("- a list item --- with dashes"));
        assert!(!is_hunk_start("   and read files via `gh api`."));
    }

    #[test]
    fn the_file_tree_folds_switches_to_flat_and_hides() {
        let files = vec![
            file("src/a.rs", ViewedState::Unviewed),
            file("src/b.rs", ViewedState::Unviewed),
            file("README.md", ViewedState::Unviewed),
        ];
        let (mut app, _) = files_tab(files);
        assert_eq!(
            view(&app).selected_file(),
            Some(0),
            "the cursor starts on a file, not the folder"
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('t')));
        assert!(!view(&app).tree_view);
        assert_eq!(
            view(&app).selected_file(),
            Some(1),
            "switching views keeps the file"
        );
        app.handle_key(key(KeyCode::Char('t')));
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            view(&app).file_rows().len(),
            2,
            "the folded src/ shows as one row"
        );
        app.handle_key(key(KeyCode::Char('z')));
        assert!(view(&app).file_list_hidden);
    }

    #[test]
    fn forgetting_colors_rebuilds_the_diff_and_the_overview() {
        let files = vec![file("a.md", ViewedState::Unviewed)];
        let (mut app, pr) = files_tab(files);
        ready_repo(&mut app, &pr);
        let job = app
            .take_diff_request()
            .expect("the open file asks for its diff");
        app.set_diff(&pr, job.key, crate::highlight::to_text(b"x\n", None));
        assert!(app.take_diff_request().is_none());
        view_mut(&mut app).overview = Some(OverviewLayout {
            width: 60,
            rows: Vec::new(),
            images: Vec::new(),
        });
        app.forget_colors();
        assert!(
            view(&app).overview.is_none(),
            "a new theme lays out the Overview again"
        );
        assert!(
            app.take_diff_request().is_some(),
            "a new theme renders the diff again"
        );
    }

    #[test]
    fn e_in_settings_opens_the_config_file() {
        let mut app = App::new();
        app.handle_key(key(KeyCode::Char(',')));
        let Some(Action::OpenConfig) = app.handle_key(key(KeyCode::Char('e'))) else {
            panic!("e should open the config");
        };
        assert!(app.settings_menu.is_none(), "the panel closes");
    }

    #[test]
    fn settings_edit_the_workspace_and_check_the_days() {
        let mut app = App::new();
        app.workspace_dirs = vec!["~/Work".to_string(), "~/Side".to_string()];
        app.handle_key(key(KeyCode::Char(',')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.setting_value(Setting::Workspace), "~/Work, ~/Side");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.settings_menu.is_none());
        let prompt = app.prompt.as_ref().unwrap();
        assert_eq!(
            (&prompt.kind, prompt.text.as_str()),
            (&PromptKind::Workspace, "~/Work, ~/Side")
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(app.prompt.is_none(), "esc keeps the folder");
        app.handle_key(key(KeyCode::Char(',')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        app.prompt.as_mut().unwrap().text = "soon".to_string();
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.prompt.as_ref().unwrap().error.is_some());
        app.prompt.as_mut().unwrap().text = "14".to_string();
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, Some(Action::SetUpdatedWithin(Some(14)))));
        app.handle_key(key(KeyCode::Char(',')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        app.prompt.as_mut().unwrap().text = " ".to_string();
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, Some(Action::SetUpdatedWithin(None))),
            "empty is no limit"
        );
    }

    /// , then Enter on a settings row.
    fn edit_setting_row(app: &mut App, setting: Setting) -> Option<Action> {
        app.handle_key(key(KeyCode::Char(',')));
        let row = SETTINGS.iter().position(|row| *row == setting).unwrap();
        for _ in 0..row {
            app.handle_key(key(KeyCode::Char('j')));
        }
        app.handle_key(key(KeyCode::Enter))
    }

    #[test]
    fn the_editor_list_offers_the_shell_editor_the_installed_ones_and_a_custom_command() {
        let installed = |program: &str| ["zed", "hx", "nvim"].contains(&program);
        let menu = EditorMenu::new("hx", None, installed);
        let labels: Vec<String> = menu
            .choices
            .iter()
            .map(|choice| match choice {
                EditorChoice::Shell => "shell".to_string(),
                EditorChoice::Known { label, .. } => label.to_string(),
                EditorChoice::Custom => "custom".to_string(),
            })
            .collect();
        assert_eq!(
            labels,
            ["shell", "Zed", "Neovim", "custom"],
            "hx is the shell's"
        );
        assert_eq!(menu.current, 0);
        let zed = crate::editor_command::config_for("zed");
        let menu = EditorMenu::new("hx", Some(&zed), installed);
        assert_eq!((menu.current, menu.shell.as_str()), (1, "hx"));
        let other = EditorConfig {
            command: "zed -n {file}".to_string(),
            wait: false,
        };
        assert_eq!(EditorMenu::new("hx", Some(&other), installed).current, 3);
    }

    #[test]
    fn settings_save_the_picked_editor_or_ask_for_a_command() {
        let mut app = App::new();
        app.editor_name = "hx".to_string();
        assert_eq!(app.setting_value(Setting::Editor), "hx (from your shell)");
        edit_setting_row(&mut app, Setting::Editor);
        let menu = app.editor_menu.as_mut().expect("the editor list");
        menu.choices = vec![
            EditorChoice::Shell,
            EditorChoice::Known {
                label: "Zed",
                program: "zed",
            },
            EditorChoice::Custom,
        ];
        menu.selected = 0;
        app.handle_key(key(KeyCode::Char('j')));
        let Some(Action::SetEditor {
            editor: Some(editor),
            ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected Zed saved");
        };
        assert_eq!(editor, crate::editor_command::config_for("zed"));
        app.editor_config = Some(editor);
        assert_eq!(app.setting_value(Setting::Editor), "Zed");

        edit_setting_row(&mut app, Setting::Editor);
        app.editor_menu.as_mut().unwrap().selected = 0;
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, Some(Action::SetEditor { editor: None, .. })),
            "{action:?}"
        );

        edit_setting_row(&mut app, Setting::Editor);
        let menu = app.editor_menu.as_mut().unwrap();
        menu.selected = menu.choices.len() - 1;
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let prompt = app.prompt.as_mut().expect("the custom command box");
        assert_eq!(prompt.text, "", "a known editor is not a custom command");
        prompt.text = "zed".to_string();
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.prompt.as_ref().unwrap().error.is_some(), "no {{file}}");
        app.prompt.as_mut().unwrap().text = "myedit {file}".to_string();
        let Some(Action::SetEditor {
            editor: Some(custom),
            ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected the custom command saved");
        };
        assert!(custom.wait, "an unknown editor runs in the terminal");
    }

    #[test]
    fn the_theme_menu_opens_from_settings_on_the_current_theme_and_applies_the_pick() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.theme_name = "dracula";
        app.handle_key(key(KeyCode::Char(',')));
        app.handle_key(key(KeyCode::Enter));
        let dracula = crate::theme::THEME_NAMES
            .iter()
            .position(|name| *name == "dracula");
        assert_eq!(app.theme_menu, dracula);
        app.handle_key(key(KeyCode::Char('j')));
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, Some(Action::SetTheme("gruvbox_dark"))));
        assert!(app.theme_menu.is_none());
        app.handle_key(key(KeyCode::Char(',')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.theme_menu.is_none(), "esc closes without a change");
    }

    #[test]
    fn a_click_switches_tabs_and_selects_rows() {
        use ratatui::layout::Rect;
        let files = vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ];
        let (mut app, _) = files_tab(files);
        let Screen::Detail(detail) = &mut app.screen else {
            unreachable!()
        };
        detail.clicks = vec![
            ClickTarget {
                area: Rect::new(0, 4, 10, 1),
                click: Click::Tab(Tab::Commits),
            },
            ClickTarget {
                area: Rect::new(0, 8, 30, 1),
                click: Click::Row(1),
            },
        ];
        app.handle_click(5, 8);
        assert_eq!(view(&app).selected_file(), Some(1));
        app.handle_click(3, 4);
        assert_eq!(view(&app).tab, Tab::Commits);
        assert!(
            app.handle_click(50, 20).is_none(),
            "a click on nothing does nothing"
        );
    }

    #[test]
    fn tab_jumps_between_group_headers() {
        let mut app = app_with(vec![group("A", &[1, 2], false), group("B", &[3], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.selected_row(), Some(Row::Header(1)));
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.selected_row(), Some(Row::Header(0)));
        assert!(!app.groups[0].collapsed, "Tab no longer folds");
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(
            app.selected_row(),
            Some(Row::Header(1)),
            "back from the first goes to the last"
        );
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            app.selected_row(),
            Some(Row::Header(0)),
            "past the last goes to the first"
        );
    }

    #[test]
    fn brackets_jump_to_unviewed_files() {
        let files = vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Viewed),
            file("c.md", ViewedState::Viewed),
            file("d.md", ViewedState::Dismissed),
        ];
        let (mut app, _) = files_tab(files);
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(view(&app).selected_file(), Some(3));
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(view(&app).selected_file(), Some(0));
    }

    #[test]
    fn z_hides_or_shows_the_list_and_enter_on_a_file_does_nothing() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(view(&app).overlays.is_empty());
        app.handle_key(key(KeyCode::Char('z')));
        assert!(view(&app).file_list_hidden);
        app.handle_key(key(KeyCode::Char('z')));
        assert!(!view(&app).file_list_hidden);
    }

    #[test]
    fn ctrl_l_and_cmd_l_open_the_link_box() {
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::SUPER] {
            let mut app = App::new();
            assert!(app.handle_key(with_modifier('l', modifiers)).is_none());
            assert!(app.prompt.is_some(), "{modifiers:?}");
        }
    }

    #[test]
    fn a_pasted_link_opens_its_pr() {
        let mut app = App::new();
        app.handle_paste(" https://github.com/acme/app/pull/2302/changes \n");
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, Some(Action::FetchDetail(ref pr)) if pr.repo == "acme/app" && pr.number == 2302)
        );
        assert!(app.prompt.is_none());
    }

    #[test]
    fn a_bad_link_keeps_the_box_open_with_an_error() {
        let mut app = App::new();
        app.handle_key(with_modifier('l', KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.prompt.as_ref().unwrap().error.is_some());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.prompt.is_none());
    }

    #[test]
    fn tab_keys_cycle_and_wrap() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::BackTab));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(view.tab, Tab::Files);
        app.handle_key(key(KeyCode::Char('2')));
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert_eq!(view.tab, Tab::Commits);
    }

    #[test]
    fn enter_on_the_overview_does_nothing_and_o_opens_the_pr() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let action = app.handle_key(key(KeyCode::Char('o')));
        assert!(
            matches!(action, Some(Action::OpenBrowser(ref url)) if url == "https://github.com/acme/app/pull/7")
        );
    }

    fn file(path: &str, viewed: ViewedState) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            additions: 1,
            deletions: 0,
            change: "modified".to_string(),
            viewed,
        }
    }

    fn ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    fn handoff_values(dir: Option<PathBuf>) -> crate::handoff::Values {
        crate::handoff::Values {
            dir,
            url: "https://github.com/acme/app/pull/1".to_string(),
            repo: "acme/app".to_string(),
            number: "1".to_string(),
            base: "main".to_string(),
            head: "topic".to_string(),
            file: String::new(),
            lines: String::new(),
        }
    }

    #[test]
    fn a_handoff_asks_for_text_then_lists_agents_then_sends_the_pick() {
        use crate::handoff::{Context, Target};
        let mut app = App::new();
        let detail = crate::model::tests::sample_detail();
        let context = Context {
            summary: vec!["acme/app#1 Title".to_string()],
            text: "I'm reviewing a pull request in revu.\n".to_string(),
            values: handoff_values(Some(PathBuf::from("/src/app"))),
        };
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 1,
        };
        app.composer = Some(Composer::handoff(pr, &detail, context));

        assert!(app.handle_key(ctrl('s')).is_none());
        let error = app
            .composer
            .as_ref()
            .and_then(|composer| composer.error.clone());
        assert_eq!(
            error.as_deref(),
            Some("write what you want the agent to do")
        );

        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('i')));
        let Some(Action::PickAgent { message, values }) = app.handle_key(ctrl('s')) else {
            panic!("ctrl+s should ask for the agent list");
        };
        assert!(message.ends_with("My request:\nhi\n"));
        assert_eq!(values.dir, Some(PathBuf::from("/src/app")));

        app.agent_menu = Some(AgentMenu {
            targets: vec![Target::NewClaude, Target::Clipboard],
            selected: 0,
            message: message.clone(),
            values: values.clone(),
        });
        app.handle_key(key(KeyCode::Esc));
        assert!(app.agent_menu.is_none(), "esc closes the list");
        assert!(app.composer.is_some(), "and keeps the text");

        app.agent_menu = Some(AgentMenu {
            targets: vec![Target::NewClaude, Target::Clipboard],
            selected: 0,
            message,
            values,
        });
        app.handle_key(key(KeyCode::Char('j')));
        let Some(Action::HandOff { target, .. }) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("Enter should hand off");
        };
        assert_eq!(target, Target::Clipboard);
        app.handed_off(Ok("copied".to_string()));
        assert!(app.composer.is_none());
        assert_eq!(app.saved.as_deref(), Some("copied"));
    }

    #[test]
    fn an_empty_request_is_allowed_when_a_target_takes_the_context_alone() {
        let mut app = App::new();
        app.handoff_request_optional = true;
        let detail = crate::model::tests::sample_detail();
        let context = crate::handoff::Context {
            summary: Vec::new(),
            text: "I'm reviewing a pull request in revu.\n".to_string(),
            values: handoff_values(None),
        };
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 1,
        };
        app.composer = Some(Composer::handoff(pr, &detail, context));

        let Some(Action::PickAgent { message, .. }) = app.handle_key(ctrl('s')) else {
            panic!("an empty box should list the targets");
        };
        assert!(message.starts_with("I'm reviewing a pull request"));
        assert!(!message.contains("My request:"));
    }

    #[test]
    fn tab_in_a_handoff_completes_the_word_before_the_cursor() {
        let detail = crate::model::tests::sample_detail();
        let context = crate::handoff::Context {
            summary: Vec::new(),
            text: String::new(),
            values: handoff_values(None),
        };
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 1,
        };
        let mut app = App::new();
        let mut composer = Composer::handoff(pr, &detail, context);
        composer.words = ["render_composer", "Renderer", "src/ui.rs"]
            .map(String::from)
            .to_vec();
        app.composer = Some(composer);
        let suggestion = |app: &App| app.composer.as_ref().and_then(Composer::suggestion);

        app.handle_paste("why does rend");
        assert_eq!(suggestion(&app).as_deref(), Some("er_composer"));
        app.handle_key(key(KeyCode::Tab));
        let text = |app: &App| {
            app.composer
                .as_ref()
                .map(|composer| composer.editor.text.clone())
        };
        assert_eq!(text(&app).as_deref(), Some("why does render_composer"));

        app.handle_paste(" ");
        assert_eq!(suggestion(&app), None, "nothing after a space");
        app.handle_paste("SRC/u");
        assert_eq!(suggestion(&app).as_deref(), Some("i.rs"), "case is ignored");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            text(&app).as_deref(),
            Some("why does render_composer src/ui.rs"),
            "Tab spells the word as the diff does"
        );
        app.handle_paste(" r");

        app.handle_key(key(KeyCode::Left));
        assert_eq!(suggestion(&app), None, "nothing inside a word");

        let words = vec!["İstanbul".to_string()];
        assert_eq!(complete(&words, "İ").as_deref(), Some("stanbul"));
        assert_eq!(complete(&words, "i̇s").as_deref(), Some("tanbul"));
    }

    #[test]
    fn tab_in_a_comment_completes_an_at_mention_from_the_org_once() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.take_org_directory_request(), Some(pr.clone()));
        assert_eq!(
            app.take_org_directory_request(),
            None,
            "one request while it loads"
        );
        app.set_org_directory(&pr, Ok(org_directory(&["Alice", "bob"])));
        let suggestion = |app: &App| app.composer.as_ref().and_then(Composer::suggestion);
        type_text(&mut app, "hey @AL");
        assert_eq!(
            suggestion(&app).as_deref(),
            Some("ice"),
            "matches the login ignoring case"
        );
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            app.composer.as_ref().unwrap().editor.text,
            "hey @Alice",
            "keeps the login as the organization spells it"
        );
        app.handle_key(key(KeyCode::Tab));
        assert!(
            matches!(
                &app.composer.as_ref().unwrap().kind,
                ComposeKind::Review {
                    verdict: Verdict::Approve,
                    ..
                }
            ),
            "with no suggestion, Tab still picks the verdict"
        );

        app.composer = None;
        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.take_org_directory_request(), None, "the list is cached");
        assert_eq!(app.composer.as_ref().unwrap().members.len(), 2);
    }

    #[test]
    fn a_mention_needs_at_at_a_word_boundary_and_the_cursor_at_its_end() {
        let words = ["alice".to_string()];
        let completed = |before: &str, after: &str| {
            mention_prefix(before, after)
                .and_then(|typed| completion_from(&words, typed))
                .map(|completion| (completion.word, completion.rest))
        };
        assert_eq!(
            completed("hi @al", ""),
            Some(("alice".to_string(), "ice".to_string()))
        );
        assert_eq!(
            completed("hi @al", ", rest"),
            Some(("alice".to_string(), "ice".to_string())),
            "a comma after the cursor does not end the mention"
        );
        assert_eq!(
            completed("hi (@al", ""),
            Some(("alice".to_string(), "ice".to_string())),
            "punctuation before @ starts a mention"
        );
        assert_eq!(
            completed("mail me@al", ""),
            None,
            "an email address is not a mention"
        );
        assert_eq!(
            completed("@al", "ice"),
            None,
            "the cursor is inside the mention"
        );
        assert_eq!(completed("hi @al,", ""), None, "the mention ended");
        assert_eq!(completed("@", ""), None, "a bare @ has no suggestion");
    }

    #[test]
    fn a_failed_org_fetch_leaves_mentions_empty_without_asking_again() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.take_org_directory_request(), Some(pr.clone()));
        app.set_org_directory(&pr, Err("offline".to_string()));
        assert_eq!(app.take_org_directory_request(), None);
        type_text(&mut app, "@al");
        assert_eq!(app.composer.as_ref().and_then(Composer::suggestion), None);
    }

    #[test]
    fn tab_completes_mentions_in_comment_edits_too() {
        let (mut app, pr) = lines_with_a_draft(2);
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            app.composer.as_ref().map(|composer| &composer.kind),
            Some(ComposeKind::EditDraft { .. })
        ));
        app.set_org_directory(&pr, Ok(org_directory(&["bob"])));
        type_text(&mut app, " hi @bo");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            app.composer.as_ref().unwrap().editor.text,
            "Draft note hi @bob"
        );
    }

    #[test]
    fn ctrl_r_in_a_review_opens_the_reviewer_checklist_and_adds_a_member() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        let directory = OrgDirectory {
            members: vec![
                crate::github::OrgMember {
                    id: "U_alice".to_string(),
                    login: "alice".to_string(),
                },
                crate::github::OrgMember {
                    id: "U_lead".to_string(),
                    login: "lead".to_string(),
                },
            ],
            teams: vec![
                crate::github::OrgTeam {
                    id: "T_core".to_string(),
                    name: "core".to_string(),
                },
                crate::github::OrgTeam {
                    id: "T_backend".to_string(),
                    name: "backend".to_string(),
                },
            ],
        };
        app.set_org_directory(&pr, Ok(directory));
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "keep me");
        assert!(app.handle_key(ctrl('r')).is_none());
        let menu = app
            .reviewer_menu
            .as_ref()
            .expect("ctrl+r opens the reviewer menu");
        let names: Vec<&str> = menu.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["lead", "backend", "peer", "alice", "core"]);
        assert_eq!(menu.current, HashSet::from([0, 1]));
        assert_eq!(menu.chosen, HashSet::from([0, 1]));
        assert!(!menu.changed());
        assert!(menu.rows[0].is_pending());
        assert!(menu.rows[2].can_dismiss());

        type_text(&mut app, "ali");
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(app.reviewer_menu.as_ref().unwrap().chosen.contains(&3));
        let Some(action) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("enter requests the ticked member");
        };
        let Action::UpdateReviewers { requested, .. } = &action else {
            panic!("enter applies the reviewer checklist");
        };
        assert_eq!(requested.users, ["U_lead", "U_alice"]);
        assert_eq!(requested.teams, ["T_backend"]);
        assert!(requested.bots.is_empty());
        assert!(app.reviewer_menu.is_none());
        assert_eq!(
            app.composer.as_ref().unwrap().editor.text,
            "keep me",
            "the review text stays in the box"
        );
        let note = action
            .save_note()
            .expect("a reviewer write has a footer note");
        assert!(note.keeps_composer);
        let id = app.begin_write(&action).expect("reviewer write id");
        assert_eq!(app.composer.as_ref().unwrap().sending, Some(id));
        app.set_written(id, &pr, Ok(()));
        let composer = app
            .composer
            .as_ref()
            .expect("a reviewer write keeps the review box open");
        assert_eq!(composer.editor.text, "keep me");
        assert!(composer.sending.is_none());
        assert!(app.reload_after_write.contains(&pr));
        assert_eq!(app.saved.as_deref(), Some("reviewers saved"));
    }

    #[test]
    fn the_reviewer_checklist_applies_adds_and_drops_together() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&["alice"])));
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        // Rows: 0 lead pending, 1 backend pending, 2 peer approved, 3 alice candidate.
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Char(' ')));
        let Some(action) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("enter applies all the ticks");
        };
        let Action::UpdateReviewers { requested, .. } = &action else {
            panic!("enter applies the reviewer checklist");
        };
        assert_eq!(requested.teams, ["T_backend"], "unticked lead is dropped");
        assert_eq!(requested.users, ["U_alice"], "ticked candidate is added");
        assert!(requested.bots.is_empty());
        let id = app.begin_write(&action).expect("reviewer write id");
        app.set_written(id, &pr, Ok(()));
        assert!(app.composer.is_some());
    }

    #[test]
    fn ctrl_r_rerequests_a_selected_submitted_reviewer_without_a_checkbox() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&[])));
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "keep me");
        app.handle_key(ctrl('r'));
        type_text(&mut app, "peer");
        let before = app.reviewer_menu.as_ref().unwrap().chosen.clone();
        app.handle_key(key(KeyCode::Char(' ')));
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert_eq!(menu.chosen, before, "submitted reviewers take no tick");
        assert!(
            menu.note
                .as_deref()
                .unwrap()
                .contains("pending requests and candidates")
        );
        let Some(action) = app.handle_key(ctrl('r')) else {
            panic!("ctrl+r re-requests the selected reviewer");
        };
        let Action::RerequestReview { ids, .. } = &action else {
            panic!("ctrl+r sends a re-request");
        };
        assert_eq!(ids.users, ["U_peer"]);
        assert!(ids.bots.is_empty() && ids.teams.is_empty());
        assert!(app.reviewer_menu.is_none());
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "keep me");
        let note = action.save_note().expect("a re-request has a footer note");
        assert!(note.keeps_composer);
        let id = app.begin_write(&action).expect("re-request write id");
        app.set_written(id, &pr, Ok(()));
        assert!(app.composer.is_some());
        assert_eq!(app.saved.as_deref(), Some("review requested again"));

        app.handle_key(ctrl('r'));
        type_text(&mut app, "lead");
        assert!(app.handle_key(ctrl('r')).is_none());
        assert!(
            app.reviewer_menu
                .as_ref()
                .unwrap()
                .note
                .as_deref()
                .unwrap()
                .contains("only a submitted reviewer")
        );
    }

    #[test]
    fn the_reviewer_checklist_needs_a_change_to_apply_and_esc_asks_first() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&[])));
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(
            app.reviewer_menu.is_none(),
            "enter closes with nothing to apply"
        );
        app.handle_key(ctrl('r'));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.reviewer_menu.is_some(), "first esc keeps changes");
        assert!(app.reviewer_menu.as_ref().unwrap().cancel_asked);
        app.handle_key(key(KeyCode::Down));
        assert!(
            !app.reviewer_menu.as_ref().unwrap().cancel_asked,
            "another key takes it back"
        );
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.reviewer_menu.is_none());
        assert_eq!(app.error.as_deref(), Some("reviewers not changed"));
    }

    #[test]
    fn the_reviewer_filter_takes_x_and_d_and_space_ticks() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&["dave", "xena"])));
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        type_text(&mut app, "dave");
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert_eq!(menu.filter, "dave");
        assert_eq!(menu.shown().len(), 1);
        assert_eq!(menu.shown()[0].1.name, "dave");
        app.handle_key(key(KeyCode::Char(' ')));
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert!(menu.chosen.contains(&menu.shown()[0].0));
    }

    #[test]
    fn the_reviewer_menu_dismisses_a_review_with_a_required_message() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&[])));
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "keep me");
        app.handle_key(ctrl('r'));
        type_text(&mut app, "peer");
        app.handle_key(ctrl('d'));
        assert!(app.reviewer_menu.as_ref().unwrap().dismiss.is_some());
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(
            app.reviewer_menu
                .as_ref()
                .unwrap()
                .dismiss
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("message")
        );
        app.handle_key(key(KeyCode::Esc));
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert!(menu.dismiss.is_none(), "esc goes back to the reviewer menu");
        app.handle_key(ctrl('d'));
        type_text(&mut app, "outdated");
        let Some(action) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("enter sends the dismissal");
        };
        let Action::DismissReview {
            review_id, message, ..
        } = &action
        else {
            panic!("enter dismisses the selected review");
        };
        assert_eq!(review_id, "R_peer");
        assert_eq!(message, "outdated");
        assert!(app.reviewer_menu.is_none());
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "keep me");

        let id = app.begin_write(&action).expect("dismissal write id");
        app.set_written(id, &pr, Err("GitHub said no".to_string()));
        let composer = app
            .composer
            .as_ref()
            .expect("a failed dismissal keeps the review box open");
        assert_eq!(composer.editor.text, "keep me");
        assert_eq!(composer.error.as_deref(), Some("GitHub said no"));
        assert!(composer.sending.is_none());
    }

    #[test]
    fn ctrl_d_waits_for_enter_to_apply_reviewer_ticks() {
        let (mut app, pr) = files_tab(vec![]);
        app.set_org_directory(&pr, Ok(org_directory(&[])));
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(ctrl('d'));
        assert!(
            app.reviewer_menu
                .as_ref()
                .unwrap()
                .note
                .as_deref()
                .unwrap()
                .contains("enter applies")
        );
        assert!(app.reviewer_menu.as_ref().unwrap().dismiss.is_none());
    }

    #[test]
    fn the_reviewer_menu_loads_org_candidates_when_the_directory_arrives() {
        let (mut app, pr) = files_tab(vec![]);
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert!(menu.loading);
        assert_eq!(
            menu.rows.len(),
            3,
            "the PR's reviewers before the directory"
        );
        app.set_org_directory(&pr, Ok(org_directory(&["alice"])));
        let menu = app.reviewer_menu.as_ref().unwrap();
        assert!(!menu.loading);
        assert_eq!(menu.rows.last().unwrap().name, "alice");
        assert_eq!(app.composer.as_ref().unwrap().members, ["alice"]);
    }

    #[test]
    fn discarding_a_review_binds_the_prompt_and_action_to_the_review_id() {
        let (mut app, pr) = files_tab(vec![]);
        if let Some(Ok(activity)) = view_mut(&mut app).activity.as_mut() {
            activity.pending_review = Some("PRR_1".to_string());
        }
        app.handle_key(key(KeyCode::Char('X')));
        match app.prompt.as_ref().map(|prompt| &prompt.kind) {
            Some(PromptKind::ConfirmDiscard { review_id, .. }) => {
                assert_eq!(review_id, "PRR_1");
            }
            other => panic!("expected a discard prompt, got {other:?}"),
        }
        type_text(&mut app, "y");
        let Some(Action::DiscardReview {
            pr: to, review_id, ..
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("y and enter discard the bound review");
        };
        assert_eq!((to, review_id.as_str()), (pr, "PRR_1"));
    }

    #[test]
    fn a_review_submission_carries_the_pending_review_snapshot() {
        let (mut app, _) = files_tab(vec![]);
        let snapshot = PendingReviewSnapshot {
            id: "PRR_1".to_string(),
            commit_oid: Some("head999".to_string()),
            body: String::new(),
            comments: vec![crate::model::PendingComment {
                id: "C1".to_string(),
                body: "Draft note".to_string(),
            }],
            comment_count: 1,
        };
        if let Some(Ok(activity)) = view_mut(&mut app).activity.as_mut() {
            activity.pending_review = Some("PRR_1".to_string());
            activity.pending_review_state = Some(snapshot.clone());
        }
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "ship it");
        app.handle_key(ctrl('s'));
        let Some(Action::SubmitReview { pending, .. }) = app.handle_key(key(KeyCode::Char('y')))
        else {
            panic!("y sends the review");
        };
        assert_eq!(pending, Some(snapshot));
    }

    #[test]
    fn only_y_confirms_and_paste_cannot_change_a_confirmed_or_sending_box() {
        let (mut app, _) = files_tab(vec![]);
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "ship it");
        app.handle_key(ctrl('s'));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(!app.composer.as_ref().unwrap().confirming);
        app.handle_key(ctrl('s'));
        app.handle_paste(" more");
        assert!(!app.composer.as_ref().unwrap().confirming);
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "ship it");
        app.handle_key(ctrl('s'));
        let Some(action) = app.handle_key(key(KeyCode::Char('y'))) else {
            panic!("y sends the review");
        };
        let id = app.begin_write(&action).expect("review write id");
        assert_eq!(app.composer.as_ref().unwrap().sending, Some(id));
        app.handle_paste(" changed");
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "ship it");
    }

    #[test]
    fn an_unrelated_write_does_not_close_an_open_composer() {
        let (mut app, pr) = files_tab(vec![]);
        let resolve = Action::ResolveThread {
            pr: pr.clone(),
            thread: "T1".to_string(),
            resolved: true,
        };
        let id = app.begin_write(&resolve).expect("resolve write id");
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "keep me");
        app.set_written(id, &pr, Ok(()));
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "keep me");
        assert_eq!(app.saved.as_deref(), Some("thread resolved"));
        assert!(app.reload_after_write.contains(&pr));
    }

    #[test]
    fn out_of_order_writes_keep_their_own_notes_and_errors() {
        let (mut app, pr) = files_tab(vec![]);
        let labels = Action::SetLabels {
            pr: pr.clone(),
            pull_request_id: "PR_node".to_string(),
            add: vec!["L1".to_string()],
            remove: Vec::new(),
        };
        let resolve = Action::ResolveThread {
            pr: pr.clone(),
            thread: "T1".to_string(),
            resolved: true,
        };
        let first = app.begin_write(&labels).expect("labels write id");
        let second = app.begin_write(&resolve).expect("resolve write id");
        assert_eq!(
            app.saving.map(|note| note.doing),
            Some("resolving the thread...")
        );
        app.set_written(second, &pr, Ok(()));
        assert_eq!(app.saved.as_deref(), Some("thread resolved"));
        assert_eq!(
            app.saving.map(|note| note.doing),
            Some("saving labels to GitHub...")
        );
        app.set_written(first, &pr, Err("label not found".to_string()));
        assert_eq!(app.error.as_deref(), Some("label not found"));
        assert_eq!(app.saved.as_deref(), Some("thread resolved"));
        assert!(app.reload_after_write.contains(&pr));
    }

    #[test]
    fn an_unrelated_failed_write_leaves_another_composer_alone() {
        let (mut app, pr) = files_tab(vec![]);
        let resolve = Action::ResolveThread {
            pr: pr.clone(),
            thread: "T1".to_string(),
            resolved: true,
        };
        let id = app.begin_write(&resolve).expect("resolve write id");
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "draft");
        app.set_written(id, &pr, Err("thread gone".to_string()));
        let composer = app.composer.as_ref().expect("the new composer stays open");
        assert_eq!(composer.editor.text, "draft");
        assert!(composer.error.is_none());
        assert_eq!(app.error.as_deref(), Some("thread gone"));
    }

    #[test]
    fn stale_files_and_diff_results_cannot_replace_the_current_request() {
        let (mut app, pr) = files_tab(vec![]);
        let old_job = app.take_files_request().expect("files job");
        let new_load = app.start_load(&pr).expect("new load");
        let revision = crate::model::tests::sample_detail().revision();
        app.set_loaded_files(
            &pr,
            new_load,
            revision.clone(),
            Ok(vec![file("new.rs", ViewedState::Unviewed)]),
        );
        app.set_loaded_files(
            &pr,
            old_job.load,
            old_job.revision.clone(),
            Ok(vec![file("old.rs", ViewedState::Unviewed)]),
        );
        let paths: Vec<&str> = view(&app)
            .loaded_files()
            .unwrap()
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(paths, ["new.rs"]);
        let mut wrong = revision.clone();
        wrong.head_oid = "other".to_string();
        app.set_loaded_files(
            &pr,
            new_load,
            wrong,
            Ok(vec![file("wrong.rs", ViewedState::Unviewed)]),
        );
        assert_eq!(
            view(&app).loaded_files().unwrap()[0].path,
            "new.rs",
            "a mismatched revision is rejected"
        );

        ready_repo(&mut app, &pr);
        view_mut(&mut app).diff_width = 80;
        let old = app.take_diff_request().expect("old diff");
        app.forget_colors();
        let new = app.take_diff_request().expect("new diff");
        assert_ne!(old.request, new.request);
        app.set_diff_result(
            &pr,
            old.key.clone(),
            old.request,
            crate::highlight::to_text(b"stale\n", None),
        );
        assert!(
            matches!(view(&app).diffs.get(&new.key), Some(DiffOutput::Pending)),
            "the old render cannot fill the new request"
        );
        app.set_diff_result(
            &pr,
            new.key.clone(),
            new.request,
            crate::highlight::to_text(b"fresh\n", None),
        );
        assert!(matches!(
            view(&app).diffs.get(&new.key),
            Some(DiffOutput::Done(Ok(_)))
        ));
    }

    #[test]
    fn stale_repo_and_activity_results_are_dropped() {
        let (mut app, pr) = files_tab(vec![]);
        let job = app.take_repo_request().expect("repo job");
        let clone = || LocalRepo {
            dir: PathBuf::from("/clone"),
            renames: HashMap::new(),
            merge_base: "base000".to_string(),
        };
        app.set_repo_result(&pr, job.request + 99, Ok(clone()));
        assert!(matches!(view(&app).repo, RepoState::Busy(_)));
        app.set_repo_result(&pr, job.request, Ok(clone()));
        assert!(matches!(view(&app).repo, RepoState::Ready(_)));

        let load = app.start_load(&pr).expect("load");
        let mut old = crate::model::tests::sample_activity();
        old.revision.head_oid = "old".to_string();
        app.set_loaded_activity(&pr, load, Ok(old));
        assert!(view(&app).activity.is_none());
        assert_eq!(
            view(&app).outdated,
            Some("GitHub changed while loading the PR; press r to reload")
        );
        assert!(app.reload_after_write.contains(&pr));
    }

    #[test]
    fn renderer_config_changes_drop_old_diff_requests() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        view_mut(&mut app).diff_width = 80;
        let job = app.take_diff_request().expect("diff job");
        let mut renderers = crate::config::default_renderers();
        renderers[0].command.push_str(" --extra");
        app.set_renderers(renderers);
        app.set_diff_result(
            &pr,
            job.key.clone(),
            job.request,
            crate::highlight::to_text(b"old\n", None),
        );
        assert!(view(&app).diffs.is_empty());
    }

    #[test]
    fn seen_marks_only_the_own_comment_when_the_pr_has_no_other_update() {
        let detail = crate::model::tests::sample_detail();
        let reference = detail.summary.reference();
        let baseline = detail.summary.clone();
        let setup = || {
            let mut app = app_with(vec![group("A", &[baseline.number], false)]);
            app.groups[0].prs[0] = baseline.clone();
            app.list_state.select(Some(1));
            app.handle_key(key(KeyCode::Enter));
            app.set_detail(&reference, Ok(detail.clone()));
            app.handle_key(key(KeyCode::Char('h')));
            app.handle_key(key(KeyCode::Enter));
            app.set_detail(&reference, Ok(detail.clone()));
            app
        };
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let fetch = |app: &mut App, row: &PrSummary| {
            let generation = app.start_inbox(&configs);
            let mut fresh = group("A", &[row.number], false);
            fresh.prs[0] = row.clone();
            app.set_group(generation, 0, Ok(fresh), Utc::now());
        };

        let mut own = setup();
        finish_write(&mut own, &reference, Ok(()));
        own.handle_key(key(KeyCode::Char('h')));
        let commented = PrSummary {
            comments: baseline.comments + 1,
            ..baseline.clone()
        };
        fetch(&mut own, &commented);
        assert!(!own.seen.is_new(&own.groups[0].prs[0]), "own comment");

        let mut both = setup();
        finish_write(&mut both, &reference, Ok(()));
        both.handle_key(key(KeyCode::Char('h')));
        let external = PrSummary {
            comments: baseline.comments + 2,
            ..baseline.clone()
        };
        fetch(&mut both, &external);
        assert!(
            both.seen.is_new(&both.groups[0].prs[0]),
            "another comment is not hidden by your own"
        );

        let mut pushed = setup();
        finish_write(&mut pushed, &reference, Ok(()));
        pushed.handle_key(key(KeyCode::Char('h')));
        let external_push = PrSummary {
            comments: baseline.comments + 1,
            head_oid: "elsewhere".to_string(),
            ..baseline.clone()
        };
        fetch(&mut pushed, &external_push);
        assert!(
            pushed.seen.is_new(&pushed.groups[0].prs[0]),
            "an external push stays new"
        );
    }

    #[test]
    fn a_stale_row_does_not_consume_the_own_comment_expectation() {
        let detail = crate::model::tests::sample_detail();
        let reference = detail.summary.reference();
        let baseline = detail.summary.clone();
        let mut app = app_with(vec![group("A", &[baseline.number], false)]);
        app.groups[0].prs[0] = baseline.clone();
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        app.set_detail(&reference, Ok(detail.clone()));
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Enter));
        app.set_detail(&reference, Ok(detail.clone()));
        finish_write(&mut app, &reference, Ok(()));
        app.handle_key(key(KeyCode::Char('h')));
        let configs = [GroupConfig {
            title: "A".to_string(),
            query: String::new(),
            collapsed: false,
        }];
        let fetch = |app: &mut App, row: &PrSummary| {
            let generation = app.start_inbox(&configs);
            let mut fresh = group("A", &[row.number], false);
            fresh.prs[0] = row.clone();
            app.set_group(generation, 0, Ok(fresh), Utc::now());
        };
        fetch(&mut app, &baseline);
        let commented = PrSummary {
            comments: baseline.comments + 1,
            ..baseline.clone()
        };
        fetch(&mut app, &commented);
        assert!(
            !app.seen.is_new(&app.groups[0].prs[0]),
            "the later own row still counts as yours"
        );
    }

    #[test]
    fn viewed_failures_invalidate_cached_files_and_restore_reopened_views() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        let action = app.handle_key(key(KeyCode::Char('v')));
        assert!(matches!(action, Some(Action::SetViewed { .. })));
        app.viewed_write_started();
        assert_eq!(app.pending_write_count(), 1);
        app.handle_key(key(KeyCode::Char('h')));
        app.set_viewed_result(
            &pr,
            "head999",
            &["a.md".to_string()],
            true,
            Err("offline".to_string()),
        );
        assert_eq!(app.pending_write_count(), 0);
        let detail = crate::model::tests::sample_detail();
        let commits = Commits::of(&detail);
        assert!(
            app.cache.files(&pr, &commits).is_none(),
            "a failed Viewed write drops the optimistic cache"
        );
    }

    #[test]
    fn mention_tab_does_not_cycle_the_verdict_while_the_directory_loads() {
        let (mut app, pr) = files_tab(vec![]);
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "@al");
        app.handle_key(key(KeyCode::Tab));
        assert!(matches!(
            &app.composer.as_ref().unwrap().kind,
            ComposeKind::Review {
                verdict: Verdict::Comment,
                ..
            }
        ));
        app.set_org_directory(&pr, Err("offline".to_string()));
        app.handle_key(key(KeyCode::Tab));
        assert!(matches!(
            &app.composer.as_ref().unwrap().kind,
            ComposeKind::Review {
                verdict: Verdict::Comment,
                ..
            }
        ));
        app.set_org_directory(&pr, Ok(org_directory(&["alice"])));
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "@alice");
    }

    #[test]
    fn obsolete_agent_lookup_results_do_not_open_a_menu() {
        let (mut app, _) = files_tab(vec![]);
        app.handle_key(key(KeyCode::Char('R')));
        let first = app.begin_agent_lookup();
        let second = app.begin_agent_lookup();
        let values = handoff_values(None);
        app.set_agent_targets(first, vec![], "old".to_string(), values.clone());
        assert!(app.agent_menu.is_none());
        app.set_agent_targets(second, vec![], "new".to_string(), values);
        assert!(app.agent_menu.is_some());
    }

    #[test]
    fn rendered_diff_cache_stays_bounded_across_resizes() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        for width in 1..=80 {
            view_mut(&mut app).diff_width = width;
            let Some(job) = app.take_diff_request() else {
                continue;
            };
            app.set_diff_result(
                &pr,
                job.key,
                job.request,
                crate::highlight::to_text(b"x\n", None),
            );
            assert!(view(&app).diffs.len() <= MAX_RENDERED_DIFFS);
        }
        assert!(view(&app).diffs.len() >= MAX_RENDERED_DIFFS - 1);
    }

    #[test]
    fn removed_lines_use_the_merge_base_not_the_base_tip() {
        let (mut app, pr) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        app.set_repo(
            &pr,
            Ok(LocalRepo {
                dir: PathBuf::from("/clone"),
                renames: HashMap::from([("b.md".to_string(), "old/b.md".to_string())]),
                merge_base: "merge123".to_string(),
            }),
        );
        let outline =
            crate::syntax::outline("b.py", b"class A:\n    def old(self):\n        x = 1\n");
        app.set_outline(&pr, "merge123".to_string(), "old/b.md".to_string(), outline);
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,3 +1,3 @@\n class A:\n-    def old(self):\n-        x = 1\n+    def new(self):\n+        x = 2\n",
            ))),
            cursor: 2,
            anchor: None,
            scroll: 0,
        });
        assert_eq!(view(&app).line_place().as_deref(), Some("A > old"));
        let names = view(&app).line_names_request().expect("line names");
        let Action::LineNames { commit, path, .. } = names else {
            panic!("expected line names");
        };
        assert_eq!((commit.as_str(), path.as_str()), ("merge123", "old/b.md"));
    }

    #[test]
    fn the_reviewer_menu_refuses_changes_when_pending_requests_are_truncated() {
        let (mut app, pr) = files_tab(vec![]);
        if let Some(Ok(detail)) = view_mut(&mut app).detail.as_mut() {
            detail.review_requests_total = 25;
        }
        app.set_org_directory(&pr, Ok(org_directory(&[])));
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('r'));
        assert!(app.reviewer_menu.as_ref().unwrap().incomplete);
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(
            app.reviewer_menu
                .as_ref()
                .unwrap()
                .note
                .as_deref()
                .unwrap()
                .contains("only some")
        );
    }

    #[test]
    fn a_viewed_failure_after_reopening_restores_the_reopened_view() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        let Some(Action::SetViewed { head_oid, .. }) = app.handle_key(key(KeyCode::Char('v')))
        else {
            panic!("v starts a Viewed write");
        };
        app.viewed_write_started();
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Enter));
        app.set_detail(&pr, Ok(crate::model::tests::sample_detail()));
        app.set_activity(&pr, Ok(crate::model::tests::sample_activity()));
        app.handle_key(key(KeyCode::Char('4')));
        assert!(
            app.take_files_request().is_none(),
            "files come from the cache"
        );
        assert_eq!(
            view(&app).loaded_files().unwrap()[0].viewed,
            ViewedState::Viewed,
            "reopening shows the optimistic state from the cache"
        );
        app.set_viewed_result(
            &pr,
            &head_oid,
            &["a.md".to_string()],
            true,
            Err("offline".to_string()),
        );
        assert_eq!(
            view(&app).loaded_files().unwrap()[0].viewed,
            ViewedState::Unviewed,
            "the app-level tracker restores the reopened view"
        );
    }

    #[test]
    fn multiple_viewed_writes_keep_a_pending_count_until_all_return() {
        let (mut app, pr) = files_tab(vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        app.viewed_write_started();
        app.viewed_write_started();
        assert_eq!(app.pending_write_count(), 2);
        app.set_viewed_result(&pr, "head999", &["a.md".to_string()], true, Ok(()));
        assert_eq!(app.pending_write_count(), 1);
        app.set_viewed_result(
            &pr,
            "head999",
            &["b.md".to_string()],
            true,
            Err("offline".into()),
        );
        assert_eq!(app.pending_write_count(), 0);
    }

    #[test]
    fn a_saved_renderer_that_is_not_installed_gives_way_to_one_that_is() {
        let names: Vec<String> = ["word", "delta", "difftastic"].map(String::from).to_vec();
        let prefs = ViewPrefs {
            renderer: Some("difftastic".to_string()),
            ..ViewPrefs::default()
        };
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 1,
        };
        let view = DetailView::new(pr.clone(), &prefs, &names, &HashSet::from([2]));
        assert_eq!(view.renderer, 0);
        let view = DetailView::new(pr, &prefs, &names, &HashSet::new());
        assert_eq!(
            view.renderer, 2,
            "the saved choice returns once it is installed"
        );
    }

    #[test]
    fn a_stand_in_renderer_is_not_saved_over_the_missing_choice() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.renderer_names = ["word", "difftastic"].map(String::from).to_vec();
        app.missing_renderers = HashSet::from([1]);
        app.prefs.renderer = Some("difftastic".to_string());
        assert_eq!(app.kept_renderer(0).as_deref(), Some("difftastic"));
        app.missing_renderers.clear();
        assert_eq!(app.kept_renderer(0).as_deref(), Some("word"));
    }

    #[test]
    fn an_inbox_where_every_group_failed_shows_the_error_not_empty_groups() {
        let configs: Vec<GroupConfig> = ["A", "B"]
            .map(|title| GroupConfig {
                title: title.to_string(),
                query: String::new(),
                collapsed: false,
            })
            .to_vec();
        let mut app = App::new();
        let generation = app.start_inbox(&configs);
        let limit = "API rate limit exceeded".to_string();
        app.set_group(generation, 0, Err(limit.clone()), Utc::now());
        assert!(app.inbox_failure().is_none(), "B is still loading");
        app.set_group(generation, 1, Err(limit.clone()), Utc::now());
        assert_eq!(
            app.inbox_failure(),
            Some(vec![limit.clone()]),
            "one copy of a shared error"
        );

        let generation = app.start_inbox(&configs);
        app.set_group(generation, 0, Ok(group("A", &[1], false)), Utc::now());
        app.set_group(generation, 1, Err(limit), Utc::now());
        assert!(app.inbox_failure().is_none(), "one group loaded");
    }

    #[test]
    fn the_gh_screen_takes_only_retry_and_quit() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.gh_problem = Some(crate::github::GhProblem::Missing);
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(matches!(app.screen, Screen::Inbox));
        assert!(matches!(
            app.handle_key(key(KeyCode::Char('q'))),
            Some(Action::Quit)
        ));
        assert!(matches!(
            app.handle_key(key(KeyCode::Char('r'))),
            Some(Action::Refresh)
        ));
        assert!(app.gh_problem.is_none(), "r clears it until the next check");
    }

    #[test]
    fn m_skips_a_renderer_that_is_not_installed() {
        let missing = HashSet::from([1]);
        assert_eq!(next_renderer(0, 3, &missing), 2);
        assert_eq!(next_renderer(2, 3, &missing), 0);
        assert_eq!(
            next_renderer(0, 1, &HashSet::from([0])),
            0,
            "a lone renderer stays"
        );
    }

    #[test]
    fn the_label_menu_filters_ticks_and_sends_only_the_changes() {
        let label = |id: &str, name: &str| RepoLabel {
            id: id.to_string(),
            name: name.to_string(),
            color: "ededed".to_string(),
        };
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        assert!(
            app.handle_key(key(KeyCode::Char('e'))).is_none(),
            "e works on the Overview only"
        );
        app.handle_key(key(KeyCode::Char('1')));
        let action = app.handle_key(key(KeyCode::Char('e')));
        assert!(matches!(action, Some(Action::FetchLabels { .. })));
        let current = app.label_menu.as_ref().unwrap().current.clone();
        let kept = current.iter().next().cloned().unwrap_or_default();
        let labels = vec![label("L1", &kept), label("L2", "docs"), label("L3", "bug")];
        app.set_repo_labels(&pr, Ok(labels));
        type_text(&mut app, "do");
        assert_eq!(
            app.label_menu.as_ref().unwrap().shown().len(),
            1,
            "only docs holds do"
        );
        app.handle_key(key(KeyCode::Char(' ')));
        let action = app.handle_key(key(KeyCode::Enter));
        let Some(Action::SetLabels { add, remove, .. }) = action else {
            panic!("enter applies the change");
        };
        assert_eq!(
            (add, remove),
            (vec!["L2".to_string()], Vec::<String>::new())
        );
        assert!(app.label_menu.is_none());
        let again = app.handle_key(key(KeyCode::Char('e')));
        assert!(
            again.is_none(),
            "the second open uses the labels already loaded"
        );
        assert!(matches!(
            app.label_menu.as_ref().unwrap().labels,
            Some(Ok(_))
        ));
    }

    #[test]
    fn esc_on_unapplied_label_ticks_warns_before_dropping_them() {
        let (mut app, pr) = files_tab(Vec::new());
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Char('e')));
        let labels = vec![RepoLabel {
            id: "L9".to_string(),
            name: "zzz-new".to_string(),
            color: "ededed".to_string(),
        }];
        app.set_repo_labels(&pr, Ok(labels));
        app.handle_key(key(KeyCode::Esc));
        assert!(
            app.label_menu.is_none(),
            "with no ticks, esc closes at once"
        );

        app.handle_key(key(KeyCode::Char('e')));
        type_text(&mut app, "zzz");
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Esc));
        let menu = app
            .label_menu
            .as_ref()
            .expect("the first esc keeps the menu");
        assert!(menu.cancel_asked);
        app.handle_key(key(KeyCode::Down));
        assert!(
            !app.label_menu.as_ref().unwrap().cancel_asked,
            "another key takes it back"
        );
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.label_menu.is_none(), "a second esc drops the changes");
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("labels not changed"))
        );
    }

    #[test]
    fn a_discard_answer_other_than_y_says_the_review_stays() {
        let (mut app, pr) = files_tab(Vec::new());
        let mut activity = crate::model::tests::sample_activity();
        activity.pending_review = Some("PRR_1".to_string());
        app.set_activity(&pr, Ok(activity));
        app.handle_key(key(KeyCode::Char('X')));
        assert!(app.prompt.is_some(), "X asks first");
        type_text(&mut app, "n");
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let prompt = app.prompt.as_ref().expect("another answer asks again");
        assert!(
            prompt
                .error
                .as_deref()
                .unwrap()
                .starts_with("review not discarded: type y")
        );
        assert!(app.handle_key(key(KeyCode::Esc)).is_none());
        assert!(app.prompt.is_none());
        assert_eq!(app.error.as_deref(), Some("review not discarded"));
    }

    #[test]
    fn arrows_move_in_the_label_filter() {
        let (mut app, pr) = files_tab(Vec::new());
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Char('e')));
        let label = |name: &str| RepoLabel {
            id: name.to_string(),
            name: name.to_string(),
            color: "ededed".to_string(),
        };
        app.set_repo_labels(&pr, Ok(vec![label("docs"), label("dx")]));
        type_text(&mut app, "dcs");
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Left));
        type_text(&mut app, "o");
        let menu = app.label_menu.as_ref().unwrap();
        assert_eq!(menu.filter, "docs");
        assert_eq!(menu.shown().len(), 1);
    }

    #[test]
    fn y_copies_a_file_path_or_a_folder_path() {
        let (mut app, _) = files_tab(vec![file("src/a.rs", ViewedState::Unviewed)]);
        view_mut(&mut app).tree_view = false;
        view_mut(&mut app).file_state.select(Some(0));
        let action = app.handle_key(key(KeyCode::Char('y')));
        assert!(
            matches!(action, Some(Action::Copy(ref text)) if text == "src/a.rs"),
            "{action:?}"
        );
        assert_eq!(app.saved.as_deref(), Some("copied src/a.rs"));
        let (mut app, _) = on_src_folder(vec![file("src/a.rs", ViewedState::Unviewed)]);
        let action = app.handle_key(key(KeyCode::Char('y')));
        assert!(
            matches!(action, Some(Action::Copy(ref text)) if text == "src/"),
            "{action:?}"
        );
    }

    /// o, then enter on GitHub, the menu's second choice.
    fn open_on_github(app: &mut App) -> Option<Action> {
        assert!(app.handle_key(key(KeyCode::Char('o'))).is_none());
        let menu = app
            .open_menu
            .as_ref()
            .expect("o on a file asks where to open it");
        if menu.selected == 0 {
            app.handle_key(key(KeyCode::Char('j')));
        }
        app.handle_key(key(KeyCode::Enter))
    }

    /// A clone folder holding `paths`, so the editor has a file to open. The user has
    /// picked an editor before, so o opens it without asking.
    fn clone_with(app: &mut App, pr: &PrRef, paths: &[&str]) -> PathBuf {
        app.prefs.editor_picked = true;
        let dir = std::env::temp_dir().join(format!(
            "revu-open-{}-{}",
            std::process::id(),
            paths.join("-").replace('/', "_")
        ));
        for path in paths {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x\n").unwrap();
        }
        app.set_repo(
            pr,
            Ok(LocalRepo {
                dir: dir.clone(),
                renames: HashMap::new(),
                merge_base: "base000".to_string(),
            }),
        );
        dir
    }

    #[test]
    fn o_on_a_changed_file_opens_the_editor_at_its_first_change() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        let dir = clone_with(&mut app, &pr, &["a.md"]);
        app.handle_key(key(KeyCode::Char('o')));
        let Some(Action::OpenEditor(target)) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("expected the editor");
        };
        assert_eq!(
            (target.dir, target.path.as_str(), target.line),
            (dir, "a.md", None)
        );
        let (_, head) = target
            .changes
            .expect("the first change, between base and head");
        assert_eq!(head, "head999");
        assert!(app.open_menu.is_none());
    }

    #[test]
    fn the_first_editor_open_asks_which_editor_then_opens_the_file_in_it() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["a.md"]);
        app.prefs.editor_picked = false;
        app.handle_key(key(KeyCode::Char('o')));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let menu = app.editor_menu.as_mut().expect("the editor list");
        assert_eq!(
            menu.open.as_ref().map(|target| target.path.as_str()),
            Some("a.md")
        );
        menu.choices = vec![
            EditorChoice::Shell,
            EditorChoice::Known {
                label: "Zed",
                program: "zed",
            },
            EditorChoice::Custom,
        ];
        app.handle_key(key(KeyCode::Char('j')));
        let Some(Action::SetEditor {
            editor: Some(editor),
            open: Some(target),
        }) = app.handle_key(key(KeyCode::Enter))
        else {
            panic!("expected Zed saved and the file opened");
        };
        assert_eq!(
            (editor.command.as_str(), target.path.as_str()),
            ("zed {dir} {file}:{line}", "a.md")
        );

        // Once picked, o opens the editor at once.
        app.prefs.editor_picked = true;
        app.handle_key(key(KeyCode::Char('o')));
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(action, Some(Action::OpenEditor(_))), "{action:?}");
    }

    #[test]
    fn the_editor_says_why_when_the_file_is_not_checked_out() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["other.md"]);
        app.handle_key(key(KeyCode::Char('o')));
        app.handle_key(key(KeyCode::Char('j')));
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        let menu = app
            .open_menu
            .as_ref()
            .expect("the menu stays, with the reason");
        assert!(
            menu.editor
                .as_ref()
                .unwrap_err()
                .contains("the PR's head has no such file")
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(app.open_menu.is_none());
    }

    #[test]
    fn select_lines_opens_the_editor_at_the_cursor_or_the_next_new_line() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["a.md"]);
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,3 +1,3 @@\n keep\n-old\n+new\n last\n",
            ))),
            // The removed line: it has no new line, so the added line after it.
            cursor: 2,
            anchor: None,
            scroll: 0,
        });
        app.handle_key(key(KeyCode::Char('o')));
        let Some(Action::OpenEditor(target)) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("expected the editor");
        };
        assert_eq!((target.line, target.changes), (Some(2), None));
    }

    #[test]
    fn a_repo_match_knows_its_block_and_the_diffs_match_count() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["a.md", "b.py"]);
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(view(&app).diff_match_count(), None, "git still looks");
        app.set_find_files(&pr, "needle", Ok(vec![("a.md".to_string(), 5)]));
        assert_eq!(view(&app).diff_match_count(), Some(5));
        let hit = GrepHit {
            path: "b.py".to_string(),
            line: 3,
            text: "needle".to_string(),
        };
        app.set_find_repo(&pr, "needle", Ok(vec![hit]));
        for _ in 0..6 {
            if view(&app).repo_hit.is_some() {
                break;
            }
            app.handle_key(key(KeyCode::Char('n')));
        }
        assert_eq!(view(&app).repo_hit, Some(0));
        assert_eq!(view(&app).file_view_place(), None, "not parsed yet");
        let code = "class A:\n    def f(self):\n        needle()\n";
        let outline = crate::syntax::outline("b.py", code.as_bytes());
        app.set_outline(&pr, "head999".to_string(), "b.py".to_string(), outline);
        assert_eq!(view(&app).file_view_place().as_deref(), Some("A > f"));
    }

    #[test]
    fn esc_clears_the_find_and_never_leaves_the_pr() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["a.md"]);
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        app.handle_key(key(KeyCode::Enter));
        app.set_find_files(&pr, "needle", Ok(vec![("a.md".to_string(), 2)]));
        app.handle_key(key(KeyCode::Esc));
        let view = view(&app);
        assert!(view.find.is_none() && view.find_files.is_none() && view.find_repo.is_none());
        assert!(matches!(app.screen, Screen::Detail(_)), "still on the PR");
        app.handle_key(key(KeyCode::Esc));
        assert!(
            matches!(app.screen, Screen::Detail(_)),
            "with no find, esc does nothing"
        );
        app.handle_key(key(KeyCode::Char('h')));
        assert!(matches!(app.screen, Screen::Inbox), "h goes back");
    }

    #[test]
    fn the_file_view_opens_with_a_few_wrapped_rows_above_its_line() {
        let text = Text::from(
            ["a", "b", "c", "d", "e", "f", "g", "h"]
                .iter()
                .map(|line| ratatui::text::Line::from(*line))
                .collect::<Vec<_>>(),
        );
        assert_eq!(context_scroll(&text, 7, 80), 2, "five short lines above");
        assert_eq!(context_scroll(&text, 2, 80), 0, "the top of the file");
        let long = Text::from(vec![
            ratatui::text::Line::from("x".repeat(600)),
            ratatui::text::Line::from("y"),
            ratatui::text::Line::from("needle"),
        ]);
        assert_eq!(
            context_scroll(&long, 2, 100),
            1,
            "a 6-row line above does not fit"
        );
        assert_eq!(context_scroll(&long, 2, 200), 0, "at 3 rows it does");
        assert_eq!(context_scroll(&long, 2, 0), 0, "no width yet: no wrap");
    }

    #[test]
    fn o_on_a_repo_match_opens_the_file_at_the_pr_head_and_line() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        clone_with(&mut app, &pr, &["a.md", "docs/x y.py"]);
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        app.handle_key(key(KeyCode::Enter));
        app.set_find_files(&pr, "needle", Ok(Vec::new()));
        let hit = GrepHit {
            path: "docs/x y.py".to_string(),
            line: 3,
            text: "needle".to_string(),
        };
        app.set_find_repo(&pr, "needle", Ok(vec![hit]));
        app.handle_key(key(KeyCode::Char('n')));
        let blob = format!(
            "https://github.com/{}/blob/head999/docs/x%20y.py#L3",
            pr.repo
        );
        let action = open_on_github(&mut app);
        assert!(
            matches!(action, Some(Action::OpenBrowser(ref url)) if *url == blob),
            "{action:?}"
        );
        assert_eq!(view(&app).overlays.len(), 1, "the file stays open");
        app.handle_key(key(KeyCode::Char('o')));
        let Some(Action::OpenEditor(target)) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("expected the editor");
        };
        assert_eq!(
            (target.path.as_str(), target.line),
            ("docs/x y.py", Some(3))
        );
    }

    #[test]
    fn o_away_from_a_file_opens_the_browser_at_once() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('1')));
        let action = app.handle_key(key(KeyCode::Char('o')));
        assert!(
            matches!(action, Some(Action::OpenBrowser(ref url)) if *url == pr.url()),
            "{action:?}"
        );
        assert!(app.open_menu.is_none());
    }

    #[test]
    fn o_opens_the_selected_file_or_line_in_githubs_diff() {
        let anchor = format!(
            "{}/files#diff-{}",
            PrRef {
                repo: "acme/app".to_string(),
                number: 7
            }
            .url(),
            crate::sha256::hex(b"a.rs")
        );
        let (mut app, _) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        view_mut(&mut app).tree_view = false;
        view_mut(&mut app).file_state.select(Some(0));
        let action = open_on_github(&mut app);
        assert!(
            matches!(action, Some(Action::OpenBrowser(ref url)) if *url == anchor),
            "{action:?}"
        );
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.rs".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,2 +1,2 @@\n keep\n-old\n+new\n",
            ))),
            cursor: 2,
            anchor: None,
            scroll: 0,
        });
        let action = open_on_github(&mut app);
        let removed = format!("{anchor}L2");
        assert!(
            matches!(action, Some(Action::OpenBrowser(ref url)) if *url == removed),
            "{action:?}"
        );
    }

    #[test]
    fn y_in_comment_mode_copies_the_line_or_the_range_as_a_snippet() {
        let (mut app, _) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.rs".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,2 +1,2 @@\n keep\n-old\n+new\n",
            ))),
            cursor: 3,
            anchor: Some(1),
            scroll: 0,
        });
        let action = app.handle_key(key(KeyCode::Char('y')));
        let expected = "a.rs:1-2\n```diff\n keep\n-old\n+new\n```\n";
        assert!(
            matches!(action, Some(Action::Copy(ref text)) if text == expected),
            "{action:?}"
        );
        assert_eq!(app.saved.as_deref(), Some("copied a.rs:1-2 (3 lines)"));
        assert!(view(&app).line_mode.is_some(), "select lines stays open");
    }

    #[test]
    fn capital_s_opens_and_closes_select_lines_and_c_does_not() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        let clone = LocalRepo {
            dir: PathBuf::from("/clone"),
            renames: HashMap::new(),
            merge_base: "base000".to_string(),
        };
        app.set_repo(&pr, Ok(clone));
        view_mut(&mut app).tree_view = false;
        view_mut(&mut app).diff_width = 80;
        view_mut(&mut app).file_state.select(Some(0));
        app.handle_key(key(KeyCode::Char('c')));
        assert!(view(&app).line_mode.is_none(), "c no longer opens it");
        app.handle_key(key(KeyCode::Char('S')));
        assert!(view(&app).line_mode.is_some(), "{:?}", app.error);
        app.handle_key(key(KeyCode::Char('S')));
        assert!(view(&app).line_mode.is_none(), "S closes it again");
        app.handle_key(key(KeyCode::Char('S')));
        app.handle_key(key(KeyCode::Char('h')));
        assert!(view(&app).line_mode.is_none(), "h closes it too");
        assert!(
            matches!(app.screen, Screen::Detail(_)),
            "h stops at the diff"
        );
    }

    #[test]
    fn an_older_load_that_finishes_last_does_not_replace_the_newer_one() {
        let (mut app, pr) = files_tab(Vec::new());
        let first = app.start_load(&pr).unwrap();
        let second = app.start_load(&pr).unwrap();
        let mut newer = crate::model::tests::sample_detail();
        newer.head_oid = "new".to_string();
        let mut older = crate::model::tests::sample_detail();
        older.head_oid = "old".to_string();
        let mut new_activity = crate::model::tests::sample_activity();
        new_activity.revision = newer.revision();
        app.set_loaded_detail(&pr, second, Ok(newer));
        app.set_loaded_activity(&pr, second, Ok(new_activity));
        app.set_loaded_detail(&pr, first, Err("late and stale".to_string()));
        app.set_loaded_detail(&pr, first, Ok(older));
        let Some(Ok(shown)) = &view(&app).detail else {
            panic!("the newer detail stays");
        };
        assert_eq!(shown.head_oid, "new");
        app.set_loaded_activity(&pr, first, Err("stale".to_string()));
        assert!(
            matches!(view(&app).activity, Some(Ok(_))),
            "stale activity dropped"
        );
        assert!(view(&app).activity.as_ref().is_some_and(|result| {
            result
                .as_ref()
                .is_ok_and(|activity| activity.revision.head_oid == "new")
        }));
    }

    #[test]
    fn the_diff_pane_names_the_block_of_the_hunk_at_its_top() {
        let (mut app, pr) = files_tab(vec![file("app.py", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().unwrap();
        assert!(app.wants_structure(&job), "asked once");
        assert!(!app.wants_structure(&job), "not again");
        let drawn = "@@ -1,3 +1,3 @@\n a\n b\n@@ -10,3 +10,3 @@\n c\n d\n";
        app.set_diff(
            &pr,
            job.key,
            crate::highlight::to_text(drawn.as_bytes(), None),
        );
        let head = "class A:\n    def one(self):\n        x = 1\n\n\n\n\n\nclass B:\n    def two(self):\n        y = 2\n";
        let outline = crate::syntax::outline("app.py", head.as_bytes());
        app.set_outline(&pr, "head999".to_string(), "app.py".to_string(), outline);
        let firsts = vec![
            crate::line_diff::LineAt::New(3),
            crate::line_diff::LineAt::New(11),
        ];
        app.set_hunk_firsts(&pr, "app.py".to_string(), firsts);
        assert_eq!(view(&app).hunk_place().as_deref(), Some("A > one"));
        view_mut(&mut app).diff_scroll = 3;
        assert_eq!(view(&app).hunk_place().as_deref(), Some("B > two"));
        // A renderer whose hunks do not line up with git's names nothing.
        app.set_hunk_firsts(
            &pr,
            "app.py".to_string(),
            vec![crate::line_diff::LineAt::New(3)],
        );
        assert_eq!(view(&app).hunk_place(), None);
        // Nor does difftastic, even with as many hunks as git.
        let firsts = vec![
            crate::line_diff::LineAt::New(3),
            crate::line_diff::LineAt::New(11),
        ];
        app.set_hunk_firsts(&pr, "app.py".to_string(), firsts);
        let key = view(&app).current_diff_key().unwrap();
        let drawn = "app.py --- 1/2 --- Python\n a\napp.py --- 2/2 --- Python\n b\n";
        app.set_diff(&pr, key, crate::highlight::to_text(drawn.as_bytes(), None));
        assert_eq!(view(&app).hunk_place(), None, "difftastic");
    }

    #[test]
    fn new_commits_after_a_reload_drop_the_stale_files_and_diffs() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        let same = crate::model::tests::sample_detail();
        app.set_detail(&pr, Ok(same.clone()));
        assert!(
            view(&app).files.is_some(),
            "the same commits keep the files"
        );
        let firsts = vec![crate::line_diff::LineAt::New(1)];
        app.set_hunk_firsts(&pr, "a.md".to_string(), firsts);
        let mut pushed = same;
        pushed.head_oid = "pushed".to_string();
        app.set_detail(&pr, Ok(pushed));
        assert!(view(&app).files.is_none(), "the file list loads again");
        assert!(
            view(&app).hunk_firsts.is_empty(),
            "the hunks are read again"
        );
        assert!(matches!(view(&app).repo, RepoState::Unknown));
        assert_eq!(view(&app).tab, Tab::Files);
        assert!(
            view(&app).activity.is_none(),
            "activity from the old revision is dropped"
        );
        assert!(app.take_files_request().is_some());
    }

    #[test]
    fn a_failed_label_write_loads_the_pr_again_to_show_what_github_has() {
        let (mut app, pr) = files_tab(Vec::new());
        let labels = Action::SetLabels {
            pr: pr.clone(),
            pull_request_id: "PR_node".to_string(),
            add: vec!["L1".to_string()],
            remove: vec!["L2".to_string()],
        };
        let id = app.begin_write(&labels).expect("label write id");
        app.set_written(id, &pr, Err("label not found".to_string()));
        assert!(app.reload_after_write.contains(&pr));
        assert_eq!(app.error.as_deref(), Some("label not found"));
        let reply = Action::ReplyToThread {
            pr: pr.clone(),
            pull_request_id: "PR_node".to_string(),
            thread: "T1".to_string(),
            body: "ok".to_string(),
            pending_review: None,
        };
        app.reload_after_write.clear();
        let id = app.begin_write(&reply).expect("reply write id");
        app.set_written(id, &pr, Err("offline".to_string()));
        assert!(
            app.reload_after_write.contains(&pr),
            "a failed reply loads the PR to show where it went"
        );
    }

    #[test]
    fn select_lines_names_the_block_around_the_cursor_on_either_side() {
        let (mut app, pr) = files_tab(vec![file("app.py", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        let parse = |code: &str| crate::syntax::outline("app.py", code.as_bytes());
        let base = "class A:\n    def old(self):\n        x = 1\n";
        let head = "class A:\n    def new(self):\n        x = 2\n";
        app.set_outline(
            &pr,
            "base000".to_string(),
            "app.py".to_string(),
            parse(base),
        );
        app.set_outline(
            &pr,
            "head999".to_string(),
            "app.py".to_string(),
            parse(head),
        );
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "app.py".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,3 +1,3 @@\n class A:\n-    def old(self):\n-        x = 1\n+    def new(self):\n+        x = 2\n",
            ))),
            cursor: 1,
            anchor: None,
            scroll: 0,
        });
        let place = |app: &mut App, cursor| {
            view_mut(app).line_mode.as_mut().unwrap().cursor = cursor;
            view(app).line_place()
        };
        assert_eq!(place(&mut app, 0), None, "the hunk header");
        assert_eq!(place(&mut app, 1).as_deref(), Some("A"));
        assert_eq!(
            place(&mut app, 3).as_deref(),
            Some("A > old"),
            "removed: the base"
        );
        assert_eq!(
            place(&mut app, 5).as_deref(),
            Some("A > new"),
            "added: the head"
        );
    }

    #[test]
    fn d_offers_the_lines_names_then_walks_the_definitions() {
        let (mut app, pr) = files_tab(vec![file("app.py", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "app.py".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -1,1 +1,1 @@\n-old()\n+bar = foo(x)\n",
            ))),
            cursor: 2,
            anchor: None,
            scroll: 0,
        });
        let Some(Action::LineNames { commit, line, .. }) = app.handle_key(key(KeyCode::Char('D')))
        else {
            panic!("expected the line's names");
        };
        assert_eq!((commit.as_str(), line), ("head999", 1));
        app.set_line_names(
            &pr,
            vec!["foo".to_string(), "bar".to_string(), "x".to_string()],
        );
        let prompt = app.prompt.as_ref().expect("several names: a prompt");
        assert_eq!(prompt.text, "foo", "the call first");
        let Some(Action::FindDefinition { name, .. }) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("expected a lookup");
        };
        assert_eq!(name, "foo");
        let hit = |path: &str, line| GrepHit {
            path: path.to_string(),
            line,
            text: "def foo():".to_string(),
        };
        app.set_definitions(&pr, name, Ok((vec![hit("a.py", 3), hit("b.py", 9)], false)));
        let Some(Action::ShowFile { path, line, .. }) = app.queued.take() else {
            panic!("expected the first definition");
        };
        assert_eq!((path.as_str(), line), ("a.py", 3));
        let Some(Action::ShowFile { path, .. }) = app.handle_key(key(KeyCode::Char('n'))) else {
            panic!("expected the next definition");
        };
        assert_eq!(path, "b.py");
        assert_eq!(view(&app).overlays.len(), 1, "one file view at a time");
        let Some(Action::ShowFile { path, .. }) = app.handle_key(key(KeyCode::Char('n'))) else {
            panic!("expected a wrap");
        };
        assert_eq!(path, "a.py", "past the last, back to the first");
        app.handle_key(key(KeyCode::Esc));
        assert!(view(&app).overlays.is_empty() && view(&app).def_walk.is_none());
        assert!(view(&app).line_mode.is_some(), "back in select lines");
    }

    #[test]
    fn d_looks_up_a_lone_name_at_once_and_says_when_nothing_defines_it() {
        let (mut app, pr) = files_tab(vec![file("app.py", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        app.set_line_names(&pr, vec!["foo".to_string()]);
        assert!(app.prompt.is_none());
        assert!(matches!(
            app.queued.take(),
            Some(Action::FindDefinition { .. })
        ));
        app.set_definitions(&pr, "foo".to_string(), Ok((Vec::new(), false)));
        assert_eq!(
            app.error.as_deref(),
            Some("no definition of foo at the PR head; it may come from a library")
        );
        app.set_line_names(&pr, Vec::new());
        assert_eq!(
            app.error.as_deref(),
            Some("no names on this line to look up")
        );
    }

    #[test]
    fn t_opens_every_thread_and_brackets_walk_the_thread_lines() {
        let (mut app, pr) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        app.set_activity(&pr, Ok(crate::model::tests::sample_activity()));
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -10,3 +10,3 @@\n x\n y\n z\n",
            ))),
            cursor: 3,
            anchor: None,
            scroll: 0,
        });
        let cursor = |app: &App| view(app).line_mode.as_ref().unwrap().cursor;
        view_mut(&mut app).line_mode.as_mut().unwrap().cursor = 1;
        app.handle_key(key(KeyCode::Char('t')));
        assert!(view(&app).threads_open, "t works on any line");
        app.handle_key(key(KeyCode::Char('t')));
        assert!(!view(&app).threads_open, "t again closes them");
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(cursor(&app), 3, "line 12 holds the thread");
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.error.as_deref(), Some("no review thread below"));
        assert_eq!(cursor(&app), 3);
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.error.as_deref(), Some("no review thread above"));
        view_mut(&mut app).line_mode.as_mut().unwrap().path = "c.md".to_string();
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.error.as_deref(),
            Some("this file has no review threads")
        );
    }

    #[test]
    fn bracket_up_past_the_first_thread_line_goes_to_the_outdated_threads() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        app.set_activity(&pr, Ok(crate::model::tests::sample_activity()));
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse("@@ -1,3 +1,3 @@\n x\n y\n z\n"))),
            cursor: 3,
            anchor: None,
            scroll: 40,
        });
        app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.error, None);
        let mode = view(&app).line_mode.as_ref().unwrap();
        assert_eq!((mode.cursor, mode.scroll), (0, 0), "the top shows them");
        assert_eq!(view(&app).line_followed, Some(0), "and stays there");
    }

    #[test]
    fn a_parsed_file_is_known_so_it_is_not_parsed_again() {
        let (mut app, pr) = files_tab(vec![file("b.py", ViewedState::Unviewed)]);
        assert!(!app.knows_outline(&pr, "c1", "b.py"));
        app.set_outline(&pr, "c1".to_string(), "b.py".to_string(), None);
        assert!(
            app.knows_outline(&pr, "c1", "b.py"),
            "a file with no outline counts too"
        );
        assert!(
            !app.knows_outline(&pr, "c2", "b.py"),
            "another commit is another file"
        );
    }

    #[test]
    fn the_footer_shows_the_keys_for_what_is_under_the_cursor() {
        let keys = |app: &App| -> Vec<(String, String)> {
            crate::ui::detail_hints(view(app))
                .into_iter()
                .map(|(key, action)| (key.to_string(), action))
                .collect()
        };
        let has = |app: &App, key: &str| keys(app).iter().any(|(k, _)| k == key);
        let at = |app: &App, key: &str| keys(app).iter().position(|(k, _)| k == key);

        let (mut app, _) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        assert!(has(&app, "M"), "merge and draft show on Files changed");
        assert_eq!(
            at(&app, "J/K"),
            Some(2),
            "scroll diff right after next file"
        );
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(at(&app, "enter"), Some(1), "enter opens the commit");
        assert!(!has(&app, "w"), "the diff pane's title shows w");
        app.handle_key(key(KeyCode::Char('4')));
        let label = |app: &App, key: &str| {
            let hints = keys(app);
            hints
                .into_iter()
                .find(|(k, _)| k == key)
                .map(|(_, action)| action)
        };
        assert_eq!(label(&app, "z").as_deref(), Some("hide list"));
        view_mut(&mut app).file_list_hidden = true;
        assert_eq!(label(&app, "z").as_deref(), Some("show list"));
        view_mut(&mut app).file_list_hidden = false;
        assert!(!has(&app, "n/N"));
        view_mut(&mut app).find = Some("x".to_string());
        assert_eq!(
            at(&app, "n/N"),
            Some(0),
            "after a find, the next match first"
        );
        app.handle_key(key(KeyCode::Char('1')));
        assert!(
            at(&app, "M") < at(&app, "F"),
            "merge before the comment order"
        );
        for tab in ['2', '3'] {
            app.handle_key(key(KeyCode::Char(tab)));
            assert!(has(&app, "M"), "tab {tab}");
        }

        let (mut app, _) = lines_with_a_draft(2);
        let hints = keys(&app);
        assert!(hints.contains(&("enter".to_string(), "edit pending".to_string())));
        assert!(hints.contains(&("V".to_string(), "range".to_string())));
        assert!(has(&app, "D"));
        assert!(hints.contains(&("R".to_string(), "review (1 pending)".to_string())));
        assert!(
            !has(&app, "X"),
            "no pending review on GitHub in this fixture"
        );
        if let Some(Ok(activity)) = view_mut(&mut app).activity.as_mut() {
            activity.pending_review = Some("PRR_1".to_string());
        }
        assert!(!has(&app, "X"), "X does not work in select lines");
        view_mut(&mut app).line_mode = None;
        assert_eq!(
            at(&app, "X"),
            at(&app, "R").map(|r| r + 1),
            "discard next to review"
        );

        let (mut app, _) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        let lines = |cursor| LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -10,3 +10,3 @@\n x\n y\n z\n",
            ))),
            cursor,
            anchor: None,
            scroll: 0,
        };
        view_mut(&mut app).line_mode = Some(lines(3));
        assert_eq!(
            at(&app, "r"),
            Some(3),
            "on a thread: reply right after comment"
        );
        assert_eq!(at(&app, "u"), Some(4));
        view_mut(&mut app).line_mode = Some(lines(1));
        assert!(!has(&app, "r") && !has(&app, "u"), "no thread on this line");
        if let Some(Ok(activity)) = view_mut(&mut app).activity.as_mut() {
            activity.drafts.push(crate::model::Draft {
                id: "C2".to_string(),
                path: "b.md".to_string(),
                side: Side::Right,
                line: 12,
                start_line: None,
                body: "Draft".to_string(),
                reply: false,
            });
        }
        view_mut(&mut app).line_mode = Some(lines(3));
        assert_eq!(at(&app, "enter"), Some(1), "your pending comment first");
        assert!(
            has(&app, "r") && has(&app, "u"),
            "and the thread on the line"
        );
        assert!(has(&app, "]/["), "the file still has threads to go to");
    }

    #[test]
    fn r_replies_to_the_thread_on_the_line_and_u_resolves_it() {
        let (mut app, pr) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        let lines = |cursor| LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -10,3 +10,3 @@\n x\n y\n z\n",
            ))),
            cursor,
            anchor: None,
            scroll: 0,
        };
        view_mut(&mut app).line_mode = Some(lines(1));
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(
            app.error.as_deref(),
            Some("no review thread on this line; ] goes to the next")
        );
        assert!(app.handle_key(key(KeyCode::Char('u'))).is_none());
        view_mut(&mut app).line_mode = Some(lines(3));
        app.handle_key(key(KeyCode::Char('r')));
        let kind = app.composer.as_ref().map(|composer| composer.kind.clone());
        assert_eq!(
            kind,
            Some(ComposeKind::Reply {
                thread: "T2".to_string(),
                author: "lead".to_string(),
                place: "b.md line 12".to_string(),
            })
        );
        type_text(&mut app, "thanks");
        app.handle_key(ctrl('s'));
        let pending = app.composer.as_ref().unwrap().pending_review.clone();
        let Some(Action::ReplyToThread {
            pr: to,
            pull_request_id,
            thread,
            body,
            pending_review: joins,
        }) = app.handle_key(key(KeyCode::Char('y')))
        else {
            panic!("y sends the reply");
        };
        assert_eq!(
            (to, pull_request_id, thread, body, joins),
            (
                pr.clone(),
                "PR_node".to_string(),
                "T2".to_string(),
                "thanks".to_string(),
                pending
            )
        );
        app.composer = None;
        let Some(Action::ResolveThread {
            thread, resolved, ..
        }) = app.handle_key(key(KeyCode::Char('u')))
        else {
            panic!("u resolves the thread");
        };
        assert_eq!((thread.as_str(), resolved), ("T2", true));
    }

    /// Select lines on b.md lines 10-12, with a pending comment of yours on line 11.
    fn lines_with_a_draft(cursor: usize) -> (App, PrRef) {
        let (mut app, pr) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        let view = view_mut(&mut app);
        if let Some(Ok(activity)) = view.activity.as_mut() {
            activity.drafts.push(crate::model::Draft {
                id: "C1".to_string(),
                path: "b.md".to_string(),
                side: Side::Right,
                line: 11,
                start_line: None,
                body: "Draft note".to_string(),
                reply: false,
            });
        }
        view.line_mode = Some(LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse(
                "@@ -10,3 +10,3 @@\n x\n y\n z\n",
            ))),
            cursor,
            anchor: None,
            scroll: 0,
        });
        (app, pr)
    }

    #[test]
    fn enter_on_a_pending_comment_edits_it_and_a_range_starts_a_new_one() {
        let (mut app, pr) = lines_with_a_draft(2);
        app.handle_key(key(KeyCode::Enter));
        let composer = app.composer.as_ref().expect("enter opens the box");
        assert_eq!(
            composer.kind,
            ComposeKind::EditDraft {
                comment: "C1".to_string(),
                place: "b.md line 11".to_string(),
            }
        );
        assert_eq!(composer.editor.text, "Draft note", "the box holds its text");
        type_text(&mut app, " again");
        app.handle_key(ctrl('s'));
        let action = app.handle_key(key(KeyCode::Char('y')));
        let Some(Action::EditDraft {
            pr: to,
            comment,
            body,
        }) = action
        else {
            panic!("y saves the edit, got {action:?}");
        };
        assert_eq!(
            (to, comment.as_str(), body.as_str()),
            (pr, "C1", "Draft note again")
        );

        let (mut app, _) = lines_with_a_draft(2);
        app.handle_key(key(KeyCode::Char('V')));
        app.handle_key(key(KeyCode::Enter));
        let kind = app.composer.as_ref().map(|composer| composer.kind.clone());
        assert!(
            matches!(kind, Some(ComposeKind::LineComment(_))),
            "V marks the line for a new comment: {kind:?}"
        );
    }

    #[test]
    fn x_deletes_the_pending_comment_on_the_line_after_a_y() {
        let (mut app, _) = lines_with_a_draft(1);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(
            app.error.as_deref(),
            Some("no pending comment of yours on this line")
        );
        let (mut app, _) = lines_with_a_draft(2);
        app.handle_key(key(KeyCode::Char('x')));
        type_text(&mut app, "y");
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&action, Some(Action::DeleteDraft { comment, .. }) if comment == "C1"),
            "{action:?}"
        );
        let (mut app, _) = lines_with_a_draft(2);
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.error.as_deref(), Some("comment not deleted"));
    }

    #[test]
    fn u_on_the_first_row_reopens_the_outdated_thread() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse("@@ -1,1 +1,1 @@\n x\n"))),
            cursor: 0,
            anchor: None,
            scroll: 0,
        });
        let Some(Action::ResolveThread {
            pr: on,
            thread,
            resolved,
        }) = app.handle_key(key(KeyCode::Char('u')))
        else {
            panic!("u acts on the outdated thread");
        };
        assert_eq!(on, pr);
        assert_eq!(
            (thread.as_str(), resolved),
            ("T1", false),
            "T1 is resolved, so u reopens it"
        );
    }

    #[test]
    fn a_click_flips_one_thread_and_t_resets_every_one() {
        let (mut app, pr) = files_tab(vec![file("b.md", ViewedState::Unviewed)]);
        app.set_activity(&pr, Ok(crate::model::tests::sample_activity()));
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "b.md".to_string(),
            rows: Some(Ok(crate::line_diff::parse("@@ -12,1 +12,1 @@\n z\n"))),
            cursor: 1,
            anchor: None,
            scroll: 0,
        });
        view_mut(&mut app).clicks = vec![ClickTarget {
            area: ratatui::layout::Rect::new(0, 9, 40, 1),
            click: Click::Thread(0),
        }];
        app.handle_click(5, 9);
        assert!(view(&app).thread_open("T2"), "the click opens it");
        app.handle_click(5, 9);
        assert!(!view(&app).thread_open("T2"), "a second click closes it");
        app.handle_click(5, 9);
        app.handle_key(key(KeyCode::Char('t')));
        assert!(view(&app).thread_open("T2"), "t opens every thread");
        assert!(
            view(&app).flipped_threads.is_empty(),
            "and forgets the clicks"
        );
    }

    #[test]
    fn an_unchanged_line_holds_threads_on_either_side() {
        let rows = crate::line_diff::parse("@@ -9,2 +12,2 @@\n same\n-gone\n+new\n");
        let (same, gone, new) = (&rows[1], &rows[2], &rows[3]);
        use crate::model::Side::{Left, Right};
        assert!(row_holds(same, (Left, 9)) && row_holds(same, (Right, 12)));
        assert!(row_holds(gone, (Left, 10)) && !row_holds(gone, (Right, 13)));
        assert!(row_holds(new, (Right, 13)) && !row_holds(new, (Left, 10)));
    }

    #[test]
    fn select_lines_on_a_binary_file_says_so_instead_of_crashing() {
        let (mut app, _) = files_tab(vec![file("logo.png", ViewedState::Unviewed)]);
        let diff =
            "diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n";
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "logo.png".to_string(),
            rows: Some(Ok(crate::line_diff::parse(diff))),
            cursor: 0,
            anchor: None,
            scroll: 0,
        });
        // o opens the menu, with no line for the editor; esc closes it.
        for code in [
            KeyCode::Enter,
            KeyCode::Char('y'),
            KeyCode::Char('o'),
            KeyCode::Esc,
        ] {
            app.handle_key(key(code));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.error.as_deref(),
            Some("this file has no lines to comment on")
        );
    }

    #[test]
    fn the_wheel_moves_the_cursor_in_select_lines() {
        let (mut app, _) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        let diff = "@@ -1,6 +1,6 @@\n a\n b\n c\n d\n e\n f\n";
        view_mut(&mut app).line_mode = Some(LineMode {
            path: "a.rs".to_string(),
            rows: Some(Ok(crate::line_diff::parse(diff))),
            cursor: 0,
            anchor: None,
            scroll: 0,
        });
        let column = view(&app).diff_left + 5;
        app.handle_scroll(column, 1);
        assert_eq!(view(&app).line_mode.as_ref().unwrap().cursor, 3);
        app.handle_scroll(column, 1);
        assert_eq!(
            view(&app).line_mode.as_ref().unwrap().cursor,
            6,
            "stops at the last row"
        );
        app.handle_scroll(column, -1);
        assert_eq!(view(&app).line_mode.as_ref().unwrap().cursor, 3);
    }

    #[test]
    fn comment_mode_targets_a_line_or_a_one_sided_range() {
        let diff = "@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";
        let mut mode = LineMode {
            path: "a.rs".to_string(),
            rows: Some(Ok(crate::line_diff::parse(diff))),
            cursor: 3,
            anchor: None,
            scroll: 0,
        };
        let target = mode.target().unwrap();
        assert_eq!(
            (target.side, target.line, target.start_line),
            (Side::Right, 2, None)
        );
        mode.anchor = Some(1);
        assert!(
            mode.target().unwrap_err().contains("one side"),
            "keep, old, new mixes sides"
        );
        mode.cursor = 1;
        mode.anchor = None;
        assert_eq!(
            mode.target().unwrap().line,
            1,
            "an unchanged line takes a comment"
        );
        mode.cursor = 0;
        assert!(mode.target().is_err(), "the hunk header takes none");
    }

    #[test]
    fn a_write_says_it_is_saving_then_saved_until_the_next_key() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        let action = Action::DiscardReview {
            pr: pr.clone(),
            review_id: "PRR_1".to_string(),
            expected: None,
        };
        let id = app.begin_write(&action).expect("discard write id");
        app.set_written(id, &pr, Ok(()));
        assert_eq!(
            (app.saving, app.saved.as_deref()),
            (None, Some("pending review discarded"))
        );
        app.handle_key(key(KeyCode::Char('j')));
        assert!(app.saved.is_none(), "the next key clears it");
    }

    #[test]
    fn a_review_picks_its_verdict_confirms_and_sends() {
        let (mut app, pr) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(ctrl('s'));
        let error = app.composer.as_ref().unwrap().error.clone();
        assert!(
            error.unwrap().contains("write a comment"),
            "an empty Comment is refused"
        );
        app.handle_key(key(KeyCode::Tab));
        type_text(&mut app, "ship it");
        app.handle_key(ctrl('s'));
        assert!(app.composer.as_ref().unwrap().confirming);
        let Some(action) = app.handle_key(key(KeyCode::Char('y'))) else {
            panic!("y sends the review");
        };
        let Action::SubmitReview {
            verdict,
            body,
            head_oid,
            pending,
            ..
        } = &action
        else {
            panic!("y sends the review");
        };
        assert_eq!((*verdict, body.as_str()), (Verdict::Approve, "ship it"));
        assert!(pending.is_none());
        assert_eq!(
            head_oid, "head999",
            "the review is pinned to the commit shown"
        );
        let id = app.begin_write(&action).expect("review write id");
        app.set_written(id, &pr, Err("GitHub said no".to_string()));
        let composer = app.composer.as_ref().expect("a failed send keeps the text");
        assert_eq!(composer.editor.text, "ship it");
        let id = app.begin_write(&action).expect("retry review write id");
        app.set_written(id, &pr, Ok(()));
        assert!(app.composer.is_none());
        assert!(
            app.reload_after_write.contains(&pr),
            "the PR loads again to show the review"
        );
    }

    #[test]
    fn your_own_pr_takes_only_comment_and_esc_asks_before_dropping_text() {
        let (mut app, _) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        if let Screen::Detail(view) = &mut app.screen
            && let Some(Ok(detail)) = &mut view.detail
        {
            detail.viewer_is_author = true;
        }
        app.handle_key(key(KeyCode::Char('R')));
        app.handle_key(key(KeyCode::Tab));
        let kind = &app.composer.as_ref().unwrap().kind;
        assert!(matches!(
            kind,
            ComposeKind::Review {
                verdict: Verdict::Comment,
                ..
            }
        ));
        type_text(&mut app, "draft");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.composer.is_some(), "the first esc asks");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.composer.is_none());
    }

    #[test]
    fn ctrl_c_in_the_box_copies_the_selection() {
        let (mut app, _) = files_tab(vec![file("a.rs", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('R')));
        type_text(&mut app, "one two");
        app.handle_key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
        ));
        let action = app.handle_key(ctrl('c'));
        assert!(matches!(action, Some(Action::Copy(text)) if text == "two"));
        app.handle_paste("2");
        assert_eq!(app.composer.as_ref().unwrap().editor.text, "one 2");
    }

    /// An open PR with its detail loaded and the Files tab showing.
    fn mergeable(state: &str) -> PrDetail {
        let mut detail = crate::model::tests::sample_detail();
        detail.merge_state = state.to_string();
        detail.merge = crate::model::MergeOptions {
            methods: vec![MergeMethod::Squash, MergeMethod::Rebase],
            default_method: Some(MergeMethod::Rebase),
            can_write: true,
            ..Default::default()
        };
        detail
    }

    fn auto_on(method: MergeMethod) -> crate::model::AutoMerge {
        crate::model::AutoMerge { method, by: None }
    }

    type Panels = (MergePanel, [Result<Vec<MergeItem>, String>; 2]);

    /// The panel M opens on and each panel's rows or why it has none, or why M opens nothing.
    fn panels(detail: &PrDetail) -> Result<Panels, String> {
        let pr = PrRef {
            repo: "o/r".to_string(),
            number: 1,
        };
        MergeMenu::new(&pr, detail).map(|menu| (menu.panel, menu.panels))
    }

    fn rows(panel: &Result<Vec<MergeItem>, String>) -> Vec<MergeItem> {
        panel.clone().unwrap_or_else(|why| panic!("no rows: {why}"))
    }

    fn why(panel: &Result<Vec<MergeItem>, String>) -> String {
        panel.clone().expect_err("a reason, not rows")
    }

    #[test]
    fn the_merge_tab_merges_now_or_runs_auto_merge_and_draft_has_its_own() {
        use MergeItem::{BypassMerge, ChangeAuto, ConvertToDraft, DisableAuto, EnableAuto, Method};
        let (squash, rebase) = (MergeMethod::Squash, MergeMethod::Rebase);
        let mut editor = mergeable("CLEAN");
        editor.merge.can_update = true;
        let (open, [merge, draft]) = panels(&editor).unwrap();
        assert_eq!(open, MergePanel::Merge);
        assert_eq!(rows(&merge), [Method(squash), Method(rebase)]);
        assert_eq!(rows(&draft), [ConvertToDraft]);
        let (_, [merge, draft]) = panels(&mergeable("UNSTABLE")).unwrap();
        assert_eq!(rows(&merge), [Method(squash), Method(rebase)]);
        assert!(why(&draft).contains("cannot edit"));

        let mut blocked = mergeable("BLOCKED");
        blocked.merge.can_enable_auto_merge = true;
        let (_, [merge, _]) = panels(&blocked).unwrap();
        assert_eq!(rows(&merge), [EnableAuto(squash), EnableAuto(rebase)]);
        blocked.merge.can_bypass = true;
        let (_, [merge, _]) = panels(&blocked).unwrap();
        assert_eq!(
            rows(&merge),
            [
                EnableAuto(squash),
                EnableAuto(rebase),
                BypassMerge(squash),
                BypassMerge(rebase)
            ],
            "an admin can still merge at once"
        );

        let mut admin = mergeable("BEHIND");
        admin.merge.can_bypass = true;
        let (_, [merge, _]) = panels(&admin).unwrap();
        assert_eq!(
            rows(&merge),
            [BypassMerge(squash), BypassMerge(rebase)],
            "with no auto-merge, the admin's merge is the only way"
        );

        let mut on = mergeable("BLOCKED");
        on.merge.auto_merge = Some(auto_on(squash));
        on.merge.can_disable_auto_merge = true;
        let (open, [merge, _]) = panels(&on).unwrap();
        assert_eq!(open, MergePanel::Merge);
        assert_eq!(
            rows(&merge),
            [ChangeAuto(rebase), DisableAuto],
            "the other methods switch it, as GitHub keeps the old one on a second enable"
        );
        on.merge.can_disable_auto_merge = false;
        on.merge.can_update = true;
        let (_, [merge, _]) = panels(&on).unwrap();
        assert!(why(&merge).contains("auto-merge is on"));
        on.merge.can_bypass = true;
        let (_, [merge, _]) = panels(&on).unwrap();
        assert_eq!(
            rows(&merge),
            [BypassMerge(squash), BypassMerge(rebase)],
            "an admin can still merge at once while auto-merge waits"
        );
        on.merge.can_disable_auto_merge = true;
        let (_, [merge, _]) = panels(&on).unwrap();
        assert_eq!(
            rows(&merge),
            [
                ChangeAuto(rebase),
                DisableAuto,
                BypassMerge(squash),
                BypassMerge(rebase)
            ]
        );
        let pr = PrRef {
            repo: "o/r".to_string(),
            number: 1,
        };
        assert_eq!(
            MergeMenu::new(&pr, &on).unwrap().selected,
            0,
            "your usual method is only a bypass row here, so the cursor starts on top"
        );

        let mut draft_pr = editor.clone();
        draft_pr.lifecycle = Lifecycle::Draft;
        let (open, [merge, draft]) = panels(&draft_pr).unwrap();
        assert_eq!(open, MergePanel::Draft);
        assert!(why(&merge).contains("draft"));
        assert_eq!(rows(&draft), [MergeItem::ReadyForReview]);
    }

    #[test]
    fn the_merge_tab_says_why_it_cannot_merge() {
        let reasons = |detail: &PrDetail| match panels(detail) {
            Ok((_, [merge, _])) => why(&merge),
            Err(error) => error,
        };
        let mut reader = mergeable("CLEAN");
        reader.merge.can_write = false;
        assert!(reasons(&reader).contains("cannot merge"));
        assert!(reasons(&mergeable("DIRTY")).contains("conflicts"));
        for checking in ["UNKNOWN", ""] {
            let error = reasons(&mergeable(checking));
            assert!(error.contains("still checking"), "{checking}: {error}");
        }
        assert!(reasons(&mergeable("BLOCKED")).contains("auto-merge is off"));
        let mut merged = mergeable("CLEAN");
        merged.merge.can_update = true;
        merged.lifecycle = Lifecycle::Merged { by: None, at: None };
        assert_eq!(
            panels(&merged).unwrap_err(),
            "the PR is merged already",
            "no tab can act, so M opens nothing"
        );
        let mut draft = mergeable("CLEAN");
        draft.lifecycle = Lifecycle::Draft;
        assert!(panels(&draft).unwrap_err().contains("draft"));
    }

    #[test]
    fn tab_switches_to_draft_and_enter_acts_in_the_tab_shown() {
        let mut open = mergeable("CLEAN");
        open.merge.can_update = true;
        let sent_draft = |action: Option<Action>| match action {
            Some(Action::SetDraft { draft, .. }) => Some(draft),
            _ => None,
        };
        let (_, action) = merge_through_menu(open.clone(), &[KeyCode::Tab, KeyCode::Enter]);
        assert_eq!(sent_draft(action), Some(true));
        let (_, action) = merge_through_menu(open.clone(), &[KeyCode::BackTab, KeyCode::Enter]);
        assert_eq!(sent_draft(action), Some(true), "shift+tab wraps round");
        let (_, action) = merge_through_menu(
            open,
            &[
                KeyCode::Char('j'),
                KeyCode::Tab,
                KeyCode::Tab,
                KeyCode::Enter,
            ],
        );
        assert!(
            matches!(
                action,
                Some(Action::Merge {
                    request: MergeRequest::Now(MergeMethod::Rebase),
                    ..
                })
            ),
            "back on Merge, the cursor starts on your usual method: {action:?}"
        );
    }

    #[test]
    fn y_sends_the_draft_switch_and_other_answers_keep_it() {
        let sent = |action: Option<Action>| match action {
            Some(Action::SetDraft { draft, .. }) => Some(draft),
            _ => None,
        };
        let mut draft = mergeable("CLEAN");
        draft.merge.can_update = true;
        draft.lifecycle = Lifecycle::Draft;
        let (_, action) = merge_through_menu(draft.clone(), &[KeyCode::Enter]);
        assert_eq!(sent(action), Some(false), "ready for review");

        let (mut app, pr) = files_tab(Vec::new());
        app.set_detail(&pr, Ok(draft));
        app.handle_key(key(KeyCode::Char('M')));
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "n");
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.prompt.is_some(), "another answer asks again");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.error.as_deref(), Some("the PR stays a draft"));
    }

    /// Opens the PR on the given detail, presses M, moves j times, Enter, then y Enter.
    fn merge_through_menu(detail: PrDetail, keys: &[KeyCode]) -> (App, Option<Action>) {
        let (mut app, pr) = files_tab(Vec::new());
        app.set_detail(&pr, Ok(detail));
        app.handle_key(key(KeyCode::Char('M')));
        for code in keys {
            app.handle_key(key(*code));
        }
        if app.prompt.is_none() {
            return (app, None);
        }
        type_text(&mut app, "y");
        let action = app.handle_key(key(KeyCode::Enter));
        (app, action)
    }

    fn sent_request(action: Option<Action>) -> Option<MergeRequest> {
        match action {
            Some(Action::Merge {
                request, head_oid, ..
            }) => {
                assert_eq!(head_oid, "head999", "the head you saw guards the merge");
                Some(request)
            }
            _ => None,
        }
    }

    #[test]
    fn m_merges_with_the_picked_method_after_a_y() {
        let (app, action) = merge_through_menu(mergeable("CLEAN"), &[KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Now(MergeMethod::Rebase)),
            "the cursor starts on GitHub's default method"
        );
        assert!(app.merge_menu.is_none() && app.prompt.is_none());
        let (_, action) =
            merge_through_menu(mergeable("CLEAN"), &[KeyCode::Char('k'), KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Now(MergeMethod::Squash))
        );
        let (app, _) = merge_through_menu(mergeable("CLEAN"), &[KeyCode::Esc]);
        assert!(
            app.merge_menu.is_none() && app.prompt.is_none(),
            "esc sends nothing"
        );
    }

    #[test]
    fn a_merge_answer_other_than_y_warns_and_asks_again() {
        let (mut app, pr) = files_tab(Vec::new());
        app.set_detail(&pr, Ok(mergeable("CLEAN")));
        app.handle_key(key(KeyCode::Char('M')));
        app.handle_key(key(KeyCode::Enter));
        type_text(&mut app, "yes please");
        assert!(
            app.handle_key(key(KeyCode::Enter)).is_none(),
            "no merge sent"
        );
        let prompt = app.prompt.as_ref().expect("the question stays open");
        assert!(
            prompt
                .error
                .as_deref()
                .is_some_and(|error| error.contains("not sent"))
        );
        assert!(prompt.text.is_empty(), "the wrong answer is cleared");
        type_text(&mut app, "y");
        assert!(sent_request(app.handle_key(key(KeyCode::Enter))).is_some());

        app.handle_key(key(KeyCode::Char('M')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.prompt.is_none());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("not sent"))
        );
    }

    #[test]
    fn a_blocked_merge_turns_on_auto_merge_or_bypasses_when_ticked() {
        let mut auto = mergeable("BLOCKED");
        auto.merge.can_enable_auto_merge = true;
        let (_, action) = merge_through_menu(auto, &[KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Auto(MergeMethod::Rebase)),
            "the cursor starts on your usual method"
        );

        let mut admin = mergeable("BLOCKED");
        admin.merge.can_bypass = true;
        let (app, action) = merge_through_menu(admin.clone(), &[KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Now(MergeMethod::Rebase)),
            "a bypass row merges at once, starting on your usual method"
        );
        assert!(app.merge_menu.is_none());
        let bypassed = |app: &App| match &app.prompt {
            Some(Prompt {
                kind: PromptKind::ConfirmMerge { bypass, .. },
                ..
            }) => *bypass,
            _ => false,
        };
        let (mut app, pr) = files_tab(Vec::new());
        app.set_detail(&pr, Ok(admin.clone()));
        app.handle_key(key(KeyCode::Char('M')));
        app.handle_key(key(KeyCode::Enter));
        assert!(
            bypassed(&app),
            "the question says it bypasses the requirements"
        );

        let mut both = admin;
        both.merge.can_enable_auto_merge = true;
        let (_, action) = merge_through_menu(
            both.clone(),
            &[KeyCode::Char('j'), KeyCode::Char('j'), KeyCode::Enter],
        );
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Now(MergeMethod::Rebase)),
            "past the auto-merge rows, the same methods merge now"
        );
        let (_, action) = merge_through_menu(both, &[KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::Auto(MergeMethod::Rebase)),
            "the cursor still starts on auto-merge with your usual method"
        );

        let mut on = mergeable("BLOCKED");
        on.merge.auto_merge = Some(auto_on(MergeMethod::Squash));
        on.merge.can_disable_auto_merge = true;
        let (_, action) = merge_through_menu(on.clone(), &[KeyCode::Enter]);
        assert_eq!(
            sent_request(action),
            Some(MergeRequest::ChangeAuto(MergeMethod::Rebase))
        );
        let (_, action) = merge_through_menu(on, &[KeyCode::Char('j'), KeyCode::Enter]);
        assert_eq!(sent_request(action), Some(MergeRequest::DisableAuto));
    }

    #[test]
    fn m_on_a_pr_that_cannot_merge_says_why() {
        let mut merged = mergeable("CLEAN");
        merged.lifecycle = Lifecycle::Merged { by: None, at: None };
        let (app, action) = merge_through_menu(merged, &[]);
        assert!(action.is_none() && app.merge_menu.is_none());
        assert_eq!(app.error.as_deref(), Some("the PR is merged already"));
    }

    fn files_tab(files: Vec<ChangedFile>) -> (App, PrRef) {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let pr = view(&app).pr.clone();
        app.set_detail(&pr, Ok(crate::model::tests::sample_detail()));
        app.set_activity(&pr, Ok(crate::model::tests::sample_activity()));
        app.handle_key(key(KeyCode::Char('4')));
        app.set_files(&pr, Ok(files));
        (app, pr)
    }

    fn view(app: &App) -> &DetailView {
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        view
    }

    #[test]
    fn view_toggles_carry_over_to_the_next_pull_request() {
        let (mut app, _) = files_tab(Vec::new());
        app.renderer_names = vec!["word".to_string(), "delta".to_string()];
        app.sync_prefs();
        assert!(!app.sync_prefs(), "nothing changed since");
        for code in ['m', 'w', 't', 'V', 'z', '1', 'n', 'F'] {
            app.handle_key(key(KeyCode::Char(code)));
        }
        assert!(app.sync_prefs());
        assert!(!app.sync_prefs(), "saved once per change");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Enter));
        let view = view(&app);
        assert_eq!(view.renderer, 1);
        assert!(!view.diff_wrap && !view.tree_view && view.hide_viewed && view.file_list_hidden);
        assert!(view.comments.newest_first && view.comments.no_bots);
    }

    #[test]
    fn find_with_a_changed_files_path_or_name_opens_that_file() {
        let (mut app, _) = files_tab(vec![
            file("src/a.rs", ViewedState::Unviewed),
            file("docs/guide.md", ViewedState::Unviewed),
            file("src/mod.rs", ViewedState::Unviewed),
            file("lib/mod.rs", ViewedState::Viewed),
        ]);
        let find = |app: &mut App, text: &str| {
            app.ask(PromptKind::FindInDiff, "");
            type_text(app, text);
            app.handle_key(key(KeyCode::Enter))
        };
        view_mut(&mut app).folded_dirs.insert("docs".to_string());
        let action = find(&mut app, "docs/guide.md");
        assert!(action.is_none(), "no text search: {action:?}");
        assert_eq!(view(&app).selected_file(), Some(1), "its folder opens");
        assert!(view(&app).find.is_none());

        find(&mut app, "a.rs");
        assert_eq!(
            view(&app).selected_file(),
            Some(0),
            "a name held by one file"
        );

        find(&mut app, "mod.rs");
        assert_eq!(
            view(&app).find.as_deref(),
            Some("mod.rs"),
            "two files hold the name, so it searches the text"
        );

        view_mut(&mut app).hide_viewed = true;
        find(&mut app, "lib/mod.rs");
        assert_eq!(
            app.error.as_deref(),
            Some("lib/mod.rs is viewed, and viewed files are hidden; V shows them")
        );
    }

    #[test]
    fn files_tab_requests_its_list_once() {
        let mut app = app_with(vec![group("A", &[7], false)]);
        app.list_state.select(Some(1));
        app.handle_key(key(KeyCode::Enter));
        let pr = view(&app).pr.clone();
        assert!(app.take_files_request().is_none());
        app.handle_key(key(KeyCode::Char('4')));
        assert!(app.take_files_request().is_none(), "waits for the detail");
        app.set_detail(&pr, Ok(crate::model::tests::sample_detail()));
        assert!(app.take_files_request().is_some());
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Char('4')));
        assert!(app.take_files_request().is_none());
    }

    #[test]
    fn reloading_on_the_files_tab_requests_the_list_again() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.take_files_request().is_none(), "waits for the detail");
        app.set_detail(&pr, Ok(crate::model::tests::sample_detail()));
        assert!(app.take_files_request().is_some());
    }

    fn ready_repo(app: &mut App, pr: &PrRef) {
        let renames = HashMap::from([("b.md".to_string(), "old/b.md".to_string())]);
        app.set_repo(
            pr,
            Ok(LocalRepo {
                dir: PathBuf::from("/clone"),
                renames,
                merge_base: "base000".to_string(),
            }),
        );
        let Screen::Detail(view) = &mut app.screen else {
            panic!("expected detail screen")
        };
        view.diff_width = 80;
    }

    #[test]
    fn the_repo_is_requested_once_the_detail_loads() {
        let (mut app, _) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        let job = app.take_repo_request().expect("repo job");
        assert_eq!(
            (job.base_oid.as_str(), job.head_oid.as_str()),
            ("base000", "head999")
        );
        assert!(app.take_repo_request().is_none(), "asked twice");
    }

    #[test]
    fn quiet_files_are_asked_for_once_and_stale_answers_are_dropped() {
        let added = ChangedFile {
            change: "added".to_string(),
            ..file("new.py", ViewedState::Unviewed)
        };
        let mut files = vec![file("a.py", ViewedState::Unviewed), added];
        for path in ["a.md", "a.json", "a.yaml", "Makefile"] {
            files.push(file(path, ViewedState::Unviewed));
        }
        let (mut app, pr) = files_tab(files);
        assert!(app.take_quiet_request().is_none(), "waits for the clone");
        ready_repo(&mut app, &pr);
        let mut job = app.take_quiet_request().expect("quiet job");
        assert_eq!(job.paths, ["a.py"], "only modified code files");
        assert_eq!(
            (job.base.as_str(), job.head.as_str()),
            ("base000", "head999")
        );
        assert!(app.take_quiet_request().is_none(), "asked twice");

        let quiet = HashMap::from([("a.py".to_string(), QuietChange::Comments)]);
        job.head = "old".to_string();
        app.set_quiet(&job, quiet.clone());
        assert!(view(&app).quiet.is_empty(), "an older head's answer");
        job.head = "head999".to_string();
        app.set_quiet(&job, quiet.clone());
        assert_eq!(view(&app).quiet, quiet);
    }

    #[test]
    fn a_pr_without_code_files_starts_no_quiet_check() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        assert!(app.take_quiet_request().is_none());
    }

    #[test]
    fn a_renamed_file_diffs_with_both_names() {
        let (mut app, pr) = files_tab(vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        ready_repo(&mut app, &pr);
        let first = app.take_diff_request().expect("diff job");
        assert_eq!(first.paths, ["a.md"]);
        assert!(
            app.take_diff_request().is_none(),
            "the pending diff was requested again"
        );
        app.handle_key(key(KeyCode::Char('j')));
        let second = app.take_diff_request().expect("diff job");
        assert_eq!(second.paths, ["old/b.md", "b.md"]);
        assert_eq!(
            (second.base.as_str(), second.head.as_str()),
            ("base000", "head999")
        );
    }

    #[test]
    fn m_switches_renderer_and_needs_a_new_diff() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        app.renderer_names = vec!["word".to_string(), "delta".to_string()];
        ready_repo(&mut app, &pr);
        let first = app.take_diff_request().unwrap();
        app.set_diff(
            &pr,
            first.key,
            crate::highlight::to_text(b"\x1b[32m+added\x1b[0m\n", None),
        );
        assert!(app.take_diff_request().is_none());
        app.handle_key(key(KeyCode::Char('m')));
        assert_eq!(app.take_diff_request().unwrap().key.renderer, 1);
        app.handle_key(key(KeyCode::Char('m')));
        assert!(app.take_diff_request().is_none(), "renderer 0 is cached");
    }

    #[test]
    fn a_commit_diffs_against_its_parent() {
        let (mut app, pr) = files_tab(vec![]);
        app.handle_key(key(KeyCode::Char('2')));
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().expect("diff job");
        assert_eq!(
            (job.base.as_str(), job.head.as_str()),
            ("aaa111~1", "aaa111")
        );
        assert!(job.paths.is_empty());
    }

    #[test]
    fn every_y_question_warns_on_another_answer_like_merge() {
        let (mut app, pr) = files_tab(vec![]);
        let questions = [
            (
                PromptKind::ConfirmDiscard {
                    pr: pr.clone(),
                    review_id: "PRR_1".to_string(),
                    expected: None,
                },
                "review not discarded: type y, then enter, to discard it; esc cancels",
            ),
            (
                PromptKind::ConfirmDraft {
                    pr: pr.clone(),
                    pull_request_id: "PR_node".to_string(),
                    draft: true,
                    auto_merge: false,
                },
                "the PR stays ready for review: type y, then enter, to convert it to a draft; esc cancels",
            ),
            (
                PromptKind::ConfirmDraft {
                    pr: pr.clone(),
                    pull_request_id: "PR_node".to_string(),
                    draft: false,
                    auto_merge: false,
                },
                "the PR stays a draft: type y, then enter, to mark it ready for review; esc cancels",
            ),
            (
                PromptKind::ConfirmDeleteDraft {
                    pr: pr.clone(),
                    comment: "C1".to_string(),
                    place: "b.md line 11".to_string(),
                },
                "comment not deleted: type y, then enter, to delete it; esc cancels",
            ),
            (
                PromptKind::ConfirmClone {
                    pr: pr.clone(),
                    dir: PathBuf::from("/w/app"),
                },
                "not cloned: type y, then enter, to clone it; esc cancels",
            ),
        ];
        for (kind, warning) in questions {
            app.ask(kind.clone(), "");
            type_text(&mut app, "n");
            assert!(app.handle_key(key(KeyCode::Enter)).is_none(), "{kind:?}");
            let prompt = app.prompt.as_ref().expect("the question stays open");
            assert_eq!(prompt.error.as_deref(), Some(warning));
            assert!(prompt.text.is_empty(), "the wrong answer is cleared");
            assert!(prompt.kind == kind);
            app.prompt = None;
        }
    }

    #[test]
    fn declining_the_clone_leaves_a_message_and_no_action() {
        let (mut app, pr) = files_tab(vec![]);
        app.ask(
            PromptKind::ConfirmClone {
                pr: pr.clone(),
                dir: PathBuf::from("/w/app"),
            },
            "",
        );
        assert!(app.handle_key(key(KeyCode::Esc)).is_none());
        let Screen::Detail(view) = &app.screen else {
            panic!("expected detail screen")
        };
        assert!(matches!(view.repo, RepoState::Failed(_)));
        app.ask(
            PromptKind::ConfirmClone {
                pr,
                dir: PathBuf::from("/w/app"),
            },
            "",
        );
        app.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(Action::CloneRepo { .. })
        ));
    }

    #[test]
    fn v_marks_viewed_moves_on_and_asks_for_a_sync() {
        let (mut app, _) = files_tab(vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        let action = app.handle_key(key(KeyCode::Char('v')));
        assert!(
            matches!(action, Some(Action::SetViewed { ref paths, viewed: true, ref pull_request_id, .. })
            if paths == &["a.md"] && pull_request_id == "PR_node")
        );
        assert_eq!(
            view(&app).loaded_files().unwrap()[0].viewed,
            ViewedState::Viewed
        );
        assert_eq!(view(&app).selected_file(), Some(1));
    }

    #[test]
    fn a_failed_sync_puts_the_checkbox_back() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        app.handle_key(key(KeyCode::Char('v')));
        app.set_viewed_result(
            &pr,
            "head999",
            &["a.md".to_string()],
            true,
            Err("forbidden".to_string()),
        );
        assert_eq!(
            view(&app).loaded_files().unwrap()[0].viewed,
            ViewedState::Unviewed
        );
        assert!(app.error.as_deref().unwrap().contains("forbidden"));
    }

    #[test]
    fn a_failed_sync_restores_what_github_last_had_after_quick_presses() {
        let state = |app: &App| view(app).loaded_files().unwrap()[0].viewed;
        let paths = ["a.md".to_string()];
        let press_v = |app: &mut App| {
            view_mut(app).file_state.select(Some(0));
            app.handle_key(key(KeyCode::Char('v')));
        };
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Dismissed)]);
        press_v(&mut app);
        app.set_viewed_result(&pr, "head999", &paths, true, Err("offline".to_string()));
        assert_eq!(
            state(&app),
            ViewedState::Dismissed,
            "not the opposite of Viewed"
        );

        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        press_v(&mut app);
        press_v(&mut app);
        app.set_viewed_result(&pr, "head999", &paths, true, Err("offline".to_string()));
        assert_eq!(
            state(&app),
            ViewedState::Unviewed,
            "the second write is still out"
        );
        app.set_viewed_result(&pr, "head999", &paths, false, Err("offline".to_string()));
        assert_eq!(state(&app), ViewedState::Unviewed, "neither reached GitHub");

        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        press_v(&mut app);
        press_v(&mut app);
        app.set_viewed_result(&pr, "head999", &paths, true, Ok(()));
        app.set_viewed_result(&pr, "head999", &paths, false, Err("offline".to_string()));
        assert_eq!(
            state(&app),
            ViewedState::Viewed,
            "GitHub kept the first write"
        );
    }

    /// The files tab as a folder tree, with the cursor on the `src` folder row.
    fn on_src_folder(files: Vec<ChangedFile>) -> (App, PrRef) {
        let (mut app, pr) = files_tab(files);
        view_mut(&mut app).tree_view = true;
        let rows = view(&app).file_rows();
        let folder = rows
            .iter()
            .position(|row| matches!(row, FileRow::Dir { path, .. } if path == "src"))
            .expect("a src folder row");
        view_mut(&mut app).file_state.select(Some(folder));
        (app, pr)
    }

    fn viewed_states(app: &App) -> Vec<ViewedState> {
        let files = view(app).loaded_files().unwrap();
        files.iter().map(|file| file.viewed).collect()
    }

    #[test]
    fn v_on_a_folder_marks_every_unviewed_file_under_it() {
        let (mut app, _) = on_src_folder(vec![
            file("src/a.rs", ViewedState::Unviewed),
            file("src/deep/b.rs", ViewedState::Viewed),
            file("src/deep/c.rs", ViewedState::Unviewed),
            file("srcx/d.rs", ViewedState::Unviewed),
            file("e.md", ViewedState::Unviewed),
        ]);
        let action = app.handle_key(key(KeyCode::Char('v')));
        assert!(
            matches!(action, Some(Action::SetViewed { ref paths, viewed: true, .. })
            if paths == &["src/a.rs", "src/deep/c.rs"]),
            "only the unviewed files under src/ are sent: {action:?}"
        );
        use ViewedState::{Unviewed, Viewed};
        assert_eq!(
            viewed_states(&app),
            [Viewed, Viewed, Viewed, Unviewed, Unviewed]
        );
    }

    #[test]
    fn v_on_a_fully_viewed_folder_unmarks_it_and_a_failure_restores_it() {
        let (mut app, pr) = on_src_folder(vec![
            file("src/a.rs", ViewedState::Viewed),
            file("src/b.rs", ViewedState::Viewed),
            file("c.md", ViewedState::Viewed),
        ]);
        let action = app.handle_key(key(KeyCode::Char('v')));
        let Some(Action::SetViewed {
            paths,
            viewed: false,
            ..
        }) = action
        else {
            panic!("expected an unmark of the folder, got {action:?}");
        };
        use ViewedState::{Unviewed, Viewed};
        assert_eq!(viewed_states(&app), [Unviewed, Unviewed, Viewed]);
        app.set_viewed_result(&pr, "head999", &paths, false, Err("forbidden".to_string()));
        assert_eq!(viewed_states(&app), [Viewed, Viewed, Viewed]);
        assert!(app.error.as_deref().unwrap().contains("2 files"));
    }

    #[test]
    fn hiding_viewed_files_skips_them_in_the_list() {
        let (mut app, _) = files_tab(vec![
            file("a.md", ViewedState::Viewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        app.handle_key(key(KeyCode::Char('V')));
        assert_eq!(view(&app).visible_files(), [1]);
        assert_eq!(view(&app).selected_file(), Some(1));
    }

    #[test]
    fn the_gallery_opens_at_the_image_row_and_pages_through_the_pr() {
        let image = |url: &str| crate::markdown::Visual::Image(url.to_string());
        let (mut app, _) = files_tab(Vec::new());
        let view = view_mut(&mut app);
        view.tab = Tab::Overview;
        let mut rows: Vec<TextRow> = (0..3)
            .map(|_| TextRow::plain(ratatui::text::Line::from("text")))
            .collect();
        rows[1].image = Some(image("https://a/2.png"));
        view.overview = Some(OverviewLayout {
            width: 60,
            rows,
            images: vec![image("https://a/1.png"), image("https://a/2.png")],
        });
        view.cursor = 1;

        let load = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(load, Some(Action::LoadImage(item)) if item == image("https://a/2.png")));
        assert_eq!(app.gallery.as_ref().unwrap().at, 1);
        assert!(
            app.handle_key(key(KeyCode::Char('l'))).is_none(),
            "no image after the last"
        );
        let back = app.handle_key(key(KeyCode::Char('h')));
        assert!(matches!(back, Some(Action::LoadImage(item)) if item == image("https://a/1.png")));
        let open = app.handle_key(key(KeyCode::Char('o')));
        assert!(matches!(open, Some(Action::OpenBrowser(url)) if url == "https://a/1.png"));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.gallery.is_none());
        assert!(
            matches!(app.screen, Screen::Detail(_)),
            "esc leaves the PR open"
        );

        let view = view_mut(&mut app);
        view.cursor = 0;
        view.scroll = 0;
        view.page = 3;
        let on_screen = app.handle_key(key(KeyCode::Char('i')));
        assert!(
            matches!(on_screen, Some(Action::LoadImage(item)) if item == image("https://a/2.png")),
            "i off an image row opens at the first image on screen"
        );
        app.handle_key(key(KeyCode::Esc));

        let view = view_mut(&mut app);
        view.scroll = 2;
        view.page = 1;
        let first = app.handle_key(key(KeyCode::Char('i')));
        assert!(
            matches!(first, Some(Action::LoadImage(item)) if item == image("https://a/1.png")),
            "with no image on screen, i opens at the PR's first image"
        );
        app.handle_key(key(KeyCode::Esc));

        let view = view_mut(&mut app);
        view.scroll = 0;
        view.clicks = vec![ClickTarget {
            area: ratatui::layout::Rect::new(0, 0, 60, 3),
            click: Click::Page { first: 0 },
        }];
        let clicked = app.handle_click(5, 1);
        assert!(
            matches!(clicked, Some(Action::LoadImage(item)) if item == image("https://a/2.png")),
            "a click on an image row opens the gallery at it"
        );
    }

    fn view_mut(app: &mut App) -> &mut DetailView {
        match &mut app.screen {
            Screen::Detail(view) => view,
            Screen::Inbox => panic!("expected detail screen"),
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(key(KeyCode::Char(character)));
        }
    }

    #[test]
    fn arrows_move_in_a_prompt_and_typing_goes_at_the_cursor() {
        let mut app = app_with(vec![group("A", &[1], false)]);
        app.ask(PromptKind::OpenLink, "");
        type_text(&mut app, "acme/ap#12");
        for _ in 0..3 {
            app.handle_key(key(KeyCode::Left));
        }
        type_text(&mut app, "p");
        assert_eq!(app.prompt.as_ref().unwrap().text, "acme/app#12");
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Delete));
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.prompt.as_ref().unwrap().text, "me/app#12");
        app.handle_key(key(KeyCode::Left));
        app.handle_key(key(KeyCode::Left));
        type_text(&mut app, "a");
        app.handle_key(key(KeyCode::End));
        type_text(&mut app, "3");
        let prompt = app.prompt.as_ref().unwrap();
        assert_eq!(prompt.text, "ame/app#123");
        assert_eq!(
            prompt.cursor.byte(&prompt.text),
            prompt.text.len(),
            "end puts the cursor last"
        );
    }

    #[test]
    fn tab_completes_only_with_the_cursor_at_the_end() {
        let mut prompt = Prompt {
            text: "ac".to_string(),
            words: vec!["acme/app".to_string()],
            ..Prompt::default()
        };
        assert_eq!(prompt.suggestion().as_deref(), Some("me/app"));
        prompt
            .cursor
            .key(&mut prompt.text, KeyEvent::from(KeyCode::Left));
        assert_eq!(
            prompt.suggestion(),
            None,
            "a completion would land after the cursor"
        );
    }

    #[test]
    fn find_jumps_to_matching_lines_and_wraps() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().unwrap();
        app.set_diff(
            &pr,
            job.key,
            crate::highlight::to_text(
                b"one\nNeedle two\nthree\nfour\nfive\nsix\nneedle seven\n",
                None,
            ),
        );
        let place = |app: &App| {
            let view = view(app);
            let hit = view.current_find_hit().expect("a hit");
            (view.diff_scroll, hit.line, hit.ordinal, hit.total)
        };
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(place(&app), (0, 1, 1, 2));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            place(&app),
            (3, 6, 2, 2),
            "three lines stay above the match"
        );
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(place(&app), (0, 1, 1, 2), "wraps to the first match");
        app.handle_key(key(KeyCode::Char('N')));
        assert_eq!(place(&app), (3, 6, 2, 2), "wraps back to the last match");
    }

    #[test]
    fn n_goes_on_from_the_diff_through_the_rest_of_the_repo_and_back() {
        let (mut app, pr) = files_tab(vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().unwrap();
        app.set_diff(&pr, job.key, crate::highlight::to_text(b"needle\n", None));
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "Needle");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            view(&app).find.as_deref(),
            Some("Needle"),
            "the find keeps its case"
        );
        app.set_find_files(&pr, "Needle", Ok(vec![("a.md".to_string(), 1)]));
        let hit = |path: &str, line| GrepHit {
            path: path.to_string(),
            line,
            text: "needle".to_string(),
        };
        let found = vec![hit("a.md", 1), hit("x.py", 3), hit("y.py", 40)];
        app.set_find_repo(&pr, "Needle", Ok(found));
        let repo = view(&app).find_repo.clone().unwrap().unwrap();
        assert_eq!(
            repo.len(),
            2,
            "a.md is changed, so n reaches it in the diff"
        );
        let shown = |action: Option<Action>| match action {
            Some(Action::ShowFile {
                path, line, commit, ..
            }) => (path, line, commit),
            other => panic!("expected a file, got {other:?}"),
        };
        let first = shown(app.handle_key(key(KeyCode::Char('n'))));
        assert_eq!(first, ("x.py".to_string(), 3, "head999".to_string()));
        assert_eq!(view(&app).repo_hit, Some(0));
        assert_eq!(shown(app.handle_key(key(KeyCode::Char('n')))).0, "y.py");
        assert_eq!(view(&app).overlays.len(), 1, "one file view at a time");
        assert!(app.handle_key(key(KeyCode::Char('n'))).is_none());
        assert!(
            view(&app).overlays.is_empty(),
            "past the last: back to the diff"
        );
        assert_eq!(view(&app).selected_file(), Some(0));
        assert_eq!(
            view(&app).current_find_hit().map(|hit| hit.ordinal),
            Some(1)
        );
        assert_eq!(shown(app.handle_key(key(KeyCode::Char('N')))).0, "y.py");
        app.handle_key(key(KeyCode::Esc));
        assert!(view(&app).overlays.is_empty());
        assert_eq!(view(&app).repo_hit, None);
    }

    #[test]
    fn a_new_find_ignores_the_repo_matches_of_the_old_one() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "new");
        app.handle_key(key(KeyCode::Enter));
        app.set_find_repo(&pr, "old", Ok(Vec::new()));
        assert!(view(&app).find_repo.is_none());
    }

    #[test]
    fn n_goes_on_to_the_next_file_that_holds_the_text() {
        let (mut app, pr) = files_tab(vec![
            file("a.md", ViewedState::Unviewed),
            file("b.md", ViewedState::Unviewed),
        ]);
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().unwrap();
        app.set_diff(&pr, job.key, crate::highlight::to_text(b"nothing\n", None));
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, Some(Action::FindFiles { .. })),
            "{action:?}"
        );
        app.set_find_files(&pr, "needle", Ok(vec![("b.md".to_string(), 2)]));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(view(&app).selected_file(), Some(1), "on to b.md");
        assert!(
            view(&app).current_find_hit().is_none(),
            "waits for its diff"
        );
        let job = app.take_diff_request().unwrap();
        app.set_diff(
            &pr,
            job.key,
            crate::highlight::to_text(b"x\nneedle\nneedle\n", None),
        );
        app.settle_find();
        let hit = view(&app).current_find_hit().expect("found once drawn");
        assert_eq!((hit.line, hit.ordinal, hit.total), (1, 1, 2));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            view(&app).current_find_hit().map(|hit| hit.ordinal),
            Some(2)
        );
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            view(&app).selected_file(),
            Some(1),
            "the only file: round to its first"
        );
        assert_eq!(
            view(&app).current_find_hit().map(|hit| hit.ordinal),
            Some(1)
        );
    }

    #[test]
    fn a_resize_keeps_the_find_on_the_same_match() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        let job = app.take_diff_request().unwrap();
        let text = b"needle\nx\nneedle\nneedle\n";
        app.set_diff(&pr, job.key, crate::highlight::to_text(text, None));
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "needle");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('n')));
        if let Screen::Detail(view) = &mut app.screen {
            view.diff_width = 60;
        }
        assert!(
            view(&app).current_find_hit().is_none(),
            "the old width's hit"
        );
        let job = app
            .take_diff_request()
            .expect("drawn again at the new width");
        app.set_diff(&pr, job.key, crate::highlight::to_text(text, None));
        app.settle_find();
        let hit = view(&app)
            .current_find_hit()
            .expect("followed to the new drawing");
        assert_eq!((hit.ordinal, hit.line), (2, 2));
    }

    #[test]
    fn tab_completes_the_find_to_a_word_from_the_diff() {
        let (mut app, pr) = files_tab(vec![file("a.md", ViewedState::Unviewed)]);
        ready_repo(&mut app, &pr);
        app.handle_key(key(KeyCode::Char('/')));
        app.set_find_words(
            &pr,
            vec!["invoice".to_string(), "consolidation".to_string()],
        );
        type_text(&mut app, "CONS");
        assert_eq!(
            app.prompt.as_ref().unwrap().suggestion().as_deref(),
            Some("olidation")
        );
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.prompt.as_ref().unwrap().text, "CONSolidation");
        assert_eq!(
            app.prompt.as_ref().unwrap().suggestion(),
            None,
            "nothing longer"
        );
    }

    #[test]
    fn a_find_marks_every_match_in_a_line_ignoring_case() {
        use ratatui::style::{Color, Style};
        use ratatui::text::{Line, Span};
        let line = Line::from(vec![Span::raw("a Needle and "), Span::raw("NEEDLE")]);
        let mark = Style::new().bg(Color::Yellow);
        let marked = crate::ui::mark_matches(line, "needle", mark);
        let hits: Vec<&str> = marked
            .spans
            .iter()
            .filter(|span| span.style == mark)
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(hits, ["Needle", "NEEDLE"]);
    }
}
