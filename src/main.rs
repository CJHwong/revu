mod agent_tab;
mod app;
mod cache;
mod config;
mod editor;
mod editor_command;
mod file_tree;
mod find;
mod gallery;
mod github;
mod handoff;
mod highlight;
mod line_cursor;
mod line_diff;
mod markdown;
mod mermaid;
mod model;
mod overview;
mod quiet;
mod repo;
mod seen;
mod sha256;
mod stack;
mod syntax;
mod syntax_theme;
mod theme;
mod ui;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::supports_keyboard_enhancement;
use highlight::Syntax;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use ratatui::text::Text;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use app::{Action, App, DiffJob, DiffKey, EditorTarget, PromptKind, RepoJob, RepoState};
use config::Config;
use model::{ChangedFile, Group, PrActivity, PrDetail, PrRef};
use repo::{CloneLookup, LocalRepo};

/// Results from the fetch threads. Errors are strings because they only get displayed.
enum Message {
    /// gh is missing or logged out; found after an inbox fetch failed.
    GhProblem(github::GhProblem),
    /// An image for the gallery, fetched and encoded.
    Image {
        item: markdown::Visual,
        result: Result<gallery::Shown, String>,
    },
    /// A PR's header and sidebar, for the inbox preview pane.
    /// A repo's open PRs, which link its stacks.
    OpenLinks {
        repo: String,
        result: Result<stack::OpenLinks, String>,
    },
    Preview {
        pr: PrRef,
        result: Result<Box<PrDetail>, String>,
    },
    /// A worktree at the PR's head, ready for the editor; or why it is not.
    Worktree {
        target: EditorTarget,
        result: Result<(std::path::PathBuf, Option<String>), String>,
    },
    /// The repo's labels, for the label menu.
    Labels {
        pr: PrRef,
        result: Result<Vec<github::RepoLabel>, String>,
    },
    /// The members and teams of the repo owner's organization, for mentions and
    /// reviewer requests.
    OrgDirectory {
        pr: PrRef,
        result: Result<github::OrgDirectory, String>,
    },
    /// One file's plain diff, for select lines.
    LineDiff {
        pr: PrRef,
        base: String,
        head: String,
        path: String,
        result: Result<String, String>,
    },
    LineNames {
        pr: PrRef,
        commit: String,
        names: Vec<String>,
    },
    Definitions {
        pr: PrRef,
        head: String,
        name: String,
        result: Result<(Vec<repo::GrepHit>, bool), String>,
    },
    /// The first changed line of each hunk in a file's plain diff.
    HunkFirsts {
        pr: PrRef,
        base: String,
        head: String,
        path: String,
        firsts: Vec<line_diff::LineAt>,
    },
    /// A file's definitions at a commit; None for a language revu does not parse.
    Outline {
        pr: PrRef,
        commit: String,
        path: String,
        outline: Option<syntax::Outline>,
    },
    /// The files whose code did not change.
    Quiet {
        job: app::QuietJob,
        result: Result<HashMap<String, quiet::QuietChange>, String>,
    },
    /// An editor started beside revu exited with an error.
    EditorFailed(String),
    /// A write to GitHub finished: a review, a line comment, or a discard.
    Written {
        id: u64,
        pr: PrRef,
        result: Result<(), String>,
    },
    /// Agent discovery finished for one handoff request.
    AgentTargets {
        request: u64,
        targets: Vec<handoff::Target>,
        message: String,
        values: handoff::Values,
    },
    /// A configured handoff target's command finished; the footer says how it went.
    HandedOff {
        target: handoff::Target,
        message: String,
        result: Result<String, String>,
    },
    Group {
        generation: u64,
        index: usize,
        result: Result<Group, String>,
        fetched_at: DateTime<Utc>,
    },
    Activity {
        pr: PrRef,
        load: u64,
        result: Result<Box<PrActivity>, String>,
    },
    /// The code under each review thread, by thread ID, after the activity.
    Hunks {
        pr: PrRef,
        load: u64,
        hunks: model::PrHunks,
    },
    Detail {
        pr: PrRef,
        load: u64,
        result: Result<Box<PrDetail>, String>,
    },
    Files {
        pr: PrRef,
        load: u64,
        revision: model::Revision,
        result: Result<Vec<ChangedFile>, String>,
    },
    /// A page of the file list arrived: the files so far and the PR's total.
    FilesProgress {
        pr: PrRef,
        load: u64,
        loaded: usize,
        total: usize,
    },
    Viewed {
        pr: PrRef,
        head_oid: String,
        paths: Vec<String>,
        viewed: bool,
        result: Result<(), String>,
    },
    Repo {
        pr: PrRef,
        request: u64,
        result: Result<LocalRepo, String>,
    },
    /// Where the PR's clone is, or should go, found off the UI thread.
    CloneLookup {
        job: RepoJob,
        result: Result<CloneLookup, String>,
    },
    Diff {
        pr: PrRef,
        key: DiffKey,
        request: u64,
        result: Result<Text<'static>, String>,
    },
    Grep {
        pr: PrRef,
        base: String,
        head: String,
        query: String,
        result: Result<Vec<repo::GrepHit>, String>,
    },
    FindFiles {
        pr: PrRef,
        base: String,
        head: String,
        query: String,
        result: Result<Vec<(String, usize)>, String>,
    },
    FindWords {
        pr: PrRef,
        base: String,
        head: String,
        result: Result<Vec<String>, String>,
    },
    CloneRepos(Vec<String>),
    File {
        pr: PrRef,
        commit: String,
        path: String,
        result: Result<Text<'static>, String>,
    },
}

enum Input {
    Key(KeyEvent),
    Paste(String),
    /// A mouse wheel tick: the pointer's column, and +1 down or -1 up.
    Scroll(u16, isize),
    /// A left click at a column and row.
    Click(u16, u16),
}

struct Session {
    config: Config,
    config_path: PathBuf,
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    /// Whether the terminal reports modifiers such as Cmd (kitty keyboard protocol).
    enhanced_keys: bool,
    /// The PR waiting on the user's answer to "clone it?".
    pending_clone: Option<RepoJob>,
    /// Viewed writes, sent one at a time in the order of the presses, so GitHub ends on
    /// the last one.
    viewed_writes: Sender<ViewedWrite>,
    /// GitHub writes, also run in queue order so two state changes cannot land backwards.
    write_queue: Sender<WriteJob>,
    /// Bounded diff render workers and the newest request for each PR.
    diff_queue: Sender<DiffTask>,
    diff_latest: Arc<Mutex<HashMap<PrRef, u64>>>,
    /// Bounded image workers.
    image_queue: Sender<ImageTask>,
    /// Bounded search workers and the newest query for each search kind and PR.
    search_queue: Sender<SearchTask>,
    search_latest: SearchLatest,
    /// Bounded pool for one-shot background jobs.
    bg_queue: Sender<BgJob>,
    /// A message printed after the terminal restores, such as writes left pending on quit.
    shutdown_note: Option<String>,
    /// When the last fetch of the inbox started, by r or in the background.
    last_fetch: Instant,
}

struct ViewedWrite {
    pr: PrRef,
    head_oid: String,
    pull_request_id: String,
    paths: Vec<String>,
    viewed: bool,
}

struct WriteJob {
    id: u64,
    pr: PrRef,
    run: Box<dyn FnOnce() -> anyhow::Result<()> + Send>,
}

struct DiffTask {
    job: DiffJob,
    command: Result<String, String>,
    syntax: Option<Syntax>,
}

struct ImageTask {
    item: markdown::Visual,
    fit: ratatui::layout::Size,
    picker: ratatui_image::picker::Picker,
}

struct BgJob {
    run: Box<dyn FnOnce() + Send>,
}

type SearchId = (PrRef, u8);
type SearchIdentity = (String, String, String);
type SearchLatest = Arc<Mutex<HashMap<SearchId, SearchIdentity>>>;

enum SearchTask {
    FindFiles {
        pr: PrRef,
        dir: PathBuf,
        base: String,
        head: String,
        query: String,
    },
    Grep {
        pr: PrRef,
        dir: PathBuf,
        base: String,
        head: String,
        query: String,
    },
}

fn main() -> Result<()> {
    let config_path = config::default_path()?;
    config::move_old_dir(&config_path)?;
    let config = config::load_or_init(&config_path)?;
    let (sender, receiver) = mpsc::channel();
    let viewed_writes = start_viewed_writer(sender.clone());
    let write_queue = start_write_writer(sender.clone());
    let (diff_queue, diff_latest) = start_diff_workers(sender.clone());
    let image_queue = start_image_workers(sender.clone());
    let (search_queue, search_latest) = start_search_workers(sender.clone());
    let bg_queue = start_bg_workers(8);
    let mut session = Session {
        config,
        config_path,
        sender,
        receiver,
        enhanced_keys: false,
        pending_clone: None,
        viewed_writes,
        write_queue,
        diff_queue,
        diff_latest,
        image_queue,
        search_queue,
        search_latest,
        bg_queue,
        shutdown_note: None,
        last_fetch: Instant::now(),
    };
    let mut app = App::new();
    show_config(&mut app, &session.config);
    let mut startup_errors = Vec::new();
    match config::load_prefs(&config::prefs_path(&session.config_path)) {
        Ok(prefs) => app.prefs = prefs,
        Err(error) => startup_errors.push(format!("view toggles not loaded: {error:#}")),
    }
    match seen::load(&seen::path(&session.config_path)) {
        Ok(marks) => app.seen = seen::Seen::new(marks),
        Err(error) => startup_errors.push(format!("new-since marks not loaded: {error:#}")),
    }
    app.theme_name = theme::name_of(&session.config.theme).unwrap_or(app.theme_name);
    use_syntax_theme(&mut app, &session.config.theme);
    start_inbox_fetch(&mut session, &mut app);
    // Ctrl+L completes the clones' repos, so their names load before its first use.
    app.queued = app.clone_repos_request();
    // Starting the fetch clears the top line's error, so these go up after it.
    if !startup_errors.is_empty() {
        app.error = Some(startup_errors.join("; "));
    }

    let mut terminal = ratatui::init();
    // Query once, in raw mode, before any extra terminal modes are on.
    session.enhanced_keys = supports_keyboard_enhancement().unwrap_or(false);
    enable_input_modes(session.enhanced_keys)?;
    let result = run(&mut terminal, &mut app, &mut session);
    // A quit in the same batch of keys as leaving a PR skips the loop's save.
    save_seen(&mut app, &session);
    let restored = disable_input_modes(session.enhanced_keys);
    ratatui::restore();
    if let Some(note) = session.shutdown_note.take() {
        eprintln!("{note}");
    }
    result.and(restored)
}

