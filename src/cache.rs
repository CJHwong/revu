//! What revu fetched about each PR. The preview pane, the open PR and the inbox read
//! the same copy, so one fetch serves every view until the inbox row says the PR
//! changed.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};

use crate::model::{ChangedFile, CheckSummary, PrActivity, PrDetail, PrRef, PrSummary};

/// A fetched detail, or why the fetch failed.
pub type Preview = Result<Box<PrDetail>, String>;

/// How far the local clock may run ahead of GitHub's. An activity fetch counts as
/// started this much earlier, so a change GitHub stamps just after it still reads as
/// newer.
const CLOCK_SKEW: Duration = Duration::seconds(60);

/// A detail matches its inbox row. The head, the checks and the merge state can change
/// without moving `updated_at`: a push to the base branch, or a check that finishes.
fn current(detail: &PrDetail, row: &PrSummary) -> bool {
    let fetched = &detail.summary;
    fetched.updated_at >= row.updated_at
        && fetched.head_oid == row.head_oid
        && fetched.checks == row.checks
        && fetched.merge_state == row.merge_state
}

/// The PR as the activity fetch saw it, so a later inbox row can tell whether the
/// activity still holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Stamp {
    /// When the fetch started, by the local clock.
    pub started: DateTime<Utc>,
    pub head_oid: String,
    pub checks: Option<CheckSummary>,
}

impl Stamp {
    /// A stamp from the newest summary the app holds when the fetch starts. A stale
    /// summary only makes the activity look stale sooner.
    #[cfg(test)]
    pub fn new(started: DateTime<Utc>, summary: &PrSummary) -> Stamp {
        Stamp {
            started,
            head_oid: summary.head_oid.clone(),
            checks: summary.checks.clone(),
        }
    }

    /// Nothing the row shows moved after the fetch started.
    fn holds_for(&self, row: &PrSummary) -> bool {
        row.updated_at <= self.started - CLOCK_SKEW
            && row.head_oid == self.head_oid
            && row.checks == self.checks
    }
}

/// The two commits a file list depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commits {
    pub base: String,
    pub head: String,
}

impl Commits {
    pub fn of(detail: &PrDetail) -> Commits {
        Commits {
            base: detail.base_oid.clone(),
            head: detail.head_oid.clone(),
        }
    }
}

#[derive(Default)]
pub struct PrCache {
    details: HashMap<PrRef, Preview>,
    activity: HashMap<PrRef, (Stamp, PrActivity)>,
    files: HashMap<PrRef, (Commits, Vec<ChangedFile>)>,
}

impl PrCache {
    pub fn detail(&self, pr: &PrRef) -> Option<&Preview> {
        self.details.get(pr)
    }

    /// The row needs a fetch when no detail is kept, or when the row is newer than the
    /// kept one. A failed fetch waits for the next refresh.
    pub fn needs_detail(&self, row: &PrSummary) -> bool {
        match self.details.get(&row.reference()) {
            None => true,
            Some(Ok(detail)) => !current(detail, row),
            Some(Err(_)) => false,
        }
    }

    /// The PR's detail when it is as new as the inbox row.
    pub fn fresh_detail(&self, row: &PrSummary) -> Option<PrDetail> {
        match self.details.get(&row.reference()) {
            Some(Ok(detail)) if current(detail, row) => Some((**detail).clone()),
            _ => None,
        }
    }

    pub fn put_detail(&mut self, pr: PrRef, result: Preview) {
        self.details.insert(pr, result);
    }

    /// A refresh retries the PRs whose fetch failed.
    pub fn forget_failures(&mut self) {
        self.details.retain(|_, result| result.is_ok());
    }

    /// The PR's checks, commits and conversation when nothing the row shows moved
    /// since they were fetched.
    pub fn fresh_activity(&self, row: &PrSummary) -> Option<PrActivity> {
        match self.activity.get(&row.reference()) {
            Some((stamp, activity)) if stamp.holds_for(row) => Some(activity.clone()),
            _ => None,
        }
    }

    pub fn put_activity(&mut self, pr: PrRef, stamp: Stamp, activity: PrActivity) {
        self.activity.insert(pr, (stamp, activity));
    }

