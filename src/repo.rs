//! Local clones: finding the user's clone of a repo, fetching a PR into it without
//! touching the working tree, and running diff renderers inside it.

use crate::quiet::QuietChange;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Where the PR's commits are kept in the user's clone. Nothing else writes here.
const REF_NAMESPACE: &str = "refs/revu/pr";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneLookup {
    Found(PathBuf),
    /// No clone anywhere in the workspace; this is where a new one would go.
    Missing(PathBuf),
    /// The folder named after the repo is a clone of something else.
    Conflict {
        dir: PathBuf,
        origin: String,
    },
}

/// The local clone, ready to diff: both PR commits exist in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRepo {
    pub dir: PathBuf,
    /// New path to old path, for files the PR renamed.
    pub renames: HashMap<String, String>,
    /// The merge base of the PR's base and head commits, which the old side of the
    /// three-dot diff uses.
    pub merge_base: String,
}

pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ if path == "~" => {
            std::env::var_os("HOME").map_or_else(|| PathBuf::from(path), PathBuf::from)
        }
        _ => PathBuf::from(path),
    }
}

/// `owner/name` in lower case from any GitHub remote form, or `None` for other hosts.
pub fn github_repo_of_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let path = [
        "git@github.com:",
        "ssh://git@github.com/",
        "https://github.com/",
        "http://github.com/",
    ]
    .iter()
    .find_map(|prefix| url.strip_prefix(prefix))?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(format!("{owner}/{name}").to_lowercase())
}

fn origin_of(dir: &Path) -> Option<String> {
    let output = git(dir, &["remote", "get-url", "origin"]).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn is_clone_of(dir: &Path, repo: &str) -> bool {
    origin_of(dir).and_then(|url| github_repo_of_remote(&url)) == Some(repo.to_lowercase())
}

/// Tries `<folder>/<name>` in every workspace folder first, then every folder directly
/// inside each, because a clone's folder name does not always match its repo name. A
/// missing clone belongs in the first folder.
pub fn find_clone(workspaces: &[PathBuf], repo: &str) -> Result<CloneLookup> {
    // Without git every folder would look like a clone of nothing, and a clone fails.
    if !on_path("git") {
        bail!("git is not installed, so no diff can show. To add it: {GIT_INSTALL}");
    }
    let Some(first) = workspaces.first() else {
        bail!("no workspace folder is set");
    };
    let name = repo.split_once('/').map_or(repo, |(_, name)| name);
    for workspace in workspaces {
        let named = workspace.join(name);
        if named.exists() && is_clone_of(&named, repo) {
            return Ok(CloneLookup::Found(named));
        }
    }
    for workspace in workspaces {
        if let Some(dir) = clone_inside(workspace, repo)? {
            return Ok(CloneLookup::Found(dir));
        }
    }
    let named = first.join(name);
    if named.exists() {
        let origin = origin_of(&named).unwrap_or_else(|| "no origin remote".to_string());
        return Ok(CloneLookup::Conflict { dir: named, origin });
    }
    Ok(CloneLookup::Missing(named))
}

/// The GitHub repo of each clone directly inside a workspace folder, `owner/name`, sorted.
/// A folder that cannot be read holds no clone to complete, so it adds none.
pub fn clones_in(workspaces: &[PathBuf]) -> Vec<String> {
    let mut repos: Vec<String> = workspaces
        .iter()
        .filter_map(|workspace| fs::read_dir(workspace).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .filter(|dir| dir.join(".git").exists())
        .filter_map(|dir| origin_of(&dir).and_then(|url| github_repo_of_remote(&url)))
        .collect();
    repos.sort();
    repos.dedup();
    repos
}

fn clone_inside(workspace: &Path, repo: &str) -> Result<Option<PathBuf>> {
    let entries =
        fs::read_dir(workspace).with_context(|| format!("read {}", workspace.display()))?;
    Ok(entries
        .flatten()
        .map(|entry| entry.path())
        .find(|dir| dir.join(".git").exists() && is_clone_of(dir, repo)))
}

/// A regular clone through gh, so it uses the user's GitHub login and protocol.
pub fn clone(repo: &str, dir: &Path) -> Result<()> {
    let output = Command::new("gh")
        .args(["repo", "clone", repo])
        .arg(dir)
        .output()
        .context("run gh repo clone")?;
    ensure_success(&output, "gh repo clone")
}

/// Makes both PR commits available without touching the working tree, the index or
/// FETCH_HEAD, which other tools in the same clone may be reading.
pub fn fetch_pr(
    dir: &Path,
    number: u64,
    base_ref: &str,
    base_oid: &str,
    head_oid: &str,
) -> Result<()> {
    if has_commit(dir, base_oid) && has_commit(dir, head_oid) {
        return Ok(());
    }
    let head_spec = format!("+refs/pull/{number}/head:{REF_NAMESPACE}/{number}/head");
    let base_spec = format!("+refs/heads/{base_ref}:{REF_NAMESPACE}/{number}/base");
    let args = [
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--refmap=",
        "origin",
        &head_spec,
        &base_spec,
    ];
    ensure_success(&git(dir, &args)?, "git fetch")?;
    for oid in [base_oid, head_oid] {
        if !has_commit(dir, oid) {
            bail!("commit {oid} is still missing after the fetch");
        }
    }
    Ok(())
}

/// The merge base of the PR's base and head commits, which the old side of a three-dot
/// diff uses. A shallow clone without the shared history is an error, never a fallback.
pub fn merge_base(dir: &Path, base_oid: &str, head_oid: &str) -> Result<String> {
    let output = git(dir, &["merge-base", base_oid, head_oid])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "cannot find the merge base of {base_oid} and {head_oid}; the clone may be shallow or missing history: {}",
            stderr.trim()
        );
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if oid.is_empty() {
        bail!("git merge-base returned no commit for {base_oid} and {head_oid}");
    }
    Ok(oid)
}

fn has_commit(dir: &Path, oid: &str) -> bool {
    let object = format!("{oid}^{{commit}}");
    git(dir, &["cat-file", "-e", &object]).is_ok_and(|output| output.status.success())
}

/// GitHub's file list carries no previous name, so renames come from the local diff.
pub fn renames(dir: &Path, base_oid: &str, head_oid: &str) -> Result<HashMap<String, String>> {
    let range = format!("{base_oid}...{head_oid}");
    let output = git(
        dir,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-status",
            "-M",
            "-z",
            &range,
        ],
    )?;
    ensure_success(&output, "git diff --name-status")?;
    Ok(parse_renames(&output.stdout))
}

/// Parses `git diff --name-status -z`: a status field, then one path, or two for a
/// rename or copy (`R<score>`, old, new).
pub fn parse_renames(output: &[u8]) -> HashMap<String, String> {
    let mut fields = output
        .split(|byte| *byte == 0)
        .map(|field| String::from_utf8_lossy(field).into_owned());
    let mut renames = HashMap::new();
    while let Some(status) = fields.next() {
        if status.is_empty() {
            break;
        }
        let first = fields.next().unwrap_or_default();
        if status.starts_with('R') || status.starts_with('C') {
            let new_path = fields.next().unwrap_or_default();
            renames.insert(new_path, first);
        }
    }
    renames
}

/// One `git grep` match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepHit {
    pub path: String,
    pub line: usize,
    pub text: String,
}

/// Stops a search for a common word from filling memory and the screen.
pub const MAX_GREP_HITS: usize = 1000;