/// Bracketed paste delivers a pasted link as one event. The keyboard flags make
/// terminals that support them report Cmd as the Super modifier.
fn enable_input_modes(enhanced_keys: bool) -> Result<()> {
    let mut stdout = std::io::stdout();
    // Without mouse capture the terminal sends the wheel as arrow keys, which move the list.
    execute!(stdout, EnableBracketedPaste, EnableMouseCapture)?;
    if enhanced_keys {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
        execute!(stdout, PushKeyboardEnhancementFlags(flags))?;
    }
    Ok(())
}

fn disable_input_modes(enhanced_keys: bool) -> Result<()> {
    let mut stdout = std::io::stdout();
    if enhanced_keys {
        execute!(stdout, PopKeyboardEnhancementFlags)?;
    }
    execute!(stdout, DisableBracketedPaste, DisableMouseCapture)?;
    Ok(())
}

fn run(terminal: &mut DefaultTerminal, app: &mut App, session: &mut Session) -> Result<()> {
    loop {
        app.rate_limit = github::rate_limit();
        terminal.draw(|frame| ui::render(frame, app, &session.config.theme, Utc::now()))?;
        apply_messages(app, &session.receiver);
        refresh_in_background(app, session);
        app.settle_background(Instant::now());
        app.settle_find();
        dispatch_requests(app, session);
        if let Some(action) = app.queued.take() {
            let write = app.begin_write(&action);
            if !perform(action, terminal, app, session, write)? {
                wait_for_writes(terminal, app, session)?;
                return Ok(());
            }
        }
        let mut input = next_input(Duration::from_millis(100))?;
        // Every input already waiting is handled before the next draw, so a long wheel
        // fling costs a few frames, not one per event. The time cap keeps the screen
        // moving while events still stream in.
        let started = Instant::now();
        while let Some(current) = input {
            if !handle_input(current, terminal, app, session)? {
                wait_for_writes(terminal, app, session)?;
                return Ok(());
            }
            if started.elapsed() > Duration::from_millis(30) {
                break;
            }
            input = next_input(Duration::ZERO)?;
        }
        save_prefs(app, session);
        save_seen(app, session);
    }
}

/// Waits a bounded time for queued and in-flight writes before the process exits, so
/// normal shutdown does not silently discard them. A second Ctrl+C exits at once.
fn spawn_bg(session: &Session, run: impl FnOnce() + Send + 'static) {
    let _ = session.bg_queue.send(BgJob { run: Box::new(run) });
}

fn start_bg_workers(count: usize) -> Sender<BgJob> {
    let (jobs, queue) = mpsc::channel::<BgJob>();
    let queue = Arc::new(Mutex::new(queue));
    for _ in 0..count {
        let queue = queue.clone();
        thread::spawn(move || {
            loop {
                let job = match queue.lock() {
                    Ok(queue) => match queue.recv() {
                        Ok(job) => job,
                        Err(_) => return,
                    },
                    Err(_) => return,
                };
                (job.run)();
            }
        });
    }
    jobs
}

fn drain_pending_writes(
    app: &mut App,
    receiver: &Receiver<Message>,
    timeout: Duration,
    mut on_wait: impl FnMut(&mut App, Duration) -> bool,
) -> Option<String> {
    if app.pending_write_count() == 0 {
        return None;
    }
    let deadline = Instant::now() + timeout;
    loop {
        apply_messages(app, receiver);
        if app.pending_write_count() == 0 {
            return None;
        }
        let left = app.pending_write_count();
        if Instant::now() >= deadline {
            return Some(format!(
                "{left} GitHub write{} still pending; revu exited without confirming {}",
                if left == 1 { "" } else { "s" },
                if left == 1 { "it" } else { "them" }
            ));
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if on_wait(app, wait) {
            return Some(format!(
                "{left} GitHub write{} still pending; forced exit",
                if left == 1 { "" } else { "s" }
            ));
        }
    }
}

fn wait_for_writes(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &mut Session,
) -> Result<()> {
    let note = drain_pending_writes(
        app,
        &session.receiver,
        Duration::from_secs(5),
        |app, wait| {
            let left = app.pending_write_count();
            app.notice = Some(format!(
                "waiting for {left} GitHub write{}; press ctrl+c again to exit now",
                if left == 1 { "" } else { "s" }
            ));
            let _ =
                terminal.draw(|frame| ui::render(frame, app, &session.config.theme, Utc::now()));
            if event::poll(wait).unwrap_or(false)
                && let Ok(Event::Key(key)) = event::read()
            {
                return key.kind == KeyEventKind::Press
                    && key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL);
            }
            false
        },
    );
    session.shutdown_note = note;
    Ok(())
}

fn save_seen(app: &mut App, session: &Session) {
    let changes = app.seen.take_unsaved();
    if changes.is_empty() {
        return;
    }
    if let Err(error) = seen::save(&seen::path(&session.config_path), changes.clone()) {
        app.error = Some(format!("new-since marks not saved: {error:#}"));
        app.seen.restore(changes);
    }
}

/// Saves the view toggles changed in the open PR, so the next start keeps them. Only
/// the changed ones: another revu may have saved the others since this one started.
fn save_prefs(app: &mut App, session: &Session) {
    let before = app.prefs.clone();
    if !app.sync_prefs() {
        return;
    }
    let path = config::prefs_path(&session.config_path);
    let saved = config::load_prefs(&path)
        .map(|on_disk| config::changed_prefs(&on_disk, &before, &app.prefs))
        .and_then(|prefs| config::save_prefs(&path, &prefs));
    if let Err(error) = saved {
        app.error = Some(format!("view toggles not saved: {error:#}"));
    }
}

/// Does what one input asks. Returns false when the app should quit.
fn handle_input(
    input: Input,
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &mut Session,
) -> Result<bool> {
    app.note_input(Instant::now());
    let action = match input {
        // The gallery holds the keys while it is open, so the wheel, clicks and a paste
        // do not reach the PR behind it.
        Input::Scroll(..) | Input::Click(..) | Input::Paste(_) if app.gallery.is_some() => None,
        Input::Paste(text) => {
            app.handle_paste(&text);
            None
        }
        Input::Scroll(column, delta) => {
            app.handle_scroll(column, delta);
            None
        }
        Input::Click(column, row) => app.handle_click(column, row),
        // In the text box ctrl+c copies; everywhere else it quits.
        Input::Key(key)
            if key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && app.composer.is_none() =>
        {
            return Ok(false);
        }
        Input::Key(key) => app.handle_key(key),
    };
    match action {
        Some(action) => {
            let write = app.begin_write(&action);
            perform(action, terminal, app, session, write)
        }
        None => Ok(true),
    }
}

/// Waits up to `wait` for an input; a short wait lets fetch results redraw when no key
/// arrives.
/// Events the app does not use, such as a mouse move, are skipped; after one, the
/// wait drops to zero, so a resize still redraws at once.
fn next_input(mut wait: Duration) -> Result<Option<Input>> {
    while event::poll(wait)? {
        if let Some(input) = to_input(event::read()?) {
            return Ok(Some(input));
        }
        wait = Duration::ZERO;
    }
    Ok(None)
}

fn to_input(event: Event) -> Option<Input> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(Input::Key(key)),
        Event::Paste(text) => Some(Input::Paste(text)),
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollDown => Some(Input::Scroll(mouse.column, 1)),
            MouseEventKind::ScrollUp => Some(Input::Scroll(mouse.column, -1)),
            MouseEventKind::Down(MouseButton::Left) => Some(Input::Click(mouse.column, mouse.row)),
            _ => None,
        },
        _ => None,
    }
}

