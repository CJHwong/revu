//! The Overview tab as GitHub lays it out: a status card, the description, then the
//! conversation, oldest first. It builds plain rows; the UI only scrolls them.

use chrono::{DateTime, Utc};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

use crate::markdown::{self, Block, FoldId, Folds, RowAction, TextRow, fold_key, line_width};
use crate::model::{Comment, HunkLine, Lifecycle, PrActivity, PrDetail, ReviewState, ThreadLine};
use crate::stack::{self, RepoStack, Slot};
use crate::theme::{PrState, Theme};
use crate::ui::relative_time;

/// GitHub's controls over the Comments list: which items, and in which order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommentView {
    pub filter: CommentFilter,
    pub newest_first: bool,
    /// Hide comments and reviews written by bots.
    pub no_bots: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommentFilter {
    #[default]
    All,
    /// Reviews with an open thread, showing only their open threads.
    Unresolved,
    /// What you wrote, and the threads you took part in.
    Mine,
}

impl CommentFilter {
    pub const ALL: [CommentFilter; 3] = [Self::All, Self::Unresolved, Self::Mine];

    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Unresolved,
            Self::Unresolved => Self::Mine,
            Self::Mine => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Unresolved => "Unresolved",
            Self::Mine => "Mine",
        }
    }

    /// The comment as this filter shows it, or None when the filter hides it.
    fn apply(self, comment: &Comment) -> Option<Comment> {
        match self {
            Self::All => Some(comment.clone()),
            // Your own comments and reviews only, not your replies in others' threads.
            Self::Mine => comment.mine.then(|| comment.clone()),
            Self::Unresolved => {
                let threads: Vec<ThreadLine> = comment
                    .threads
                    .iter()
                    .filter(|thread| !thread.resolved)
                    .cloned()
                    .collect();
                (!threads.is_empty()).then(|| Comment {
                    threads,
                    ..comment.clone()
                })
            }
        }
    }

    fn empty_text(self) -> &'static str {
        match self {
            Self::All => "No comments yet.",
            Self::Unresolved => "No unresolved threads.",
            Self::Mine => "Nothing from you here yet.",
        }
    }
}

pub struct Context<'a> {
    pub detail: &'a PrDetail,
    pub activity: Option<&'a Result<PrActivity, String>>,
    /// Folds the user flipped from their default state.
    pub toggled: &'a HashSet<FoldId>,
    pub comments: CommentView,
    pub theme: &'a Theme,
    pub now: DateTime<Utc>,
    /// The stack this PR sits in.
    pub stack: Option<&'a RepoStack>,
    /// The Stack card lists every PR, not only the ones around this one.
    pub stack_full: bool,
}

impl Context<'_> {
    fn span(&self, text: impl Into<String>, color: Color) -> Span<'static> {
        Span::styled(text.into(), Style::new().fg(color))
    }

    fn bold(&self, text: impl Into<String>, color: Color) -> Span<'static> {
        Span::styled(
            text.into(),
            Style::new().fg(color).add_modifier(Modifier::BOLD),
        )
    }
}

pub fn build(context: &Context, width: usize) -> Vec<TextRow> {
    let mut folds = Folds::new(context.toggled);
    folds.enter("description");
    let mut rows = merge_box(context, width);
    rows.push(TextRow::blank());
    if let Some(found) = context.stack {
        rows.extend(stack_card(context, found, width));
        rows.push(TextRow::blank());
    }
    rows.extend(description_card(context, width, &mut folds));
    rows.push(TextRow::blank());
    rows.push(TextRow::plain(comments_header(context)));
    rows.push(TextRow::blank());
    rows.extend(timeline_rows(context, width, &mut folds));
    rows
}

/// A rounded box with the title in its top border. `content` is already laid out to
/// `width - 4`. The top border is an anchor, so `]` and `[` jump between cards.
/// A rounded box with the title in its top border. With `folds`, the card can collapse:
/// Enter on the top border folds it to that one line, which then counts the hidden lines.
fn card(
    title: Vec<Span<'static>>,
    content: Vec<TextRow>,
    width: usize,
    theme: &Theme,
    fold: Option<FoldId>,
    toggled: &HashSet<FoldId>,
) -> Vec<TextRow> {
    let border = Style::new().fg(theme.muted);
    let fold = fold.map(|id| (id, !toggled.contains(&id)));
    let open = fold.is_none_or(|(_, open)| open);
    let (start, end) = if open {
        ("╭─ ", "╮")
    } else {
        ("╶─ ", "╴")
    };
    let chevron = match fold {
        None => String::new(),
        Some(_) if open => "▼ ".to_string(),
        Some(_) => "▶ ".to_string(),
    };
    let hint = if open {
        String::new()
    } else {
        format!(" {} lines, enter opens ─", content.len() + 1)
    };
    let used = 3 + chevron.width() + line_width(&Line::from(title.clone())) + 1 + hint.width() + 1;
    let mut top = vec![
        Span::styled(start, border),
        Span::styled(
            chevron,
            Style::new().fg(theme.fold).add_modifier(Modifier::BOLD),
        ),
    ];
    top.extend(title);
    top.push(Span::styled(
        format!(" {}", "─".repeat(width.saturating_sub(used))),
        border,
    ));
    top.push(Span::styled(hint, Style::new().fg(theme.fold)));
    top.push(Span::styled(end, border));
    let top = TextRow {
        line: Line::from(top),
        fold: fold.map(|(id, _)| id),
        anchor: true,
        action: None,
        image: None,
    };
    if !open {
        return vec![top];
    }
    let inner = width.saturating_sub(4);
    let mut rows = vec![top];
    for row in content {
        let padding = inner.saturating_sub(line_width(&row.line));
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(row.line.spans);
        spans.push(Span::raw(" ".repeat(padding)));
        spans.push(Span::styled(" │", border));
        rows.push(TextRow {
            line: Line::from(spans),
            ..row
        });
    }
    rows.push(TextRow::plain(Line::styled(
        format!("╰{}╯", "─".repeat(width.saturating_sub(2))),
        border,
    )));
    rows
}

