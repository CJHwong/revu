//! Talks to GitHub through `gh api graphql`, so the tool reuses the user's gh login.

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde_json::Value;
use std::collections::HashSet;
use std::process::Command;
use std::sync::Mutex;

use crate::config::GroupConfig;
use crate::model::{
    self, ChangedFile, Group, MergeRequest, PendingReviewSnapshot, PrActivity, PrDetail, RateLimit,
    ReviewerKind, Side, TIMELINE_LIMIT, Verdict,
};
use crate::stack::{self};

/// The GraphQL budgets the responses reported, one per reset time. GitHub reports two
/// counters with different reset times for one token, picking one per response, so
/// keeping only the latest made the count flip between them. Calls run on worker
/// threads; the UI reads this before each draw.
static RATE_LIMITS: Mutex<Vec<RateLimit>> = Mutex::new(Vec::new());

/// The budget closest to running out, or None before the first call.
pub fn rate_limit() -> Option<RateLimit> {
    let limits = RATE_LIMITS.lock().ok()?;
    limits.iter().min_by_key(|limit| limit.remaining).copied()
}

/// Adds a response's budget. Within one counter the count only falls, so a response that
/// arrives late cannot raise it; a counter goes once its reset time passes.
fn record_rate_limit(
    limits: &mut Vec<RateLimit>,
    latest: RateLimit,
    now: chrono::DateTime<chrono::Utc>,
) {
    limits.retain(|limit| limit.reset_at > now);
    match limits
        .iter_mut()
        .find(|limit| limit.reset_at == latest.reset_at)
    {
        Some(known) => known.remaining = known.remaining.min(latest.remaining),
        None => limits.push(latest),
    }
}

/// GitHub's maximum page size for a search connection.
const PAGE_SIZE: u32 = 100;

const ROW_FIELDS: &str = "number title url isDraft updatedAt reviewDecision totalCommentsCount \
    additions deletions changedFiles headRefOid baseRefName headRefName isCrossRepository viewerDidAuthor mergeable mergeStateStatus \
    viewerLatestReview { state commit { oid } } \
    latestOpinionatedReviews(first: 20) { nodes { id author { __typename login ... on User { id } ... on Bot { id } ... on Mannequin { id } ... on EnterpriseUserAccount { id } } state viewerDidAuthor commit { oid } } } \
    viewerLatestReviewRequest { requestedReviewer { __typename } } author { login } repository { nameWithOwner defaultBranchRef { name } }";

const ROLLUP_COUNTS: &str = "totalCount \
    checkRunCountsByState { state count } \
    statusContextCountsByState { state count }";

pub fn search_query(group_query: &str, updated_since: Option<NaiveDate>) -> String {
    let mut query = format!("is:pr is:open archived:false {group_query}");
    if let Some(date) = updated_since {
        query.push_str(&format!(" updated:>={date}"));
    }
    // A group past one page keeps its newest PRs; a group's own sort wins.
    if !group_query.contains("sort:") {
        query.push_str(" sort:updated-desc");
    }
    query
}

/// One group's search. Each group is its own request, so the groups load in parallel and
/// a fast group shows before a slow one.
pub fn group_document() -> String {
    format!(
        "query($q: String!) {{ search(query: $q, type: ISSUE, first: {PAGE_SIZE}) {{ issueCount nodes {{ \
         ... on PullRequest {{ {ROW_FIELDS} \
         commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ state contexts(first: 0) {{ {ROLLUP_COUNTS} }} }} }} }} }} }} }} }} }}"
    )
}

const PR_VARIABLES: &str = "$owner: String!, $name: String!, $number: Int!";

/// The header, description and sidebar: what the Overview shows first.
pub fn detail_document() -> String {
    format!(
        "query($owner: String!, $name: String!, $number: Int!, $labelsCursor: String,          $assigneesCursor: String, $requestsCursor: String, $reviewsCursor: String) {{ \
         repository(owner: $owner, name: $name) {{ pullRequest(number: $number) {{ \
         {ROW_FIELDS} id baseRefOid body createdAt \
         commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ state contexts(first: 0) {{ {ROLLUP_COUNTS} }} }} }} }} }} \
         commitCount: commits {{ totalCount }} \
         labels(first: 100, after: $labelsCursor) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ name color }} }} \
         assignees(first: 100, after: $assigneesCursor) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ login }} }} \
         reviewRequests(first: 100, after: $requestsCursor) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ asCodeOwner requestedReviewer {{ __typename \
           ... on User {{ id login }} ... on Bot {{ id login }} ... on Mannequin {{ id login }} ... on Team {{ id name }} }} }} }} \
         latestReviews(first: 100, after: $reviewsCursor) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ id author {{ __typename login \
           ... on User {{ id }} ... on Bot {{ id }} ... on Mannequin {{ id }} ... on EnterpriseUserAccount {{ id }} }} \
           state onBehalfOf(first: 5) {{ nodes {{ name }} }} }} }} \
         milestone {{ title }} state mergedAt closedAt mergedBy {{ login }} \
         closingIssuesReferences(first: 10) {{ nodes {{ number title url }} }} \
         viewerCanMergeAsAdmin viewerCanEnableAutoMerge viewerCanDisableAutoMerge viewerCanUpdate \
         autoMergeRequest {{ mergeMethod enabledBy {{ login }} }} \
         baseRepository {{ viewerPermission mergeCommitAllowed squashMergeAllowed \
           rebaseMergeAllowed viewerDefaultMergeMethod }} \
         }} }} }}"
    )
}

/// Checks, commits and the conversation, fetched at the same time as the detail.
pub fn activity_document() -> String {
    format!(
        "query({PR_VARIABLES}, $threadsCursor: String, $commitsCursor: String, $checksCursor: String) {{ \
         repository(owner: $owner, name: $name) {{ pullRequest(number: $number) {{ \
         baseRefOid headRefOid \
         commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ state contexts(first: 100, after: $checksCursor) {{ totalCount pageInfo {{ hasNextPage endCursor }} {ROLLUP_COUNTS} \
           nodes {{ __typename \
             ... on CheckRun {{ name conclusion status detailsUrl startedAt completedAt \
               checkSuite {{ workflowRun {{ workflow {{ name }} }} }} }} \
             ... on StatusContext {{ context state targetUrl createdAt }} }} }} }} }} }} }} \
         commitList: commits(first: 100, after: $commitsCursor) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ commit {{ \
           oid message authoredDate committedDate url author {{ name user {{ login }} }} \
           statusCheckRollup {{ state }} }} }} }} \
         timelineItems(last: {TIMELINE_LIMIT}, itemTypes: [ISSUE_COMMENT, PULL_REQUEST_REVIEW]) {{ nodes {{ __typename \
           ... on IssueComment {{ author {{ __typename login }} createdAt body viewerDidAuthor }} \
           ... on PullRequestReview {{ id viewerDidAuthor author {{ __typename login }} state submittedAt createdAt body }} }} }} \
         events: timelineItems(last: {TIMELINE_LIMIT}, itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT, BASE_REF_CHANGED_EVENT, BASE_REF_FORCE_PUSHED_EVENT, REVIEW_REQUESTED_EVENT]) {{ nodes {{ __typename \
           ... on HeadRefForcePushedEvent {{ createdAt }} ... on BaseRefChangedEvent {{ createdAt }} \
           ... on BaseRefForcePushedEvent {{ createdAt }} ... on ReviewRequestedEvent {{ createdAt }} }} }} \
         reviewThreads(first: 100, after: $threadsCursor) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ id isResolved path line originalLine startLine originalStartLine \
           diffSide comments(first: 100) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ id pullRequestReview {{ id state }} viewerDidAuthor author {{ __typename login }} createdAt body }} }} }} }} \
         pendingReviews: reviews(first: 1, states: PENDING) {{ nodes {{ {PENDING_REVIEW_FIELDS} }} }} \
         }} }} }}"
    )
}

pub fn fetch_group(group: &GroupConfig, updated_since: Option<NaiveDate>) -> Result<Group> {
    let args = [
        "-f".to_string(),
        format!("query={}", group_document()),
        "-f".to_string(),
        format!("q={}", search_query(&group.query, updated_since)),
    ];
    let data = run_graphql(&args)?;
    let search = data.get("search").context("response has no search field")?;
    model::parse_group(search, group)
}

fn fetch_pull_request(document: &str, repo: &str, number: u64) -> Result<Value> {
    let (owner, name) = split_repo(repo)?;
    let args = [
        "-f".to_string(),
        format!("query={document}"),
        "-f".to_string(),
        format!("owner={owner}"),
        "-f".to_string(),
        format!("name={name}"),
        "-F".to_string(),
        format!("number={number}"),
    ];
    let data = run_graphql(&args)?;
    data.pointer("/repository/pullRequest")
        .filter(|value| !value.is_null())
        .cloned()
        .with_context(|| format!("{repo}#{number} not found"))
}

fn fetch_pull_request_vars(
    document: &str,
    repo: &str,
    number: u64,
    cursor: Option<(&str, &str)>,
) -> Result<Value> {
    let (owner, name) = split_repo(repo)?;
    let mut args = graphql_args(
        document,
        &[("owner", owner), ("name", name)],
        &[("number", number)],
    );
    if let Some((variable, value)) = cursor {
        args.extend(["-f".to_string(), format!("{variable}={value}")]);
    }
    let data = run_graphql(&args)?;
    data.pointer("/repository/pullRequest")
        .filter(|value| !value.is_null())
        .cloned()
        .with_context(|| format!("{repo}#{number} not found"))
}

fn connection_nodes_pointer(connection: &[&str]) -> String {
    let mut path = String::from("/");
    path.push_str(&connection.join("/"));
    path.push_str("/nodes");
    path
}