fn apply_messages(app: &mut App, receiver: &Receiver<Message>) {
    for message in receiver.try_iter() {
        match message {
            Message::Group {
                generation,
                index,
                result,
                fetched_at,
            } => app.set_group(generation, index, result, fetched_at),
            Message::GhProblem(problem) => {
                app.gh_problem = Some(problem);
                app.gh_checked_at = Some(Utc::now());
            }
            Message::Activity { pr, load, result } => {
                app.set_loaded_activity(&pr, load, result.map(|activity| *activity))
            }
            Message::Hunks { pr, load, hunks } => app.set_loaded_hunks(&pr, load, hunks),
            Message::Detail { pr, load, result } => {
                app.set_loaded_detail(&pr, load, result.map(|detail| *detail))
            }
            Message::Files {
                pr,
                load,
                revision,
                result,
            } => app.set_loaded_files(&pr, load, revision, result),
            Message::Written { id, pr, result } => app.set_written(id, &pr, result),
            Message::AgentTargets {
                request,
                targets,
                message,
                values,
            } => app.set_agent_targets(request, targets, message, values),
            Message::HandedOff {
                target,
                message,
                result,
            } => finish_hand_off(app, &target, &message, result),
            Message::EditorFailed(message) => app.error = Some(message),
            Message::LineDiff {
                pr,
                base,
                head,
                path,
                result,
            } => app.set_loaded_line_rows(&pr, &base, &head, &path, result),
            Message::Outline {
                pr,
                commit,
                path,
                outline,
            } => app.set_outline(&pr, commit, path, outline),
            Message::Quiet { job, result } => match result {
                Ok(quiet) => app.set_quiet(&job, quiet),
                Err(error) => app.error = Some(error),
            },
            Message::HunkFirsts {
                pr,
                base,
                head,
                path,
                firsts,
            } => app.set_loaded_hunk_firsts(&pr, &base, &head, path, firsts),
            Message::LineNames { pr, commit, names } => {
                app.set_loaded_line_names(&pr, &commit, names)
            }
            Message::Definitions {
                pr,
                head,
                name,
                result,
            } => app.set_loaded_definitions(&pr, &head, name, result),
            Message::Labels { pr, result } => app.set_repo_labels(&pr, result),
            // Without the directory the comment box only loses mention completion.
            Message::OrgDirectory { pr, result } => app.set_org_directory(&pr, result),
            Message::Preview { pr, result } => app.set_preview(pr, result),
            Message::OpenLinks { repo, result } => app.set_open_links_result(repo, result),
            Message::Worktree { target, result } => open_in_worktree(app, target, result),
            Message::Image { item, result } => app.set_image(item, result),
            Message::FilesProgress {
                pr,
                load,
                loaded,
                total,
            } => app.set_files_progress(&pr, load, loaded, total),
            Message::Viewed {
                pr,
                head_oid,
                paths,
                viewed,
                result,
            } => app.set_viewed_result(&pr, &head_oid, &paths, viewed, result),
            Message::Repo {
                pr,
                request,
                result,
            } => app.set_repo_result(&pr, request, result),
            Message::CloneLookup { job, result } => {
                if app.accepts_repo_job(&job) {
                    app.clone_lookup = Some((job, result));
                }
            }
            Message::Diff {
                pr,
                key,
                request,
                result,
            } => app.set_diff_result(&pr, key, request, result),
            Message::Grep {
                pr,
                base,
                head,
                query,
                result,
            } => app.set_loaded_find_repo(&pr, &base, &head, &query, result),
            Message::FindFiles {
                pr,
                base,
                head,
                query,
                result,
            } => app.set_loaded_find_files(&pr, &base, &head, &query, result),
            // Without the words the prompt only loses its completion.
            Message::FindWords {
                pr,
                base,
                head,
                result,
            } => app.set_loaded_find_words(&pr, &base, &head, result.unwrap_or_default()),
            Message::File {
                pr,
                commit,
                path,
                result,
            } => app.set_loaded_file(&pr, &commit, &path, result),
            Message::CloneRepos(repos) => app.set_clone_repos(repos),
        }
    }
}

/// Queues a gallery image for one of the bounded image workers, sized to the gallery.
fn load_image(
    terminal: &DefaultTerminal,
    app: &mut App,
    session: &Session,
    item: markdown::Visual,
) -> Result<()> {
    let screen = terminal.size()?;
    let fit = gallery::image_area(Rect::new(0, 0, screen.width, screen.height)).as_size();
    let picker = app.picker.get_or_insert_with(gallery::picker).clone();
    let task = ImageTask {
        item: item.clone(),
        fit,
        picker,
    };
    if let Err(mpsc::SendError(task)) = session.image_queue.send(task) {
        let _ = session.sender.send(Message::Image {
            item: task.item,
            result: Err("the image worker stopped".to_string()),
        });
    }
    Ok(())
}

