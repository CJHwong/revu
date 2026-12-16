//! Stacked PRs: a PR whose base branch is another open PR's head sits on top of it.
//! The links come from branch names only, inside one repo.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{self, PrSummary, ReviewState};

/// A repo's open PRs for stack links, and whether GitHub returned every page.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenLinks {
    pub links: Vec<Link>,
    pub complete: bool,
}

/// One open PR, with only what linking and the Stack card need.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub number: u64,
    pub title: String,
    pub base: String,
    pub head: String,
    /// The head lives in a fork. Its branch name says nothing about this repo's
    /// branches, so no PR here can sit on top of it.
    pub cross_repo: bool,
    pub is_draft: bool,
    pub review: ReviewState,
    /// How many PRs it sits on inside its stack, 0 for the bottom one. Only `trees`
    /// sets it.
    pub depth: usize,
}

impl Link {
    pub fn from_summary(pr: &PrSummary) -> Link {
        Link {
            number: pr.number,
            title: pr.title.clone(),
            base: pr.base.clone(),
            head: pr.head.clone(),
            cross_repo: pr.cross_repo,
            is_draft: pr.is_draft,
            review: pr.review,
            depth: 0,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLinks {
    page_info: RawPageInfo,
    nodes: Vec<RawLink>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLink {
    number: u64,
    title: String,
    base_ref_name: String,
    head_ref_name: String,
    is_cross_repository: bool,
    is_draft: bool,
    review_decision: Option<String>,
}

/// One page of a repo's open PRs, and the cursor of the next page when there is one.
pub fn parse_links_page(pull_requests: &Value) -> Result<(Vec<Link>, Option<String>)> {
    let raw: RawLinks =
        serde_json::from_value(pull_requests.clone()).context("parse the open PRs")?;
    let next = match (raw.page_info.has_next_page, raw.page_info.end_cursor) {
        (false, _) => None,
        (true, Some(cursor)) => Some(cursor),
        (true, None) => {
            anyhow::bail!("GitHub returned no cursor for the next page of open pull requests")
        }
    };
    let links = raw
        .nodes
        .into_iter()
        .map(|node| Link {
            number: node.number,
            title: node.title,
            base: node.base_ref_name,
            head: node.head_ref_name,
            cross_repo: node.is_cross_repository,
            is_draft: node.is_draft,
            review: model::review_state(node.review_decision.as_deref()),
            depth: 0,
        })
        .collect();
    Ok((links, next))
}

/// Two or more PRs in one repo, each based on another one of them except the bottom.
#[derive(Debug, Clone, PartialEq)]
pub struct Stack {
    /// The branch the bottom PR merges into.
    pub root: String,
    /// Bottom first, then depth first: each branch whole before the next.
    pub members: Vec<Link>,
}

impl Stack {
    /// The PR's place in the stack, counted from 1 at the bottom.
    pub fn position(&self, number: u64) -> Option<usize> {
        self.members
            .iter()
            .position(|member| member.number == number)
            .map(|index| index + 1)
    }

    pub fn bottom(&self) -> u64 {
        self.members[0].number
    }

    pub fn depths(&self) -> Vec<usize> {
        self.members.iter().map(|member| member.depth).collect()
    }

    /// What goes before each member's title: a rail for every fork under it. The
    /// first PR of a branch gets `├`, or `└` on the last branch; the PRs above it on
    /// the same branch get `│`, or a blank on the last branch. A straight chain has
    /// no fork, so it shows no marks.
    pub fn marks(&self) -> Vec<String> {
        let depths = self.depths();
        // Depth first, a member's parent is the nearest earlier one a step shallower.
        let parents: Vec<Option<usize>> = (0..depths.len())
            .map(|index| {
                (0..index)
                    .rev()
                    .find(|&earlier| depths[earlier] + 1 == depths[index])
            })
            .collect();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); depths.len()];
        for (index, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(index);
            }
        }
        (0..depths.len())
            .map(|index| rails(index, &parents, &children))
            .collect()
    }
}

impl Stack {
    /// The rails in the blank line below each member: the ones still open, and a new
    /// bar under a fork, which leads into its first branch.
    pub fn rails_below(&self) -> Vec<String> {
        let depths = self.depths();
        self.marks()
            .iter()
            .enumerate()
            .map(|(index, mark)| {
                let forks = children(&depths, index).len() > 1;
                format!("{}{}", rail(mark), if forks { "│  " } else { "" })
            })
            .collect()
    }
}

/// The rails that run on below a member's title, through its other lines: a branch
/// still open keeps its bar, a branch that started here or ended goes blank.
pub fn rail(mark: &str) -> String {
    mark.chars()
        .map(|glyph| match glyph {
            '├' | '│' => '│',
            _ => ' ',
        })
        .collect()
}

/// The rails of one member, outermost fork first.
fn rails(index: usize, parents: &[Option<usize>], children: &[Vec<usize>]) -> String {
    // Each fork under the member, with the child that starts the member's branch.
    let mut forks = Vec::new();
    let mut child = index;
    while let Some(parent) = parents[child] {
        if children[parent].len() > 1 {
            forks.push((parent, child));
        }
        child = parent;
    }
    forks.reverse();
    let innermost = forks.len().saturating_sub(1);
    forks
        .iter()
        .enumerate()
        .map(|(level, &(fork, branch))| {
            let last = children[fork].last() == Some(&branch);
            let starts = level == innermost && branch == index;
            match (starts, last) {
                (true, false) => "├─ ",
                (true, true) => "└─ ",
                (false, false) => "│  ",
                (false, true) => "   ",
            }
        })
        .collect()
}

/// The stacks among one repo's open PRs. A stack is one tree: a bottom PR and every
/// PR that sits on it, directly or through others. A branch point keeps both branches
/// in the stack. A tree of one PR is not a stack, so it is left out.
pub fn trees(links: &[Link]) -> Vec<Stack> {
    let heads: HashSet<&str> = links
        .iter()
        .filter(|link| !link.cross_repo)
        .map(|link| link.head.as_str())
        .collect();
    let mut on_top: HashMap<&str, Vec<&Link>> = HashMap::new();
    for link in links {
        on_top.entry(link.base.as_str()).or_default().push(link);
    }
    for children in on_top.values_mut() {
        children.sort_by_key(|child| child.number);
    }
    let mut stacks: Vec<Stack> = links
        .iter()
        .filter(|link| !heads.contains(link.base.as_str()))
        .map(|bottom| Stack {
            root: bottom.base.clone(),
            members: depth_first(bottom, &on_top),
        })
        .filter(|stack| stack.members.len() > 1)
        .collect();
    stacks.sort_by_key(Stack::bottom);
    stacks
}

/// The bottom PR and every PR above it, each branch listed whole before the next.
fn depth_first(bottom: &Link, on_top: &HashMap<&str, Vec<&Link>>) -> Vec<Link> {
    let mut members = Vec::new();
    let mut visited = HashSet::new();
    let mut pending = vec![(bottom, 0)];
    while let Some((link, depth)) = pending.pop() {
        // Two PRs can share a head branch; each PR goes in once.
        if !visited.insert(link.number) {
            continue;
        }
        members.push(Link {
            depth,
            ..link.clone()
        });
        // A fork's branch name says nothing about this repo's branches.
        if link.cross_repo {
            continue;
        }
        let children = on_top
            .get(link.head.as_str())
            .map_or(&[][..], Vec::as_slice);
        pending.extend(children.iter().rev().map(|child| (*child, depth + 1)));
    }
    members
}

/// The stacks of several repos, and where each PR sits in them.
#[derive(Debug, Default)]
pub struct StackIndex {
    pub stacks: Vec<RepoStack>,
    places: HashMap<(String, u64), Place>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RepoStack {
    pub repo: String,
    pub stack: Stack,
    /// The links came from every open PR of the repo, not only the rows revu loaded,
    /// so no PR is missing from the chain.
    pub complete: bool,
}

impl RepoStack {
    /// The stack's identity across refreshes, for its fold state.
    pub fn key(&self) -> (String, u64) {
        (self.repo.clone(), self.stack.bottom())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// An index into `StackIndex::stacks`.
    pub stack: usize,
    /// Counted from 1 at the bottom.
    pub position: usize,
}

impl StackIndex {
    /// `complete` says whether `links` holds every open PR of the repo.
    pub fn add_repo(&mut self, repo: &str, links: &[Link], complete: bool) {
        for stack in trees(links) {
            let index = self.stacks.len();
            for (offset, member) in stack.members.iter().enumerate() {
                let place = Place {
                    stack: index,
                    position: offset + 1,
                };
                self.places.insert((repo.to_string(), member.number), place);
            }
            self.stacks.push(RepoStack {
                repo: repo.to_string(),
                stack,
                complete,
            });
        }
    }