fn next_cursor_at(value: &Value, page_info: &str) -> Result<Option<String>> {
    let has_next = value
        .pointer(&format!("{page_info}/hasNextPage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_next {
        return Ok(None);
    }
    value
        .pointer(&format!("{page_info}/endCursor"))
        .and_then(Value::as_str)
        .map(|cursor| Some(cursor.to_string()))
        .context("GitHub returned no cursor for the next page")
}

fn connection_has_next(pull_request: &Value, connection: &[&str]) -> Result<Option<String>> {
    let mut base = String::from("/");
    base.push_str(&connection.join("/"));
    next_cursor_at(pull_request, &format!("{base}/pageInfo"))
}

fn extend_connection_pages(
    document: &str,
    repo: &str,
    number: u64,
    mut pull_request: Value,
    connection: &[&str],
    cursor_var: &str,
) -> Result<Value> {
    let mut cursor = connection_has_next(&pull_request, connection)?;
    let mut seen = HashSet::new();
    while let Some(after) = cursor {
        if !seen.insert(after.clone()) {
            bail!("GitHub repeated the cursor for {connection:?}");
        }
        let page = fetch_pull_request_vars(document, repo, number, Some((cursor_var, &after)))?;
        let nodes = page
            .pointer(&connection_nodes_pointer(connection))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(target) = pull_request.pointer_mut(&connection_nodes_pointer(connection))
            && let Some(array) = target.as_array_mut()
        {
            array.extend(nodes);
        }
        cursor = connection_has_next(&page, connection)?;
    }
    let mut base = String::from("/");
    base.push_str(&connection.join("/"));
    if let Some(page_info) = pull_request
        .pointer_mut(&format!("{base}/pageInfo"))
        .and_then(Value::as_object_mut)
    {
        page_info.insert("hasNextPage".to_string(), Value::Bool(false));
        page_info.insert("endCursor".to_string(), Value::Null);
    }
    Ok(pull_request)
}

pub fn fetch_detail(repo: &str, number: u64) -> Result<PrDetail> {
    let document = detail_document();
    let mut pull_request = fetch_pull_request(&document, repo, number)?;
    for (connection, cursor_var) in [
        (&["labels"][..], "labelsCursor"),
        (&["assignees"][..], "assigneesCursor"),
        (&["reviewRequests"][..], "requestsCursor"),
        (&["latestReviews"][..], "reviewsCursor"),
    ] {
        pull_request = extend_connection_pages(
            &document,
            repo,
            number,
            pull_request,
            connection,
            cursor_var,
        )?;
    }
    model::parse_detail(&pull_request)
}

const THREAD_COMMENTS_DOCUMENT: &str = "query($thread: ID!, $cursor: String) { \
    node(id: $thread) { ... on PullRequestReviewThread { \
    comments(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } \
    nodes { id pullRequestReview { id state } viewerDidAuthor author { __typename login } \
    createdAt body } } } } }";

fn extend_thread_comments(repo: &str, number: u64, mut pull_request: Value) -> Result<Value> {
    let thread_count = pull_request
        .pointer("/reviewThreads/nodes")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    for index in 0..thread_count {
        let node = pull_request
            .pointer(&format!("/reviewThreads/nodes/{index}"))
            .cloned()
            .unwrap_or(Value::Null);
        let thread_id = node
            .get("id")
            .and_then(Value::as_str)
            .context("GitHub returned a review thread without an id")?
            .to_string();
        let mut cursor = next_cursor_at(&node, "/comments/pageInfo")?;
        let mut seen = HashSet::new();
        while let Some(after) = cursor {
            if !seen.insert(after.clone()) {
                bail!("GitHub repeated the cursor for comments of thread {thread_id}");
            }
            let args = graphql_args(
                THREAD_COMMENTS_DOCUMENT,
                &[("thread", &thread_id), ("cursor", &after)],
                &[],
            );
            let data = run_graphql(&args)?;
            let comments = data
                .pointer("/node/comments")
                .context("GitHub returned no comments for a review thread")?;
            let nodes = comments
                .get("nodes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(target) = pull_request
                .pointer_mut(&format!("/reviewThreads/nodes/{index}/comments/nodes"))
                .and_then(Value::as_array_mut)
            {
                target.extend(nodes);
            }
            cursor = next_cursor_at(comments, "/pageInfo")?;
        }
        if let Some(page_info) = pull_request
            .pointer_mut(&format!("/reviewThreads/nodes/{index}/comments/pageInfo"))
            .and_then(Value::as_object_mut)
        {
            page_info.insert("hasNextPage".to_string(), Value::Bool(false));
            page_info.insert("endCursor".to_string(), Value::Null);
        }
    }
    let _ = (repo, number);
    Ok(pull_request)
}

pub fn fetch_activity(repo: &str, number: u64) -> Result<PrActivity> {
    let document = activity_document();
    let pull_request = fetch_pull_request_vars(&document, repo, number, None)?;
    let pull_request = extend_connection_pages(
        &document,
        repo,
        number,
        pull_request,
        &["reviewThreads"],
        "threadsCursor",
    )?;
    let mut pull_request = extend_thread_comments(repo, number, pull_request)?;
    if let Some(review) = pull_request.pointer_mut("/pendingReviews/nodes/0") {
        extend_pending_comments(review, &mut run_graphql)?;
    }
    let pull_request = extend_connection_pages(
        &document,
        repo,
        number,
        pull_request,
        &["commitList"],
        "commitsCursor",
    )?;
    let pull_request = extend_connection_pages(
        &document,
        repo,
        number,
        pull_request,
        &[
            "commits",
            "nodes",
            "0",
            "commit",
            "statusCheckRollup",
            "contexts",
        ],
        "checksCursor",
    )?;
    model::parse_activity(&pull_request)
}

/// The diff hunk under each review thread. A hunk runs from its header down to the
/// commented line, so on a big pull request the hunks can outweigh the whole
/// conversation; they come in a call of their own, after the comments show.
fn hunks_document() -> String {
    format!(
        "query({PR_VARIABLES}, $cursor: String) {{ repository(owner: $owner, name: $name) {{ pullRequest(number: $number) {{ \
         baseRefOid headRefOid \
         reviewThreads(first: 100, after: $cursor) {{ pageInfo {{ hasNextPage endCursor }}          nodes {{ id comments(first: 1) {{ nodes {{ diffHunk }} }} }} }} }} }} }}"
    )
}

pub fn fetch_hunks(repo: &str, number: u64) -> Result<model::PrHunks> {
    let document = hunks_document();
    let pull_request = fetch_pull_request_vars(&document, repo, number, None)?;
    let pull_request = extend_connection_pages(
        &document,
        repo,
        number,
        pull_request,
        &["reviewThreads"],
        "cursor",
    )?;
    model::parse_hunks(&pull_request)
}

const FILES_DOCUMENT: &str = "query($owner: String!, $name: String!, $number: Int!, $cursor: String) { \
    repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
    baseRefOid headRefOid \
    files(first: 100, after: $cursor) { totalCount pageInfo { hasNextPage endCursor } \
    nodes { path additions deletions changeType viewerViewedState } } } } }";

/// Follows the cursor until GitHub reports no next page. Every page must describe the
/// expected commits: a push during pagination fails the fetch instead of mixing files.
pub fn fetch_files(
    repo: &str,
    number: u64,
    expected: &model::Revision,
    progress: impl FnMut(usize, usize),
) -> Result<Vec<ChangedFile>> {
    fetch_files_pages(repo, number, expected, progress, run_graphql)
}

fn fetch_files_pages(
    repo: &str,
    number: u64,
    expected: &model::Revision,
    mut progress: impl FnMut(usize, usize),
    mut call: impl FnMut(&[String]) -> Result<Value>,
) -> Result<Vec<ChangedFile>> {
    let (owner, name) = split_repo(repo)?;
    let mut files = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            "-f".to_string(),
            format!("query={FILES_DOCUMENT}"),
            "-f".to_string(),
            format!("owner={owner}"),
            "-f".to_string(),
            format!("name={name}"),
            "-F".to_string(),
            format!("number={number}"),
        ];
        if let Some(after) = &cursor {
            args.extend(["-f".to_string(), format!("cursor={after}")]);
        }
        let data = call(&args)?;
        let pull_request = data
            .pointer("/repository/pullRequest")
            .with_context(|| format!("{repo}#{number} has no files field"))?;
        let revision = model::Revision {
            base_oid: pull_request
                .get("baseRefOid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            head_oid: pull_request
                .get("headRefOid")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        if &revision != expected {
            bail!(
                "{}#{} changed while its files loaded; press r to reload",
                repo,
                number
            );
        }
        let raw = pull_request
            .get("files")
            .with_context(|| format!("{repo}#{number} has no files field"))?;
        let page = model::parse_files_page(raw)?;
        files.extend(page.files);
        progress(files.len(), page.total);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(files),
        }
    }
}

const OPEN_LINKS_DOCUMENT: &str = "query($owner: String!, $name: String!, $cursor: String) { \
    repository(owner: $owner, name: $name) { \
    pullRequests(states: OPEN, first: 100, after: $cursor, orderBy: {field: UPDATED_AT, direction: DESC}) { pageInfo { hasNextPage endCursor } \
    nodes { number title baseRefName headRefName isCrossRepository isDraft reviewDecision } } } }";

/// A repo with more open PRs than this many pages links only the newest ones.
const OPEN_LINKS_PAGES: usize = 10;

/// Every open PR of a repo, with only the branch names that link a stack. One request
/// per 100 PRs, however deep the stacks are.
pub fn fetch_open_links(repo: &str) -> Result<stack::OpenLinks> {
    let (owner, name) = split_repo(repo)?;
    let mut links = Vec::new();
    let mut cursor: Option<String> = None;
    let mut complete = false;
    for _ in 0..OPEN_LINKS_PAGES {
        let mut args = graphql_args(
            OPEN_LINKS_DOCUMENT,
            &[("owner", owner), ("name", name)],
            &[],
        );
        if let Some(after) = &cursor {
            args.extend(["-f".to_string(), format!("cursor={after}")]);
        }
        let data = run_graphql(&args)?;
        let raw = data
            .pointer("/repository/pullRequests")
            .with_context(|| format!("{repo} has no pullRequests field"))?;
        let (page, next) = stack::parse_links_page(raw)?;
        links.extend(page);
        match next {
            Some(next) => cursor = Some(next),
            None => {
                complete = true;
                break;
            }
        }
    }
    Ok(stack::OpenLinks { links, complete })
}