fn start_image_workers(sender: Sender<Message>) -> Sender<ImageTask> {
    let (tasks, queue) = mpsc::channel::<ImageTask>();
    let queue = Arc::new(Mutex::new(queue));
    for _ in 0..2 {
        let queue = queue.clone();
        let sender = sender.clone();
        thread::spawn(move || {
            loop {
                let task = match queue.lock() {
                    Ok(queue) => match queue.recv() {
                        Ok(task) => task,
                        Err(_) => return,
                    },
                    Err(_) => return,
                };
                let result = gallery::load(&task.item, &task.picker, task.fit);
                if sender
                    .send(Message::Image {
                        item: task.item,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    }
    tasks
}

fn start_search_workers(sender: Sender<Message>) -> (Sender<SearchTask>, SearchLatest) {
    let (tasks, queue) = mpsc::channel::<SearchTask>();
    let queue = Arc::new(Mutex::new(queue));
    let latest = Arc::new(Mutex::new(HashMap::<SearchId, SearchIdentity>::new()));
    for _ in 0..2 {
        let queue = queue.clone();
        let sender = sender.clone();
        let latest = latest.clone();
        thread::spawn(move || {
            loop {
                let task = match queue.lock() {
                    Ok(queue) => match queue.recv() {
                        Ok(task) => task,
                        Err(_) => return,
                    },
                    Err(_) => return,
                };
                let current = |key: SearchId, query: &str| {
                    latest
                        .lock()
                        .ok()
                        .and_then(|latest| latest.get(&key).map(|entry| entry.2 == query))
                        .unwrap_or(false)
                };
                match task {
                    SearchTask::FindFiles {
                        pr,
                        dir,
                        base,
                        head,
                        query,
                    } => {
                        if !current((pr.clone(), 0), &query) {
                            continue;
                        }
                        let result = repo::files_with_text(&dir, &base, &head, &query)
                            .map_err(|error| format!("{error:#}"));
                        if sender
                            .send(Message::FindFiles {
                                pr,
                                base,
                                head,
                                query,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    SearchTask::Grep {
                        pr,
                        dir,
                        base,
                        head,
                        query,
                    } => {
                        if !current((pr.clone(), 1), &query) {
                            continue;
                        }
                        let result = repo::find_in_repo(&dir, &head, &query)
                            .map_err(|error| format!("{error:#}"));
                        if sender
                            .send(Message::Grep {
                                pr,
                                base,
                                head,
                                query,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
        });
    }
    (tasks, latest)
}

/// Returns false when the app should quit.
fn perform(
    action: Action,
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &mut Session,
    write: Option<u64>,
) -> Result<bool> {
    match action {
        Action::Quit => return Ok(false),
        Action::Refresh => refresh(app, session),
        Action::FetchDetail(pr) => start_load(app, session, pr),
        Action::OpenBrowser(url) => open_browser(app, &url),
        Action::LoadImage(item) => load_image(terminal, app, session, item)?,
        Action::RunDiff(pr) => run_diff(terminal, app, session, &pr)?,
        Action::OpenEditor(target) if target.elsewhere.is_some() => {
            start_worktree(app, session, target)
        }
        Action::OpenEditor(target) => open_editor(terminal, app, session, &target)?,
        Action::OpenConfig => open_config(terminal, app, session)?,
        Action::LineNames {
            pr,
            dir,
            commit,
            path,
            line,
        } => {
            let sender = session.sender.clone();
            spawn_bg(session, move || {
                let names = repo::show_file(&dir, &commit, &path)
                    .map(|text| syntax::names_on_line(&path, text.as_bytes(), line))
                    .unwrap_or_default();
                let _ = sender.send(Message::LineNames { pr, commit, names });
            });
        }
        Action::FindDefinition {
            pr,
            dir,
            head,
            name,
            changed,
        } => {
            let sender = session.sender.clone();
            spawn_bg(session, move || {
                let result = repo::definitions(&dir, &head, &name, &changed)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Definitions {
                    pr,
                    head,
                    name,
                    result,
                });
            });
        }
        Action::FindWords {
            pr,
            dir,
            base,
            head,
        } => {
            let sender = session.sender.clone();
            spawn_bg(session, move || {
                let result =
                    repo::diff_words(&dir, &base, &head).map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::FindWords {
                    pr,
                    base,
                    head,
                    result,
                });
            });
        }
        Action::CloneRepos => {
            let workspaces: Vec<_> = session
                .config
                .workspace_dirs
                .iter()
                .map(|folder| repo::expand_home(folder))
                .collect();
            let sender = session.sender.clone();
            // Each clone's origin is a git call, so the reading stays off the UI thread.
            spawn_bg(session, move || {
                let _ = sender.send(Message::CloneRepos(repo::clones_in(&workspaces)));
            });
        }
        Action::FindFiles {
            pr,
            dir,
            base,
            head,
            query,
        } => {
            for (kind, task) in [
                (
                    0_u8,
                    SearchTask::FindFiles {
                        pr: pr.clone(),
                        dir: dir.clone(),
                        base: base.clone(),
                        head: head.clone(),
                        query: query.clone(),
                    },
                ),
                (
                    1_u8,
                    SearchTask::Grep {
                        pr: pr.clone(),
                        dir,
                        base: base.clone(),
                        head: head.clone(),
                        query: query.clone(),
                    },
                ),
            ] {
                if let Ok(mut latest) = session.search_latest.lock() {
                    latest.insert(
                        (pr.clone(), kind),
                        (base.clone(), head.clone(), query.clone()),
                    );
                }
                if let Err(mpsc::SendError(task)) = session.search_queue.send(task) {
                    match task {
                        SearchTask::FindFiles {
                            pr,
                            base,
                            head,
                            query,
                            ..
                        } => {
                            let _ = session.sender.send(Message::FindFiles {
                                pr,
                                base,
                                head,
                                query,
                                result: Err("the search worker stopped".to_string()),
                            });
                        }
                        SearchTask::Grep {
                            pr,
                            base,
                            head,
                            query,
                            ..
                        } => {
                            let _ = session.sender.send(Message::Grep {
                                pr,
                                base,
                                head,
                                query,
                                result: Err("the search worker stopped".to_string()),
                            });
                        }
                    }
                }
            }
        }
        Action::ShowFile {
            pr,
            dir,
            commit,
            path,
            line,
        } => {
            let sender = session.sender.clone();
            let bat_theme = session.config.theme.bat_theme;
            let parse = !app.knows_outline(&pr, &commit, &path);
            spawn_bg(session, move || {
                let result = repo::highlight_file(&dir, &commit, &path, line, bat_theme)
                    .map_err(|error| format!("{error:#}"))
                    .and_then(|bytes| highlight::to_text(&bytes, None));
                let _ = sender.send(Message::File {
                    pr: pr.clone(),
                    commit: commit.clone(),
                    path: path.clone(),
                    result,
                });
                // The title names the block around the line once the file is parsed.
                if !parse {
                    return;
                }
                let outline = repo::show_file(&dir, &commit, &path)
                    .ok()
                    .and_then(|text| syntax::outline(&path, text.as_bytes()));
                let _ = sender.send(Message::Outline {
                    pr,
                    commit,
                    path,
                    outline,
                });
            });
        }
        Action::SetWorkspace(text) => set_workspace(app, session, text),
        Action::SetTheme(name) => set_theme(app, session, name),
        Action::SetUpdatedWithin(days) => set_updated_within(app, session, days),
        Action::SetEditor { editor, open } => {
            let value = editor.as_ref().map(config::editor_value);
            if save_and_reload(app, session, "editor", value) {
                remember_editor_picked(app, session);
                if let Some(target) = open {
                    open_editor(terminal, app, session, &target)?;
                }
            }
        }
        Action::Copy(text) => {
            copy_to_clipboard(app, &text);
        }
        Action::PickAgent {
            message,
            mut values,
        } => {
            // The lookup can finish while the request is typed.
            if values.dir.is_none() {
                values.dir = app.open_clone_dir();
            }
            let request = app.begin_agent_lookup();
            let sender = session.sender.clone();
            let custom = session.config.handoff_targets.clone();
            let dir = values.dir.clone();
            spawn_bg(session, move || {
                let targets = handoff::find_targets(dir.as_deref(), &custom);
                let _ = sender.send(Message::AgentTargets {
                    request,
                    targets,
                    message,
                    values,
                });
            });
        }
        Action::HandOff {
            target,
            message,
            values,
        } => hand_off(terminal, app, session, &target, &values, &message)?,
        Action::SubmitReview {
            pr,
            pull_request_id,
            head_oid,
            pending,
            verdict,
            body,
        } => start_write(session, pr, write, move || {
            let target = github::Submission {
                pull_request_id: &pull_request_id,
                head_oid: &head_oid,
                pending: pending.as_ref(),
            };
            github::submit_review(&target, verdict, &body)
        }),
        Action::AddComment {
            pr,
            pull_request_id,
            head_oid,
            target,
            body,
        } => start_write(session, pr, write, move || {
            let comment = github::NewComment {
                path: &target.path,
                side: target.side,
                line: target.line,
                start_line: target.start_line,
                body: &body,
            };
            let review = github::Review {
                pull_request_id: &pull_request_id,
                head_oid: &head_oid,
            };
            github::add_line_comment(&review, &comment).map(|_| ())
        }),
        Action::LineDiff(job) => {
            let sender = session.sender.clone();
            let old = job.paths.first().cloned().unwrap_or_default();
            let new = job.paths.last().cloned().unwrap_or_default();
            let parse_head = !app.knows_outline(&job.pr, &job.head, &new);
            let parse_base = !app.knows_outline(&job.pr, &job.base, &old);
            spawn_bg(session, move || {
                let path = job.paths.last().cloned().unwrap_or_default();
                let result = repo::file_diff(&job.dir, &job.base, &job.head, &job.paths)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::LineDiff {
                    pr: job.pr.clone(),
                    base: job.base.clone(),
                    head: job.head.clone(),
                    path: path.clone(),
                    result,
                });
                // The head's version for added and kept lines, the base's (by its old
                // name, for a rename) for removed ones.
                // A file already parsed keeps its outline.
                if parse_head {
                    send_outline(&sender, &job, &job.head, &path);
                }
                if parse_base {
                    send_outline(&sender, &job, &job.base, &old);
                }
            });
        }
        Action::FetchLabels { pr } => {
            let sender = session.sender.clone();
            spawn_bg(session, move || {
                let result = github::repo_labels(&pr.repo).map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Labels { pr, result });
            });
        }
        Action::SetLabels {
            pr,
            pull_request_id,
            add,
            remove,
        } => start_write(session, pr, write, move || {
            github::set_labels(&pull_request_id, &add, &remove)
        }),
        Action::UpdateReviewers {
            pr,
            pull_request_id,
            requested,
        } => start_write(session, pr, write, move || {
            github::update_reviewers(&pull_request_id, Some(&requested), None)
        }),
        Action::RerequestReview {
            pr,
            pull_request_id,
            ids,
        } => start_write(session, pr, write, move || {
            github::update_reviewers(&pull_request_id, None, Some(&ids))
        }),
        Action::DismissReview {
            pr,
            review_id,
            message,
        } => start_write(session, pr, write, move || {
            github::dismiss_review(&review_id, &message)
        }),
        Action::Merge {
            pr,
            pull_request_id,
            head_oid,
            request,
        } => start_write(session, pr, write, move || {
            github::merge(&pull_request_id, &head_oid, request)
        }),
        Action::SetDraft {
            pr,
            pull_request_id,
            draft,
        } => start_write(session, pr, write, move || {
            github::set_draft(&pull_request_id, draft)
        }),
        Action::EditDraft { pr, comment, body } => start_write(session, pr, write, move || {
            github::edit_review_comment(&comment, &body)
        }),
        Action::DeleteDraft { pr, comment } => start_write(session, pr, write, move || {
            github::delete_review_comment(&comment)
        }),
        Action::DiscardReview {
            pr,
            review_id,
            expected,
        } => start_write(session, pr, write, move || {
            github::discard_review(&review_id, expected.as_ref())
        }),
        Action::ReplyToThread {
            pr,
            pull_request_id,
            thread,
            body,
            pending_review,
        } => start_write(session, pr, write, move || {
            github::reply_to_thread(&pull_request_id, &thread, &body, pending_review.as_deref())
        }),
        Action::ResolveThread {
            pr,
            thread,
            resolved,
        } => start_write(session, pr, write, move || {
            github::set_thread_resolved(&thread, resolved)
        }),
        Action::CloneRepo { pr, dir } => match session.pending_clone.take() {
            Some(job) if job.pr == pr => {
                app.set_repo_state(RepoState::Busy(format!(
                    "cloning {} into {}",
                    pr.repo,
                    dir.display()
                )));
                start_repo_fetch(session, job, dir, true);
            }
            _ => app.set_repo(&pr, Err("the clone request expired; press r".to_string())),
        },
        Action::SetViewed {
            pr,
            pull_request_id,
            head_oid,
            paths,
            viewed,
        } => {
            app.viewed_write_started();
            start_viewed_sync(session, pr, head_oid, pull_request_id, paths, viewed);
        }
    }
    Ok(true)
}

/// Leaves renderers whose program is not on PATH out of the m cycle, and words the
/// warning the diff footer shows once.
fn check_renderers(config: &Config, app: &mut App) {
    app.missing_renderers.clear();
    // Every renderer runs git, so without it the warning is about git alone.
    if !repo::on_path("git") {
        app.notice = Some(format!(
            "git is not installed, so diffs, find and search cannot run. To add it: {}",
            repo::GIT_INSTALL
        ));
        return;
    }
    let mut missing = Vec::new();
    let mut installs = Vec::new();
    for (index, renderer) in config.diff_renderers.iter().enumerate() {
        let Some(program) = &renderer.requires else {
            continue;
        };
        if repo::on_path(program) {
            continue;
        }
        app.missing_renderers.insert(index);
        missing.push(renderer.name.clone());
        installs.extend(renderer.install.clone());
    }
    app.notice = renderer_warning(&missing, &installs);
}

/// "difftastic is not installed, so m skips it. To add it: brew install difftastic"
fn renderer_warning(missing: &[String], installs: &[String]) -> Option<String> {
    let (names, verb, them) = match missing {
        [] => return None,
        [one] => (one.clone(), "is", "it"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "are", "them"),
    };
    let mut warning = format!("{names} {verb} not installed, so m skips {them}");
    if !installs.is_empty() {
        warning.push_str(&format!(". To add {them}: {}", installs.join("; ")));
    }
    Some(warning)
}

/// Leaves out configured targets whose program is not on PATH, and says how to
/// install it. The notice joins a missing renderer's notice when both apply.
fn check_handoff_targets(config: &Config, app: &mut App) {
    let missing: Vec<&config::HandoffTarget> = config
        .handoff_targets
        .iter()
        .filter(|target| {
            target
                .requires
                .as_deref()
                .is_some_and(|program| !repo::on_path(program))
        })
        .collect();
    if missing.is_empty() {
        return;
    }
    let names: Vec<String> = missing.iter().map(|target| target.name.clone()).collect();
    let installs: Vec<String> = missing
        .iter()
        .filter_map(|target| target.install.clone())
        .collect();
    let warning = target_warning(&names, &installs);
    app.notice = match app.notice.take() {
        Some(notice) => Some(format!("{notice}. {warning}")),
        None => Some(warning),
    };
}

/// "My tool needs my-tool, so the handoff menu leaves it out"
fn target_warning(names: &[String], installs: &[String]) -> String {
    let (joined, verb, them) = match names {
        [] => return String::new(),
        [one] => (one.clone(), "is", "it"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "are", "them"),
    };
    let mut warning = format!("{joined} {verb} not on PATH, so the handoff menu leaves {them} out");
    if !installs.is_empty() {
        warning.push_str(&format!(". To add {them}: {}", installs.join("; ")));
    }
    warning
}

fn renderer_names(config: &Config) -> Vec<String> {
    config
        .diff_renderers
        .iter()
        .map(|renderer| renderer.name.clone())
        .collect()
}

/// Starts whatever the screen now needs: a file list, a local clone, or a diff.
fn dispatch_requests(app: &mut App, session: &mut Session) {
    let reloads = std::mem::take(&mut app.reload_after_write);
    for pr in reloads {
        start_load(app, session, pr);
    }
    if let Some(job) = app.take_files_request() {
        start_files_fetch(session, job);
    }
    if let Some((job, lookup)) = app.clone_lookup.take() {
        finish_repo_lookup(app, session, job, lookup);
    }
    if let Some(job) = app.take_repo_request() {
        prepare_repo(app, session, job);
    }
    if let Some(job) = app.take_quiet_request() {
        start_quiet_check(session, job);
    }
    if let Some(job) = app.take_diff_request() {
        if app.wants_structure(&job) {
            start_structure(session, &job);
        }
        start_diff(session, job);
    }
    if let Some(pr) = app.take_preview_request(Instant::now()) {
        start_preview_fetch(session, pr);
    }
    for repo in app.take_links_requests() {
        start_links_fetch(session, repo);
    }
    if let Some(pr) = app.take_org_directory_request() {
        start_org_directory_fetch(session, pr);
    }
}

fn start_quiet_check(session: &Session, job: app::QuietJob) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = repo::quiet_changes(&job.dir, &job.base, &job.head, &job.paths)
            .map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::Quiet { job, result });
    });
}

fn start_org_directory_fetch(session: &Session, pr: PrRef) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = github::org_directory(&pr.repo).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::OrgDirectory { pr, result });
    });
}

fn start_links_fetch(session: &Session, repo: String) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = github::fetch_open_links(&repo).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::OpenLinks { repo, result });
    });
}

