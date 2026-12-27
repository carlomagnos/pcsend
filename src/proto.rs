//! Messages between the two PCs.

use crate::error::Error;
use crate::git::RepoState;
use crate::scan::{FileEntry, Hash};
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Ping,
    Sync(Box<SyncRequest>),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncRequest {
    pub version: u32,
    pub folder: String,
    pub overwrite: bool,
    pub dry_run: bool,
    pub link: Option<String>,
    pub files: Vec<FileEntry>,
    pub repo: Option<Repo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Repo {
    pub format: String,
    pub roots: Vec<String>,
    pub state: RepoState,
    pub remotes: Vec<(String, String)>,
}

/// Things only the sending PC can answer.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Questions {
    /// Is the second commit part of the first?
    pub contains: Vec<(String, String)>,
    /// Would you ignore or skip these paths?
    pub protected: Vec<String>,
    /// Do your branches or tags include these commits?
    pub reachable: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Answers {
    pub contains: Vec<bool>,
    pub protected: Vec<bool>,
    pub reachable: Vec<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Pong,
    Ask(Questions),
    Plan(Box<Plan>),
    /// What happened, and the content both PCs now have.
    Done(Box<Report>, Vec<(String, Hash)>),
    Failed(Error),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Plan {
    pub report: Report,
    /// Contents they still need, with sizes.
    pub need: Vec<Hash>,
    /// Commits they already have.
    pub have: Vec<String>,
    /// False when they already have every commit and staged file.
    pub wants_history: bool,
    pub link: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Transfer {
    /// Followed by data frames until `PackEnd`.
    PackStart,
    PackEnd,
    /// Followed by exactly `1` bytes of data frames.
    File(Hash, u64),
    /// Nothing changed here since the scan. Apply it.
    Commit,
    Cancel(Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub path: String,
    pub copy: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub path: String,
    pub created: bool,
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub deleted: Vec<String>,
    pub conflicts: Vec<Conflict>,
    pub changed_there: Vec<String>,
    pub only_there: Vec<String>,
    /// Left alone because of what is already there, with the reason.
    pub blocked: Vec<(String, String)>,
    /// Files that differ but stayed as they are because history diverged.
    pub files_held_back: Vec<String>,
    pub git: Option<GitReport>,
    pub at_risk: AtRisk,
    pub backup_id: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitReport {
    pub head: String,
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    pub newer_there: Vec<String>,
    /// Both have new commits: branch, and where ours was saved.
    pub diverged: Vec<Conflict>,
    pub different_tags: Vec<String>,
    pub stashes_added: usize,
    pub stashes_removed: usize,
    pub staged_kept: bool,
}

/// Work that exists only on the other PC and that an overwrite removes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AtRisk {
    pub commits: Vec<RiskCommit>,
    pub branches: Vec<String>,
    pub stashes: Vec<String>,
    pub uncommitted: Vec<RiskFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskCommit {
    pub id: String,
    pub subject: String,
    pub branch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskFile {
    pub path: String,
    pub state: String,
}

impl AtRisk {
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.branches.is_empty() && self.stashes.is_empty() && self.uncommitted.is_empty()
    }
}