/// Sets the viewer's Viewed checkbox, the same one the web shows, for each path: one
/// request with one mutation per file.
pub fn set_viewed(pull_request_id: &str, paths: &[String], viewed: bool) -> Result<()> {
    let mut args = vec![
        "-f".to_string(),
        format!("query={}", viewed_document(paths.len(), viewed)),
        "-f".to_string(),
        format!("id={pull_request_id}"),
    ];
    for (index, path) in paths.iter().enumerate() {
        args.extend(["-f".to_string(), format!("p{index}={path}")]);
    }
    run_graphql(&args)?;
    Ok(())
}

fn viewed_document(count: usize, viewed: bool) -> String {
    let mutation = if viewed {
        "markFileAsViewed"
    } else {
        "unmarkFileAsViewed"
    };
    let variables: String = (0..count)
        .map(|index| format!(", $p{index}: String!"))
        .collect();
    let fields: String = (0..count)
        .map(|index| {
            format!(
                " f{index}: {mutation}(input: {{ pullRequestId: $id, path: $p{index} }}) {{ clientMutationId }}"
            )
        })
        .collect();
    format!("mutation($id: ID!{variables}) {{{fields} }}")
}

/// A line comment to add to your pending review.
pub struct NewComment<'a> {
    pub path: &'a str,
    pub side: Side,
    pub line: u64,
    pub start_line: Option<u64>,
    pub body: &'a str,
}

/// A label of the repo, with the node id the label mutations take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLabel {
    pub id: String,
    pub name: String,
    pub color: String,
}

/// `-f` sends a string variable and `-F` a typed one, such as a number.
fn graphql_args(document: &str, strings: &[(&str, &str)], numbers: &[(&str, u64)]) -> Vec<String> {
    let mut args = vec!["-f".to_string(), format!("query={document}")];
    for (name, value) in strings {
        args.extend(["-f".to_string(), format!("{name}={value}")]);
    }
    for (name, value) in numbers {
        args.extend(["-F".to_string(), format!("{name}={value}")]);
    }
    args
}

/// The PR a review goes on, and the head commit the diff showed. A review revu creates
/// is pinned to that commit, so it covers what you saw, not commits pushed since.
pub struct Review<'a> {
    pub pull_request_id: &'a str,
    pub head_oid: &'a str,
}

/// A review submission's PR, head, and the pending review the user confirmed.
pub struct Submission<'a> {
    pub pull_request_id: &'a str,
    pub head_oid: &'a str,
    pub pending: Option<&'a PendingReviewSnapshot>,
}

/// Creates your pending review: a review with no verdict, which GitHub keeps hidden
/// from others until you submit it. GitHub allows one per person per PR.
fn start_pending_review(review: &Review) -> Result<String> {
    let document = "mutation($pr: ID!, $commit: GitObjectID!) { addPullRequestReview(input: { \
                    pullRequestId: $pr, commitOID: $commit }) { pullRequestReview { id } } }";
    let strings = [("pr", review.pull_request_id), ("commit", review.head_oid)];
    let response = run_graphql(&graphql_args(document, &strings, &[]))?;
    let id = response.pointer("/addPullRequestReview/pullRequestReview/id");
    id.and_then(Value::as_str)
        .map(str::to_string)
        .context("GitHub did not create the pending review")
}

/// What revu compares before it submits or discards a pending review.
const PENDING_REVIEW_FIELDS: &str = "id state commit { oid } body \
    comments(first: 100) { totalCount pageInfo { hasNextPage endCursor } nodes { id body } }";

const PENDING_COMMENTS_DOCUMENT: &str = "query($review: ID!, $cursor: String!) { \
    node(id: $review) { ... on PullRequestReview { \
    comments(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } \
    nodes { id body } } } } }";

/// Your pending review on the PR as GitHub has it now, with the first page of comments.
fn query_pending_review(
    pull_request_id: &str,
    run: &mut impl FnMut(&[String]) -> Result<Value>,
) -> Result<Option<Value>> {
    let document = format!(
        "query($pr: ID!) {{ node(id: $pr) {{ ... on PullRequest {{ \
         reviews(first: 1, states: PENDING) {{ nodes {{ {PENDING_REVIEW_FIELDS} }} }} }} }} }}"
    );
    let response = run(&graphql_args(&document, &[("pr", pull_request_id)], &[]))?;
    let review = response.pointer("/node/reviews/nodes/0");
    Ok(review.filter(|review| !review.is_null()).cloned())
}

/// Your pending review on the PR, asked fresh with its commit, body and every comment.
fn fetch_pending_review(
    pull_request_id: &str,
    run: &mut impl FnMut(&[String]) -> Result<Value>,
) -> Result<Option<PendingReviewSnapshot>> {
    let Some(mut review) = query_pending_review(pull_request_id, run)? else {
        return Ok(None);
    };
    extend_pending_comments(&mut review, run)?;
    model::parse_pending_review(&review).map(Some)
}

/// The specific pending review, with its commit, body and every comment.
fn fetch_pending_review_by_id(
    review_id: &str,
    run: &mut impl FnMut(&[String]) -> Result<Value>,
) -> Result<Option<PendingReviewSnapshot>> {
    let document = format!(
        "query($review: ID!) {{ node(id: $review) {{ ... on PullRequestReview {{ \
         {PENDING_REVIEW_FIELDS} }} }} }}"
    );
    let mut response = run(&graphql_args(&document, &[("review", review_id)], &[]))?;
    let Some(review) = response
        .pointer_mut("/node")
        .filter(|review| review.get("state").and_then(Value::as_str) == Some("PENDING"))
    else {
        return Ok(None);
    };
    extend_pending_comments(review, run)?;
    model::parse_pending_review(review).map(Some)
}

/// Adds the comments after the first page to a pending review node.
fn extend_pending_comments(
    review: &mut Value,
    run: &mut impl FnMut(&[String]) -> Result<Value>,
) -> Result<()> {
    let id = review
        .get("id")
        .and_then(Value::as_str)
        .context("GitHub returned a pending review without an id")?
        .to_string();
    let mut cursor = next_cursor_at(review, "/comments/pageInfo")?;
    let mut seen = HashSet::new();
    while let Some(after) = cursor {
        if !seen.insert(after.clone()) {
            bail!("GitHub repeated the cursor for the comments of your pending review");
        }
        let strings = [("review", id.as_str()), ("cursor", after.as_str())];
        let data = run(&graphql_args(PENDING_COMMENTS_DOCUMENT, &strings, &[]))?;
        let comments = data
            .pointer("/node/comments")
            .context("your pending review went away while its comments loaded")?;
        let nodes = comments.get("nodes").and_then(Value::as_array).cloned();
        if let Some(target) = review
            .pointer_mut("/comments/nodes")
            .and_then(Value::as_array_mut)
        {
            target.extend(nodes.unwrap_or_default());
        }
        cursor = next_cursor_at(comments, "/pageInfo")?;
    }
    Ok(())
}

/// Why the pending review on GitHub is not the one the user confirmed, if it is not. A
/// partial answer cannot show that nothing changed, so it counts as a change.
fn check_confirmed(
    expected: &PendingReviewSnapshot,
    found: &PendingReviewSnapshot,
) -> std::result::Result<(), &'static str> {
    if expected.id != found.id {
        return Err("your pending review was replaced on GitHub");
    }
    if !expected.has_same_content(found) {
        return Err("your pending review changed on GitHub");
    }
    if !expected.is_complete() || !found.is_complete() {
        return Err("GitHub did not return every comment of your pending review");
    }
    Ok(())
}

/// Your pending review's id, asked fresh for line comments and replies that join it.
fn find_pending_review(pull_request_id: &str) -> Result<Option<String>> {
    let review = query_pending_review(pull_request_id, &mut run_graphql)?;
    review
        .map(|review| {
            let id = review.get("id").and_then(Value::as_str);
            id.map(str::to_string)
                .context("GitHub returned a pending review without an id")
        })
        .transpose()
}

/// Adds a line comment to your pending review, creating the review first when there is
/// none. Returns the pending review's id. The review is looked up fresh: GitHub deletes a
/// pending review once its last comment goes, and you may submit or discard it on the
/// web, so the id the app loaded can name a review that no longer exists.
pub fn add_line_comment(target: &Review, comment: &NewComment) -> Result<String> {
    let review = match find_pending_review(target.pull_request_id)? {
        Some(review) => review,
        None => start_pending_review(target)?,
    };
    let document = "mutation($review: ID!, $path: String!, $body: String!, $side: DiffSide!, \
                    $line: Int!, $startLine: Int) { addPullRequestReviewThread(input: { \
                    pullRequestReviewId: $review, path: $path, body: $body, side: $side, \
                    line: $line, startLine: $startLine, startSide: $side }) { thread { id } } }";
    let strings = [
        ("review", review.as_str()),
        ("path", comment.path),
        ("body", comment.body),
        ("side", comment.side.graphql()),
    ];
    let mut numbers = vec![("line", comment.line)];
    numbers.extend(comment.start_line.map(|start| ("startLine", start)));
    let response = run_graphql(&graphql_args(document, &strings, &numbers))?;
    // A line outside the diff gets a null thread and no error at all.
    if response
        .pointer("/addPullRequestReviewThread/thread")
        .is_none_or(Value::is_null)
    {
        bail!(
            "GitHub did not take the comment on {} line {}: only lines in the diff take comments",
            comment.path,
            comment.line
        );
    }
    Ok(review)
}

#[derive(Debug)]
enum SubmitPlan {
    Existing(String),
    New,
}

/// Decides how a submission proceeds, or why it must not proceed. A pending review the
/// user did not see, or one that changed since it was loaded, is never submitted in
/// place of the confirmed one.
fn plan_submission(
    expected: Option<&PendingReviewSnapshot>,
    found: Option<&PendingReviewSnapshot>,
    head_oid: &str,
) -> std::result::Result<SubmitPlan, String> {
    match (expected, found) {
        (None, None) => Ok(SubmitPlan::New),
        (None, Some(_)) => Err(
            "a pending review appeared on GitHub while you were writing; press r to load it before submitting"
                .to_string(),
        ),
        (Some(_), None) => Err(
            "your pending review was submitted or discarded elsewhere; press r and try again"
                .to_string(),
        ),
        (Some(expected), Some(found)) => {
            check_confirmed(expected, found)
                .map_err(|reason| format!("{reason}; press r and try again"))?;
            if let Some(commit) = found.commit_oid.as_deref()
                && commit != head_oid
            {
                return Err(
                    "your pending review belongs to an older commit; discard it with X or submit it on GitHub"
                        .to_string(),
                );
            }
            Ok(SubmitPlan::Existing(found.id.clone()))
        }
    }
}