/// Searches every file at `commit`, case-insensitive and literal, without a checkout.
/// Reads the output as it streams and stops git at `MAX_GREP_HITS`, so a common word
/// in a large repo does not buffer hundreds of megabytes.
pub fn grep(dir: &Path, commit: &str, query: &str) -> Result<Vec<GrepHit>> {
    let args = [
        "grep",
        "-n",
        "-I",
        "-i",
        "-F",
        "-z",
        "--no-color",
        "-e",
        query,
        commit,
    ];
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| git_spawn_error(error, "git grep"))?;
    let stdout = child.stdout.take().context("read git grep output")?;
    let prefix = format!("{commit}:");
    let mut hits = Vec::new();
    let mut reader = BufReader::new(stdout);
    loop {
        let mut path = Vec::new();
        if reader
            .read_until(0, &mut path)
            .context("read git grep output")?
            == 0
        {
            break;
        }
        let mut line = Vec::new();
        reader
            .read_until(0, &mut line)
            .context("read git grep output")?;
        let mut text = Vec::new();
        reader
            .read_until(b'\n', &mut text)
            .context("read git grep output")?;
        if let Some(hit) = parse_grep_parts(&path, &line, &text, &prefix) {
            hits.push(hit);
        }
        if hits.len() == MAX_GREP_HITS {
            // Enough to show; git's exit status no longer matters.
            let _ = child.kill();
            let _ = child.wait();
            return Ok(hits);
        }
    }
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr)
            .context("read git grep errors")?;
    }
    let status = child.wait().context("wait for git grep")?;
    // git grep exits 1 when nothing matches, which is a result, not a failure.
    if status.success() || (status.code() == Some(1) && stderr.is_empty()) {
        return Ok(hits);
    }
    bail!("git grep failed ({status}): {}", stderr.trim())
}

/// The lines in every file at `commit` that a find matches, anchors included: git looks
/// for the text, then the anchors drop the lines where it is not at the code's start or end.
pub fn find_in_repo(dir: &Path, commit: &str, query: &str) -> Result<Vec<GrepHit>> {
    let pattern = crate::find::Pattern::parse(query);
    let hits = grep(dir, commit, &pattern.text)?;
    Ok(hits
        .into_iter()
        .filter(|hit| pattern.matches_code(&hit.text))
        .collect())
}

/// D reads at most this many files for a name; a name like `get` is in thousands.
pub const MAX_DEFINITION_FILES: usize = 300;

/// Where `name` is defined at `commit`: git finds the files that hold the word, in the
/// languages revu parses, and tree-sitter keeps the lines that define it. The changed
/// files come first. True when git found more files than revu reads.
pub fn definitions(
    dir: &Path,
    commit: &str,
    name: &str,
    changed: &[String],
) -> Result<(Vec<GrepHit>, bool)> {
    let globs: Vec<String> = crate::syntax::code_extensions()
        .iter()
        .map(|extension| format!("*.{extension}"))
        .collect();
    let mut args = vec![
        "grep", "-l", "-z", "-w", "-F", "-I", "-e", name, commit, "--",
    ];
    args.extend(globs.iter().map(String::as_str));
    let output = git(dir, &args)?;
    // git grep exits 1 when nothing matches.
    if !output.status.success() && output.status.code() != Some(1) {
        ensure_success(&output, "git grep")?;
    }
    let prefix = format!("{commit}:");
    let mut paths: Vec<String> = output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|field| {
            let field = String::from_utf8_lossy(field);
            field.strip_prefix(&prefix).map(str::to_string)
        })
        .collect();
    paths.sort_by_key(|path| !changed.contains(path));
    let capped = paths.len() > MAX_DEFINITION_FILES;
    paths.truncate(MAX_DEFINITION_FILES);
    let files = read_files(dir, commit, &paths)?;
    // Parsing is most of the time, and each file parses on its own, so the files are
    // split across the cores. The chunks keep their order.
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let chunk = files.len().div_ceil(cores).max(1);
    let hits = std::thread::scope(|scope| {
        let workers: Vec<_> = files
            .chunks(chunk)
            .map(|files| scope.spawn(move || definitions_in(files, name)))
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("parsing the files for {name} failed"))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    Ok((hits.into_iter().flatten().collect(), capped))
}

/// The lines in `files` that define `name`, each file parsed by tree-sitter.
fn definitions_in(files: &[(String, String)], name: &str) -> Vec<GrepHit> {
    let mut hits = Vec::new();
    for (path, text) in files {
        let Some(outline) = crate::syntax::outline(path, text.as_bytes()) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        for line in outline.definitions_of(name) {
            let code = lines.get(line - 1).copied().unwrap_or_default();
            hits.push(GrepHit {
                path: path.clone(),
                line,
                text: code.trim().to_string(),
            });
        }
    }
    hits
}

/// The files among `paths` whose change between the commits left their code alone.
pub fn quiet_changes(
    dir: &Path,
    base: &str,
    head: &str,
    paths: &[String],
) -> Result<HashMap<String, QuietChange>> {
    let mut old: HashMap<String, String> = read_files(dir, base, paths)?.into_iter().collect();
    let pairs: Vec<(String, String, String)> = read_files(dir, head, paths)?
        .into_iter()
        .filter_map(|(path, new)| old.remove(&path).map(|old| (path, old, new)))
        .collect();
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let chunk = pairs.len().div_ceil(cores).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = pairs
            .chunks(chunk)
            .map(|pairs| scope.spawn(move || quiet_changes_in(pairs)))
            .collect();
        let mut quiet = HashMap::new();
        for worker in workers {
            let found = worker
                .join()
                .map_err(|_| anyhow::anyhow!("comparing the files' code failed"))?;
            quiet.extend(found);
        }
        Ok(quiet)
    })
}

/// Each file is its path, its old text and its new text.
fn quiet_changes_in(files: &[(String, String, String)]) -> Vec<(String, QuietChange)> {
    files
        .iter()
        .filter_map(|(path, old, new)| {
            crate::quiet::quiet_change(path, old, new).map(|change| (path.clone(), change))
        })
        .collect()
}

/// Many files at a commit in one `git cat-file --batch`, rather than a git per file.
/// Paths with a newline cannot share the line-based request, so those use `git show`.
fn read_files(dir: &Path, commit: &str, paths: &[String]) -> Result<Vec<(String, String)>> {
    let simple: Vec<&String> = paths
        .iter()
        .filter(|path| !path.contains(['\n', '\r']))
        .collect();
    let mut by_path: HashMap<String, String> = HashMap::new();
    if !simple.is_empty() {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| git_spawn_error(error, "git cat-file"))?;
        let mut stdin = child.stdin.take().context("open git cat-file's input")?;
        let request: String = simple
            .iter()
            .map(|path| format!("{commit}:{path}\n"))
            .collect();
        // Write from another thread: git fills its output pipe while it reads the list.
        let writer = std::thread::spawn(move || stdin.write_all(request.as_bytes()));
        let mut stdout = BufReader::new(child.stdout.take().context("read git cat-file")?);
        for path in &simple {
            let mut header = String::new();
            stdout.read_line(&mut header).context("read git cat-file")?;
            // "<oid> blob <size>", or "<name> missing".
            let Some(size) = header
                .split_whitespace()
                .nth(2)
                .and_then(|size| size.parse::<usize>().ok())
            else {
                continue;
            };
            let mut body = vec![0; size + 1];
            stdout.read_exact(&mut body).context("read git cat-file")?;
            body.pop();
            by_path.insert((*path).clone(), String::from_utf8_lossy(&body).into_owned());
        }
        let _ = writer.join();
        child.wait().context("wait for git cat-file")?;
    }
    for path in paths {
        if by_path.contains_key(path) || !path.contains(['\n', '\r']) {
            continue;
        }
        if let Ok(text) = show_file(dir, commit, path) {
            by_path.insert(path.clone(), text);
        }
    }
    Ok(paths
        .iter()
        .filter_map(|path| by_path.remove(path).map(|text| (path.clone(), text)))
        .collect())
}

/// Parses one `git grep -n -z <commit>` record: `<commit>:<path>\0<line>\0<text>`.
pub fn parse_grep_record(record: &[u8], prefix: &str) -> Option<GrepHit> {
    let record = String::from_utf8_lossy(record);
    let mut fields = record.splitn(3, '\0');
    let path = fields.next()?;
    let line = fields.next()?;
    let text = fields.next().unwrap_or_default();
    let path = path.strip_prefix(prefix)?;
    let line = line.parse().ok()?;
    Some(GrepHit {
        path: path.to_string(),
        line,
        text: text.to_string(),
    })
}