    pub fn place(&self, repo: &str, number: u64) -> Option<Place> {
        self.places.get(&(repo.to_string(), number)).copied()
    }
}

/// What the Stack card lists around the PR at `position`: a run of PRs, or a gap of
/// PRs it leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// An index into the stack's members.
    Member(usize),
    /// How many members the card leaves out here.
    Gap(usize),
}

/// How many PRs the card keeps on each side of the open one.
const NEIGHBORS: usize = 2;

/// The bottom, the top, the open PR with its neighbors, and each branch point under
/// it; the rest folds into gaps. `depths` holds each member's depth in stack order.
/// `position` counts from 1. With `full`, every member shows.
pub fn window(depths: &[usize], position: usize, full: bool) -> Vec<Slot> {
    let length = depths.len();
    let current = position.saturating_sub(1);
    let forks = forks_under(depths, current);
    let keep = |index: usize| {
        full || index == 0
            || index + 1 == length
            || index.abs_diff(current) <= NEIGHBORS
            || forks.contains(&index)
    };
    let mut slots = Vec::new();
    let mut gap = 0;
    for index in 0..length {
        if keep(index) {
            if gap > 0 {
                slots.push(Slot::Gap(gap));
                gap = 0;
            }
            slots.push(Slot::Member(index));
        } else {
            gap += 1;
        }
    }
    slots
}

/// The PRs under `current` that two or more PRs sit on, and the first PR of each of
/// their branches, so every rail the card draws shows where it starts. A straight
/// chain has none.
fn forks_under(depths: &[usize], current: usize) -> Vec<usize> {
    let Some(&current_depth) = depths.get(current) else {
        return Vec::new();
    };
    let mut forks = Vec::new();
    let mut lowest = current_depth;
    for index in (0..current).rev() {
        if depths[index] >= lowest {
            continue;
        }
        lowest = depths[index];
        let branches = children(depths, index);
        if branches.len() > 1 {
            forks.push(index);
            forks.extend(branches);
        }
    }
    forks
}

/// The PRs that sit directly on the member at `index`.
fn children(depths: &[usize], index: usize) -> Vec<usize> {
    let depth = depths[index];
    (index + 1..depths.len())
        .take_while(|&other| depths[other] > depth)
        .filter(|&other| depths[other] == depth + 1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(number: u64, base: &str, head: &str) -> Link {
        Link {
            number,
            title: format!("PR {number}"),
            base: base.to_string(),
            head: head.to_string(),
            cross_repo: false,
            is_draft: false,
            review: ReviewState::Awaiting,
            depth: 0,
        }
    }

    fn numbers(stack: &Stack) -> Vec<u64> {
        stack.members.iter().map(|member| member.number).collect()
    }

    fn depths(stack: &Stack) -> Vec<usize> {
        stack.members.iter().map(|member| member.depth).collect()
    }

    #[test]
    fn a_linear_chain_runs_bottom_to_top_in_any_input_order() {
        let links = vec![
            link(3, "b", "c"),
            link(1, "feature/x", "a"),
            link(2, "a", "b"),
            link(9, "main", "lone"),
        ];
        let stacks = trees(&links);
        assert_eq!(stacks.len(), 1, "a lone PR is not a stack");
        assert_eq!(numbers(&stacks[0]), vec![1, 2, 3]);
        assert_eq!(stacks[0].root, "feature/x");
        assert_eq!(stacks[0].position(3), Some(3));
        assert_eq!(stacks[0].position(9), None);
    }

    #[test]
    fn a_fork_head_never_becomes_a_parent() {
        // A fork's PR from its own `main` must not adopt every PR based on `main`.
        let mut fork = link(5, "main", "main");
        fork.cross_repo = true;
        let links = vec![fork, link(6, "main", "fix"), link(7, "fix", "more")];
        let stacks = trees(&links);
        assert_eq!(stacks.len(), 1);
        assert_eq!(numbers(&stacks[0]), vec![6, 7]);
    }

    #[test]
    fn a_fork_pr_can_still_sit_on_a_branch_here() {
        let mut fork = link(8, "a", "patch");
        fork.cross_repo = true;
        let stacks = trees(&[link(1, "main", "a"), fork]);
        assert_eq!(numbers(&stacks[0]), vec![1, 8]);
    }

    #[test]
    fn a_branch_point_keeps_the_whole_tree_in_one_stack() {
        // main <- 2503 <- (2506 <- 2511 <- 2518) and (2514)
        let links = vec![
            link(2514, "rejudge", "verdict"),
            link(2518, "owner", "worker"),
            link(2503, "main", "rejudge"),
            link(2511, "skill", "owner"),
            link(2506, "rejudge", "skill"),
        ];
        let stacks = trees(&links);
        assert_eq!(stacks.len(), 1, "one tree is one stack");
        assert_eq!(numbers(&stacks[0]), vec![2503, 2506, 2511, 2518, 2514]);
        assert_eq!(depths(&stacks[0]), vec![0, 1, 2, 3, 1]);
        assert_eq!(stacks[0].root, "main");
        assert_eq!(stacks[0].position(2514), Some(5));
    }

    #[test]
    fn every_pr_after_a_fork_rides_its_branch_rail() {
        let tree = &trees(&[
            link(2503, "main", "rejudge"),
            link(2506, "rejudge", "skill"),
            link(2511, "skill", "owner"),
            link(2518, "owner", "worker"),
            link(2514, "rejudge", "verdict"),
            link(2520, "verdict", "more"),
        ])[0];
        assert_eq!(numbers(tree), vec![2503, 2506, 2511, 2518, 2514, 2520]);
        assert_eq!(tree.marks(), vec!["", "├─ ", "│  ", "│  ", "└─ ", "   "]);
        let rails: Vec<String> = tree.marks().iter().map(|mark| rail(mark)).collect();
        assert_eq!(rails, vec!["", "│  ", "│  ", "│  ", "   ", "   "]);
        assert_eq!(
            tree.rails_below(),
            vec!["│  ", "│  ", "│  ", "│  ", "   ", "   "],
            "the fork's bar runs down into its first branch"
        );
        let chain = &trees(&[link(1, "main", "a"), link(2, "a", "b"), link(3, "b", "c")])[0];
        assert!(
            chain.marks().iter().all(String::is_empty),
            "a chain has no marks"
        );
    }

    #[test]
    fn a_fork_inside_a_branch_adds_a_rail() {
        // 1 forks into 2 and 6; 2 forks into 3 and 4; 5 sits on 3.
        let tree = &trees(&[
            link(1, "main", "a"),
            link(2, "a", "b"),
            link(3, "b", "c"),
            link(5, "c", "d"),
            link(4, "b", "e"),
            link(6, "a", "f"),
        ])[0];
        assert_eq!(numbers(tree), vec![1, 2, 3, 5, 4, 6]);
        assert_eq!(
            tree.marks(),
            vec!["", "├─ ", "│  ├─ ", "│  │  ", "│  └─ ", "└─ "]
        );
    }

    #[test]
    fn branches_two_levels_deep_list_depth_first() {
        let links = vec![
            link(1, "main", "a"),
            link(2, "a", "b"),
            link(3, "b", "c1"),
            link(4, "b", "c2"),
            link(5, "c1", "d"),
            link(6, "a", "e"),
        ];
        let stacks = trees(&links);
        assert_eq!(numbers(&stacks[0]), vec![1, 2, 3, 5, 4, 6]);
        assert_eq!(depths(&stacks[0]), vec![0, 1, 2, 3, 2, 1]);
    }

    #[test]
    fn a_cycle_of_branches_does_not_loop() {
        let links = vec![link(1, "x", "y"), link(2, "y", "x")];
        assert!(trees(&links).is_empty(), "no bottom PR, so no stack");
    }

    #[test]
    fn a_missing_middle_pr_splits_the_chain() {
        // The caller decides whether the links are complete; the chains only follow them.
        let links = vec![
            link(1, "main", "a"),
            link(2, "a", "b"),
            link(4, "c", "d"),
            link(5, "d", "e"),
        ];
        let found: Vec<_> = trees(&links).iter().map(numbers).collect();
        assert_eq!(found, vec![vec![1, 2], vec![4, 5]]);
    }

    #[test]
    fn the_index_places_each_member_in_its_repo() {
        let mut index = StackIndex::default();
        index.add_repo("acme/app", &[link(1, "main", "a"), link(2, "a", "b")], true);
        index.add_repo("acme/lib", &[link(1, "main", "x")], false);
        let place = index.place("acme/app", 2).unwrap();
        assert_eq!(place.position, 2);
        assert_eq!(index.stacks[place.stack].key(), ("acme/app".to_string(), 1));
        assert_eq!(index.place("acme/lib", 1), None, "same number, other repo");
    }

    #[test]
    fn a_page_of_open_prs_parses_with_its_cursor() {
        let page = serde_json::json!({
            "pageInfo": {"hasNextPage": true, "endCursor": "abc"},
            "nodes": [{
                "number": 4, "title": "Add auth", "baseRefName": "main", "headRefName": "auth",
                "isCrossRepository": false, "isDraft": true, "reviewDecision": "APPROVED"
            }]
        });
        let (links, next) = parse_links_page(&page).unwrap();
        assert_eq!(next.as_deref(), Some("abc"));
        assert_eq!(links[0].head, "auth");
        assert!(links[0].is_draft);
        assert_eq!(links[0].review, ReviewState::Approved);
        let last =
            serde_json::json!({"pageInfo": {"hasNextPage": false, "endCursor": "z"}, "nodes": []});
        assert_eq!(parse_links_page(&last).unwrap().1, None);
        let missing =
            serde_json::json!({"pageInfo": {"hasNextPage": true, "endCursor": null}, "nodes": []});
        assert!(parse_links_page(&missing).is_err());
    }

    #[test]
    fn the_window_keeps_both_ends_and_two_neighbors() {
        use Slot::{Gap, Member};
        // A straight chain: each PR sits on the one before.
        let line = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let line3 = [0, 1, 2];
        assert_eq!(
            window(&line, 1, false),
            vec![Member(0), Member(1), Member(2), Gap(6), Member(9)]
        );
        assert_eq!(
            window(&line, 5, false),
            vec![
                Member(0),
                Gap(1),
                Member(2),
                Member(3),
                Member(4),
                Member(5),
                Member(6),
                Gap(2),
                Member(9)
            ]
        );
        assert_eq!(
            window(&line, 10, false),
            vec![Member(0), Gap(6), Member(7), Member(8), Member(9)]
        );
        assert_eq!(window(&line, 5, true).len(), 10);
        assert_eq!(window(&line3, 2, false).len(), 3);
    }

    #[test]
    fn the_window_keeps_the_fork_a_branch_starts_from() {
        use Slot::{Gap, Member};
        // 3 forks into 4..5 and 6..9; the open PR is 9.
        let depths = [0, 1, 2, 3, 4, 5, 4, 5, 6, 7];
        assert_eq!(
            window(&depths, 10, false),
            vec![
                Member(0),
                Gap(2),
                Member(3),
                Member(4),
                Gap(1),
                Member(6),
                Member(7),
                Member(8),
                Member(9)
            ],
            "the fork and the first PR of each of its branches"
        );
        // #2503 forks into #2506..#2518 and #2514; #2514 is open.
        assert_eq!(window(&[0, 1, 2, 3, 1], 5, false).len(), 5);
    }
}