/// Submits the pending review the user confirmed, or sends a new review in one step
/// when they confirmed one with no pending review.
pub fn submit_review(target: &Submission, verdict: Verdict, body: &str) -> Result<()> {
    let found = fetch_pending_review(target.pull_request_id, &mut run_graphql)?;
    let plan = plan_submission(target.pending, found.as_ref(), target.head_oid)
        .map_err(anyhow::Error::msg)?;
    let (path, args) = match plan {
        SubmitPlan::Existing(review) => (
            "/submitPullRequestReview/pullRequestReview/id",
            graphql_args(
                "mutation($review: ID!, $event: PullRequestReviewEvent!, $body: String) { \
                 submitPullRequestReview(input: { pullRequestReviewId: $review, event: $event, \
                 body: $body }) { pullRequestReview { id } } }",
                &[
                    ("review", review.as_str()),
                    ("event", verdict.graphql()),
                    ("body", body),
                ],
                &[],
            ),
        ),
        SubmitPlan::New => (
            "/addPullRequestReview/pullRequestReview/id",
            graphql_args(
                "mutation($pr: ID!, $commit: GitObjectID!, $event: PullRequestReviewEvent!, \
                 $body: String) { addPullRequestReview(input: { pullRequestId: $pr, \
                 commitOID: $commit, event: $event, body: $body }) { pullRequestReview { id } } }",
                &[
                    ("pr", target.pull_request_id),
                    ("commit", target.head_oid),
                    ("event", verdict.graphql()),
                    ("body", body),
                ],
                &[],
            ),
        ),
    };
    let response = run_graphql(&args)?;
    if response.pointer(path).is_none_or(Value::is_null) {
        bail!("GitHub did not accept the review; press r to check its state");
    }
    Ok(())
}

/// Replies to a review thread. With a pending review, the reply joins that exact review
/// only when it matches the pending review the user confirmed; otherwise the reply is
/// posted at once and GitHub's returned comment state must confirm the outcome.
fn plan_reply(
    expected: Option<&str>,
    found: Option<&str>,
) -> std::result::Result<Option<String>, &'static str> {
    match (expected, found) {
        (Some(expected), Some(found)) if expected == found => Ok(Some(found.to_string())),
        (Some(_), _) => Err(
            "your pending review changed on GitHub: the reply was not posted; press r and try again",
        ),
        (None, Some(_)) => Err(
            "a pending review now exists on GitHub, so this reply would join it instead of posting at once; press r to load it before replying",
        ),
        (None, None) => Ok(None),
    }
}

fn check_reply_outcome(pending: Option<&str>, comment: &Value) -> Result<()> {
    let state = comment
        .get("state")
        .and_then(Value::as_str)
        .context("GitHub did not say whether the reply is pending or posted; press r to check")?;
    match pending {
        Some(expected) => {
            let review_id = comment
                .pointer("/pullRequestReview/id")
                .and_then(Value::as_str);
            let review_state = comment
                .pointer("/pullRequestReview/state")
                .and_then(Value::as_str);
            if state != "PENDING" || review_state != Some("PENDING") || review_id != Some(expected)
            {
                bail!(
                    "GitHub did not keep the reply in your pending review; press r to check where it went"
                );
            }
        }
        None if state != "SUBMITTED" => {
            bail!("GitHub did not post the reply at once; press r to check where it went");
        }
        None => {}
    }
    Ok(())
}

pub fn reply_to_thread(
    pull_request_id: &str,
    thread: &str,
    body: &str,
    expected_pending: Option<&str>,
) -> Result<()> {
    let found = find_pending_review(pull_request_id)?;
    let pending = plan_reply(expected_pending, found.as_deref()).map_err(anyhow::Error::msg)?;
    let (document, strings) = match pending.as_deref() {
        Some(review) => (
            "mutation($thread: ID!, $body: String!, $review: ID!) { \
             addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $thread, \
             pullRequestReviewId: $review, body: $body }) { comment { id state \
             pullRequestReview { id state } } } }",
            vec![("thread", thread), ("body", body), ("review", review)],
        ),
        None => (
            "mutation($thread: ID!, $body: String!) { addPullRequestReviewThreadReply(\
             input: { pullRequestReviewThreadId: $thread, body: $body }) { comment { id state \
             pullRequestReview { id state } } } }",
            vec![("thread", thread), ("body", body)],
        ),
    };
    let response = run_graphql(&graphql_args(document, &strings, &[]))?;
    let comment = response
        .pointer("/addPullRequestReviewThreadReply/comment")
        .filter(|comment| !comment.is_null())
        .context("GitHub did not take the reply")?;
    check_reply_outcome(pending.as_deref(), comment)?;
    Ok(())
}

/// Resolves a review thread, or opens it again.
pub fn set_thread_resolved(thread: &str, resolved: bool) -> Result<()> {
    let mutation = if resolved {
        "resolveReviewThread"
    } else {
        "unresolveReviewThread"
    };
    let document = format!(
        "mutation($thread: ID!) {{ {mutation}(input: {{ threadId: $thread }}) {{ thread {{ isResolved }} }} }}"
    );
    let response = run_graphql(&graphql_args(&document, &[("thread", thread)], &[]))?;
    let now = response.pointer(&format!("/{mutation}/thread/isResolved"));
    if now.and_then(Value::as_bool) != Some(resolved) {
        bail!(
            "GitHub did not {} the thread",
            if resolved { "resolve" } else { "reopen" }
        );
    }
    Ok(())
}

/// Changes the text of a comment in your pending review.
pub fn edit_review_comment(comment: &str, body: &str) -> Result<()> {
    let document = "mutation($comment: ID!, $body: String!) { updatePullRequestReviewComment(\
                    input: { pullRequestReviewCommentId: $comment, body: $body }) { \
                    pullRequestReviewComment { id } } }";
    let response = run_graphql(&graphql_args(
        document,
        &[("comment", comment), ("body", body)],
        &[],
    ))
    .map_err(gone_comment)?;
    if response
        .pointer("/updatePullRequestReviewComment/pullRequestReviewComment")
        .is_none_or(Value::is_null)
    {
        bail!("GitHub did not take the edit");
    }
    Ok(())
}

/// Deletes one comment from your pending review. GitHub deletes the review with its last
/// comment.
pub fn delete_review_comment(comment: &str) -> Result<()> {
    let document = "mutation($comment: ID!) { deletePullRequestReviewComment(input: { \
                    id: $comment }) { clientMutationId } }";
    run_graphql(&graphql_args(document, &[("comment", comment)], &[])).map_err(gone_comment)?;
    Ok(())
}

/// GitHub's answer for an id it no longer has, as for a pending comment submitted or
/// deleted on the web since revu loaded it, in words saying so.
fn gone_comment(error: anyhow::Error) -> anyhow::Error {
    if format!("{error:#}").contains("Could not resolve to a node") {
        return anyhow::anyhow!(
            "this pending comment is no longer on GitHub: it was submitted or deleted elsewhere"
        );
    }
    error
}

/// Switches the PR to draft, or out of draft, ready for review. GitHub answers a switch
/// to the state the PR is already in with a null and no error, so the state is checked.
pub fn set_draft(pull_request_id: &str, draft: bool) -> Result<()> {
    let mutation = if draft {
        "convertPullRequestToDraft"
    } else {
        "markPullRequestReadyForReview"
    };
    let document = format!(
        "mutation($pr: ID!) {{ {mutation}(input: {{ pullRequestId: $pr }}) {{ \
         pullRequest {{ isDraft }} }} }}"
    );
    let response = run_graphql(&graphql_args(&document, &[("pr", pull_request_id)], &[]))?;
    let now = response.pointer(&format!("/{mutation}/pullRequest/isDraft"));
    if now.and_then(Value::as_bool) != Some(draft) {
        bail!(
            "GitHub did not {}; r fetches the PR to show its state",
            if draft {
                "convert the PR to a draft"
            } else {
                "mark the PR ready for review"
            }
        );
    }
    Ok(())
}

/// Deletes your pending review and every line comment in it. The review is looked up
/// fresh, as in `add_line_comment`.
const DISCARD_REVIEW_DOCUMENT: &str = "mutation($review: ID!) { deletePullRequestReview(input: { \
                    pullRequestReviewId: $review }) { pullRequestReview { id } } }";

/// Deletes the exact pending review the user confirmed. The id is never resolved again,
/// so a different pending review created since cannot be deleted in its place.
pub fn discard_review(review_id: &str, expected: Option<&PendingReviewSnapshot>) -> Result<()> {
    let expected = expected.context("press r to load your pending review before discarding it")?;
    let found = fetch_pending_review_by_id(review_id, &mut run_graphql)?;
    let Some(found) = found else {
        bail!("your pending review was submitted or discarded elsewhere; press r to load the PR");
    };
    if let Err(reason) = check_confirmed(expected, &found) {
        bail!("{reason}; press r and try again before discarding it");
    }
    let response = run_graphql(&graphql_args(
        DISCARD_REVIEW_DOCUMENT,
        &[("review", review_id)],
        &[],
    ))
    .map_err(gone_review)?;
    if response
        .pointer("/deletePullRequestReview/pullRequestReview")
        .is_none_or(Value::is_null)
    {
        bail!("GitHub did not delete the pending review; it may have changed or disappeared");
    }
    Ok(())
}

fn gone_review(error: anyhow::Error) -> anyhow::Error {
    if format!("{error:#}").contains("Could not resolve to a node") {
        return anyhow::anyhow!(
            "this pending review is no longer on GitHub: it was submitted, deleted or replaced"
        );
    }
    error
}

/// Reviewer node ids, grouped by the input field each kind takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewerIds {
    pub users: Vec<String>,
    pub bots: Vec<String>,
    pub teams: Vec<String>,
}