/// The stack around this PR: the branch it starts on, the bottom and the top, and the
/// PRs next to this one. Enter on a PR opens it; Enter on a gap lists every PR.
fn stack_card(context: &Context, found: &RepoStack, width: usize) -> Vec<TextRow> {
    let theme = context.theme;
    let members = &found.stack.members;
    let number = context.detail.summary.number;
    let current = found
        .stack
        .position(number)
        .map_or(0, |position| position - 1);
    let length = members.len();
    let depths = found.stack.depths();
    let marks = found.stack.marks();
    let mut title = vec![
        context.bold("Stack", theme.heading),
        context.span(format!(" {}/{length}", current + 1), theme.accent),
    ];
    if !found.complete {
        title.push(context.span("  linking...", theme.warning));
    }
    let inner = width.saturating_sub(4);
    let number_width = members
        .iter()
        .map(|member| member.number.to_string().len())
        .max()
        .unwrap_or(1);
    let position_width = length.to_string().len();
    let mut content = vec![TextRow::plain(Line::from(
        context.span(format!("  on {}", found.stack.root), theme.muted),
    ))];
    for slot in stack::window(&depths, current + 1, context.stack_full) {
        let row = match slot {
            Slot::Gap(count) => TextRow {
                action: Some(RowAction::FullStack),
                anchor: true,
                ..TextRow::plain(Line::from(
                    context.span(format!("  … {count} more, enter lists all"), theme.fold),
                ))
            },
            Slot::Member(index) => {
                let member = &members[index];
                let this = index == current;
                let (state, color) = match (member.is_draft, member.review) {
                    (true, _) => ("draft", theme.muted),
                    (false, ReviewState::Approved) => ("approved", theme.success),
                    (false, ReviewState::ChangesRequested) => ("changes requested", theme.danger),
                    (false, ReviewState::Awaiting) => ("open", theme.muted),
                };
                let head = format!(
                    "{} {:>position_width$}/{length} {}#{:<number_width$} ",
                    if this { "▶" } else { " " },
                    index + 1,
                    marks[index],
                    member.number,
                );
                let room = inner.saturating_sub(head.width() + state.width() + 2);
                let title = markdown::truncate(&member.title, room);
                let padding = room.saturating_sub(title.width());
                let title_span = if this {
                    context.bold(title, theme.foreground)
                } else {
                    context.span(title, theme.foreground)
                };
                let row = TextRow::plain(Line::from(vec![
                    context.span(head, if this { theme.accent } else { theme.muted }),
                    title_span,
                    Span::raw(" ".repeat(padding + 2)),
                    context.span(state, color),
                ]));
                // j, k, ] and [ stop on each PR they can open.
                TextRow {
                    action: (!this).then_some(RowAction::OpenPr(member.number)),
                    anchor: !this,
                    ..row
                }
            }
        };
        content.push(row);
    }
    if context.stack_full && length > stack::window(&depths, current + 1, false).len() {
        content.push(TextRow {
            action: Some(RowAction::FullStack),
            anchor: true,
            ..TextRow::plain(Line::from(
                context.span("  enter folds the list", theme.fold),
            ))
        });
    }
    card(title, content, width, theme, None, &HashSet::new())
}

/// GitHub's merge box: whether the PR can merge, then checks, review threads and
/// approvals, each with a bar.
fn merge_box(context: &Context, width: usize) -> Vec<TextRow> {
    let theme = context.theme;
    if let Some(rows) = finished_box(context, width) {
        return rows;
    }
    let (title, color, note) = merge_headline(context.detail, theme);
    let inner = width.saturating_sub(4);
    let mut content = Vec::new();
    if let Some(note) = note {
        content.push(TextRow::plain(Line::from(context.span(note, theme.muted))));
    }
    if let Some(auto) = &context.detail.merge.auto_merge {
        let by = auto
            .by
            .as_ref()
            .map(|login| format!(", by {login}"))
            .unwrap_or_default();
        let note = format!(
            "Auto-merge is on: {} once the requirements pass{by}",
            auto.method.title().to_lowercase()
        );
        content.push(TextRow::plain(Line::from(
            context.span(note, theme.success),
        )));
    }
    content.extend(tally_rows(
        context,
        "Checks",
        check_tally(context),
        Some(RowAction::ChecksTab),
        inner,
    ));
    content.extend(tally_rows(
        context,
        "Comments",
        thread_tally(context),
        Some(RowAction::UnresolvedComments),
        inner,
    ));
    content.extend(tally_rows(
        context,
        "Approvals",
        approval_tally(context),
        None,
        inner,
    ));
    card(
        vec![context.bold(title, color)],
        content,
        width,
        theme,
        None,
        context.toggled,
    )
}