fn start_preview_fetch(session: &Session, pr: PrRef) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = github::fetch_detail(&pr.repo, pr.number)
            .map(Box::new)
            .map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::Preview { pr, result });
    });
}

/// Finds the clone in the workspace, asking for the workspace or for a clone first when needed.
fn prepare_repo(app: &mut App, session: &mut Session, job: RepoJob) {
    if session.config.workspace_dirs.is_empty() {
        app.set_repo_state(RepoState::Busy(
            "waiting for the workspace folder".to_string(),
        ));
        app.ask(PromptKind::Workspace, "~/Workspace");
        return;
    }
    let workspaces: Vec<_> = session
        .config
        .workspace_dirs
        .iter()
        .map(|folder| repo::expand_home(folder))
        .collect();
    app.set_repo_state(RepoState::Busy(format!(
        "looking for the clone of {}",
        job.pr.repo
    )));
    // The lookup reads every workspace folder and runs git, so it stays off the UI thread.
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result =
            repo::find_clone(&workspaces, &job.pr.repo).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::CloneLookup { job, result });
    });
}

/// Fetches into the clone that was found, or asks before cloning a missing one.
fn finish_repo_lookup(
    app: &mut App,
    session: &mut Session,
    job: RepoJob,
    lookup: Result<CloneLookup, String>,
) {
    let for_handoff = app.handoff_clone_requested;
    app.handoff_clone_requested = false;
    match lookup {
        Ok(CloneLookup::Found(dir)) => {
            app.set_repo_state(RepoState::Busy(format!(
                "fetching the PR into {}",
                dir.display()
            )));
            app.set_clone_dir(Some(dir.clone()));
            start_repo_fetch(session, job, dir, false);
        }
        // The handoff wanted the clone only to find an agent running in it. Leave the
        // clone question to the diff, which needs an answer.
        Ok(CloneLookup::Missing(_)) if for_handoff => {
            app.set_repo_state(RepoState::Unknown);
        }
        Ok(CloneLookup::Missing(dir)) => {
            app.set_repo_state(RepoState::Busy("waiting for your answer".to_string()));
            app.ask(
                PromptKind::ConfirmClone {
                    pr: job.pr.clone(),
                    dir,
                },
                "",
            );
            session.pending_clone = Some(job);
        }
        Ok(CloneLookup::Conflict { dir, origin }) => {
            let message = format!(
                "{} is a clone of {origin}, not {}",
                dir.display(),
                job.pr.repo
            );
            app.set_repo_result(&job.pr, job.request, Err(message));
        }
        Err(error) => app.set_repo_result(&job.pr, job.request, Err(error)),
    }
}

/// Applies the theme at once, redraws the diffs in its colors, and saves it.
fn set_theme(app: &mut App, session: &mut Session, name: &'static str) {
    let theme = match theme::by_name(name) {
        Ok(theme) => theme,
        Err(error) => {
            app.error = Some(format!("{error:#}"));
            return;
        }
    };
    if theme != session.config.theme {
        use_syntax_theme(app, &theme);
        session.config.theme = theme;
        app.forget_colors();
    }
    app.theme_name = name;
    if let Err(error) = config::save_theme(&session.config_path, name) {
        app.error = Some(format!("theme applied but not saved: {error:#}"));
    }
}

/// Gets the code colors ready for the theme. Without them `bat` uses its default theme,
/// so the app still works; the footer says why.
fn use_syntax_theme(app: &mut App, theme: &theme::Theme) {
    if let Err(error) = syntax_theme::use_theme(theme.bat_theme) {
        app.error = Some(format!(
            "code colors for {} not ready, so bat uses its own: {error:#}",
            theme.bat_theme
        ));
    }
}

/// Saves the workspace folders, typed with commas between them, then lets the open PR
/// look for its clone again.
fn set_workspace(app: &mut App, session: &mut Session, text: String) {
    let folders = config::split_folders(&text);
    let not_a_folder = folders
        .iter()
        .map(|folder| repo::expand_home(folder))
        .find(|dir| !dir.is_dir());
    if let Some(dir) = not_a_folder {
        let error = format!("{} is not a folder", dir.display());
        app.set_prompt_error(PromptKind::Workspace, &text, error);
        return;
    }
    if folders.is_empty() {
        app.set_prompt_error(PromptKind::Workspace, &text, "type a folder".to_string());
        return;
    }
    let saved = config::save_setting(
        &session.config_path,
        "workspace_dir",
        &config::workspace_value(&folders),
    );
    if let Err(error) = saved {
        app.set_prompt_error(PromptKind::Workspace, &text, format!("{error:#}"));
        return;
    }
    session.config.workspace_dirs = folders.clone();
    app.workspace_dirs = folders;
    // An open PR looks for its clone again, in the new folder.
    app.set_repo_state(RepoState::Unknown);
}

/// Saves how many days back the inbox looks, then reloads the inbox with it.
fn set_updated_within(app: &mut App, session: &mut Session, days: Option<u32>) {
    // YAML's null reads back as no limit.
    let value = days.map_or_else(|| "null".to_string(), |days| days.to_string());
    let saved = config::save_setting(&session.config_path, "updated_within_days", &value);
    match saved {
        Ok(()) => refresh(app, session),
        Err(error) => app.error = Some(format!("not saved: {error:#}")),
    }
}

fn start_repo_fetch(session: &Session, job: RepoJob, dir: PathBuf, clone_first: bool) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result =
            fetch_local_repo(&job, &dir, clone_first).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::Repo {
            pr: job.pr,
            request: job.request,
            result,
        });
    });
}

fn fetch_local_repo(job: &RepoJob, dir: &std::path::Path, clone_first: bool) -> Result<LocalRepo> {
    if clone_first {
        repo::clone(&job.pr.repo, dir)?;
    }
    repo::fetch_pr(
        dir,
        job.pr.number,
        &job.base_ref,
        &job.base_oid,
        &job.head_oid,
    )?;
    let merge_base = repo::merge_base(dir, &job.base_oid, &job.head_oid)?;
    let renames = repo::renames(dir, &job.base_oid, &job.head_oid)?;
    Ok(LocalRepo {
        dir: dir.to_path_buf(),
        renames,
        merge_base,
    })
}

/// The renderer the diff asks for, or why there is none.
fn pick_renderer(
    renderers: &[config::Renderer],
    index: usize,
) -> Result<&config::Renderer, String> {
    renderers
        .get(index)
        .ok_or_else(|| "no diff view: diff_renderers in the config is empty".to_string())
}

/// The renderer's shell command for this job, with its values quoted.
fn renderer_command(session: &Session, job: &DiffJob) -> Result<String, String> {
    let renderer = pick_renderer(&session.config.diff_renderers, job.key.renderer)?;
    let theme = &session.config.theme;
    let paths: Vec<String> = job
        .paths
        .iter()
        .map(|path| repo::shell_quote(path))
        .collect();
    Ok(repo::fill_template(
        &renderer.command,
        &[
            ("base", repo::shell_quote(&job.base)),
            ("head", repo::shell_quote(&job.head)),
            ("paths", paths.join(" ")),
            ("width", job.key.width.to_string()),
            ("syntax_theme", repo::shell_quote(theme.bat_theme)),
            (
                "added_bg",
                repo::shell_quote(&theme::color_name(theme.added_bg)),
            ),
            (
                "removed_bg",
                repo::shell_quote(&theme::color_name(theme.removed_bg)),
            ),
        ],
    ))
}

/// The syntax colors to add to this job's renderer, when its config asks for them.
fn renderer_syntax(session: &Session, job: &DiffJob) -> Option<Syntax> {
    let renderer = session.config.diff_renderers.get(job.key.renderer)?;
    let theme = &session.config.theme;
    renderer.highlight.then_some(Syntax {
        bat_theme: theme.bat_theme,
        added: theme.added_bg,
        removed: theme.removed_bg,
    })
}