impl ReviewerIds {
    pub fn push(&mut self, kind: ReviewerKind, id: &str) {
        let list = match kind {
            ReviewerKind::Bot => &mut self.bots,
            ReviewerKind::Team => &mut self.teams,
            ReviewerKind::User | ReviewerKind::Mannequin | ReviewerKind::Other => &mut self.users,
        };
        list.push(id.to_string());
    }
}

const DISMISS_REVIEW_DOCUMENT: &str = "mutation($review: ID!, $message: String!) { \
    dismissPullRequestReview(input: { pullRequestReviewId: $review, message: $message }) \
    { clientMutationId } }";

/// Applies the reviewer checklist in one GraphQL request. `requested` replaces the
/// pending request set; `rerequested` asks reviewers who already reviewed to review again.
pub fn update_reviewers(
    pull_request_id: &str,
    requested: Option<&ReviewerIds>,
    rerequested: Option<&ReviewerIds>,
) -> Result<()> {
    let Some(document) = reviewers_document(requested.is_some(), rerequested.is_some()) else {
        return Ok(());
    };
    let mut args = graphql_args(&document, &[("pr", pull_request_id)], &[]);
    if let Some(ids) = requested {
        append_reviewer_ids(&mut args, ["userIds", "botIds", "teamIds"], ids);
    }
    if let Some(ids) = rerequested {
        append_reviewer_ids(
            &mut args,
            ["rerequestUserIds", "rerequestBotIds", "rerequestTeamIds"],
            ids,
        );
    }
    run_graphql(&args)?;
    Ok(())
}

/// The reviewer mutations for one request: a pending set replacement, a re-request, or
/// both. GraphQL refuses a declared variable that goes unused, so each field declares
/// its own variables.
fn reviewers_document(requested: bool, rerequested: bool) -> Option<String> {
    if !requested && !rerequested {
        return None;
    }
    let mut variables = String::from("$pr: ID!");
    let mut fields = String::new();
    if requested {
        variables.push_str(", $userIds: [ID!], $botIds: [ID!], $teamIds: [ID!]");
        fields.push_str(
            " requestReviews(input: { pullRequestId: $pr, userIds: $userIds, botIds: $botIds, \
             teamIds: $teamIds, union: false }) { clientMutationId }",
        );
    }
    if rerequested {
        variables.push_str(
            ", $rerequestUserIds: [ID!], $rerequestBotIds: [ID!], $rerequestTeamIds: [ID!]",
        );
        fields.push_str(
            " rerequestReviews(input: { pullRequestId: $pr, userIds: $rerequestUserIds, \
             botIds: $rerequestBotIds, teamIds: $rerequestTeamIds }) { clientMutationId }",
        );
    }
    Some(format!("mutation({variables}) {{{fields} }}"))
}

/// Dismisses a submitted review with a message.
pub fn dismiss_review(pull_request_review_id: &str, message: &str) -> Result<()> {
    run_graphql(&graphql_args(
        DISMISS_REVIEW_DOCUMENT,
        &[("review", pull_request_review_id), ("message", message)],
        &[],
    ))?;
    Ok(())
}

fn append_reviewer_ids(args: &mut Vec<String>, variables: [&str; 3], ids: &ReviewerIds) {
    let groups = [
        (variables[0], &ids.users),
        (variables[1], &ids.bots),
        (variables[2], &ids.teams),
    ];
    for (variable, values) in groups {
        for id in values {
            args.extend(["-f".to_string(), format!("{variable}[]={id}")]);
        }
    }
}

/// Merges the PR, or turns auto-merge on or off. `head_oid` is the head you saw: GitHub
/// refuses the merge when someone pushed after it, so revu never merges unseen commits.
pub fn merge(pull_request_id: &str, head_oid: &str, request: MergeRequest) -> Result<()> {
    let (mutation, method) = match request {
        MergeRequest::Now(method) => ("mergePullRequest", method),
        MergeRequest::Auto(method) => ("enablePullRequestAutoMerge", method),
        MergeRequest::DisableAuto => return disable_auto_merge(pull_request_id),
        MergeRequest::ChangeAuto(method) => {
            disable_auto_merge(pull_request_id)?;
            return merge(pull_request_id, head_oid, MergeRequest::Auto(method)).context(
                "auto-merge is off now: GitHub turned it off but did not turn it on again",
            );
        }
    };
    let document = format!(
        "mutation($pr: ID!, $head: GitObjectID!, $method: PullRequestMergeMethod!) {{ \
         {mutation}(input: {{ pullRequestId: $pr, expectedHeadOid: $head, \
         mergeMethod: $method }}) {{ clientMutationId }} }}"
    );
    let strings = [
        ("pr", pull_request_id),
        ("head", head_oid),
        ("method", method.graphql()),
    ];
    run_graphql(&graphql_args(&document, &strings, &[]))?;
    Ok(())
}

fn disable_auto_merge(pull_request_id: &str) -> Result<()> {
    let document = "mutation($pr: ID!) { disablePullRequestAutoMerge(input: { \
                    pullRequestId: $pr }) { clientMutationId } }";
    run_graphql(&graphql_args(document, &[("pr", pull_request_id)], &[]))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgMember {
    pub id: String,
    pub login: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgTeam {
    pub id: String,
    pub name: String,
}

/// The organization that owns a repo: members for mentions and reviewer requests, and
/// teams for reviewer requests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgDirectory {
    pub members: Vec<OrgMember>,
    pub teams: Vec<OrgTeam>,
}

impl OrgDirectory {
    pub fn logins(&self) -> Vec<String> {
        self.members
            .iter()
            .map(|member| member.login.clone())
            .collect()
    }
}

const ORG_MEMBERS_DOCUMENT: &str = "query($owner: String!, $name: String!, $cursor: String) { \
    repository(owner: $owner, name: $name) { owner { __typename \
    ... on Organization { membersWithRole(first: 100, after: $cursor) { \
    pageInfo { hasNextPage endCursor } nodes { id login } } } } } }";

const ORG_TEAMS_DOCUMENT: &str = "query($owner: String!, $name: String!, $cursor: String) { \
    repository(owner: $owner, name: $name) { owner { __typename \
    ... on Organization { teams(first: 100, after: $cursor) { \
    pageInfo { hasNextPage endCursor } nodes { id name } } } } } }";

/// The members and teams of the organization that owns `repo`. A repository owned by a
/// user has neither. Reads 100 per page.
pub fn org_directory(repo: &str) -> Result<OrgDirectory> {
    let Some(members) = org_members(repo)? else {
        return Ok(OrgDirectory::default());
    };
    let mut teams = org_teams(repo)?;
    teams.sort_by_key(|team| team.name.to_lowercase());
    Ok(OrgDirectory { members, teams })
}

fn org_members(repo: &str) -> Result<Option<Vec<OrgMember>>> {
    let (owner, name) = split_repo(repo)?;
    let mut members = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = graphql_args(
            ORG_MEMBERS_DOCUMENT,
            &[("owner", owner), ("name", name)],
            &[],
        );
        if let Some(after) = &cursor {
            args.extend(["-f".to_string(), format!("cursor={after}")]);
        }
        let data = run_graphql(&args)?;
        let repository_owner = data
            .pointer("/repository/owner")
            .context("GitHub returned no repository owner")?;
        let Some(connection) = repository_owner.get("membersWithRole") else {
            // The owner is a user, not an organization.
            return Ok(None);
        };
        let (page, next) = parse_org_members_page(connection)?;
        members.extend(page);
        match next {
            Some(after) => cursor = Some(after),
            None => break,
        }
    }
    members.sort_by_key(|member| member.login.to_lowercase());
    Ok(Some(members))
}

fn org_teams(repo: &str) -> Result<Vec<OrgTeam>> {
    let (owner, name) = split_repo(repo)?;
    let mut teams = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = graphql_args(ORG_TEAMS_DOCUMENT, &[("owner", owner), ("name", name)], &[]);
        if let Some(after) = &cursor {
            args.extend(["-f".to_string(), format!("cursor={after}")]);
        }
        let data = run_graphql(&args)?;
        let repository_owner = data
            .pointer("/repository/owner")
            .context("GitHub returned no repository owner")?;
        let Some(connection) = repository_owner.get("teams") else {
            return Ok(Vec::new());
        };
        let (page, next) = parse_org_teams_page(connection)?;
        teams.extend(page);
        match next {
            Some(after) => cursor = Some(after),
            None => break,
        }
    }
    Ok(teams)
}