fn parse_grep_parts(path: &[u8], line: &[u8], text: &[u8], prefix: &str) -> Option<GrepHit> {
    let path = path.strip_suffix(&[0])?;
    let line = line.strip_suffix(&[0])?;
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let mut record = Vec::with_capacity(path.len() + line.len() + text.len() + 2);
    record.extend_from_slice(path);
    record.push(0);
    record.extend_from_slice(line);
    record.push(0);
    record.extend_from_slice(text);
    parse_grep_record(&record, prefix)
}

/// The file's full text at `commit`, for reading code the diff does not show.
pub fn show_file(dir: &Path, commit: &str, path: &str) -> Result<String> {
    let object = format!("{commit}:{path}");
    let output = git(dir, &["show", &object])?;
    ensure_success(&output, "git show")?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The file at `commit` with syntax colors from `bat`, the `line` highlighted (0 for none).
/// Without `bat` the file comes back plain, with line numbers.
pub fn highlight_file(
    dir: &Path,
    commit: &str,
    path: &str,
    line: usize,
    bat_theme: &str,
) -> Result<Vec<u8>> {
    let text = show_file(dir, commit, path)?;
    let line = line.to_string();
    let mut args = vec!["--color=always", "--style=numbers", "--paging=never"];
    args.extend(["--file-name", path, "--theme", bat_theme]);
    if line != "0" {
        args.extend(["--highlight-line", &line]);
    }
    match bat(text.clone(), &args) {
        Err(error) if is_missing(&error) => Ok(numbered(&text)),
        result => result,
    }
}

/// Runs `bat` on `input` and returns its colored output.
pub fn bat(input: String, args: &[&str]) -> Result<Vec<u8>> {
    let mut bat = Command::new("bat");
    crate::syntax_theme::apply(&mut bat);
    let mut child = bat
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run bat")?;
    let mut stdin = child.stdin.take().context("open bat's input")?;
    // Write from another thread: bat fills its output pipe while it reads a large file.
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output().context("wait for bat")?;
    let _ = writer.join();
    ensure_success(&output, "bat")?;
    Ok(output.stdout)
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn numbered(text: &str) -> Vec<u8> {
    let gutter = text.lines().count().to_string().len();
    let lines = text
        .lines()
        .enumerate()
        .map(|(index, line)| format!("{:>gutter$} {line}\n", index + 1));
    lines.collect::<String>().into_bytes()
}

/// Single-quotes a value for `sh`, so a file name such as `$(rm -rf ~).md` stays text.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// $XDG_CACHE_HOME/revu/worktrees, else ~/.cache/revu/worktrees: where `o` checks out
/// a PR's head when your clone is on another branch.
pub fn worktree_root() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".cache"),
    };
    Ok(base.join("revu").join("worktrees"))
}

/// A worktree of `clone` at the PR's head, at `root/owner/name/number`, so a file opens
/// at the PR's code while the clone stays on its own branch. A worktree already there
/// moves to `head`, unless it holds uncommitted changes: then it stays, and the second
/// value is the short commit it is on.
pub fn pr_worktree(
    root: &Path,
    clone: &Path,
    pr: &crate::model::PrRef,
    head: &str,
) -> Result<(PathBuf, Option<String>)> {
    let dir = root.join(&pr.repo).join(pr.number.to_string());
    if !dir.join(".git").exists() {
        // A worktree folder you deleted is still registered until a prune.
        ensure_success(&git(clone, &["worktree", "prune"])?, "git worktree prune")?;
        fs::create_dir_all(root.join(&pr.repo))
            .with_context(|| format!("create {}", root.display()))?;
        let path = dir.to_string_lossy();
        let output = git(clone, &["worktree", "add", "-q", "--detach", &path, head])?;
        ensure_success(&output, "git worktree add")?;
        return Ok((dir, None));
    }
    let current = git(&dir, &["rev-parse", "HEAD"])?;
    ensure_success(&current, "git rev-parse")?;
    let current = String::from_utf8_lossy(&current.stdout).trim().to_string();
    if current == head {
        return Ok((dir, None));
    }
    let status = git(&dir, &["status", "--porcelain"])?;
    ensure_success(&status, "git status")?;
    if !status.stdout.is_empty() {
        let short = current.get(..7).unwrap_or(&current).to_string();
        return Ok((dir, Some(short)));
    }
    ensure_success(
        &git(&dir, &["checkout", "-q", "--detach", head])?,
        "git checkout",
    )?;
    Ok((dir, None))
}

fn read_gitdir(dir: &Path) -> Option<PathBuf> {
    let dotgit = dir.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let text = fs::read_to_string(&dotgit).ok()?;
    let value = text.trim().strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(value);
    Some(if path.is_absolute() {
        path
    } else {
        dir.join(path)
    })
}

fn packed_ref(gitdir: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(gitdir.join("packed-refs")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some((oid, reference)) = line.split_once(' ')
            && reference == name
        {
            return Some(oid.to_string());
        }
    }
    None
}

fn checkout_from_files(dir: &Path) -> Option<(String, Option<String>)> {
    let gitdir = read_gitdir(dir)?;
    let head = fs::read_to_string(gitdir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let oid = fs::read_to_string(gitdir.join(reference))
            .ok()
            .map(|text| text.trim().to_string())
            .or_else(|| packed_ref(&gitdir, reference))?;
        return Some((
            oid,
            reference.strip_prefix("refs/heads/").map(str::to_string),
        ));
    }
    (head.len() >= 40 && head.chars().all(|character| character.is_ascii_hexdigit()))
        .then(|| (head.to_string(), None))
}

/// What the clone has checked out when it is not `commit`: its branch, else the short
/// commit. None when it is `commit`, or when git cannot tell. The normal case reads
/// `.git/HEAD` directly, avoiding two subprocesses on the handoff key path.
pub fn checked_out_elsewhere(dir: &Path, commit: &str) -> Option<String> {
    let (head, branch) = match checkout_from_files(dir) {
        Some(found) => found,
        None => {
            let head = git(dir, &["rev-parse", "HEAD"])
                .ok()
                .filter(|output| output.status.success())?;
            let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
            let branch = git(dir, &["symbolic-ref", "--short", "-q", "HEAD"]).ok()?;
            let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
            (head, (!branch.is_empty()).then_some(branch))
        }
    };
    if head == commit || head.len() < 7 {
        return None;
    }
    Some(branch.unwrap_or_else(|| head[..7].to_string()))
}

/// Replaces each `{name}` with its value. Values must already be quoted for the shell.
pub fn fill_template(template: &str, values: &[(&str, String)]) -> String {
    values
        .iter()
        .fold(template.to_string(), |command, (name, value)| {
            command.replace(&format!("{{{name}}}"), value)
        })
}

/// How to install git here, for the warnings.
pub const GIT_INSTALL: &str = if cfg!(target_os = "macos") {
    "xcode-select --install"
} else {
    "your package manager, such as apt install git"
};

/// A git that would not start says why: git missing has its own words.
fn git_spawn_error(error: std::io::Error, what: &str) -> anyhow::Error {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            anyhow::anyhow!("git is not installed, so {what} cannot run. To add it: {GIT_INSTALL}")
        }
        _ => anyhow::Error::new(error).context(format!("run {what}")),
    }
}

/// True when `program` is an executable file in one of PATH's folders.
pub fn on_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        fs::metadata(dir.join(program))
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

/// The words a renderer's error starts with when its command is missing; the app then
/// leaves that renderer out of the m cycle.
pub const NOT_INSTALLED: &str = "is not installed";

/// Below this many columns difftastic's two columns wrap nearly every line, so it draws
/// one column instead, unless DFT_DISPLAY is already set.
const SIDE_BY_SIDE_MIN_WIDTH: u16 = 100;