    /// Your own write changed the PR, and GitHub may not move the row for it: a
    /// pending comment shows only to you.
    pub fn forget_activity(&mut self, pr: &PrRef) {
        self.activity.remove(pr);
    }

    /// The file list kept for exactly these commits, with the Viewed boxes as you
    /// left them.
    pub fn files(&self, pr: &PrRef, commits: &Commits) -> Option<Vec<ChangedFile>> {
        match self.files.get(pr) {
            Some((kept, files)) if kept == commits => Some(files.clone()),
            _ => None,
        }
    }

    pub fn put_files(&mut self, pr: PrRef, commits: Commits, files: Vec<ChangedFile>) {
        self.files.insert(pr, (commits, files));
    }

    /// Drops a cached file list whose Viewed states may no longer match GitHub.
    pub fn forget_files(&mut self, pr: &PrRef) {
        self.files.remove(pr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tests::{sample_activity, sample_detail};

    #[test]
    fn a_detail_is_stale_when_the_merge_state_head_or_checks_move() {
        let mut detail = sample_detail();
        detail.summary.merge_state = "CLEAN".to_string();
        let row = detail.summary.clone();
        assert!(row.checks.is_some(), "a fixture with checks");
        let mut cache = PrCache::default();
        cache.put_detail(row.reference(), Ok(Box::new(detail)));
        assert!(cache.fresh_detail(&row).is_some());
        assert!(!cache.needs_detail(&row));
        let changes = [
            PrSummary {
                merge_state: "BEHIND".to_string(),
                ..row.clone()
            },
            PrSummary {
                head_oid: "pushed".to_string(),
                ..row.clone()
            },
            PrSummary {
                checks: None,
                ..row.clone()
            },
        ];
        for changed in changes {
            assert!(cache.fresh_detail(&changed).is_none(), "{changed:?}");
            assert!(cache.needs_detail(&changed));
        }
    }

    #[test]
    fn activity_holds_until_the_row_moves() {
        let row = sample_detail().summary;
        let started = row.updated_at + Duration::minutes(5);
        let mut cache = PrCache::default();
        cache.put_activity(
            row.reference(),
            Stamp::new(started, &row),
            sample_activity(),
        );
        assert!(cache.fresh_activity(&row).is_some());
        let changes = [
            PrSummary {
                updated_at: started,
                ..row.clone()
            },
            PrSummary {
                head_oid: "pushed".to_string(),
                ..row.clone()
            },
            PrSummary {
                checks: None,
                ..row.clone()
            },
        ];
        for changed in changes {
            assert!(cache.fresh_activity(&changed).is_none(), "{changed:?}");
        }
        cache.forget_activity(&row.reference());
        assert!(cache.fresh_activity(&row).is_none(), "a write forgets it");
    }

    #[test]
    fn a_change_just_after_the_fetch_started_is_never_hidden_by_clock_skew() {
        let row = sample_detail().summary;
        // The local clock runs 30 seconds ahead; GitHub stamps a comment 10 seconds
        // after the fetch started, which reads as 20 seconds before it.
        let started = row.updated_at + Duration::seconds(20);
        let mut cache = PrCache::default();
        cache.put_activity(
            row.reference(),
            Stamp::new(started, &row),
            sample_activity(),
        );
        assert!(cache.fresh_activity(&row).is_none());
    }

    #[test]
    fn files_are_kept_for_their_commits_only() {
        let detail = sample_detail();
        let pr = detail.summary.reference();
        let commits = Commits::of(&detail);
        let file = ChangedFile {
            path: "a.rs".to_string(),
            additions: 1,
            deletions: 0,
            change: "modified".to_string(),
            viewed: crate::model::ViewedState::Viewed,
        };
        let mut cache = PrCache::default();
        cache.put_files(pr.clone(), commits.clone(), vec![file.clone()]);
        assert_eq!(cache.files(&pr, &commits), Some(vec![file]));
        let pushed = Commits {
            head: "pushed".to_string(),
            ..commits
        };
        assert_eq!(cache.files(&pr, &pushed), None);
    }
}