/// Runs the renderer and turns its output into styled text, off the UI thread.
fn render_diff(
    job: &DiffJob,
    command: &str,
    syntax: Option<Syntax>,
) -> Result<Text<'static>, String> {
    let bytes = repo::run_renderer(&job.dir, command, job.key.width)
        .map_err(|error| format!("{error:#}"))?;
    highlight::to_text(&bytes, syntax)
}

fn start_diff(session: &Session, job: DiffJob) {
    if let Ok(mut latest) = session.diff_latest.lock() {
        latest.insert(job.pr.clone(), job.request);
    }
    let command = renderer_command(session, &job);
    let syntax = renderer_syntax(session, &job);
    let task = DiffTask {
        job: job.clone(),
        command,
        syntax,
    };
    if let Err(mpsc::SendError(task)) = session.diff_queue.send(task) {
        let _ = session.sender.send(Message::Diff {
            pr: task.job.pr,
            key: task.job.key,
            request: task.job.request,
            result: Err("the diff renderer stopped".to_string()),
        });
    }
}

/// Two workers run diff renderers. A queued task for an older request of the same PR is
/// skipped, so rapid resizing or file changes do not pile up obsolete processes.
fn start_diff_workers(
    sender: Sender<Message>,
) -> (Sender<DiffTask>, Arc<Mutex<HashMap<PrRef, u64>>>) {
    let (tasks, queue) = mpsc::channel::<DiffTask>();
    let queue = Arc::new(Mutex::new(queue));
    let latest = Arc::new(Mutex::new(HashMap::<PrRef, u64>::new()));
    for _ in 0..2 {
        let queue = queue.clone();
        let sender = sender.clone();
        let latest = latest.clone();
        thread::spawn(move || {
            loop {
                let task = match queue.lock() {
                    Ok(queue) => match queue.recv() {
                        Ok(task) => task,
                        Err(_) => return,
                    },
                    Err(_) => return,
                };
                let current = latest
                    .lock()
                    .ok()
                    .and_then(|latest| latest.get(&task.job.pr).copied());
                if current != Some(task.job.request) {
                    continue;
                }
                let result = task
                    .command
                    .and_then(|command| render_diff(&task.job, &command, task.syntax));
                if sender
                    .send(Message::Diff {
                        pr: task.job.pr,
                        key: task.job.key,
                        request: task.job.request,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    }
    (tasks, latest)
}

/// Reads a changed file's structure once: the first changed line of each hunk, and the
/// file's definitions at base and head, so the diff pane can name the block it shows.
fn start_structure(session: &Session, job: &DiffJob) {
    let sender = session.sender.clone();
    let job = job.clone();
    spawn_bg(session, move || {
        let path = job.paths.last().cloned().unwrap_or_default();
        let old = job.paths.first().cloned().unwrap_or_default();
        let firsts = repo::file_diff(&job.dir, &job.base, &job.head, &job.paths)
            .map(|diff| line_diff::first_changes(&line_diff::parse(&diff)))
            .unwrap_or_default();
        let _ = sender.send(Message::HunkFirsts {
            pr: job.pr.clone(),
            base: job.base.clone(),
            head: job.head.clone(),
            path: path.clone(),
            firsts,
        });
        send_outline(&sender, &job, &job.head, &path);
        send_outline(&sender, &job, &job.base, &old);
    });
}

/// Reloads the config first, so edits to the groups apply without a restart.
/// Copies the config's values the app reads or the settings panel shows.
fn show_config(app: &mut App, config: &config::Config) {
    app.renderer_names = renderer_names(config);
    app.set_renderers(config.diff_renderers.clone());
    app.editor_name =
        editor_command::editor_name(config.editor.as_ref(), &editor_command::shell_editor());
    app.editor_config = config.editor.clone();
    check_renderers(config, app);
    check_handoff_targets(config, app);
    app.handoff_request_optional = config.handoff_targets.iter().any(|target| {
        !target.takes_message() && target.requires.as_deref().is_none_or(repo::on_path)
    });
    app.workspace_dirs = config.workspace_dirs.clone();
    app.updated_within_days = config.updated_within_days;
}

/// Saves a key the settings panel changed, then loads the config again without
/// fetching the inbox, which the key does not change.
fn save_and_reload(app: &mut App, session: &mut Session, key: &str, value: Option<String>) -> bool {
    let saved = match &value {
        Some(value) => config::save_setting(&session.config_path, key, value),
        None => config::remove_setting(&session.config_path, key),
    };
    let loaded = saved.and_then(|()| config::load_or_init(&session.config_path));
    match loaded {
        Ok(config) => {
            show_config(app, &config);
            session.config = config;
            true
        }
        Err(error) => {
            app.error = Some(format!("not saved: {error:#}"));
            false
        }
    }
}

/// Writes to view.yaml that the user picked an editor, so o stops asking.
fn remember_editor_picked(app: &mut App, session: &Session) {
    if app.prefs.editor_picked {
        return;
    }
    app.prefs.editor_picked = true;
    let path = config::prefs_path(&session.config_path);
    let saved = config::load_prefs(&path).and_then(|mut prefs| {
        prefs.editor_picked = true;
        config::save_prefs(&path, &prefs)
    });
    if let Err(error) = saved {
        app.error = Some(format!("editor choice not remembered: {error:#}"));
    }
}

fn refresh(app: &mut App, session: &mut Session) {
    match config::load_or_init(&session.config_path) {
        Ok(config) => {
            if config.theme != session.config.theme {
                use_syntax_theme(app, &config.theme);
                app.forget_colors();
            }
            app.theme_name = theme::name_of(&config.theme).unwrap_or(app.theme_name);
            show_config(app, &config);
            session.config = config;
        }
        Err(error) => {
            app.set_inbox_error(format!("config not reloaded: {error:#}"));
            return;
        }
    }
    start_inbox_fetch(session, app);
}

/// One thread per group, so each group shows as soon as its own search returns.
fn start_inbox_fetch(session: &mut Session, app: &mut App) {
    app.cache.forget_failures();
    let generation = app.start_inbox(&session.config.groups);
    fetch_groups(session, generation, true);
}

/// Fetches the inbox again once `refresh_minutes` passed since the last fetch, while
/// no fetch runs. Its rows wait while you read; see `App::settle_background`.
fn refresh_in_background(app: &mut App, session: &mut Session) {
    let minutes = session.config.refresh_minutes;
    let due = session.last_fetch.elapsed() >= Duration::from_secs(u64::from(minutes) * 60);
    if minutes == 0 || !due || app.loading || app.background_running() {
        return;
    }
    let generation = app.start_background();
    fetch_groups(session, generation, false);
}

/// One thread per group, so each group shows as soon as its own search returns. A
/// failed background fetch asks gh nothing: a lost network would take the whole
/// screen while you read, and the next fetch you start says so anyway.
fn fetch_groups(session: &mut Session, generation: u64, ask_gh: bool) {
    session.last_fetch = Instant::now();
    let updated_since = session
        .config
        .updated_within_days
        .map(|days| Local::now().date_naive() - chrono::Duration::days(i64::from(days)));
    for (index, group) in session.config.groups.iter().cloned().enumerate() {
        let sender = session.sender.clone();
        spawn_bg(session, move || {
            let result =
                github::fetch_group(&group, updated_since).map_err(|error| format!("{error:#}"));
            if let Err(error) = &result
                && ask_gh
            {
                report_gh_problem(&sender, error);
            }
            // The receiver only goes away when the app exits, so a failed send needs no handling.
            let _ = sender.send(Message::Group {
                generation,
                index,
                result,
                fetched_at: Utc::now(),
            });
        });
    }
}

/// After a GitHub call fails, asks gh why. A missing gh, a lost login or no network
/// takes the whole screen, since nothing else can load until it is fixed; any other
/// failure stays where it happened.
/// A fetch that already failed on the network says so at once; asking gh would wait
/// out the same timeout again.
fn report_gh_problem(sender: &Sender<Message>, error: &str) {
    let problem = match github::network_error(error) {
        Some(error) => Some(github::GhProblem::Offline(error)),
        None => github::gh_problem(),
    };
    if let Some(problem) = problem {
        let _ = sender.send(Message::GhProblem(problem));
    }
}

/// Loads the open PR's detail and activity, numbered so an older load that finishes
/// later cannot replace them.
fn start_load(app: &mut App, session: &Session, pr: PrRef) {
    let Some(load) = app.start_load(&pr) else {
        return;
    };
    let preloaded = app.take_preloaded(&pr);
    // An open from the inbox shows what the cache holds for it; each part kept saves
    // one call.
    if !preloaded.activity {
        start_activity_fetch(session, pr.clone(), load);
    }
    if !preloaded.detail {
        start_detail_fetch(session, pr, load);
    }
}

fn start_activity_fetch(session: &Session, pr: PrRef, load: u64) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = github::fetch_activity(&pr.repo, pr.number)
            .map(Box::new)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &result {
            report_gh_problem(&sender, error);
        }
        let loaded = result.is_ok();
        let _ = sender.send(Message::Activity {
            pr: pr.clone(),
            load,
            result,
        });
        if !loaded {
            return;
        }
        // The code is extra: when it fails, the threads stay as they are, without it.
        if let Ok(hunks) = github::fetch_hunks(&pr.repo, pr.number) {
            let _ = sender.send(Message::Hunks { pr, load, hunks });
        }
    });
}

fn start_detail_fetch(session: &Session, pr: PrRef, load: u64) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = github::fetch_detail(&pr.repo, pr.number)
            .map(Box::new)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &result {
            report_gh_problem(&sender, error);
        }
        let _ = sender.send(Message::Detail { pr, load, result });
    });
}