/// The headline, its color, and a line on what blocks the merge.
/// A merged or closed PR gets GitHub's closing line in place of the merge checks, which
/// no longer apply.
fn finished_box(context: &Context, width: usize) -> Option<Vec<TextRow>> {
    let theme = context.theme;
    let when = |at: &Option<DateTime<Utc>>| {
        at.map(|at| format!(" {}", relative_time(at, context.now)))
            .unwrap_or_default()
    };
    let (title, color, note) = match &context.detail.lifecycle {
        Lifecycle::Merged { by, at } => {
            let by = by
                .as_deref()
                .map(|login| format!(" by {login}"))
                .unwrap_or_default();
            let color = theme.github_state(PrState::Merged);
            ("⇄ Merged", color, format!("Merged{by}{}", when(at)))
        }
        Lifecycle::Closed { at } => (
            "✗ Closed",
            theme.github_state(PrState::Closed),
            format!("Closed without merging{}", when(at)),
        ),
        Lifecycle::Open | Lifecycle::Draft => return None,
    };
    let content = vec![TextRow::plain(Line::from(context.span(note, theme.muted)))];
    Some(card(
        vec![context.bold(title, color)],
        content,
        width,
        theme,
        None,
        context.toggled,
    ))
}

pub(crate) fn merge_headline(
    detail: &PrDetail,
    theme: &Theme,
) -> (&'static str, Color, Option<&'static str>) {
    if detail.summary.is_draft || detail.merge_state == "DRAFT" {
        let note = "Mark it ready for review before it can merge";
        return ("◌ Draft", theme.github_state(PrState::Draft), Some(note));
    }
    match detail.merge_state.as_str() {
        "CLEAN" | "HAS_HOOKS" => ("✓ Able to merge", theme.success, None),
        "UNSTABLE" => {
            let note = "Some non-required checks are failing or still in progress";
            ("✓ Able to merge", theme.success, Some(note))
        }
        "DIRTY" => {
            let note = "Resolve them before it can merge";
            ("✗ This branch has conflicts", theme.danger, Some(note))
        }
        "BEHIND" => {
            let note = "Update the branch before it can merge";
            ("◷ Out of date with the base", theme.warning, Some(note))
        }
        "BLOCKED" => {
            let note = blocked_reason(detail.summary.review);
            ("◷ Merging is blocked", theme.warning, Some(note))
        }
        _ => ("◷ Checking whether it can merge", theme.muted, None),
    }
}

fn blocked_reason(review: ReviewState) -> &'static str {
    match review {
        ReviewState::ChangesRequested => "Changes were requested",
        ReviewState::Awaiting => "An approval is required",
        ReviewState::Approved => "A required check or rule has not passed",
    }
}
/// One merge box row: a summary, and bar parts as counts and colors.
struct Tally {
    summary: String,
    parts: Vec<(u64, Color)>,
}

fn check_tally(context: &Context) -> Tally {
    let theme = context.theme;
    let Some(counts) = context.detail.check_counts else {
        return Tally {
            summary: "none".to_string(),
            parts: Vec::new(),
        };
    };
    let mut words = Vec::new();
    if counts.failing > 0 {
        words.push(format!("{} failing", counts.failing));
    }
    if counts.pending > 0 {
        words.push(format!("{} pending", counts.pending));
    }
    if words.is_empty() {
        words.push(format!("all {} passed", counts.passed + counts.skipped));
    }
    let parts = vec![
        (counts.passed, theme.success),
        (counts.skipped, theme.muted),
        (counts.pending, theme.warning),
        (counts.failing, theme.danger),
    ];
    Tally {
        summary: words.join(", "),
        parts,
    }
}

fn thread_tally(context: &Context) -> Tally {
    let theme = context.theme;
    let activity = match context.activity {
        Some(Ok(activity)) => activity,
        Some(Err(_)) => {
            return Tally {
                summary: "not loaded".to_string(),
                parts: Vec::new(),
            };
        }
        None => {
            return Tally {
                summary: "loading".to_string(),
                parts: Vec::new(),
            };
        }
    };
    let (total, unresolved) = (activity.threads_total, activity.threads_unresolved);
    if activity.threads_cut {
        let loaded = activity.threads_loaded;
        let missing = total.saturating_sub(loaded);
        let resolved = loaded.saturating_sub(unresolved);
        let summary =
            format!("{unresolved} unresolved in {loaded} loaded, {missing} more not loaded");
        return Tally {
            summary,
            parts: vec![
                (resolved, theme.success),
                (unresolved, theme.muted),
                (missing, theme.warning),
            ],
        };
    }
    let summary = match (total, unresolved) {
        (0, _) => "no review threads".to_string(),
        (_, 0) => format!("all {total} resolved"),
        _ => format!("{unresolved} unresolved"),
    };
    let parts = vec![
        (total - unresolved, theme.success),
        (unresolved, theme.muted),
    ];
    Tally { summary, parts }
}