fn page_cursor(connection: &Value, what: &str) -> Result<Option<String>> {
    let page_info = connection.get("pageInfo");
    let has_next = page_info
        .and_then(|info| info.get("hasNextPage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_next {
        return Ok(None);
    }
    let next = page_info
        .and_then(|info| info.get("endCursor"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| {
            format!("GitHub returned no cursor for the next page of organization {what}")
        })?;
    Ok(Some(next))
}

/// One page of an organization's members: the members with ids, and the next cursor.
fn parse_org_members_page(members: &Value) -> Result<(Vec<OrgMember>, Option<String>)> {
    let nodes = members
        .get("nodes")
        .and_then(Value::as_array)
        .context("GitHub returned no organization members")?;
    let page: Vec<OrgMember> = nodes
        .iter()
        .filter_map(|node| {
            let id = node.get("id")?.as_str()?.to_string();
            let login = node.get("login")?.as_str()?.to_string();
            Some(OrgMember { id, login })
        })
        .collect();
    Ok((page, page_cursor(members, "members")?))
}

/// One page of an organization's teams: the teams with ids, and the next cursor.
fn parse_org_teams_page(teams: &Value) -> Result<(Vec<OrgTeam>, Option<String>)> {
    let nodes = teams
        .get("nodes")
        .and_then(Value::as_array)
        .context("GitHub returned no organization teams")?;
    let page: Vec<OrgTeam> = nodes
        .iter()
        .filter_map(|node| {
            let id = node.get("id")?.as_str()?.to_string();
            let name = node.get("name")?.as_str()?.to_string();
            Some(OrgTeam { id, name })
        })
        .collect();
    Ok((page, page_cursor(teams, "teams")?))
}

/// Every label of the repo, by name, following every page.
pub fn repo_labels(repo: &str) -> Result<Vec<RepoLabel>> {
    let (owner, name) = repo.split_once('/').context("repo is not owner/name")?;
    let document = "query($owner: String!, $name: String!, $cursor: String) { \
                    repository(owner: $owner, name: $name) { \
                    labels(first: 100, after: $cursor, orderBy: { field: NAME, direction: ASC }) \
                    { pageInfo { hasNextPage endCursor } nodes { id name color } } } }";
    let mut labels = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let mut strings = vec![("owner", owner), ("name", name)];
        if let Some(after) = &cursor {
            strings.push(("cursor", after));
        }
        let response = run_graphql(&graphql_args(document, &strings, &[]))?;
        let connection = response
            .pointer("/repository/labels")
            .context("GitHub returned no labels")?;
        let nodes = connection
            .get("nodes")
            .and_then(Value::as_array)
            .context("GitHub returned no labels")?;
        let label = |node: &Value| {
            let field = |key: &str| node.get(key).and_then(Value::as_str).map(str::to_string);
            Some(RepoLabel {
                id: field("id")?,
                name: field("name")?,
                color: field("color").unwrap_or_default(),
            })
        };
        labels.extend(nodes.iter().filter_map(label));
        match next_cursor_at(connection, "/pageInfo")? {
            Some(after) => {
                if !seen.insert(after.clone()) {
                    bail!("GitHub repeated the cursor for repository labels");
                }
                cursor = Some(after);
            }
            None => return Ok(labels),
        }
    }
}

/// Adds and removes labels on a PR, one call each.
/// Adds and removes labels in one request.
pub fn set_labels(pull_request_id: &str, add: &[String], remove: &[String]) -> Result<()> {
    let Some(document) = labels_document(!add.is_empty(), !remove.is_empty()) else {
        return Ok(());
    };
    let mut args = graphql_args(&document, &[("id", pull_request_id)], &[]);
    for (variable, ids) in [("add", add), ("remove", remove)] {
        for label in ids {
            args.extend(["-f".to_string(), format!("{variable}[]={label}")]);
        }
    }
    run_graphql(&args)?;
    Ok(())
}

/// The label mutations for one request: an add, a remove, or both. GraphQL refuses a
/// declared variable that goes unused, so each list is declared only when it is sent.
fn labels_document(add: bool, remove: bool) -> Option<String> {
    let parts = [
        (add, "add", "addLabelsToLabelable"),
        (remove, "remove", "removeLabelsFromLabelable"),
    ];
    let mut variables = String::from("$id: ID!");
    let mut fields = String::new();
    for (_, variable, mutation) in parts.iter().filter(|(sent, ..)| *sent) {
        variables.push_str(&format!(", ${variable}: [ID!]!"));
        fields.push_str(&format!(
            " {variable}: {mutation}(input: {{ labelableId: $id, labelIds: ${variable} }}) \
             {{ clientMutationId }}"
        ));
    }
    (add || remove).then(|| format!("mutation({variables}) {{{fields} }}"))
}

/// Splits `gh api -i` output into the header block and the body. Output without a status
/// line is all body.
fn split_headers(response: &str) -> (&str, &str) {
    if !response.starts_with("HTTP/") {
        return ("", response);
    }
    response
        .split_once("\r\n\r\n")
        .or_else(|| response.split_once("\n\n"))
        .unwrap_or((response, ""))
}

fn parse_rate_limit(headers: &str) -> Option<RateLimit> {
    let value = |name: &str| {
        headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().parse::<u64>().ok())?
        })
    };
    let reset = i64::try_from(value("x-ratelimit-reset")?).ok()?;
    Some(RateLimit {
        remaining: value("x-ratelimit-remaining")?,
        limit: value("x-ratelimit-limit")?,
        reset_at: chrono::DateTime::from_timestamp(reset, 0)?,
    })
}

fn split_repo(repo: &str) -> Result<(&str, &str)> {
    repo.split_once('/')
        .with_context(|| format!("repo \"{repo}\" is not owner/name"))
}

/// How to install gh here, for the gh screen.
pub const GH_INSTALL: &str = if cfg!(target_os = "macos") {
    "brew install gh"
} else {
    "see https://cli.github.com for your system's package"
};

/// Why gh cannot reach GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhProblem {
    /// gh is not on PATH.
    Missing,
    /// gh runs but has no working login; holds what gh said.
    LoggedOut(String),
    /// gh cannot reach GitHub; holds the network error gh hit.
    Offline(String),
}

/// What gh prints when the network, not the login, failed. gh then also calls the
/// token invalid, so these words decide which one it is.
const NETWORK_ERRORS: &[&str] = &[
    "dial tcp",
    "no such host",
    "i/o timeout",
    "network is unreachable",
    "connection refused",
    "connection reset",
    "TLS handshake timeout",
    "error connecting to",
];

/// The line of gh's output that names a network failure, without gh's prefixes.
pub fn network_error(said: &str) -> Option<String> {
    let line = said
        .lines()
        .rev()
        .find(|line| NETWORK_ERRORS.iter().any(|marker| line.contains(marker)))?;
    let line = line
        .trim()
        .trim_start_matches("- ")
        .trim_start_matches("Error: ");
    Some(line.to_string())
}

/// A 5xx from GitHub as its status line, in place of the HTML page gh prints with it.
fn server_error(said: &str) -> Option<String> {
    let (_, after) = said.split_once("HTTP ")?;
    let code: String = after.chars().take_while(char::is_ascii_digit).collect();
    if code.len() != 3 || !code.starts_with('5') {
        return None;
    }
    let title = said
        .split_once("<title>")
        .and_then(|(_, rest)| rest.split_once("</title>"))
        .map(|(title, _)| title.trim_start_matches(code.as_str()).trim());
    let line = after[code.len()..].lines().next().unwrap_or_default();
    let reason = line
        .trim_start_matches(':')
        .split(" (")
        .next()
        .unwrap_or_default()
        .trim();
    let reason = title.filter(|title| !title.is_empty()).unwrap_or(reason);
    let status = format!("HTTP {code} {reason}");
    Some(format!(
        "GitHub had a server error ({}). Try again in a moment.",
        status.trim()
    ))
}

/// GitHub's rate limits as what to do, in place of gh's text and the raw JSON.
/// `limit` comes from the same response, so its reset time is the one that applies.
fn rate_limit_message(said: &str, limit: Option<&RateLimit>) -> Option<String> {
    let said = said.to_lowercase();
    if said.contains("secondary rate limit") {
        return Some(
            "GitHub's secondary rate limit was hit: too many requests in a short time. Wait a few minutes, then try again."
                .to_string(),
        );
    }
    if !said.contains("rate limit") {
        return None;
    }
    let reset = limit.map_or(String::new(), |limit| {
        let at = limit.reset_at.with_timezone(&chrono::Local);
        format!(" It resets at {}.", at.format("%H:%M"))
    });
    Some(format!("GitHub's API limit is used up.{reset}"))
}

/// Reads what `gh auth status` said when it failed.
fn classify_auth_failure(said: &str) -> GhProblem {
    match network_error(said) {
        Some(error) => GhProblem::Offline(error),
        None => GhProblem::LoggedOut(said.to_string()),
    }
}

/// Asks gh whether it is installed and logged in. It runs only after a fetch fails, so
/// a working setup pays nothing for it.
pub fn gh_problem() -> Option<GhProblem> {
    let output = match Command::new("gh").args(["auth", "status"]).output() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(GhProblem::Missing);
        }
        // gh could not start for another reason; the fetch error already says so.
        Err(_) => return None,
        Ok(output) => output,
    };
    if output.status.success() {
        return None;
    }
    let said = [output.stderr, output.stdout]
        .iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    Some(classify_auth_failure(&said))
}