fn start_files_fetch(session: &Session, job: app::FilesJob) {
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let progress = |loaded, total| {
            let _ = sender.send(Message::FilesProgress {
                pr: job.pr.clone(),
                load: job.load,
                loaded,
                total,
            });
        };
        let result = github::fetch_files(&job.pr.repo, job.pr.number, &job.revision, progress)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &result {
            report_gh_problem(&sender, error);
        }
        let _ = sender.send(Message::Files {
            pr: job.pr,
            load: job.load,
            revision: job.revision,
            result,
        });
    });
}

/// Queues a GitHub write; one writer runs writes in order so their effects cannot land
/// backwards. Each completion carries its operation ID.
fn start_write(
    session: &Session,
    pr: PrRef,
    id: Option<u64>,
    write: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) {
    let id = id.expect("a GitHub write was registered before it ran");
    let job = WriteJob {
        id,
        pr: pr.clone(),
        run: Box::new(write),
    };
    if let Err(mpsc::SendError(job)) = session.write_queue.send(job) {
        let _ = session.sender.send(Message::Written {
            id: job.id,
            pr: job.pr,
            result: Err("the GitHub writer stopped".to_string()),
        });
    }
}

/// The one thread that runs GitHub writes, in queue order.
fn start_write_writer(sender: Sender<Message>) -> Sender<WriteJob> {
    let (jobs, queue) = mpsc::channel::<WriteJob>();
    thread::spawn(move || {
        for job in queue {
            let result = (job.run)().map_err(|error| format!("{error:#}"));
            if sender
                .send(Message::Written {
                    id: job.id,
                    pr: job.pr,
                    result,
                })
                .is_err()
            {
                return;
            }
        }
    });
    jobs
}

/// OSC 52 asks the terminal to set the clipboard, which also works over ssh; pbcopy
/// covers a terminal or tmux that ignores it. Neither reports a failure, so both run.
/// False when neither could start.
fn copy_to_clipboard(app: &mut App, text: &str) -> bool {
    let mut stdout = std::io::stdout();
    let osc = execute!(
        stdout,
        crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
    );
    let pbcopy = Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            if let Some(mut input) = child.stdin.take() {
                input.write_all(text.as_bytes())?;
            }
            child.wait()
        });
    if osc.is_err() && pbcopy.is_err() {
        app.error = Some("could not reach the clipboard".to_string());
        return false;
    }
    true
}

/// Hands the request to the agent picked. When that fails, the text goes to the
/// clipboard, unless the target never took the text; when the clipboard fails too,
/// the box stays open with the text.
fn hand_off(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &Session,
    target: &handoff::Target,
    values: &handoff::Values,
    message: &str,
) -> Result<()> {
    if *target == handoff::Target::Clipboard {
        if copy_to_clipboard(app, message) {
            app.handed_off(Ok("copied the request and its context".to_string()));
        }
        return Ok(());
    }
    // A configured command can be slow: it may clone and analyze a repository
    // before it answers. It runs beside the screen, which stays live.
    if matches!(target, handoff::Target::Custom { .. }) {
        let target = target.clone();
        let values = values.clone();
        let request = message.to_string();
        let sender = session.sender.clone();
        app.handed_off(Ok(format!("handing off to {}...", target.label())));
        spawn_bg(session, move || {
            let result = match handoff::deliver(&target, &values, &request) {
                Ok(handoff::Delivery::Sent(note)) => Ok(note),
                Ok(handoff::Delivery::RunHere(_)) => {
                    Err("a configured target cannot take over the terminal".to_string())
                }
                Err(error) => Err(error),
            };
            let _ = sender.send(Message::HandedOff {
                target,
                message: request,
                result,
            });
        });
        return Ok(());
    }
    let outcome = match handoff::deliver(target, values, message) {
        Ok(handoff::Delivery::Sent(note)) => Ok(note),
        Ok(handoff::Delivery::RunHere(command)) => run_in_foreground(terminal, session, command)?,
        Err(error) => Err(error),
    };
    match outcome {
        Ok(note) => app.handed_off(Ok(note)),
        Err(error) if target.uses_message() && copy_to_clipboard(app, message) => {
            app.handed_off(Err(format!(
                "{error}; copied the request to the clipboard instead"
            )))
        }
        Err(error) if target.uses_message() => {
            app.error = Some(format!(
                "{error}, and the clipboard failed; your text is still in the box"
            ))
        }
        Err(error) => app.handed_off(Err(error)),
    }
    Ok(())
}

/// Reports a configured target's result. A target that took the request still gets
/// the clipboard when its command fails.
fn finish_hand_off(
    app: &mut App,
    target: &handoff::Target,
    message: &str,
    result: Result<String, String>,
) {
    match result {
        Ok(note) => app.handed_off(Ok(note)),
        Err(error) if target.uses_message() && copy_to_clipboard(app, message) => {
            app.handed_off(Err(format!(
                "{error}; copied the request to the clipboard instead"
            )))
        }
        Err(error) if target.uses_message() => app.handed_off(Err(format!(
            "{error}, and the clipboard failed; the request was not kept"
        ))),
        Err(error) => app.handed_off(Err(error)),
    }
}

/// Gives the terminal to an agent session until it exits, like a terminal editor.
fn run_in_foreground(
    terminal: &mut DefaultTerminal,
    session: &Session,
    mut command: Command,
) -> Result<Result<String, String>> {
    let failure = suspended(terminal, session, || {
        let failure = match command.status() {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!("the agent exited with {status}")),
            Err(error) => Some(format!("the agent did not start: {error}")),
        };
        if let Some(message) = &failure {
            wait_for_enter(message)?;
        }
        Ok(failure)
    })?;
    Ok(match failure {
        None => Ok("the agent session ended".to_string()),
        Some(error) => Err(error),
    })
}

fn start_viewed_sync(
    session: &Session,
    pr: PrRef,
    head_oid: String,
    pull_request_id: String,
    paths: Vec<String>,
    viewed: bool,
) {
    let write = ViewedWrite {
        pr,
        head_oid,
        pull_request_id,
        paths,
        viewed,
    };
    if let Err(mpsc::SendError(write)) = session.viewed_writes.send(write) {
        let _ = session.sender.send(Message::Viewed {
            pr: write.pr,
            head_oid: write.head_oid,
            paths: write.paths,
            viewed: write.viewed,
            result: Err("the Viewed writer stopped".to_string()),
        });
    }
}

/// The one thread that sends Viewed writes, in order.
fn start_viewed_writer(sender: Sender<Message>) -> Sender<ViewedWrite> {
    let (writes, queue) = mpsc::channel::<ViewedWrite>();
    thread::spawn(move || {
        for write in queue {
            let result = github::set_viewed(&write.pull_request_id, &write.paths, write.viewed)
                .map_err(|error| format!("{error:#}"));
            let message = Message::Viewed {
                pr: write.pr,
                head_oid: write.head_oid,
                paths: write.paths,
                viewed: write.viewed,
                result,
            };
            if sender.send(message).is_err() {
                return;
            }
        }
    });
    writes
}

fn open_browser(app: &mut App, url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(error) = Command::new(opener).arg(url).status() {
        app.error = Some(format!("{opener} failed: {error}"));
    }
}

/// Hands the terminal to the diff command, then takes it back.
fn run_diff(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &Session,
    pr: &PrRef,
) -> Result<()> {
    let command = session
        .config
        .open_diff
        .replace("{repo}", &repo::shell_quote(&pr.repo))
        .replace("{number}", &pr.number.to_string())
        .replace("{url}", &repo::shell_quote(&pr.url()));
    let failure = suspended(terminal, session, || {
        let status = Command::new("sh").arg("-c").arg(&command).status();
        let failure = match status {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!("diff command exited with {status}: {command}")),
            Err(error) => Some(format!("diff command did not start: {error}")),
        };
        if let Some(message) = &failure {
            wait_for_enter(message)?;
        }
        Ok(failure)
    })?;
    app.error = failure;
    Ok(())
}

/// Parses a file at a commit and sends its definitions back; a file missing at that
/// commit, such as one the PR adds, has none.
fn send_outline(sender: &mpsc::Sender<Message>, job: &DiffJob, commit: &str, path: &str) {
    let outline = repo::show_file(&job.dir, commit, path)
        .ok()
        .and_then(|text| syntax::outline(path, text.as_bytes()));
    let _ = sender.send(Message::Outline {
        pr: job.pr.clone(),
        commit: commit.to_string(),
        path: path.to_string(),
        outline,
    });
}

/// Opens a file in the clone at the line asked for, else at the file's first change. A
/// terminal editor gets the screen until it exits; one with its own window starts beside
/// revu, and the footer says so.
fn open_editor(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &Session,
    target: &EditorTarget,
) -> Result<()> {
    let line = target.line.or_else(|| first_change(target)).unwrap_or(1);
    open_in_editor(
        terminal,
        app,
        session,
        &target.dir,
        &target.path,
        line,
        |name| opened_note(name, target, line),
    )
}

/// Opens config.yaml in the editor, from Settings.
fn open_config(terminal: &mut DefaultTerminal, app: &mut App, session: &Session) -> Result<()> {
    let path = session.config_path.display().to_string();
    let dir = session
        .config_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    open_in_editor(terminal, app, session, dir, &path, 1, |name| {
        format!("opened {path} in {name}")
    })
}

/// Runs the editor on a file, and leaves the screen to it when the editor has no window.
fn open_in_editor(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &Session,
    dir: &Path,
    path: &str,
    line: u64,
    note: impl Fn(&str) -> String,
) -> Result<()> {
    let command = editor_command::editor_command(
        session.config.editor.as_ref(),
        &editor_command::shell_editor(),
        dir,
        path,
        line,
    );
    let mut process = Command::new("sh");
    process.arg("-c").arg(&command.shell).current_dir(dir);
    if !command.wait {
        start_beside(process, &command.name, session);
        app.saved = Some(note(&command.name));
        return Ok(());
    }
    let failure = suspended(terminal, session, || {
        let failure = match process.status() {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!("{} exited with {status}", command.name)),
            Err(error) => Some(format!("the editor did not start: {error}")),
        };
        if let Some(message) = &failure {
            wait_for_enter(message)?;
        }
        Ok(failure)
    })?;
    app.error = failure;
    Ok(())
}