fn approval_tally(context: &Context) -> Tally {
    let theme = context.theme;
    let reviewers = &context.detail.reviewers;
    let count = |state: &str| {
        reviewers
            .iter()
            .filter(|reviewer| reviewer.state == state)
            .count() as u64
    };
    let parts = vec![
        (count("approved"), theme.success),
        (count("changes requested"), theme.danger),
        (count("requested"), theme.muted),
    ];
    let names = ["approved", "changes requested", "pending"];
    let words: Vec<String> = parts
        .iter()
        .zip(names)
        .filter(|((count, _), _)| *count > 0)
        .map(|((count, _), name)| format!("{count} {name}"))
        .collect();
    let summary = if words.is_empty() {
        "none requested".to_string()
    } else {
        words.join(", ")
    };
    Tally { summary, parts }
}

/// The row's label and summary, then its bar. Both rows carry the action, so a click on
/// either one works.
fn tally_rows(
    context: &Context,
    label: &str,
    tally: Tally,
    action: Option<RowAction>,
    width: usize,
) -> Vec<TextRow> {
    let theme = context.theme;
    let heading = Line::from(vec![
        context.bold(label.to_string(), theme.foreground),
        context.span(format!(" {}", tally.summary), theme.muted),
    ]);
    let mut rows = vec![TextRow {
        action,
        ..TextRow::plain(heading)
    }];
    if let Some(bar) = tally_bar(&tally.parts, width) {
        rows.push(TextRow {
            action,
            ..TextRow::plain(bar)
        });
    }
    rows
}

/// A bar `width` cells wide, split by the counts. A part with any count gets at least
/// one cell, as GitHub keeps a sliver for it.
fn tally_bar(parts: &[(u64, Color)], width: usize) -> Option<Line<'static>> {
    let total: u64 = parts.iter().map(|(count, _)| count).sum();
    if total == 0 || width == 0 {
        return None;
    }
    let mut cells: Vec<usize> = parts
        .iter()
        .map(|(count, _)| match *count {
            0 => 0,
            count => ((count as usize * width) / total as usize).max(1),
        })
        .collect();
    // Rounding leaves the sum off by a few cells; the widest part takes the difference.
    let widest = (0..cells.len())
        .max_by_key(|index| cells[*index])
        .unwrap_or(0);
    let others: usize = cells
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != widest)
        .map(|(_, cells)| cells)
        .sum();
    cells[widest] = width.saturating_sub(others);
    let spans = parts.iter().zip(cells).filter(|(_, cells)| *cells > 0);
    let spans =
        spans.map(|((_, color), cells)| Span::styled("━".repeat(cells), Style::new().fg(*color)));
    Some(Line::from(spans.collect::<Vec<_>>()))
}

fn description_card(context: &Context, width: usize, folds: &mut Folds) -> Vec<TextRow> {
    let detail = context.detail;
    let title = vec![
        context.bold(detail.summary.author.clone(), context.theme.foreground),
        context.span(
            format!(" opened {}", relative_time(detail.created_at, context.now)),
            context.theme.muted,
        ),
    ];
    let body = body_rows(
        context,
        &detail.body,
        width.saturating_sub(4),
        folds,
        "No description provided.",
    );
    card(
        title,
        body,
        width,
        context.theme,
        Some(fold_key("description:card")),
        context.toggled,
    )
}

fn body_rows(
    context: &Context,
    body: &str,
    width: usize,
    folds: &mut Folds,
    empty: &str,
) -> Vec<TextRow> {
    let rows = markdown::layout(
        &markdown::parse(body, context.theme),
        width,
        folds,
        context.theme,
    );
    if rows.is_empty() {
        let style = Style::new()
            .fg(context.theme.muted)
            .add_modifier(Modifier::ITALIC);
        return vec![TextRow::plain(Line::styled(empty.to_string(), style))];
    }
    rows
}

fn timeline_rows(context: &Context, width: usize, folds: &mut Folds) -> Vec<TextRow> {
    let theme = context.theme;
    let notice = |text: String, color: Color| {
        vec![TextRow::plain(Line::from(
            context.span(format!(" {text}"), color),
        ))]
    };
    let activity = match context.activity {
        None => return notice("loading comments...".to_string(), theme.warning),
        Some(Err(error)) => return notice(error.clone(), theme.danger),
        Some(Ok(activity)) => activity,
    };
    let items = shown_items(activity, context.comments);
    if items.is_empty() {
        return notice(
            context.comments.filter.empty_text().to_string(),
            theme.muted,
        );
    }
    let mut rows = Vec::new();
    if activity.timeline_cut {
        let text = "Older comments are not shown here. o opens the pull request on GitHub.";
        rows.extend(notice(text.to_string(), theme.muted));
        rows.push(TextRow::blank());
    }
    for item in &items {
        rows.extend(item_rows(context, item, width, folds));
    }
    rows
}

/// The comments the list shows, in the order it shows them.
fn shown_items(activity: &PrActivity, view: CommentView) -> Vec<Comment> {
    let mut items: Vec<Comment> = activity
        .timeline
        .iter()
        .filter(|item| !(view.no_bots && is_bot(item)))
        .filter_map(|item| view.filter.apply(item))
        .collect();
    if view.newest_first {
        items.reverse();
    }
    items
}