/// Runs a renderer command inside the clone and returns its colored output.
pub fn run_renderer(dir: &Path, command: &str, width: u16) -> Result<Vec<u8>> {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(command).current_dir(dir);
    shell.env("GIT_LITERAL_PATHSPECS", "1");
    crate::syntax_theme::apply(&mut shell);
    if width < SIDE_BY_SIDE_MIN_WIDTH && std::env::var_os("DFT_DISPLAY").is_none() {
        shell.env("DFT_DISPLAY", "inline");
    }
    let output = shell.output().context("run the diff renderer")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let code = output.status.code();
    let git_error = lines
        .iter()
        .any(|line| line.starts_with("fatal:") || line.starts_with("error:"));
    if code.is_none() {
        bail!("the renderer was terminated by a signal{}", said(&lines));
    }
    let success = output.status.success()
        || (code == Some(1) && !output.stdout.is_empty() && lines.is_empty());
    if success && !git_error {
        // Some diff tools exit 1 when files differ, and a pipeline's first stage can
        // fail while its last stage exits 0. Git errors on stderr still fail the render.
        return Ok(output.stdout);
    }
    if output.stdout.is_empty() {
        match missing_program(&stderr) {
            // Every renderer needs git, so m has nothing to switch to.
            Some("git") => {
                bail!("git is not installed, so no diff can show. To add it: {GIT_INSTALL}")
            }
            Some(program) => bail!(
                "{program} {NOT_INSTALLED}, so this renderer cannot run. m switches to another one."
            ),
            None => {}
        }
    }
    let reason = if output.stdout.is_empty() && code == Some(0) {
        "the renderer printed no diff, and said".to_string()
    } else if git_error {
        "the renderer failed".to_string()
    } else {
        format!("renderer exited with {}", output.status)
    };
    bail!("{reason}:{}", said(&lines))
}

fn said(lines: &[&str]) -> String {
    match lines.is_empty() {
        true => String::new(),
        false => format!("\n{}", lines.join("\n")),
    }
}

/// The program the shell could not find, from bash's "sh: delta: command not found",
/// dash's "sh: 1: delta: not found", or git's "difft --width=94: difft: command not found".
fn missing_program(stderr: &str) -> Option<&str> {
    let before = stderr.lines().find_map(|line| {
        line.split_once(": command not found")
            .map(|(before, _)| before)
            .or_else(|| line.strip_suffix(": not found"))
    })?;
    before.rsplit([':', ' ']).find(|word| !word.is_empty())
}

/// The changed files whose diff holds `query`, ignoring case, each with the number of
/// lines that hold it, in git's order. It reads the plain diff once, so it covers files
/// no renderer has drawn yet.
fn stream_diff(dir: &Path, base: &str, head: &str) -> Result<std::process::Child> {
    let range = format!("{base}...{head}");
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &range,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| git_spawn_error(error, "git diff"))
}

fn read_diff_lines(
    dir: &Path,
    base: &str,
    head: &str,
    mut on_line: impl FnMut(&str),
) -> Result<()> {
    let mut child = stream_diff(dir, base, head)?;
    let stdout = child.stdout.take().context("read git diff output")?;
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    });
    let mut reader = BufReader::new(stdout);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .context("read git diff output")?;
        if read == 0 {
            break;
        }
        if buffer.ends_with(b"\n") {
            buffer.pop();
            if buffer.ends_with(b"\r") {
                buffer.pop();
            }
        }
        let line = String::from_utf8_lossy(&buffer);
        on_line(&line);
    }
    let status = child.wait()?;
    let stderr = errors.join().unwrap_or_default();
    if !status.success() {
        bail!("git diff failed ({status}): {}", stderr.trim());
    }
    Ok(())
}

pub fn files_with_text(
    dir: &Path,
    base: &str,
    head: &str,
    query: &str,
) -> Result<Vec<(String, usize)>> {
    let pattern = crate::find::Pattern::parse(query);
    let mut counter = DiffLineCounter::default();
    read_diff_lines(dir, base, head, |line| counter.push(line, &pattern))?;
    Ok(counter.finish())
}

/// The words of the PR's changed lines, the most used first, for the find prompt to
/// complete. Words shorter than four characters are left out; they type faster than
/// they complete.
/// One file's plain diff, which select lines turns into numbered rows.
pub fn file_diff(dir: &Path, base: &str, head: &str, paths: &[String]) -> Result<String> {
    let range = format!("{base}...{head}");
    let mut args = vec![
        "-c",
        "core.quotepath=false",
        "--literal-pathspecs",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        range.as_str(),
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    let output = git(dir, &args)?;
    ensure_success(&output, "git diff")?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn diff_words(dir: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let mut words = WordAccumulator::default();
    read_diff_lines(dir, base, head, |line| words.push(line))?;
    Ok(words.finish())
}

/// Every word find can land on in the diff: the changed lines' words first, then the
/// context lines', each group most used first.
#[cfg(test)]
fn changed_words(diff: &str) -> Vec<String> {
    let header = |line: &&str| line.starts_with("+++") || line.starts_with("---");
    let changed = diff
        .lines()
        .filter(|line| !header(line) && (line.starts_with('+') || line.starts_with('-')));
    let context = diff.lines().filter(|line| line.starts_with(' '));
    let mut words = most_used_words(changed);
    for word in most_used_words(context) {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words
}

/// The words of 4 or more characters in lines that start with a diff mark, most used
/// first.
#[cfg(test)]
fn most_used_words<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for line in lines {
        let words =
            line[1..].split(|character: char| !(character.is_alphanumeric() || character == '_'));
        for word in words.filter(|word| word.chars().count() >= 4) {
            *counts.entry(word).or_default() += 1;
        }
    }
    let mut words: Vec<(&str, usize)> = counts.into_iter().collect();
    words.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(right.0)));
    words
        .into_iter()
        .map(|(word, _)| word.to_string())
        .collect()
}

/// The path on a `diff --git` line, unquoted when Git quotes it. This is a fallback for
/// real diffs whose `---` and `+++` headers follow; those headers give the exact path.
pub(crate) fn diff_git_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if rest.starts_with('"') {
        let (old, after) = quoted_token(rest)?;
        let after = after.strip_prefix(' ')?;
        let (new, _) = match quoted_token(after) {
            Some((new, rest)) => (new, rest),
            None => (unquote_git_path(after), ""),
        };
        return Some(
            new.strip_prefix("b/")
                .or_else(|| old.strip_prefix("a/"))
                .unwrap_or(&new)
                .to_string(),
        );
    }
    let (_, new) = rest.rsplit_once(" b/")?;
    Some(new.to_string())
}

fn quoted_token(text: &str) -> Option<(String, &str)> {
    if !text.starts_with('"') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => {
                let token = &text[..=index];
                return Some((unquote_git_path(token), &text[index + 1..]));
            }
            _ => index += 1,
        }
    }
    None
}