/// Starts an editor that has its own window, and reports it if it fails.
fn start_beside(mut process: Command, name: &str, session: &Session) {
    process
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let name = name.to_string();
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let failure = match process.output() {
            Ok(output) if output.status.success() => return,
            Ok(output) => format!(
                "{name} exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => format!("{name} did not start: {error}"),
        };
        let _ = sender.send(Message::EditorFailed(failure));
    });
}

/// The footer after an editor opened beside revu, warning when the clone is not at the PR.
/// Your clone is on another branch, so the file opens in a worktree at the PR's head.
/// `git worktree add` checks out every file, which takes a while on a big repo.
fn start_worktree(app: &mut App, session: &Session, target: EditorTarget) {
    app.notice = Some("checking out the PR's head in a worktree...".to_string());
    let sender = session.sender.clone();
    spawn_bg(session, move || {
        let result = repo::worktree_root()
            .and_then(|root| repo::pr_worktree(&root, &target.dir, &target.pr, &target.head))
            .map_err(|error| format!("no worktree at the PR's head: {error:#}"));
        let _ = sender.send(Message::Worktree { target, result });
    });
}

fn open_in_worktree(
    app: &mut App,
    target: EditorTarget,
    result: Result<(std::path::PathBuf, Option<String>), String>,
) {
    app.notice = None;
    let (dir, kept) = match result {
        Ok(found) => found,
        Err(error) => {
            app.error = Some(error);
            return;
        }
    };
    if !dir.join(&target.path).is_file() {
        app.error = Some(format!("the PR's head has no {}", target.path));
        return;
    }
    if let Some(commit) = kept {
        app.notice = Some(format!(
            "the worktree {} keeps your changes, on {commit}, not the PR's head",
            dir.display()
        ));
    }
    app.queued = Some(Action::OpenEditor(EditorTarget {
        dir,
        elsewhere: None,
        ..target
    }));
}

fn opened_note(name: &str, target: &EditorTarget, line: u64) -> String {
    let opened = format!("opened {} at line {line} in {name}", target.path);
    match &target.elsewhere {
        Some(elsewhere) => format!("{opened}, but the clone is on {elsewhere}, not the PR's head"),
        None => opened,
    }
}

/// The new file's line of the first added line in the PR, else of its first line shown.
fn first_change(target: &EditorTarget) -> Option<u64> {
    let (base, head) = target.changes.as_ref()?;
    let diff = repo::file_diff(&target.dir, base, head, std::slice::from_ref(&target.path)).ok()?;
    let rows = line_diff::parse(&diff);
    let added = rows
        .iter()
        .find(|row| row.kind == line_diff::RowKind::Added);
    added
        .or_else(|| rows.iter().find(|row| row.new.is_some()))
        .and_then(|row| row.new)
}

/// Hands the terminal to another program while `run` runs, then takes it back.
fn suspended<T>(
    terminal: &mut DefaultTerminal,
    session: &Session,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    disable_input_modes(session.enhanced_keys)?;
    ratatui::restore();
    let result = run();
    *terminal = ratatui::init();
    enable_input_modes(session.enhanced_keys)?;
    terminal.clear()?;
    result
}

/// Keeps a failed command's output on screen until the user has read it.
fn wait_for_enter(message: &str) -> Result<()> {
    let mut stdout = std::io::stdout();
    write!(stdout, "\n{message}\nPress Enter to return to the inbox.")?;
    stdout.flush()?;
    std::io::stdin()
        .read_line(&mut String::new())
        .context("read Enter")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_writer_runs_jobs_in_order() {
        let (sender, receiver) = mpsc::channel();
        let queue = start_write_writer(sender);
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for id in [1_u64, 2, 3] {
            let order = order.clone();
            let pr = PrRef {
                repo: "acme/app".to_string(),
                number: 7,
            };
            queue
                .send(WriteJob {
                    id,
                    pr,
                    run: Box::new(move || {
                        order.lock().unwrap().push(id);
                        Ok(())
                    }),
                })
                .unwrap();
        }
        let mut finished = Vec::new();
        for _ in 0..3 {
            match receiver.recv_timeout(Duration::from_secs(2)).unwrap() {
                Message::Written { id, result, .. } => {
                    assert!(result.is_ok());
                    finished.push(id);
                }
                _ => panic!("expected Written"),
            }
        }
        assert_eq!(finished, [1, 2, 3]);
        assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
    }

    #[test]
    fn diff_workers_skip_tasks_superseded_by_a_new_request() {
        let (sender, receiver) = mpsc::channel();
        let (queue, latest) = start_diff_workers(sender);
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 7,
        };
        let job = |request| crate::app::DiffJob {
            pr: pr.clone(),
            key: crate::app::DiffKey {
                target: crate::app::DiffTarget::File("a.rs".to_string()),
                renderer: 0,
                width: 80,
            },
            request,
            dir: std::env::temp_dir(),
            base: "base".to_string(),
            head: "head".to_string(),
            paths: vec!["a.rs".to_string()],
        };
        latest.lock().unwrap().insert(pr.clone(), 2);
        for (request, command) in [(1, "printf stale"), (2, "printf fresh")] {
            queue
                .send(DiffTask {
                    job: job(request),
                    command: Ok(command.to_string()),
                    syntax: None,
                })
                .unwrap();
        }
        match receiver.recv_timeout(Duration::from_secs(3)).unwrap() {
            Message::Diff {
                request, result, ..
            } => {
                assert_eq!(request, 2);
                assert!(result.is_ok());
            }
            _ => panic!("expected Diff"),
        }
        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "the superseded task produced no message"
        );
    }

    #[test]
    fn shutdown_wait_handles_delayed_writes_timeouts_and_forced_exit() {
        let pr = PrRef {
            repo: "acme/app".to_string(),
            number: 7,
        };
        let start_write = |app: &mut App| {
            let action = Action::SetLabels {
                pr: pr.clone(),
                pull_request_id: "PR_node".to_string(),
                add: vec!["L1".to_string()],
                remove: Vec::new(),
            };
            app.begin_write(&action).expect("write id")
        };
        let (sender, receiver) = mpsc::channel();
        let mut app = App::new();
        let id = start_write(&mut app);
        let delayed_pr = pr.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = sender.send(Message::Written {
                id,
                pr: delayed_pr,
                result: Ok(()),
            });
        });
        let note = drain_pending_writes(&mut app, &receiver, Duration::from_secs(1), |_, wait| {
            std::thread::sleep(wait);
            false
        });
        assert_eq!(note, None);
        assert_eq!(app.pending_write_count(), 0);
        assert_eq!(app.saved.as_deref(), Some("labels saved"));

        let (_sender, receiver) = mpsc::channel();
        let mut timed_out = App::new();
        start_write(&mut timed_out);
        let note = drain_pending_writes(
            &mut timed_out,
            &receiver,
            Duration::from_millis(40),
            |_, wait| {
                std::thread::sleep(wait);
                false
            },
        );
        assert!(note.unwrap().contains("still pending"));

        let (_sender, receiver) = mpsc::channel();
        let mut forced = App::new();
        start_write(&mut forced);
        let note =
            drain_pending_writes(&mut forced, &receiver, Duration::from_secs(2), |_, _| true);
        assert!(note.unwrap().contains("forced exit"));

        let (sender, receiver) = mpsc::channel();
        let mut viewed = App::new();
        viewed.viewed_write_started();
        viewed.viewed_write_started();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            for index in 0..2 {
                let _ = sender.send(Message::Viewed {
                    pr: pr.clone(),
                    head_oid: "head".to_string(),
                    paths: vec![format!("{index}.rs")],
                    viewed: true,
                    result: Ok(()),
                });
            }
        });
        let note =
            drain_pending_writes(&mut viewed, &receiver, Duration::from_secs(1), |_, wait| {
                std::thread::sleep(wait);
                false
            });
        assert_eq!(note, None);
        assert_eq!(viewed.pending_write_count(), 0);
    }

    #[test]
    fn no_renderer_is_an_error_the_diff_pane_shows() {
        let error = pick_renderer(&[], 0).unwrap_err();
        assert!(error.contains("diff_renderers"), "{error}");
        let renderers = config::default_renderers();
        assert_eq!(
            pick_renderer(&renderers, 1).unwrap().name,
            renderers[1].name
        );
    }

    #[test]
    fn the_renderer_warning_names_what_is_missing_and_how_to_add_it() {
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert_eq!(renderer_warning(&[], &[]), None);
        assert_eq!(
            renderer_warning(
                &names(&["difftastic"]),
                &names(&["brew install difftastic"])
            )
            .unwrap(),
            "difftastic is not installed, so m skips it. To add it: brew install difftastic"
        );
        assert_eq!(
            renderer_warning(&names(&["delta", "difftastic"]), &[]).unwrap(),
            "delta and difftastic are not installed, so m skips them"
        );
    }

    #[test]
    fn the_handoff_warning_names_what_is_missing_and_how_to_add_it() {
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert_eq!(target_warning(&[], &[]), "");
        assert_eq!(
            target_warning(&names(&["My tool"]), &names(&["brew install my-tool"])),
            "My tool is not on PATH, so the handoff menu leaves it out. To add it: brew install my-tool"
        );
        assert_eq!(
            target_warning(&names(&["One", "Two"]), &[]),
            "One and Two are not on PATH, so the handoff menu leaves them out"
        );
    }
}