/// Every image and diagram the Overview shows, in its order: the description, then each
/// comment and its threads. Those in closed folds count too.
pub fn images(context: &Context) -> Vec<markdown::Visual> {
    let mut urls = markdown::images(&context.detail.body, context.theme);
    let Some(Ok(activity)) = context.activity else {
        return urls;
    };
    for item in shown_items(activity, context.comments) {
        urls.extend(markdown::images(&item.body, context.theme));
        for thread in &item.threads {
            for reply in &thread.comments {
                urls.extend(markdown::images(&reply.body, context.theme));
            }
        }
    }
    urls
}

fn is_bot(comment: &Comment) -> bool {
    comment.author.bot
}

/// " Comments   All  Unresolved  Mine    Oldest first      f filter  F order", with the
/// current filter as a chip.
fn comments_header(context: &Context) -> Line<'static> {
    let theme = context.theme;
    let mut spans = vec![context.bold(" Comments   ", theme.heading)];
    for filter in CommentFilter::ALL {
        let style = if filter == context.comments.filter {
            Style::new()
                .bg(theme.selection)
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(theme.muted)
        };
        spans.push(Span::styled(format!(" {} ", filter.label()), style));
    }
    let order = if context.comments.newest_first {
        "Newest first"
    } else {
        "Oldest first"
    };
    spans.push(context.span(format!("    ↕ {order}"), theme.accent));
    let bots = if context.comments.no_bots {
        "    ☑ No bots"
    } else {
        "    ☐ No bots"
    };
    spans.push(context.span(bots, theme.accent));
    spans.push(context.span("      f filter  F order  n bots", theme.muted));
    Line::from(spans)
}

fn item_rows(
    context: &Context,
    comment: &Comment,
    width: usize,
    folds: &mut Folds,
) -> Vec<TextRow> {
    // An approval with no text is one line on GitHub, not a card.
    if comment.body.trim().is_empty() && comment.threads.is_empty() {
        return vec![
            TextRow::anchor(Line::from(comment_title(context, comment))),
            TextRow::blank(),
        ];
    }
    let inner = width.saturating_sub(4);
    let mut content = Vec::new();
    let key = format!(
        "comment:{}:{}",
        comment.author.login,
        comment.at.timestamp()
    );
    // A review made only of inline comments has no text of its own to show.
    if !comment.body.trim().is_empty() || comment.threads.is_empty() {
        folds.enter(&key);
        content = body_rows(context, &comment.body, inner, folds, "No text.");
        content.push(TextRow::blank());
    }
    for thread in &comment.threads {
        // Its own scope, so a filter that hides other threads leaves its ID alone.
        let first = thread
            .comments
            .first()
            .map_or(0, |reply| reply.at.timestamp());
        folds.enter(&format!("thread:{}:{}:{first}", thread.path, thread.lines));
        let block = thread_block(context, thread);
        content.extend(markdown::layout(&[block], inner, folds, context.theme));
    }
    trim_blank_rows(&mut content);
    let mut rows = card(
        comment_title(context, comment),
        content,
        width,
        context.theme,
        Some(fold_key(&format!("{key}:card"))),
        context.toggled,
    );
    rows.push(TextRow::blank());
    rows
}

fn comment_title(context: &Context, comment: &Comment) -> Vec<Span<'static>> {
    let theme = context.theme;
    let mut spans = vec![context.bold(comment.author.login.clone(), theme.foreground)];
    if comment.author.bot {
        let chip = Style::new().fg(theme.background).bg(theme.muted);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(" bot ", chip));
    }
    let verb_color = match comment.verb.as_str() {
        "approved" => theme.success,
        "requested changes" => theme.danger,
        _ => theme.muted,
    };
    spans.push(context.span(format!(" {}", comment.verb), verb_color));
    spans.push(context.span(
        format!(" {}", relative_time(comment.at, context.now)),
        theme.muted,
    ));
    spans
}

/// A review thread as a fold, like GitHub: the bar names the file, the lines and whether
/// it is resolved, and the body holds the thread's comments. An unresolved thread starts
/// open; a resolved one starts closed.
fn thread_block(context: &Context, thread: &ThreadLine) -> Block {
    let theme = context.theme;
    let status = if thread.resolved {
        "✓ Resolved"
    } else {
        "● Unresolved"
    };
    // The status comes first, so a narrow bar cuts the path, not the status.
    let summary = vec![Span::raw(format!(
        "{status}   {}  {}",
        thread.path, thread.lines
    ))];
    let mut body = code_lines(context, &thread.code);
    if !body.is_empty() {
        body.push(Block::Blank);
    }
    for comment in &thread.comments {
        let title = vec![
            context.bold(comment.author.login.clone(), theme.foreground),
            context.span(
                format!(" {}", relative_time(comment.at, context.now)),
                theme.muted,
            ),
        ];
        body.push(Block::Line {
            spans: title,
            indent: 0,
            image: None,
        });
        body.extend(markdown::parse(&comment.body, theme));
        body.push(Block::Blank);
    }
    body.pop();
    Block::Details {
        summary,
        body,
        open: !thread.resolved,
    }
}