/// Git's C-style quoted path, such as `"a/caf\303\251.rs"`, as its actual text.
pub(crate) fn unquote_git_path(value: &str) -> String {
    if !value.starts_with('"') || !value.ends_with('"') || value.len() < 2 {
        return value.to_string();
    }
    let inner = &value.as_bytes()[1..value.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut index = 0;
    while index < inner.len() {
        if inner[index] != b'\\' {
            out.push(inner[index]);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&escaped) = inner.get(index) else {
            break;
        };
        index += 1;
        match escaped {
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(10),
            b'r' => out.push(13),
            b't' => out.push(9),
            b'v' => out.push(11),
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b'0'..=b'7' => {
                let mut byte = u32::from(escaped - b'0');
                let mut digits = 1;
                while digits < 3
                    && inner
                        .get(index)
                        .is_some_and(|next| (b'0'..=b'7').contains(next))
                {
                    byte = byte * 8 + u32::from(inner[index] - b'0');
                    index += 1;
                    digits += 1;
                }
                out.push(byte as u8);
            }
            other => out.push(other),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `--- a/path` or `+++ b/path`: outer Some when the line is a marker, inner None for
/// `/dev/null`.
pub(crate) fn diff_marker_path(line: &str, marker: &str, prefix: &str) -> Option<Option<String>> {
    let value = line.strip_prefix(marker)?;
    let value = value.strip_suffix('\t').unwrap_or(value);
    if value == "/dev/null" {
        return Some(None);
    }
    let path = unquote_git_path(value);
    Some(Some(path.strip_prefix(prefix).unwrap_or(&path).to_string()))
}

/// Each changed file's path, from the diff headers, with quoted paths unquoted. The
/// hunk content is not mistaken for headers.
#[cfg(test)]
fn diff_paths(diff: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut old = None;
    let mut headers = false;
    for line in diff.lines() {
        if let Some(path) = diff_git_path(line) {
            paths.push(path);
            old = None;
            headers = true;
            continue;
        }
        if headers {
            if let Some(found) = diff_marker_path(line, "--- ", "a/") {
                old = found;
                continue;
            }
            if let Some(found) = diff_marker_path(line, "+++ ", "b/") {
                let path = found.or_else(|| old.take());
                match (paths.last_mut(), path) {
                    (Some(last), Some(path)) => *last = path,
                    (None, Some(path)) => paths.push(path),
                    _ => {}
                }
                headers = false;
                continue;
            }
            if line.starts_with("@@")
                || line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with(' ')
            {
                headers = false;
            }
        }
    }
    paths
}

/// Each changed file's path, file name and folder names, so find completes them too.
/// They come after the code words: those hold no dot or slash, so typing one picks a
/// file name.
#[cfg(test)]
fn file_names(diff: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for path in diff_paths(diff) {
        let pieces = std::iter::once(path.as_str()).chain(path.split('/'));
        for piece in pieces.filter(|piece| piece.chars().count() >= 3) {
            if !names.iter().any(|name| name == piece) {
                names.push(piece.to_string());
            }
        }
    }
    names
}

#[derive(Default)]
struct DiffLineCounter {
    found: Vec<(String, usize)>,
    old: Option<String>,
    headers: bool,
}

impl DiffLineCounter {
    fn push(&mut self, line: &str, pattern: &crate::find::Pattern) {
        if let Some(path) = diff_git_path(line) {
            self.found.push((path, 0));
            self.old = None;
            self.headers = true;
            return;
        }
        if self.headers {
            if let Some(found_old) = diff_marker_path(line, "--- ", "a/") {
                self.old = found_old;
                return;
            }
            if let Some(found_new) = diff_marker_path(line, "+++ ", "b/") {
                if let Some((path, _)) = self.found.last_mut()
                    && let Some(actual) = found_new.or_else(|| self.old.take())
                {
                    *path = actual;
                }
                self.headers = false;
                return;
            }
            if line.starts_with("@@")
                || line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with(' ')
            {
                self.headers = false;
            } else {
                return;
            }
        }
        if pattern.matches_raw(line)
            && let Some((_, count)) = self.found.last_mut()
        {
            *count += 1;
        }
    }

    fn finish(mut self) -> Vec<(String, usize)> {
        self.found.retain(|(_, count)| *count > 0);
        self.found
    }
}

#[derive(Default)]
struct WordAccumulator {
    changed: HashMap<String, usize>,
    context: HashMap<String, usize>,
    paths: Vec<String>,
    old: Option<String>,
    headers: bool,
}

impl WordAccumulator {
    fn push(&mut self, line: &str) {
        if let Some(path) = diff_git_path(line) {
            self.paths.push(path);
            self.old = None;
            self.headers = true;
            return;
        }
        if self.headers {
            if let Some(found_old) = diff_marker_path(line, "--- ", "a/") {
                self.old = found_old;
                return;
            }
            if let Some(found_new) = diff_marker_path(line, "+++ ", "b/") {
                if let Some(path) = self.paths.last_mut()
                    && let Some(actual) = found_new.or_else(|| self.old.take())
                {
                    *path = actual;
                }
                self.headers = false;
                return;
            }
            if line.starts_with("@@")
                || line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with(' ')
            {
                self.headers = false;
            } else {
                return;
            }
        }
        let (map, text) = match line.as_bytes().first() {
            Some(b'+' | b'-') => (&mut self.changed, &line[1..]),
            Some(b' ') => (&mut self.context, &line[1..]),
            _ => return,
        };
        let words =
            text.split(|character: char| !(character.is_alphanumeric() || character == '_'));
        for word in words.filter(|word| word.chars().count() >= 4) {
            match map.get_mut(word) {
                Some(count) => *count += 1,
                None => {
                    map.insert(word.to_string(), 1);
                }
            }
        }
    }

    fn finish(self) -> Vec<String> {
        let ordered = |counts: HashMap<String, usize>| -> Vec<String> {
            let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
            entries.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
            entries.into_iter().map(|(word, _)| word).collect()
        };
        let mut words = ordered(self.changed);
        for word in ordered(self.context) {
            if !words.contains(&word) {
                words.push(word);
            }
        }
        for path in self.paths {
            let pieces = std::iter::once(path.as_str()).chain(path.split('/'));
            for piece in pieces.filter(|piece| piece.chars().count() >= 3) {
                if !words.iter().any(|name| name == piece) {
                    words.push(piece.to_string());
                }
            }
        }
        words
    }
}

#[cfg(test)]
fn count_lines_with(diff: &str, pattern: &crate::find::Pattern) -> Vec<(String, usize)> {
    let mut found: Vec<(String, usize)> = Vec::new();
    let mut old = None;
    let mut headers = false;
    for line in diff.lines() {
        if let Some(path) = diff_git_path(line) {
            found.push((path, 0));
            old = None;
            headers = true;
            continue;
        }
        if headers {
            if let Some(found_old) = diff_marker_path(line, "--- ", "a/") {
                old = found_old;
                continue;
            }
            if let Some(found_new) = diff_marker_path(line, "+++ ", "b/") {
                if let Some((path, _)) = found.last_mut()
                    && let Some(actual) = found_new.or_else(|| old.take())
                {
                    *path = actual;
                }
                headers = false;
                continue;
            }
            if line.starts_with("@@")
                || line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with(' ')
            {
                headers = false;
            } else {
                continue;
            }
        }
        if pattern.matches_raw(line)
            && let Some((_, count)) = found.last_mut()
        {
            *count += 1;
        }
    }
    found.retain(|(_, count)| *count > 0);
    found
}

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| git_spawn_error(error, &format!("git {}", args.first().unwrap_or(&""))))
}

fn ensure_success(output: &Output, what: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!("{what} failed ({}): {}", output.status, stderr.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clone_of(dir: &Path, repo: &str) {
        fs::create_dir_all(dir).unwrap();
        let url = format!("https://github.com/{repo}.git");
        for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
            assert!(git(dir, args).unwrap().status.success());
        }
    }

    #[test]
    fn find_clone_searches_every_workspace_folder_in_order() {
        let base = std::env::temp_dir().join(format!("revu-find-{}", std::process::id()));
        let (work, side) = (base.join("work"), base.join("side"));
        clone_of(&work.join("other"), "acme/other");
        clone_of(&side.join("tool"), "acme/tool");
        clone_of(&side.join("renamed"), "acme/lib");
        let folders = [work.clone(), side.clone()];
        let found = |repo| match find_clone(&folders, repo).unwrap() {
            CloneLookup::Found(dir) => Some(dir),
            _ => None,
        };
        assert_eq!(
            found("acme/tool"),
            Some(side.join("tool")),
            "by name, second folder"
        );
        assert_eq!(found("acme/lib"), Some(side.join("renamed")), "by origin");
        assert!(
            matches!(
                find_clone(&folders, "acme/new").unwrap(),
                CloneLookup::Missing(dir) if dir == work.join("new")
            ),
            "a new clone goes into the first folder"
        );
        clone_of(&work.join("tool"), "acme/tool");
        assert_eq!(
            found("acme/tool"),
            Some(work.join("tool")),
            "the first folder wins"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn clones_in_lists_the_github_repo_of_each_clone() {
        let base = std::env::temp_dir().join(format!("revu-clones-{}", std::process::id()));
        let (work, side) = (base.join("work"), base.join("side"));
        clone_of(&work.join("renamed"), "Acme/Lib");
        clone_of(&side.join("tool"), "acme/tool");
        clone_of(&side.join("again"), "acme/tool");
        fs::create_dir_all(side.join("notes")).unwrap();
        let folders = [work, side, base.join("missing")];
        assert_eq!(clones_in(&folders), ["acme/lib", "acme/tool"]);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn file_names_give_the_path_the_name_and_each_folder() {
        let diff = "diff --git a/src/app/main.rs b/src/app/main.rs\n+x\ndiff --git a/src/lib.rs b/src/lib.rs\n";
        assert_eq!(
            file_names(diff),
            [
                "src/app/main.rs",
                "src",
                "app",
                "main.rs",
                "src/lib.rs",
                "lib.rs"
            ]
        );
    }

    #[test]
    fn changed_words_come_first_then_the_context_most_used_first() {
        let diff = "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -1 +1 @@ header_word\n\
                    +invoice = make_invoice(invoice)\n-old_name\n unchanged_context invoice\n";
        assert_eq!(
            changed_words(diff),
            ["invoice", "make_invoice", "old_name", "unchanged_context"]
        );
    }

    #[test]
    fn diff_matches_count_per_file_by_the_new_path() {
        let diff = "diff --git a/a.py b/a.py\n+Invoice one\n-invoice two\n x\n\
                    diff --git a/old.py b/new.py\n+nothing here\n\
                    diff --git a/c.py b/c.py\n+an INVOICE\n";
        assert_eq!(
            count_lines_with(diff, &crate::find::Pattern::parse("invoice")),
            [("a.py".to_string(), 2), ("c.py".to_string(), 1)]
        );
    }

    #[test]
    fn remotes_normalize_across_protocols() {
        for url in [
            "git@github.com:Acme/App.git",
            "https://github.com/acme/app",
            "https://github.com/acme/app.git/",
            "ssh://git@github.com/acme/app.git",
        ] {
            assert_eq!(
                github_repo_of_remote(url).as_deref(),
                Some("acme/app"),
                "{url}"
            );
        }
        assert_eq!(github_repo_of_remote("git@gitlab.com:acme/app.git"), None);
    }

    #[test]
    fn quoting_keeps_hostile_names_as_text() {
        let quoted = shell_quote("it's $(touch pwned) `x`.md");
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s {quoted}"))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "it's $(touch pwned) `x`.md"
        );
    }

    #[test]
    fn template_fills_every_placeholder() {
        let command = fill_template(
            "git diff {base}...{head} -- {paths} --width={width}",
            &[
                ("base", shell_quote("b1")),
                ("head", shell_quote("h2")),
                (
                    "paths",
                    format!("{} {}", shell_quote("old name"), shell_quote("new")),
                ),
                ("width", "80".to_string()),
            ],
        );
        assert_eq!(
            command,
            "git diff 'b1'...'h2' -- 'old name' 'new' --width=80"
        );
    }

    #[test]
    fn name_status_maps_renames_new_to_old() {
        let output = b"M\0a.md\0R087\0old/b.md\0new/b.md\0A\0c.md\0C100\0x.md\0y.md\0";
        let renames = parse_renames(output);
        assert_eq!(renames.len(), 2);
        assert_eq!(renames["new/b.md"], "old/b.md");
        assert_eq!(renames["y.md"], "x.md");
    }

    #[test]
    fn home_expands_only_at_the_start() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            expand_home("~/Workspace"),
            PathBuf::from(&home).join("Workspace")
        );
        assert_eq!(expand_home("/tmp/~x"), PathBuf::from("/tmp/~x"));
    }

    #[test]
    fn a_file_without_bat_comes_back_numbered() {
        assert_eq!(numbered("a\nb\n"), b"1 a\n2 b\n");
    }

    #[test]
    fn a_missing_renderer_command_says_so_and_narrow_difftastic_goes_inline() {
        let dir = std::env::temp_dir();
        let error = run_renderer(&dir, "no-such-renderer-xyz", 200)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("no-such-renderer-xyz is not installed"),
            "{error}"
        );
        assert_eq!(
            missing_program("x --width=94: difft: command not found\nfatal: external diff died"),
            Some("difft")
        );
        // dash, the sh of Debian and Ubuntu, words it differently.
        assert_eq!(missing_program("sh: 1: delta: not found"), Some("delta"));
        assert_eq!(
            missing_program("x --width=94: 1: difft: not found\nfatal: external diff died"),
            Some("difft")
        );
        assert_eq!(missing_program("error: path not found in the tree"), None);
        let narrow = run_renderer(&dir, "printf \"$DFT_DISPLAY\"", 60).unwrap();
        if std::env::var_os("DFT_DISPLAY").is_none() {
            assert_eq!(narrow, b"inline");
        }
    }

    #[test]
    fn renderer_output_survives_a_nonzero_exit() {
        let dir = std::env::temp_dir();
        assert_eq!(
            run_renderer(&dir, "printf diff; exit 1", 200).unwrap(),
            b"diff"
        );
        assert!(
            run_renderer(&dir, "echo broken >&2; exit 2", 200)
                .unwrap_err()
                .to_string()
                .contains("broken")
        );
    }

    #[test]
    fn a_pipeline_that_fails_says_what_the_shell_printed_to_stderr() {
        let dir = std::env::temp_dir();
        // `sh` reports the last command's status, so a failed first stage reads as success.
        let error = run_renderer(&dir, "echo 'fatal: bad revision' >&2 | cat", 200)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("the renderer printed no diff"), "{error}");
        assert!(error.contains("fatal: bad revision"), "{error}");
        // An empty diff prints nothing and says nothing, so it stays an empty diff.
        assert!(run_renderer(&dir, "true", 200).unwrap().is_empty());
    }

    #[test]
    fn grep_record_splits_on_nul_and_keeps_colons_in_text() {
        let hit = parse_grep_record(b"abc:src/a.rs\x0012\x00let x: u8 = 1;", "abc:");
        let expected = GrepHit {
            path: "src/a.rs".to_string(),
            line: 12,
            text: "let x: u8 = 1;".to_string(),
        };
        assert_eq!(hit, Some(expected));
        assert_eq!(parse_grep_record(b"other:src/a.rs\x001\x00x", "abc:"), None);
    }

    #[test]
    fn definitions_finds_where_a_name_is_defined_not_where_it_is_called() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let head = String::from_utf8(git(dir, &["rev-parse", "HEAD"]).unwrap().stdout).unwrap();
        let (hits, capped) = definitions(dir, head.trim(), "parse_grep_record", &[]).unwrap();
        assert!(!capped);
        let places: Vec<(&str, &str)> = hits
            .iter()
            .map(|hit| (hit.path.as_str(), hit.text.as_str()))
            .collect();
        assert_eq!(
            places,
            [(
                "src/repo.rs",
                "pub fn parse_grep_record(record: &[u8], prefix: &str) -> Option<GrepHit> {"
            )]
        );
    }

    #[test]
    fn quiet_changes_names_the_files_whose_code_stayed() {
        let dir = temp_dir("quiet");
        run_git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.py"), "x = 1  # a\n").unwrap();
        fs::write(dir.join("b.py"), "x = 1\n").unwrap();
        let base = commit_all(&dir, "base");
        fs::write(dir.join("a.py"), "x = 1  # b\n").unwrap();
        fs::write(dir.join("b.py"), "x = 2\n").unwrap();
        fs::write(dir.join("new.py"), "# new\n").unwrap();
        let head = commit_all(&dir, "head");
        let paths = ["a.py", "b.py", "new.py"].map(str::to_string);
        let quiet = quiet_changes(&dir, &base, &head, &paths).unwrap();
        assert_eq!(
            quiet,
            HashMap::from([("a.py".to_string(), QuietChange::Comments)])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_reads_many_files_at_once_and_skips_missing_ones() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let paths = [
            "Cargo.toml".to_string(),
            "no/such.rs".to_string(),
            "LICENSE".to_string(),
        ];
        let files = read_files(dir, "HEAD", &paths).unwrap();
        let names: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(names, ["Cargo.toml", "LICENSE"]);
        assert!(files[0].1.contains("[package]"));
    }

    #[test]
    fn find_in_repo_keeps_the_anchors_of_a_find() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let head = String::from_utf8(git(dir, &["rev-parse", "HEAD"]).unwrap().stdout).unwrap();
        let hits = find_in_repo(dir, head.trim(), "^[package]$").unwrap();
        let paths: Vec<&str> = hits.iter().map(|hit| hit.path.as_str()).collect();
        assert_eq!(
            paths,
            ["Cargo.toml"],
            "only the line that is just [package]"
        );
    }

    #[test]
    fn grep_stops_at_the_hit_limit() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let head = String::from_utf8(git(dir, &["rev-parse", "HEAD"]).unwrap().stdout).unwrap();
        // An empty pattern matches every line, far more than the limit.
        assert_eq!(grep(dir, head.trim(), "").unwrap().len(), MAX_GREP_HITS);
    }

    #[test]
    fn grep_finds_text_in_a_real_commit_and_reports_no_match_as_empty() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let head = String::from_utf8(git(dir, &["rev-parse", "HEAD"]).unwrap().stdout).unwrap();
        let head = head.trim();
        let hits = grep(dir, head, "[package]").unwrap();
        assert!(hits.iter().any(|hit| hit.path == "Cargo.toml"));
        // Joined at run time, so the searched text never appears in this file at HEAD.
        let absent = ["zz", "no-such-text", "zz"].join("-");
        assert!(grep(dir, head, &absent).unwrap().is_empty());
        assert!(
            show_file(dir, head, "Cargo.toml")
                .unwrap()
                .contains("[package]")
        );
    }

    #[test]
    fn a_pr_worktree_opens_the_head_and_keeps_your_changes() {
        let scratch = std::env::temp_dir().join(format!("revu-worktree-{}", std::process::id()));
        let clone = scratch.join("clone");
        let root = scratch.join("worktrees");
        fs::create_dir_all(&clone).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let output = git(dir, args).unwrap();
            ensure_success(&output, "git").unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        run(&clone, &["init", "-q", "-b", "main"]);
        for text in ["one", "two"] {
            fs::write(clone.join("file.txt"), text).unwrap();
            run(&clone, &["add", "file.txt"]);
            run(
                &clone,
                &[&commit[..], &["commit", "-q", "-m", text]].concat(),
            );
        }
        let head = run(&clone, &["rev-parse", "HEAD"]);
        let older = run(&clone, &["rev-parse", "HEAD~1"]);
        run(&clone, &["checkout", "-q", "--detach", &older]);
        let pr = crate::model::PrRef {
            repo: "acme/app".to_string(),
            number: 7,
        };

        let (dir, kept) = pr_worktree(&root, &clone, &pr, &head).unwrap();
        assert_eq!(dir, root.join("acme/app/7"));
        assert_eq!(kept, None);
        assert_eq!(fs::read_to_string(dir.join("file.txt")).unwrap(), "two");
        assert_eq!(
            run(&clone, &["rev-parse", "HEAD"]),
            older,
            "the clone stays put"
        );
        assert_eq!(
            pr_worktree(&root, &clone, &pr, &head).unwrap(),
            (dir.clone(), None)
        );

        // The PR moves while you have edits in the worktree: they stay.
        fs::write(dir.join("file.txt"), "mine").unwrap();
        let kept = pr_worktree(&root, &clone, &pr, &older).unwrap().1;
        assert_eq!(kept, Some(head[..7].to_string()));
        assert_eq!(fs::read_to_string(dir.join("file.txt")).unwrap(), "mine");

        // Without edits, it follows the PR.
        run(&dir, &["checkout", "-q", "--", "file.txt"]);
        assert_eq!(pr_worktree(&root, &clone, &pr, &older).unwrap().1, None);
        assert_eq!(fs::read_to_string(dir.join("file.txt")).unwrap(), "one");

        // A worktree folder you deleted comes back.
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pr_worktree(&root, &clone, &pr, &head).unwrap().1, None);
        assert_eq!(fs::read_to_string(dir.join("file.txt")).unwrap(), "two");
        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn the_clone_says_which_branch_it_is_on_when_not_at_the_pr() {
        let dir = std::env::temp_dir().join(format!("revu-elsewhere-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let output = git(&dir, args).unwrap();
            ensure_success(&output, "git").unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        for message in ["one", "two"] {
            run(&[
                &commit[..],
                &["commit", "-q", "--allow-empty", "-m", message],
            ]
            .concat());
        }
        let head = run(&["rev-parse", "HEAD"]);
        let older = run(&["rev-parse", "HEAD~1"]);
        assert_eq!(checked_out_elsewhere(&dir, &head), None);
        assert_eq!(
            checked_out_elsewhere(&dir, &older),
            Some("main".to_string())
        );
        run(&["checkout", "-q", "--detach", &older]);
        assert_eq!(
            checked_out_elsewhere(&dir, &head),
            Some(older[..7].to_string())
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            checked_out_elsewhere(&dir, &head),
            None,
            "no clone, no warning"
        );
    }

    #[test]
    fn the_word_renderer_diffs_a_path_with_a_space_and_a_quote() {
        let dir = std::env::temp_dir().join(format!("revu-quote-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = "docs/it's a file.md";
        fs::create_dir_all(dir.join("docs")).unwrap();
        let run = |args: &[&str]| {
            let output = git(&dir, args).unwrap();
            ensure_success(&output, "git").unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        run(&["init", "-q"]);
        let commit = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        fs::write(dir.join(path), "the old words\n").unwrap();
        run(&["add", "."]);
        run(&[&commit[..], &["commit", "-q", "-m", "one"]].concat());
        let base = run(&["rev-parse", "HEAD"]);
        fs::write(dir.join(path), "the new words\n").unwrap();
        run(&[&commit[..], &["commit", "-q", "-am", "two"]].concat());
        let head = run(&["rev-parse", "HEAD"]);

        let template = "git diff --word-diff=plain {base}...{head} -- {paths}";
        let values = [
            ("base", shell_quote(&base)),
            ("head", shell_quote(&head)),
            ("paths", shell_quote(path)),
        ];
        let output = run_renderer(&dir, &fill_template(template, &values), 200).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("[-old-]{+new+}")
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("revu-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = git(dir, args).unwrap();
        ensure_success(&output, "git").unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit_all(dir: &Path, message: &str) -> String {
        run_git(dir, &["add", "."]);
        run_git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
        run_git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn file_diff_and_renderers_keep_literal_paths() {
        let dir = temp_dir("literal");
        run_git(&dir, &["init", "-q", "-b", "main"]);
        for name in [
            "a.txt",
            "[ab].txt",
            "foo*.txt",
            "foo1.txt",
            ":(literal)z.txt",
        ] {
            fs::write(dir.join(name), "old value\n").unwrap();
        }
        let base = commit_all(&dir, "base");
        for name in [
            "a.txt",
            "[ab].txt",
            "foo*.txt",
            "foo1.txt",
            ":(literal)z.txt",
        ] {
            fs::write(dir.join(name), "new value\n").unwrap();
        }
        let head = commit_all(&dir, "head");

        for name in ["[ab].txt", ":(literal)z.txt"] {
            let diff = file_diff(&dir, &base, &head, &[name.to_string()]).unwrap();
            assert!(diff.contains(&format!("b/{name}")), "{diff}");
            assert!(!diff.contains("a.txt"), "{diff}");
            let template = "git --literal-pathspecs -c core.quotepath=false diff --word-diff=plain {base}...{head} -- {paths}";
            let values = [
                ("base", shell_quote(&base)),
                ("head", shell_quote(&head)),
                ("paths", shell_quote(name)),
            ];
            let rendered = run_renderer(&dir, &fill_template(template, &values), 200).unwrap();
            let rendered = String::from_utf8_lossy(&rendered);
            assert!(rendered.contains(name), "{rendered}");
            assert!(!rendered.contains("a.txt"), "{rendered}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_base_is_the_shared_commit_when_the_base_advances() {
        let dir = temp_dir("merge-base");
        run_git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let shared = commit_all(&dir, "shared");
        run_git(&dir, &["checkout", "-q", "-b", "feature"]);
        fs::write(dir.join("a.txt"), "one\ntwo\nfeature\n").unwrap();
        let head = commit_all(&dir, "feature");
        run_git(&dir, &["checkout", "-q", "main"]);
        fs::write(dir.join("a.txt"), "top\none\ntwo\nthree\n").unwrap();
        let base_tip = commit_all(&dir, "main moves");
        assert_eq!(merge_base(&dir, &base_tip, &head).unwrap(), shared);
        assert_ne!(base_tip, shared);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_pr_does_not_move_tracking_refs_or_fetch_head() {
        let scratch = temp_dir("fetch-refmap");
        let remote = scratch.join("remote.git");
        let seed = scratch.join("seed");
        let work = scratch.join("work");
        fs::create_dir_all(&remote).unwrap();
        fs::create_dir_all(&seed).unwrap();
        run_git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        run_git(&seed, &["init", "-q", "-b", "main"]);
        fs::write(seed.join("a.txt"), "one\n").unwrap();
        let old = commit_all(&seed, "one");
        run_git(&seed, &["branch", "feature"]);
        run_git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&seed, &["push", "-q", "origin", "main", "feature"]);
        run_git(&seed, &["push", "-q", "origin", "feature:refs/pull/7/head"]);
        run_git(
            &scratch,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        let origin_main = run_git(&work, &["rev-parse", "refs/remotes/origin/main"]);
        assert_eq!(origin_main, old);

        run_git(&seed, &["checkout", "-q", "feature"]);
        fs::write(seed.join("a.txt"), "two\n").unwrap();
        let head = commit_all(&seed, "two");
        run_git(&seed, &["push", "-q", "origin", "feature"]);
        run_git(&seed, &["push", "-q", "origin", "feature:refs/pull/7/head"]);
        run_git(&seed, &["checkout", "-q", "main"]);
        fs::write(seed.join("base.txt"), "base\n").unwrap();
        let base_tip = commit_all(&seed, "base moves");
        run_git(&seed, &["push", "-q", "origin", "main"]);

        fetch_pr(&work, 7, "main", &base_tip, &head).unwrap();
        assert_eq!(
            run_git(&work, &["rev-parse", "refs/remotes/origin/main"]),
            old,
            "the user's tracking ref stays put"
        );
        assert_eq!(
            run_git(&work, &["rev-parse", "refs/revu/pr/7/base"]),
            base_tip
        );
        assert_eq!(run_git(&work, &["rev-parse", "refs/revu/pr/7/head"]), head);
        assert!(
            !work.join(".git/FETCH_HEAD").exists(),
            "FETCH_HEAD is not written"
        );
        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn unusual_paths_keep_their_exact_identity() {
        let dir = temp_dir("paths");
        run_git(&dir, &["init", "-q", "-b", "main"]);
        let paths = ["café.rs", "sp ace.rs", "we\"ird.rs", "new\nline.rs"];
        for path in paths {
            fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            fs::write(dir.join(path), "old line\n").unwrap();
        }
        fs::create_dir_all(dir.join("x b")).unwrap();
        fs::write(dir.join("x b/y.rs"), "old line\n").unwrap();
        let base = commit_all(&dir, "base");
        for path in paths.iter().chain(["x b/y.rs"].iter()) {
            fs::write(dir.join(path), "needle once\n").unwrap();
        }
        let head = commit_all(&dir, "head");

        let found = files_with_text(&dir, &base, &head, "needle").unwrap();
        let found_paths: Vec<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
        let expected = [
            "café.rs",
            "sp ace.rs",
            "we\"ird.rs",
            "new\nline.rs",
            "x b/y.rs",
        ];
        for path in expected {
            assert!(found_paths.contains(&path), "{found_paths:?}");
        }
        assert_eq!(found.len(), expected.len(), "{found:?}");
        for path in expected {
            assert_eq!(show_file(&dir, &head, path).unwrap(), "needle once\n");
        }
        let hits = grep(&dir, &head, "needle").unwrap();
        assert_eq!(hits.len(), expected.len(), "{hits:?}");
        for path in expected {
            assert!(hits.iter().any(|hit| hit.path == path), "{hits:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_diff_headers_parse_to_the_actual_path() {
        let diff = "diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n\
                    --- \"a/caf\\303\\251.rs\"\n+++ \"b/caf\\303\\251.rs\"\n\
                    @@ -1 +1 @@\n-old\n+new\n\
                    diff --git a/x b/y.rs b/x b/y.rs\n\
                    --- a/x b/y.rs\n+++ b/x b/y.rs\n+needle\n";
        assert_eq!(file_names(diff), ["café.rs", "x b/y.rs", "x b", "y.rs"]);
        assert_eq!(
            count_lines_with(diff, &crate::find::Pattern::parse("needle")),
            [("x b/y.rs".to_string(), 1)]
        );
        assert_eq!(unquote_git_path("\"a/tab\\tname.rs\""), "a/tab\tname.rs");
    }

    #[test]
    fn renderer_rejects_partial_output_from_failed_processes() {
        let dir = std::env::temp_dir();
        for command in [
            "printf partial; echo 'fatal: external diff died' >&2; exit 128",
            "printf partial; echo 'fatal: bad revision' >&2",
            "printf partial; (echo 'error: bad revision' >&2) | cat",
            "printf partial; kill -SEGV $$",
        ] {
            let error = run_renderer(&dir, command, 200).unwrap_err().to_string();
            assert!(
                error.contains("bad revision")
                    || error.contains("external diff")
                    || error.contains("signal"),
                "{command}: {error}"
            );
        }
        assert_eq!(
            run_renderer(&dir, "printf diff; exit 1", 200).unwrap(),
            b"diff"
        );
        assert!(run_renderer(&dir, "true", 200).unwrap().is_empty());
    }

    #[test]
    #[ignore]
    fn performance_workloads() {
        use std::time::Instant;
        for (label, count) in [("small", 10_usize), ("medium", 100), ("large", 1000)] {
            let dir = temp_dir(&format!("bench-{label}"));
            run_git(&dir, &["init", "-q", "-b", "main"]);
            for index in 0..count {
                let folder = dir.join(format!("dir{}", index % 10));
                fs::create_dir_all(&folder).unwrap();
                fs::write(
                    folder.join(format!("file{index}.txt")),
                    format!("old line {index}\ncommon context\n"),
                )
                .unwrap();
            }
            let base = commit_all(&dir, "base");
            for index in 0..count {
                let folder = dir.join(format!("dir{}", index % 10));
                fs::write(
                    folder.join(format!("file{index}.txt")),
                    format!("needle streaming change {index}\ncommon context\n"),
                )
                .unwrap();
            }
            let head = commit_all(&dir, "head");
            let started = Instant::now();
            let streamed = files_with_text(&dir, &base, &head, "needle").unwrap();
            let files_stream_ms = started.elapsed().as_secs_f64() * 1000.0;
            let started = Instant::now();
            let output = git(
                &dir,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &format!("{base}...{head}"),
                ],
            )
            .unwrap();
            let diff = String::from_utf8_lossy(&output.stdout);
            let buffered = count_lines_with(&diff, &crate::find::Pattern::parse("needle"));
            let files_buffered_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(streamed, buffered);
            let started = Instant::now();
            let streamed_words = diff_words(&dir, &base, &head).unwrap();
            let words_stream_ms = started.elapsed().as_secs_f64() * 1000.0;
            let started = Instant::now();
            let output = git(
                &dir,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &format!("{base}...{head}"),
                ],
            )
            .unwrap();
            let diff = String::from_utf8_lossy(&output.stdout);
            let old_words = {
                let mut words = changed_words(&diff);
                for name in file_names(&diff) {
                    if !words.contains(&name) {
                        words.push(name);
                    }
                }
                words
            };
            let words_buffered_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(streamed_words, old_words);
            let started = Instant::now();
            let first = "dir0/file0.txt".to_string();
            let _ = file_diff(&dir, &base, &head, &[first]).unwrap();
            let file_diff_ms = started.elapsed().as_secs_f64() * 1000.0;
            println!(
                "{label}: files={count} find_stream={files_stream_ms:.2}ms find_buffered={files_buffered_ms:.2}ms words_stream={words_stream_ms:.2}ms words_buffered={words_buffered_ms:.2}ms file_diff={file_diff_ms:.2}ms"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
