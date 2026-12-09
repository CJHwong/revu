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
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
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
        result: Result<Vec<stack::Link>, String>,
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
    /// One file's plain diff, for select lines.
    LineDiff {
        pr: PrRef,
        path: String,
        result: Result<String, String>,
    },
    LineNames {
        pr: PrRef,
        names: Vec<String>,
    },
    Definitions {
        pr: PrRef,
        name: String,
        result: Result<(Vec<repo::GrepHit>, bool), String>,
    },
    /// The first changed line of each hunk in a file's plain diff.
    HunkFirsts {
        pr: PrRef,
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
    /// An editor started beside revu exited with an error.
    EditorFailed(String),
    /// A write to GitHub finished: a review, a line comment, or a discard.
    Written {
        pr: PrRef,
        result: Result<(), String>,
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
        hunks: std::collections::HashMap<String, Vec<model::HunkLine>>,
    },
    Detail {
        pr: PrRef,
        load: u64,
        result: Result<Box<PrDetail>, String>,
    },
    Files {
        pr: PrRef,
        result: Result<Vec<ChangedFile>, String>,
    },
    /// A page of the file list arrived: the files so far and the PR's total.
    FilesProgress {
        pr: PrRef,
        loaded: usize,
        total: usize,
    },
    Viewed {
        pr: PrRef,
        paths: Vec<String>,
        viewed: bool,
        result: Result<(), String>,
    },
    Repo {
        pr: PrRef,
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
        result: Result<Text<'static>, String>,
    },
    Grep {
        pr: PrRef,
        query: String,
        result: Result<Vec<repo::GrepHit>, String>,
    },
    FindFiles {
        pr: PrRef,
        query: String,
        result: Result<Vec<(String, usize)>, String>,
    },
    FindWords {
        pr: PrRef,
        result: Result<Vec<String>, String>,
    },
    CloneRepos(Vec<String>),
    File {
        pr: PrRef,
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
    /// When the last fetch of the inbox started, by r or in the background.
    last_fetch: Instant,
}

struct ViewedWrite {
    pr: PrRef,
    pull_request_id: String,
    paths: Vec<String>,
    viewed: bool,
}

fn main() -> Result<()> {
    let config_path = config::default_path()?;
    config::move_old_dir(&config_path)?;
    let config = config::load_or_init(&config_path)?;
    let (sender, receiver) = mpsc::channel();
    let viewed_writes = start_viewed_writer(sender.clone());
    let mut session = Session {
        config,
        config_path,
        sender,
        receiver,
        enhanced_keys: false,
        pending_clone: None,
        viewed_writes,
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
        if let Some(action) = app.queued.take()
            && !perform(action, terminal, app, session)?
        {
            return Ok(());
        }
        let mut input = next_input(Duration::from_millis(100))?;
        // Every input already waiting is handled before the next draw, so a long wheel
        // fling costs a few frames, not one per event. The time cap keeps the screen
        // moving while events still stream in.
        let started = Instant::now();
        while let Some(current) = input {
            if !handle_input(current, terminal, app, session)? {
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

fn save_seen(app: &mut App, session: &Session) {
    let changes = app.seen.take_unsaved();
    if changes.is_empty() {
        return;
    }
    if let Err(error) = seen::save(&seen::path(&session.config_path), changes) {
        app.error = Some(format!("new-since marks not saved: {error:#}"));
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
            app.saving = action.save_note().or(app.saving);
            perform(action, terminal, app, session)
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
            Message::Files { pr, result } => app.set_files(&pr, result),
            Message::Written { pr, result } => app.set_written(&pr, result),
            Message::HandedOff {
                target,
                message,
                result,
            } => finish_hand_off(app, &target, &message, result),
            Message::EditorFailed(message) => app.error = Some(message),
            Message::LineDiff { pr, path, result } => app.set_line_rows(&pr, &path, result),
            Message::Outline {
                pr,
                commit,
                path,
                outline,
            } => app.set_outline(&pr, commit, path, outline),
            Message::HunkFirsts { pr, path, firsts } => app.set_hunk_firsts(&pr, path, firsts),
            Message::LineNames { pr, names } => app.set_line_names(&pr, names),
            Message::Definitions { pr, name, result } => app.set_definitions(&pr, name, result),
            Message::Labels { pr, result } => app.set_repo_labels(&pr, result),
            Message::Preview { pr, result } => app.set_preview(pr, result),
            Message::OpenLinks { repo, result } => app.set_open_links(repo, result),
            Message::Worktree { target, result } => open_in_worktree(app, target, result),
            Message::Image { item, result } => app.set_image(item, result),
            Message::FilesProgress { pr, loaded, total } => {
                app.set_files_progress(&pr, loaded, total)
            }
            Message::Viewed {
                pr,
                paths,
                viewed,
                result,
            } => app.set_viewed_result(&pr, &paths, viewed, result),
            Message::Repo { pr, result } => app.set_repo(&pr, result),
            Message::CloneLookup { job, result } => {
                if app.shows(&job.pr) {
                    app.clone_lookup = Some((job, result));
                }
            }
            Message::Diff { pr, key, result } => app.set_diff(&pr, key, result),
            Message::Grep { pr, query, result } => app.set_find_repo(&pr, &query, result),
            Message::FindFiles { pr, query, result } => app.set_find_files(&pr, &query, result),
            // Without the words the prompt only loses its completion.
            Message::FindWords { pr, result } => {
                app.set_find_words(&pr, result.unwrap_or_default())
            }
            Message::File { pr, path, result } => app.set_file(&pr, &path, result),
            Message::CloneRepos(repos) => app.set_clone_repos(repos),
        }
    }
}

/// Fetches and encodes a gallery image off the UI thread, sized to the gallery.
fn load_image(
    terminal: &DefaultTerminal,
    app: &mut App,
    session: &Session,
    item: markdown::Visual,
) -> Result<()> {
    let screen = terminal.size()?;
    let fit = gallery::image_area(Rect::new(0, 0, screen.width, screen.height)).as_size();
    let picker = app.picker.get_or_insert_with(gallery::picker).clone();
    let sender = session.sender.clone();
    thread::spawn(move || {
        let result = gallery::load(&item, &picker, fit);
        let _ = sender.send(Message::Image { item, result });
    });
    Ok(())
}

/// Returns false when the app should quit.
fn perform(
    action: Action,
    terminal: &mut DefaultTerminal,
    app: &mut App,
    session: &mut Session,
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
            thread::spawn(move || {
                let names = repo::show_file(&dir, &commit, &path)
                    .map(|text| syntax::names_on_line(&path, text.as_bytes(), line))
                    .unwrap_or_default();
                let _ = sender.send(Message::LineNames { pr, names });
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
            thread::spawn(move || {
                let result = repo::definitions(&dir, &head, &name, &changed)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Definitions { pr, name, result });
            });
        }
        Action::FindWords {
            pr,
            dir,
            base,
            head,
        } => {
            let sender = session.sender.clone();
            thread::spawn(move || {
                let result =
                    repo::diff_words(&dir, &base, &head).map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::FindWords { pr, result });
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
            thread::spawn(move || {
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
            let sender = session.sender.clone();
            let (repo_pr, repo_dir, repo_head, repo_query) =
                (pr.clone(), dir.clone(), head.clone(), query.clone());
            thread::spawn(move || {
                let result = repo::files_with_text(&dir, &base, &head, &query)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::FindFiles { pr, query, result });
            });
            // The same text in every file at the PR head, for n past the diff's last match.
            let sender = session.sender.clone();
            thread::spawn(move || {
                let result = repo::find_in_repo(&repo_dir, &repo_head, &repo_query)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Grep {
                    pr: repo_pr,
                    query: repo_query,
                    result,
                });
            });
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
            thread::spawn(move || {
                let result = repo::highlight_file(&dir, &commit, &path, line, bat_theme)
                    .map_err(|error| format!("{error:#}"))
                    .and_then(|bytes| highlight::to_text(&bytes, None));
                let _ = sender.send(Message::File {
                    pr: pr.clone(),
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
            app.agent_menu = Some(app::AgentMenu {
                targets: handoff::find_targets(
                    values.dir.as_deref(),
                    &session.config.handoff_targets,
                ),
                selected: 0,
                message,
                values,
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
            verdict,
            body,
        } => start_write(session, pr, move || {
            let review = github::Review {
                pull_request_id: &pull_request_id,
                head_oid: &head_oid,
            };
            github::submit_review(&review, verdict, &body)
        }),
        Action::AddComment {
            pr,
            pull_request_id,
            head_oid,
            target,
            body,
        } => start_write(session, pr, move || {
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
            thread::spawn(move || {
                let path = job.paths.last().cloned().unwrap_or_default();
                let result = repo::file_diff(&job.dir, &job.base, &job.head, &job.paths)
                    .map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::LineDiff {
                    pr: job.pr.clone(),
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
            thread::spawn(move || {
                let result = github::repo_labels(&pr.repo).map_err(|error| format!("{error:#}"));
                let _ = sender.send(Message::Labels { pr, result });
            });
        }
        Action::SetLabels {
            pr,
            pull_request_id,
            add,
            remove,
        } => start_write(session, pr, move || {
            github::set_labels(&pull_request_id, &add, &remove)
        }),
        Action::Merge {
            pr,
            pull_request_id,
            head_oid,
            request,
        } => start_write(session, pr, move || {
            github::merge(&pull_request_id, &head_oid, request)
        }),
        Action::SetDraft {
            pr,
            pull_request_id,
            draft,
        } => start_write(session, pr, move || {
            github::set_draft(&pull_request_id, draft)
        }),
        Action::EditDraft { pr, comment, body } => start_write(session, pr, move || {
            github::edit_review_comment(&comment, &body)
        }),
        Action::DeleteDraft { pr, comment } => {
            start_write(session, pr, move || github::delete_review_comment(&comment))
        }
        Action::DiscardReview {
            pr,
            pull_request_id,
        } => start_write(session, pr, move || {
            github::discard_review(&pull_request_id)
        }),
        Action::ReplyToThread {
            pr, thread, body, ..
        } => start_write(session, pr, move || github::reply_to_thread(&thread, &body)),
        Action::ResolveThread {
            pr,
            thread,
            resolved,
        } => start_write(session, pr, move || {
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
            paths,
            viewed,
        } => start_viewed_sync(session, pr, pull_request_id, paths, viewed),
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
    if let Some(pr) = app.reload_after_write.take() {
        start_load(app, session, pr);
    }
    if let Some(pr) = app.take_files_request() {
        start_files_fetch(session, pr);
    }
    if let Some((job, lookup)) = app.clone_lookup.take() {
        finish_repo_lookup(app, session, job, lookup);
    }
    if let Some(job) = app.take_repo_request() {
        prepare_repo(app, session, job);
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
}

fn start_links_fetch(session: &Session, repo: String) {
    let sender = session.sender.clone();
    thread::spawn(move || {
        let result = github::fetch_open_links(&repo).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::OpenLinks { repo, result });
    });
}

fn start_preview_fetch(session: &Session, pr: PrRef) {
    let sender = session.sender.clone();
    thread::spawn(move || {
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
    thread::spawn(move || {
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
            app.set_repo(&job.pr, Err(message));
        }
        Err(error) => app.set_repo(&job.pr, Err(error)),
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
    thread::spawn(move || {
        let result =
            fetch_local_repo(&job, &dir, clone_first).map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::Repo { pr: job.pr, result });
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
    let renames = repo::renames(dir, &job.base_oid, &job.head_oid)?;
    Ok(LocalRepo {
        dir: dir.to_path_buf(),
        renames,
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
    let command = renderer_command(session, &job);
    let syntax = renderer_syntax(session, &job);
    let sender = session.sender.clone();
    thread::spawn(move || {
        let result = command.and_then(|command| render_diff(&job, &command, syntax));
        let _ = sender.send(Message::Diff {
            pr: job.pr,
            key: job.key,
            result,
        });
    });
}

/// Reads a changed file's structure once: the first changed line of each hunk, and the
/// file's definitions at base and head, so the diff pane can name the block it shows.
fn start_structure(session: &Session, job: &DiffJob) {
    let sender = session.sender.clone();
    let job = job.clone();
    thread::spawn(move || {
        let path = job.paths.last().cloned().unwrap_or_default();
        let old = job.paths.first().cloned().unwrap_or_default();
        let firsts = repo::file_diff(&job.dir, &job.base, &job.head, &job.paths)
            .map(|diff| line_diff::first_changes(&line_diff::parse(&diff)))
            .unwrap_or_default();
        let _ = sender.send(Message::HunkFirsts {
            pr: job.pr.clone(),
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
        thread::spawn(move || {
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
    thread::spawn(move || {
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
    thread::spawn(move || {
        let result = github::fetch_detail(&pr.repo, pr.number)
            .map(Box::new)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &result {
            report_gh_problem(&sender, error);
        }
        let _ = sender.send(Message::Detail { pr, load, result });
    });
}

fn start_files_fetch(session: &Session, pr: PrRef) {
    let sender = session.sender.clone();
    thread::spawn(move || {
        let progress = |loaded, total| {
            let _ = sender.send(Message::FilesProgress {
                pr: pr.clone(),
                loaded,
                total,
            });
        };
        let result = github::fetch_files(&pr.repo, pr.number, progress)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &result {
            report_gh_problem(&sender, error);
        }
        let _ = sender.send(Message::Files { pr, result });
    });
}

/// Runs a write to GitHub off the UI thread; the PR reloads when it succeeds.
fn start_write(
    session: &Session,
    pr: PrRef,
    write: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) {
    let sender = session.sender.clone();
    thread::spawn(move || {
        let result = write().map_err(|error| format!("{error:#}"));
        let _ = sender.send(Message::Written { pr, result });
    });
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
        thread::spawn(move || {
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
    pull_request_id: String,
    paths: Vec<String>,
    viewed: bool,
) {
    let write = ViewedWrite {
        pr,
        pull_request_id,
        paths,
        viewed,
    };
    if let Err(mpsc::SendError(write)) = session.viewed_writes.send(write) {
        let _ = session.sender.send(Message::Viewed {
            pr: write.pr,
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
        start_beside(process, &command.name, session.sender.clone());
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
fn start_beside(mut process: Command, name: &str, sender: Sender<Message>) {
    process
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let name = name.to_string();
    thread::spawn(move || {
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
    thread::spawn(move || {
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