/// The diff lines under a thread: the number, then the line in the diff's colors.
fn code_lines(context: &Context, code: &[HunkLine]) -> Vec<Block> {
    let theme = context.theme;
    let width = code
        .iter()
        .map(|line| line.number.to_string().len())
        .max()
        .unwrap_or(0);
    code.iter()
        .map(|line| {
            let color = match line.mark {
                '+' => theme.success,
                '-' => theme.danger,
                _ => theme.foreground,
            };
            Block::Line {
                spans: vec![
                    context.span(format!("{:>width$} ", line.number), theme.muted),
                    context.span(format!("{} {}", line.mark, line.text), color),
                ],
                // A wrapped line continues under the code, not under the number.
                indent: width + 3,
                image: None,
            }
        })
        .collect()
}

fn trim_blank_rows(rows: &mut Vec<TextRow>) {
    while rows
        .last()
        .is_some_and(|row| markdown::line_width(&row.line) == 0)
    {
        rows.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::{sample_activity, sample_detail};
    use crate::theme;

    /// The Stack card of a 10-PR stack with the sample PR at `position`.
    fn stack_rows(position: usize, full: bool) -> Vec<TextRow> {
        let theme = theme::by_name("dracula").unwrap();
        let detail = sample_detail();
        let members = (1..=10)
            .map(|place| crate::stack::Link {
                number: if place == position {
                    detail.summary.number
                } else {
                    100 + place as u64
                },
                title: format!("step {place}"),
                base: String::new(),
                head: String::new(),
                cross_repo: false,
                is_draft: place == 10,
                review: ReviewState::Awaiting,
                depth: place - 1,
            })
            .collect();
        let found = RepoStack {
            repo: "acme/app".to_string(),
            stack: crate::stack::Stack {
                root: "feature/x".to_string(),
                members,
            },
            complete: true,
        };
        let toggled = HashSet::new();
        let context = Context {
            detail: &detail,
            activity: None,
            toggled: &toggled,
            comments: CommentView::default(),
            theme: &theme,
            now: detail.created_at,
            stack: Some(&found),
            stack_full: full,
        };
        stack_card(&context, &found, 60)
    }

    fn texts(rows: &[TextRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_stack_card_keeps_the_ends_and_the_neighbors_of_this_pr() {
        for (position, gaps) in [
            (1, vec!["6 more"]),
            (5, vec!["1 more", "2 more"]),
            (10, vec!["6 more"]),
        ] {
            let text = texts(&stack_rows(position, false)).join("\n");
            assert!(text.contains(&format!("Stack {position}/10")), "{text}");
            assert!(text.contains("on feature/x"));
            assert!(text.contains(&format!("▶ {position:>2}/10")), "{text}");
            assert!(
                text.contains("step 1 ") && text.contains("step 10"),
                "{text}"
            );
            for gap in gaps {
                assert!(text.contains(gap), "{position}: {text}");
            }
        }
    }

    #[test]
    fn the_stack_card_opens_another_pr_and_lists_all_on_a_gap() {
        let rows = stack_rows(5, false);
        let actions: Vec<_> = rows.iter().filter_map(|row| row.action).collect();
        assert!(actions.contains(&RowAction::OpenPr(101)));
        assert!(actions.contains(&RowAction::FullStack));
        assert!(
            !actions.contains(&RowAction::OpenPr(56)),
            "this PR opens nothing"
        );
        let stops = rows.iter().filter(|row| row.anchor).count();
        assert_eq!(
            stops,
            1 + 6 + 2,
            "the border, each other PR shown and each gap"
        );
        let full = texts(&stack_rows(5, true)).join("\n");
        assert!((1..=10).all(|place| full.contains(&format!("step {place} ")) || place == 10));
        assert!(full.contains("enter folds the list") && !full.contains("more,"));
        assert!(full.contains("draft"), "{full}");
    }

    fn rendered(open: &[FoldId]) -> Vec<String> {
        rendered_with(open, CommentView::default())
    }

    fn rendered_with(open: &[FoldId], comments: CommentView) -> Vec<String> {
        let theme = theme::by_name("dracula").unwrap();
        let detail = sample_detail();
        let activity = Ok(sample_activity());
        let open: HashSet<FoldId> = open.iter().copied().collect();
        let now = detail.created_at + chrono::Duration::days(3);
        let context = Context {
            stack: None,
            stack_full: false,
            detail: &detail,
            activity: Some(&activity),
            toggled: &open,
            comments,
            theme: &theme,
            now,
        };
        build(&context, 60)
            .iter()
            .map(|row| {
                row.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn images_run_from_the_description_through_each_comment_and_its_threads() {
        let theme = theme::by_name("dracula").unwrap();
        let mut detail = sample_detail();
        detail.body = "![desc](https://a/desc.png)".to_string();
        let mut activity = sample_activity();
        let first = &mut activity.timeline[0];
        first.body.push_str("\n\n![first](https://a/first.png)");
        let threaded = activity
            .timeline
            .iter_mut()
            .find(|item| !item.threads.is_empty())
            .expect("a review with a thread");
        threaded.threads[0].comments[0]
            .body
            .push_str("\n\n![reply](https://a/reply.png)");
        let activity = Ok(activity);
        let none = HashSet::new();
        let context = |comments| Context {
            stack: None,
            stack_full: false,
            detail: &detail,
            activity: Some(&activity),
            toggled: &none,
            comments,
            theme: &theme,
            now: detail.created_at,
        };
        let image = |url: &str| markdown::Visual::Image(url.to_string());
        let oldest = images(&context(CommentView::default()));
        assert_eq!(
            oldest,
            [
                image("https://a/desc.png"),
                image("https://a/first.png"),
                image("https://a/reply.png")
            ]
        );
        let newest = images(&context(CommentView {
            newest_first: true,
            ..CommentView::default()
        }));
        assert_eq!(
            newest,
            [
                image("https://a/desc.png"),
                image("https://a/reply.png"),
                image("https://a/first.png")
            ],
            "the gallery follows the list's order"
        );
    }

    #[test]
    fn an_open_thread_shows_its_code_before_the_comments() {
        let lines = rendered(&[]);
        let position = |text: &str| lines.iter().position(|line| line.contains(text));
        let code = position("12   twelve").expect("the commented line shows");
        assert!(position("10 - old ten").is_some(), "{lines:#?}");
        assert!(position("b.md").unwrap() < code);
        assert!(code < position("Why here?").unwrap());
    }

    #[test]
    fn the_comment_filters_and_order_match_github() {
        let shows = |lines: &[String], text: &str| lines.iter().any(|line| line.contains(text));
        let view = |filter, newest_first| CommentView {
            filter,
            newest_first,
            no_bots: false,
        };

        let unresolved = rendered_with(&[], view(CommentFilter::Unresolved, false));
        assert!(shows(&unresolved, "Why here?"));
        assert!(
            !shows(&unresolved, "lines 827-830"),
            "the resolved thread is hidden"
        );
        assert!(
            !shows(&unresolved, "Looks fine"),
            "a comment with no open thread is hidden"
        );

        let mine = rendered_with(&[], view(CommentFilter::Mine, false));
        assert_eq!(
            mine.last().map(|line| line.trim()),
            Some("Nothing from you here yet."),
            "a reply in someone else's thread is not Mine"
        );
        let activity = sample_activity();
        let own = activity
            .timeline
            .iter()
            .find(|comment| comment.author.login == "lead")
            .map(|comment| Comment {
                mine: true,
                ..comment.clone()
            });
        let own = own.expect("the lead review");
        assert_eq!(
            CommentFilter::Mine.apply(&own),
            Some(own.clone()),
            "my own review is Mine, threads and all"
        );

        let humans = rendered_with(
            &[],
            CommentView {
                no_bots: true,
                ..CommentView::default()
            },
        );
        assert!(!shows(&humans, "Looks fine"), "the bot's comment is hidden");
        assert!(shows(&humans, "lead requested"));

        let newest = rendered_with(&[], view(CommentFilter::All, true));
        let position = |lines: &[String], text: &str| {
            lines.iter().position(|line| line.contains(text)).unwrap()
        };
        assert!(position(&newest, "lead requested") < position(&newest, "Looks fine"));
        assert!(shows(&newest, "Newest first"));
    }

    #[test]
    fn a_closed_card_and_thread_stay_closed_under_another_filter() {
        let theme = theme::by_name("dracula").unwrap();
        let detail = sample_detail();
        let activity = Ok(sample_activity());
        let none = HashSet::new();
        let context = Context {
            stack: None,
            stack_full: false,
            detail: &detail,
            activity: Some(&activity),
            toggled: &none,
            comments: CommentView::default(),
            theme: &theme,
            now: detail.created_at,
        };
        let rows = build(&context, 60);
        let fold_of = |text: &str| {
            rows.iter()
                .find(|row| {
                    row.line
                        .spans
                        .iter()
                        .any(|span| span.content.contains(text))
                })
                .and_then(|row| row.fold)
                .unwrap()
        };
        let thread = fold_of("● Unresolved");
        let shows = |lines: &[String], text: &str| lines.iter().any(|line| line.contains(text));
        let unresolved = CommentView {
            filter: CommentFilter::Unresolved,
            ..CommentView::default()
        };
        assert!(shows(&rendered_with(&[], unresolved), "Why here?"));
        assert!(
            !shows(&rendered_with(&[thread], unresolved), "Why here?"),
            "the thread closed under All is still closed under Unresolved"
        );
    }

    #[test]
    fn enter_on_a_card_border_folds_the_card_to_one_line() {
        let open = rendered(&[]);
        let border = open
            .iter()
            .position(|line| line.contains("▼ ") && line.contains("opened"))
            .unwrap();
        let theme = theme::by_name("dracula").unwrap();
        let detail = sample_detail();
        let activity = Ok(sample_activity());
        let toggled = HashSet::new();
        let context = Context {
            stack: None,
            stack_full: false,
            detail: &detail,
            activity: Some(&activity),
            toggled: &toggled,
            comments: CommentView::default(),
            theme: &theme,
            now: detail.created_at,
        };
        let id = build(&context, 60)[border]
            .fold
            .expect("the description card folds");
        let closed = rendered(&[id]);
        assert!(closed[border].starts_with("╶─ ▶ "), "{}", closed[border]);
        assert!(closed[border].contains("lines, enter opens"));
        assert!(closed.len() < open.len());
        assert_eq!(closed[border].chars().count(), 60);
    }

    #[test]
    fn a_merged_or_closed_pull_request_says_so_instead_of_its_checks() {
        let theme = theme::by_name("dracula").unwrap();
        let mut detail = sample_detail();
        let activity = Ok(sample_activity());
        let now = detail.created_at + chrono::Duration::days(3);
        let shown = |detail: &PrDetail| {
            let context = Context {
                stack: None,
                stack_full: false,
                detail,
                activity: Some(&activity),
                toggled: &HashSet::new(),
                comments: CommentView::default(),
                theme: &theme,
                now,
            };
            let rows = merge_box(&context, 60);
            let text = |row: &TextRow| -> String {
                row.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            };
            rows.iter().map(text).collect::<Vec<_>>().join("\n")
        };
        detail.lifecycle = Lifecycle::Merged {
            by: Some("lead".to_string()),
            at: Some(detail.created_at + chrono::Duration::days(1)),
        };
        let merged = shown(&detail);
        assert!(
            merged.contains("⇄ Merged") && merged.contains("Merged by lead 2d ago"),
            "{merged}"
        );
        assert!(!merged.contains("Checks"), "{merged}");
        detail.lifecycle = Lifecycle::Closed { at: None };
        assert!(shown(&detail).contains("Closed without merging"));
    }

    #[test]
    fn the_merge_box_names_what_blocks_and_counts_like_github() {
        let theme = theme::by_name("dracula").unwrap();
        let mut detail = sample_detail();
        let cases = [
            ("CLEAN", "✓ Able to merge"),
            ("UNSTABLE", "✓ Able to merge"),
            ("BLOCKED", "◷ Merging is blocked"),
            ("DIRTY", "✗ This branch has conflicts"),
            ("BEHIND", "◷ Out of date with the base"),
        ];
        for (state, headline) in cases {
            detail.merge_state = state.to_string();
            assert_eq!(merge_headline(&detail, &theme).0, headline, "{state}");
        }
        detail.check_counts = Some(crate::model::CheckCounts {
            passed: 7,
            skipped: 3,
            pending: 1,
            failing: 11,
        });
        detail.merge.auto_merge = Some(crate::model::AutoMerge {
            method: crate::model::MergeMethod::Squash,
            by: Some("octo".to_string()),
        });
        let activity = Ok(sample_activity());
        let toggled = HashSet::new();
        let context = Context {
            stack: None,
            stack_full: false,
            detail: &detail,
            activity: Some(&activity),
            toggled: &toggled,
            comments: CommentView::default(),
            theme: &theme,
            now: detail.created_at,
        };
        let rows: Vec<String> = merge_box(&context, 90)
            .iter()
            .map(|row| {
                row.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        let text = rows.join("\n");
        assert!(
            text.contains("Auto-merge is on: squash and merge once the requirements pass, by octo"),
            "{text}"
        );
        assert!(text.contains("Checks 11 failing, 1 pending"), "{text}");
        assert!(text.contains("Comments 1 unresolved"), "{text}");
        assert!(text.contains("Approvals 1 approved, 2 pending"), "{text}");
        let bar = rows.iter().find(|row| row.contains('━')).unwrap();
        assert_eq!(
            bar.chars().filter(|c| *c == '━').count(),
            86,
            "the bar fills the card"
        );
    }

    #[test]
    fn a_bar_keeps_a_sliver_for_a_small_part() {
        let parts = [(99, Color::Green), (1, Color::Red)];
        let bar = tally_bar(&parts, 20).unwrap();
        let widths: Vec<usize> = bar
            .spans
            .iter()
            .map(|span| span.content.chars().count())
            .collect();
        assert_eq!(widths, [19, 1]);
        assert!(tally_bar(&[(0, Color::Green)], 20).is_none());
    }

    #[test]
    fn cards_are_closed_boxes_of_the_full_width() {
        let lines = rendered(&[]);
        assert!(lines[0].starts_with("╭─ ◷ Checking whether it can merge"));
        for line in lines
            .iter()
            .filter(|line| line.starts_with('╭') || line.starts_with('│') || line.starts_with('╰'))
        {
            assert_eq!(line.width(), 60, "{line:?}");
        }
    }

    #[test]
    fn the_timeline_shows_bot_comments_and_review_threads() {
        let lines = rendered(&[]);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("╭─ ▼ coderabbitai  bot  commented"))
        );
        assert!(
            lines.iter().any(|line| line.contains("│ Looks fine")),
            "the HTML comment is dropped"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("╭─ ▼ lead requested changes"))
        );
        let thread = lines
            .iter()
            .find(|line| line.contains("✓ Resolved   a.md"))
            .unwrap();
        assert!(thread.contains("lines 8"), "{thread}");
        assert!(
            !lines.iter().any(|line| line.contains("Rename this.")),
            "a resolved thread starts closed"
        );
        assert!(
            lines.iter().any(|line| line.contains("│ Why here?")),
            "an unresolved thread starts open"
        );
        assert!(lines.iter().any(|line| line.contains("│ Because.")));
        assert!(
            !lines.iter().any(|line| line.contains("No text.")),
            "a review of only threads shows no placeholder"
        );
    }
}