/// Returns the GraphQL `data` object. A GraphQL error fails the call even when gh exits 0.
fn run_graphql(args: &[String]) -> Result<Value> {
    // -i adds the response headers, which carry the rate limit.
    let output = Command::new("gh")
        .args(["api", "graphql", "-i"])
        .args(args)
        .output()
        .context("run gh; is the GitHub CLI installed and on PATH?")?;
    let response = String::from_utf8_lossy(&output.stdout);
    let (headers, stdout) = split_headers(&response);
    let limit = parse_rate_limit(headers);
    if let Some(limit) = limit
        && let Ok(mut limits) = RATE_LIMITS.lock()
    {
        record_rate_limit(&mut limits, limit, chrono::Utc::now());
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = format!("{stderr}\n{stdout}");
        if let Some(message) = rate_limit_message(&said, limit.as_ref()) {
            bail!("{message}");
        }
        if let Some(error) = network_error(&stderr) {
            bail!("{error}");
        }
        if let Some(error) = server_error(&stderr) {
            bail!("{error}");
        }
        bail!(
            "gh api graphql failed ({}): {} {}",
            output.status,
            stderr.trim(),
            stdout.trim()
        );
    }
    let response: Value = serde_json::from_str(stdout).context("gh returned invalid JSON")?;
    if let Some(errors) = response.get("errors") {
        if let Some(message) = rate_limit_message(&errors.to_string(), limit.as_ref()) {
            bail!("{message}");
        }
        bail!("GitHub GraphQL errors: {errors}");
    }
    response
        .get("data")
        .cloned()
        .context("GraphQL response has no data field")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_go_in_one_request_declaring_only_the_lists_sent() {
        assert_eq!(labels_document(false, false), None);
        let both = labels_document(true, true).unwrap();
        assert!(
            both.starts_with("mutation($id: ID!, $add: [ID!]!, $remove: [ID!]!)"),
            "{both}"
        );
        assert!(
            both.contains("add: addLabelsToLabelable")
                && both.contains("remove: removeLabelsFromLabelable")
        );
        let remove_only = labels_document(false, true).unwrap();
        assert!(
            !remove_only.contains("$add") && !remove_only.contains("addLabels"),
            "{remove_only}"
        );
    }

    #[test]
    fn a_pending_comment_gone_from_github_says_so() {
        let gone = anyhow::anyhow!(
            "gh api graphql failed (exit status: 1): gh: Could not resolve to a node with the global id of 'PRRC_x'."
        );
        assert!(format!("{}", gone_comment(gone)).contains("no longer on GitHub"));
        let other = anyhow::anyhow!("HTTP 502");
        assert_eq!(format!("{}", gone_comment(other)), "HTTP 502");
    }

    #[test]
    fn rate_limits_read_as_what_to_do() {
        let limit = RateLimit {
            remaining: 0,
            limit: 5000,
            reset_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        };
        let at = limit.reset_at.with_timezone(&chrono::Local).format("%H:%M");
        assert_eq!(
            rate_limit_message(
                "gh: API rate limit already exceeded for user ID 1.",
                Some(&limit)
            ),
            Some(format!("GitHub's API limit is used up. It resets at {at}."))
        );
        assert!(
            rate_limit_message("You have exceeded a secondary rate limit.", Some(&limit))
                .unwrap()
                .contains("Wait a few minutes")
        );
        assert_eq!(
            rate_limit_message("Could not resolve to a PullRequest", None),
            None
        );
    }

    #[test]
    fn a_fetch_error_names_its_network_failure() {
        assert_eq!(
            network_error("Post \"https://api.github.com/graphql\": proxyconnect tcp: dial tcp 10.0.0.1:9: i/o timeout").as_deref(),
            Some("Post \"https://api.github.com/graphql\": proxyconnect tcp: dial tcp 10.0.0.1:9: i/o timeout")
        );
        assert_eq!(network_error("HTTP 502: Bad Gateway"), None);
    }

    #[test]
    fn a_server_error_shows_its_status_not_the_html_page() {
        let html = "gh: HTTP 502 <html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>";
        assert_eq!(
            server_error(html).as_deref(),
            Some("GitHub had a server error (HTTP 502 Bad Gateway). Try again in a moment.")
        );
        assert_eq!(
            server_error("HTTP 503: Service Unavailable (https://api.github.com/graphql)")
                .as_deref(),
            Some(
                "GitHub had a server error (HTTP 503 Service Unavailable). Try again in a moment."
            )
        );
        assert_eq!(
            server_error("gh: HTTP 504").as_deref(),
            Some("GitHub had a server error (HTTP 504). Try again in a moment.")
        );
        assert_eq!(server_error("HTTP 401: Bad credentials"), None);
        assert_eq!(server_error("Could not resolve to a PullRequest"), None);
    }

    #[test]
    fn a_network_failure_is_not_read_as_a_bad_login() {
        let offline = "github.com\n  X Failed to log in to github.com account someone (keyring)\n  - The token in keyring is invalid.\n  - Error: Get \"https://api.github.com/\": proxyconnect tcp: dial tcp 127.0.0.1:9: connect: connection refused";
        assert_eq!(
            classify_auth_failure(offline),
            GhProblem::Offline(
                "Get \"https://api.github.com/\": proxyconnect tcp: dial tcp 127.0.0.1:9: connect: connection refused".to_string()
            )
        );
        let logged_out = "You are not logged into any GitHub hosts. To log in, run: gh auth login";
        assert_eq!(
            classify_auth_failure(logged_out),
            GhProblem::LoggedOut(logged_out.to_string())
        );
    }

    #[test]
    fn the_budget_shown_never_flips_between_githubs_two_counters() {
        let at = |minutes: i64| {
            chrono::DateTime::from_timestamp(1_800_000_000 + minutes * 60, 0).unwrap()
        };
        let limit = |remaining: u64, reset: i64| RateLimit {
            remaining,
            limit: 5000,
            reset_at: at(reset),
        };
        let mut limits = Vec::new();
        record_rate_limit(&mut limits, limit(3838, 30), at(0));
        record_rate_limit(&mut limits, limit(4992, 60), at(0));
        record_rate_limit(&mut limits, limit(3840, 30), at(1));
        let lowest = limits.iter().min_by_key(|limit| limit.remaining).unwrap();
        assert_eq!(
            lowest.remaining, 3838,
            "the other counter and a late response do not raise it"
        );
        record_rate_limit(&mut limits, limit(4990, 60), at(31));
        assert_eq!(limits, [limit(4990, 60)], "a counter goes once it resets");
    }

    #[test]
    fn the_rate_limit_comes_from_the_response_headers() {
        let response = "HTTP/2.0 200 OK\nX-Ratelimit-Limit: 5000\nX-Ratelimit-Remaining: 4073\nX-Ratelimit-Reset: 1794914863\n\n{\"data\":{}}";
        let (headers, body) = split_headers(response);
        assert_eq!(body, "{\"data\":{}}");
        let limit = parse_rate_limit(headers).unwrap();
        assert_eq!((limit.remaining, limit.limit), (4073, 5000));
        assert_eq!(limit.reset_at.timestamp(), 1794914863);
        assert_eq!(split_headers("{}"), ("", "{}"), "a body alone stays whole");
    }

    #[test]
    fn search_query_scopes_to_open_prs_and_adds_the_date() {
        let date = NaiveDate::from_ymd_opt(2026, 10, 18).unwrap();
        assert_eq!(
            search_query("author:@me", Some(date)),
            "is:pr is:open archived:false author:@me updated:>=2026-10-18 sort:updated-desc"
        );
        assert_eq!(
            search_query("author:@me sort:created-asc", None),
            "is:pr is:open archived:false author:@me sort:created-asc"
        );
    }

    #[test]
    fn group_document_takes_one_search_variable() {
        let document = group_document();
        assert!(document.starts_with("query($q: String!)"));
        assert!(document.contains("search(query: $q, type: ISSUE, first: 100)"));
    }

    #[test]
    fn org_members_and_teams_read_the_owner_organization_and_follow_the_cursor() {
        assert!(ORG_MEMBERS_DOCUMENT.contains("... on Organization"));
        assert!(ORG_MEMBERS_DOCUMENT.contains("membersWithRole(first: 100, after: $cursor)"));
        assert!(ORG_MEMBERS_DOCUMENT.contains("nodes { id login }"));
        assert!(ORG_TEAMS_DOCUMENT.contains("teams(first: 100, after: $cursor)"));
        assert!(ORG_TEAMS_DOCUMENT.contains("nodes { id name }"));

        let first = serde_json::json!({
            "pageInfo": { "hasNextPage": true, "endCursor": "cursor1" },
            "nodes": [{ "id": "U1", "login": "alice" }, { "id": "U2", "login": "bob" }]
        });
        let (members, next) = parse_org_members_page(&first).unwrap();
        assert_eq!(
            members,
            [
                OrgMember {
                    id: "U1".to_string(),
                    login: "alice".to_string()
                },
                OrgMember {
                    id: "U2".to_string(),
                    login: "bob".to_string()
                }
            ]
        );
        assert_eq!(next.as_deref(), Some("cursor1"));

        let last = serde_json::json!({
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [{ "id": "U3", "login": "carol" }]
        });
        assert_eq!(
            parse_org_members_page(&last).unwrap(),
            (
                vec![OrgMember {
                    id: "U3".to_string(),
                    login: "carol".to_string()
                }],
                None
            )
        );

        let teams = serde_json::json!({
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [{ "id": "T1", "name": "backend" }]
        });
        assert_eq!(
            parse_org_teams_page(&teams).unwrap(),
            (
                vec![OrgTeam {
                    id: "T1".to_string(),
                    name: "backend".to_string()
                }],
                None
            )
        );

        let missing_cursor = serde_json::json!({
            "pageInfo": { "hasNextPage": true },
            "nodes": []
        });
        assert!(parse_org_members_page(&missing_cursor).is_err());
    }

    #[test]
    fn reviewer_updates_batch_request_and_rerequest_in_one_mutation() {
        assert_eq!(reviewers_document(false, false), None);
        let request = reviewers_document(true, false).unwrap();
        assert!(request.contains("union: false"));
        assert!(request.contains("$userIds: [ID!]"));
        assert!(!request.contains("$rerequestUserIds"));
        let rerequest = reviewers_document(false, true).unwrap();
        assert!(rerequest.contains("rerequestReviews(input:"));
        assert!(rerequest.contains("$rerequestUserIds: [ID!]"));
        assert!(!rerequest.contains("$userIds:"));
        assert!(!rerequest.contains("union: false"));
        let both = reviewers_document(true, true).unwrap();
        assert!(both.contains("union: false"));
        assert!(
            both.contains("$rerequestUserIds: [ID!]")
                && both.contains("userIds: $rerequestUserIds")
        );
        assert!(both.contains("$userIds: [ID!]") && both.contains("userIds: $userIds"));
        assert!(DISMISS_REVIEW_DOCUMENT.contains("dismissPullRequestReview(input:"));
        assert!(DISMISS_REVIEW_DOCUMENT.contains("message: $message"));
        let mut ids = ReviewerIds::default();
        ids.push(ReviewerKind::User, "U1");
        ids.push(ReviewerKind::Team, "T1");
        ids.push(ReviewerKind::Bot, "B1");
        ids.push(ReviewerKind::Mannequin, "M1");
        let mut args = vec!["-f".to_string(), "query=test".to_string()];
        append_reviewer_ids(&mut args, ["userIds", "botIds", "teamIds"], &ids);
        append_reviewer_ids(
            &mut args,
            ["rerequestUserIds", "rerequestBotIds", "rerequestTeamIds"],
            &ids,
        );
        for pair in [
            "userIds[]=U1",
            "userIds[]=M1",
            "teamIds[]=T1",
            "botIds[]=B1",
            "rerequestUserIds[]=U1",
            "rerequestTeamIds[]=T1",
        ] {
            assert!(args.iter().any(|arg| arg == pair), "{args:?}");
        }
    }

    fn comment(id: &str, body: &str) -> model::PendingComment {
        model::PendingComment {
            id: id.to_string(),
            body: body.to_string(),
        }
    }

    fn pending(id: &str, commit: &str, comments: &[&str]) -> PendingReviewSnapshot {
        PendingReviewSnapshot {
            id: id.to_string(),
            commit_oid: Some(commit.to_string()),
            body: String::new(),
            comments: comments
                .iter()
                .map(|id| comment(id, "Draft note"))
                .collect(),
            comment_count: comments.len() as u64,
        }
    }

    #[test]
    fn review_submission_only_submits_the_pending_review_the_user_confirmed() {
        let expected = pending("PRR_1", "head", &["C1"]);
        assert!(matches!(
            plan_submission(None, None, "head"),
            Ok(SubmitPlan::New)
        ));
        assert!(
            plan_submission(None, Some(&expected), "head")
                .unwrap_err()
                .contains("appeared")
        );
        assert!(
            plan_submission(Some(&expected), None, "head")
                .unwrap_err()
                .contains("submitted or discarded")
        );
        let replacement = pending("PRR_2", "head", &["C1"]);
        assert!(
            plan_submission(Some(&expected), Some(&replacement), "head")
                .unwrap_err()
                .contains("replaced")
        );
        let changed = pending("PRR_1", "head", &["C1", "C2"]);
        assert!(
            plan_submission(Some(&expected), Some(&changed), "head")
                .unwrap_err()
                .contains("changed")
        );
        let older = pending("PRR_1", "older", &["C1"]);
        assert!(
            plan_submission(Some(&older), Some(&older), "head")
                .unwrap_err()
                .contains("older commit")
        );
        match plan_submission(Some(&expected), Some(&expected), "head") {
            Ok(SubmitPlan::Existing(id)) => assert_eq!(id, "PRR_1"),
            _ => panic!("the confirmed pending review is submitted"),
        }
    }

    #[test]
    fn reply_planning_and_outcome_never_turn_a_draft_into_a_published_reply() {
        assert_eq!(plan_reply(None, None), Ok(None));
        assert!(
            plan_reply(None, Some("P1"))
                .unwrap_err()
                .contains("pending review")
        );
        assert!(
            plan_reply(Some("P1"), None)
                .unwrap_err()
                .contains("changed")
        );
        assert!(
            plan_reply(Some("P1"), Some("P2"))
                .unwrap_err()
                .contains("changed")
        );
        assert_eq!(
            plan_reply(Some("P1"), Some("P1")),
            Ok(Some("P1".to_string()))
        );

        let draft = serde_json::json!({
            "state": "PENDING",
            "pullRequestReview": { "id": "P1", "state": "PENDING" }
        });
        assert!(check_reply_outcome(Some("P1"), &draft).is_ok());
        assert!(check_reply_outcome(Some("P2"), &draft).is_err());
        let published = serde_json::json!({ "state": "SUBMITTED" });
        assert!(check_reply_outcome(None, &published).is_ok());
        assert!(check_reply_outcome(Some("P1"), &published).is_err());
        assert!(check_reply_outcome(None, &draft).is_err());
        assert!(check_reply_outcome(None, &serde_json::json!({})).is_err());
    }

    #[test]
    fn pending_review_discard_and_gone_errors_name_the_bound_review() {
        assert!(DISCARD_REVIEW_DOCUMENT.contains("deletePullRequestReview(input:"));
        assert!(DISCARD_REVIEW_DOCUMENT.contains("pullRequestReviewId: $review"));
        let gone = anyhow::anyhow!(
            "gh api graphql failed: Could not resolve to a node with the global id of 'PRR_x'."
        );
        assert!(format!("{}", gone_review(gone)).contains("no longer on GitHub"));
        let other = anyhow::anyhow!("HTTP 502");
        assert_eq!(format!("{}", gone_review(other)), "HTTP 502");
    }

    #[test]
    fn pagination_cursors_must_be_present_when_more_pages_exist() {
        let more = serde_json::json!({
            "pageInfo": { "hasNextPage": true, "endCursor": "C1" }
        });
        assert_eq!(
            next_cursor_at(&more, "/pageInfo").unwrap().as_deref(),
            Some("C1")
        );
        let last = serde_json::json!({
            "pageInfo": { "hasNextPage": false, "endCursor": "C1" }
        });
        assert_eq!(next_cursor_at(&last, "/pageInfo").unwrap(), None);
        let missing = serde_json::json!({
            "pageInfo": { "hasNextPage": true, "endCursor": null }
        });
        assert!(next_cursor_at(&missing, "/pageInfo").is_err());
    }

    #[test]
    fn pending_reviews_must_match_the_confirmed_snapshot() {
        let expected = pending("PRR_1", "head", &["C1", "C2"]);
        assert!(check_confirmed(&expected, &expected).is_ok());
        let reordered = pending("PRR_1", "head", &["C2", "C1"]);
        assert!(check_confirmed(&expected, &reordered).is_ok());
        for (found, reason) in [
            (pending("PRR_1", "head", &["C1"]), "changed"),
            (pending("PRR_1", "head", &["C1", "C3"]), "changed"),
            (pending("PRR_1", "other", &["C1", "C2"]), "changed"),
            (pending("PRR_2", "head", &["C1", "C2"]), "replaced"),
        ] {
            let error = check_confirmed(&expected, &found).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn an_edited_draft_is_a_changed_review() {
        let expected = pending("PRR_1", "head", &["C1", "C2"]);
        let mut found = expected.clone();
        found.comments[1].body = "Rewritten on the web".to_string();
        assert!(check_confirmed(&expected, &found).is_err());
        assert!(
            plan_submission(Some(&expected), Some(&found), "head")
                .unwrap_err()
                .contains("changed")
        );
    }

    #[test]
    fn a_partial_snapshot_confirms_nothing() {
        let mut partial = pending("PRR_1", "head", &["C1"]);
        partial.comment_count = 2;
        let error = plan_submission(Some(&partial), Some(&partial), "head").unwrap_err();
        assert!(error.contains("every comment"), "{error}");
        assert!(error.contains("press r"), "{error}");
        partial.comments.push(comment("C1", "Draft note"));
        assert!(
            check_confirmed(&partial, &partial).is_err(),
            "a repeated comment does not stand in for a missing one"
        );
    }

    /// GitHub with one pending review, which answers in pages of 100 comments.
    fn answer_pending(comments: &[model::PendingComment], args: &[String]) -> Value {
        let after = args.iter().find_map(|arg| arg.strip_prefix("cursor="));
        let start: usize = after.map_or(0, |cursor| cursor.parse().unwrap());
        let end = comments.len().min(start + 100);
        let nodes: Vec<Value> = comments[start..end]
            .iter()
            .map(|comment| serde_json::json!({ "id": comment.id, "body": comment.body }))
            .collect();
        let review = serde_json::json!({
            "id": "PRR_1", "state": "PENDING", "commit": { "oid": "head" }, "body": "",
            "comments": {
                "totalCount": comments.len(),
                "pageInfo": { "hasNextPage": end < comments.len(), "endCursor": end.to_string() },
                "nodes": nodes,
            },
        });
        match args.iter().any(|arg| arg.starts_with("pr=")) {
            true => serde_json::json!({ "node": { "reviews": { "nodes": [review] } } }),
            false => serde_json::json!({ "node": review }),
        }
    }

    #[test]
    fn a_change_beyond_the_first_hundred_comments_is_seen() {
        let comments: Vec<_> = (0..250)
            .map(|number| comment(&format!("C{number}"), "Draft note"))
            .collect();
        let mut replaced = comments.clone();
        replaced[249] = comment("C999", "Draft note");
        let by_pull_request = |comments: &[model::PendingComment]| {
            fetch_pending_review("PR_1", &mut |args: &[String]| {
                Ok(answer_pending(comments, args))
            })
            .unwrap()
            .unwrap()
        };
        let by_id = |comments: &[model::PendingComment]| {
            fetch_pending_review_by_id("PRR_1", &mut |args: &[String]| {
                Ok(answer_pending(comments, args))
            })
            .unwrap()
            .unwrap()
        };
        let expected = by_pull_request(&comments);
        assert_eq!(expected.comments.len(), 250);
        assert!(expected.is_complete());
        assert!(check_confirmed(&expected, &by_id(&comments)).is_ok());
        assert!(check_confirmed(&expected, &by_pull_request(&replaced)).is_err());
        assert!(check_confirmed(&expected, &by_id(&replaced)).is_err());
    }

    #[test]
    fn a_submitted_review_is_not_found_as_pending() {
        let submitted = serde_json::json!({ "node": { "id": "PRR_1", "state": "COMMENTED" } });
        let found = fetch_pending_review_by_id("PRR_1", &mut |_: &[String]| Ok(submitted.clone()));
        assert_eq!(found.unwrap(), None);
    }

    #[test]
    fn every_pending_review_query_asks_for_the_comment_texts() {
        assert!(PENDING_REVIEW_FIELDS.contains("nodes { id body }"));
        assert!(PENDING_COMMENTS_DOCUMENT.contains("nodes { id body }"));
        assert!(activity_document().contains(PENDING_REVIEW_FIELDS));
    }

    #[test]
    fn file_pages_must_keep_the_expected_revision() {
        let expected = model::Revision {
            base_oid: "base".to_string(),
            head_oid: "head".to_string(),
        };
        let page = |cursor_next: Option<&str>, head: &str, path: &str| {
            serde_json::json!({
                "repository": { "pullRequest": {
                    "baseRefOid": "base",
                    "headRefOid": head,
                    "files": {
                        "totalCount": 2,
                        "pageInfo": {
                            "hasNextPage": cursor_next.is_some(),
                            "endCursor": cursor_next
                        },
                        "nodes": [{
                            "path": path,
                            "additions": 1,
                            "deletions": 0,
                            "changeType": "MODIFIED",
                            "viewerViewedState": "UNVIEWED"
                        }]
                    }
                } }
            })
        };
        let mut calls = 0;
        let mut progress = Vec::new();
        let files = fetch_files_pages(
            "acme/app",
            7,
            &expected,
            |loaded, total| progress.push((loaded, total)),
            |_| {
                calls += 1;
                match calls {
                    1 => Ok(page(Some("C2"), "head", "a.rs")),
                    _ => Ok(page(None, "head", "b.rs")),
                }
            },
        )
        .unwrap();
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "b.rs"]);
        assert_eq!(calls, 2);
        assert_eq!(progress, [(1, 2), (2, 2)]);

        let mut call = 0;
        let error = fetch_files_pages(
            "acme/app",
            7,
            &expected,
            |_, _| {},
            |_| {
                call += 1;
                match call {
                    1 => Ok(page(Some("C2"), "head", "a.rs")),
                    _ => Ok(page(None, "new-head", "b.rs")),
                }
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("changed while its files loaded"), "{error}");
    }
}
