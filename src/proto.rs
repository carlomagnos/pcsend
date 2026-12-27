//! Messages between the two PCs.

use crate::delta::{Piece, Sketch};
use crate::error::Error;
use crate::git::RepoState;
use crate::scan::{FileEntry, Hash};
use crate::send::{Offer, Saved, SendPlan};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const VERSION: u32 = 8;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Sent at once, so the other PC can start looking at the folder.
    Hello(String),
    Sync(Box<SyncRequest>),
    Send(Offer),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SyncRequest {
    pub version: u32,
    pub folder: String,
    pub overwrite: bool,
    pub dry_run: bool,
    pub link: Option<String>,
    /// Digest of the content both PCs had after the last sync.
    pub base: Hash,
    /// Digest of each part of the file list. Only parts that differ are sent.
    pub parts: Vec<Digest>,
    pub repo: Option<Repo>,
}

/// Files and staged entries whose paths fall in the same group.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Part {
    pub files: Vec<FileEntry>,
    /// Lines of `RepoState::index`.
    pub index: Vec<String>,
}

pub type Digest = [u8; 16];
pub const PARTS: usize = 256;

impl Part {
    pub fn digest(&self) -> Digest {
        let hash = blake3::hash(&postcard::to_stdvec(self).unwrap_or_default());
        *hash.as_bytes().first_chunk().expect("long enough")
    }
}

pub fn part_of(path: &str) -> usize {
    blake3::hash(crate::paths::key(path).as_bytes()).as_bytes()[0].into()
}

/// Splits a file list the same way on both PCs.
pub fn parts<'a>(files: impl Iterator<Item = &'a FileEntry>, index: &str) -> Vec<Part> {
    let files: Vec<&FileEntry> = files.collect();
    let files: Vec<(usize, FileEntry)> = files.par_iter().map(|f| (part_of(&f.path), (*f).clone())).collect();
    let lines: Vec<(&str, (&str, &str))> = index.split_inclusive('\0').zip(crate::git::index_entries(index)).collect();
    let lines: Vec<(usize, String)> = lines.par_iter().map(|(line, (path, _))| (part_of(path), line.to_string())).collect();
    let mut all = vec![Part::default(); PARTS];
    files.into_iter().for_each(|(n, f)| all[n].files.push(f));
    lines.into_iter().for_each(|(n, l)| all[n].index.push(l));
    all
}

/// Puts index lines back in Git's order: by path, then by stage.
pub fn join_index(mut lines: Vec<String>) -> String {
    lines.par_sort_by_cached_key(|l| {
        let (meta, path) = l.split_once('\t').unwrap_or(("", l));
        (path.trim_end_matches('\0').as_bytes().to_vec(), meta.bytes().last().unwrap_or(0))
    });
    lines.concat()
}

/// How the content both PCs have changed since the last sync.
#[derive(Debug, Serialize, Deserialize)]
pub enum BaseUpdate {
    Same,
    Changes(Vec<(String, Option<Hash>)>),
    All(Vec<(String, Hash)>),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Repo {
    pub format: String,
    /// The index is empty here. It is sent in parts.
    pub state: RepoState,
    pub remotes: Vec<(String, String)>,
}

pub fn digest(base: &BTreeMap<String, Hash>) -> Hash {
    *blake3::hash(&postcard::to_stdvec(base).unwrap_or_default()).as_bytes()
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
    Welcome,
    /// Send these parts of the file list.
    Parts(Vec<u8>),
    /// Which commits does your history start with?
    Roots,
    /// Which files the last sync left the same on both PCs.
    Base,
    Ask(Questions),
    Plan(Box<Plan>),
    Done(Box<Report>, BaseUpdate),
    /// True if small files can come before the list.
    Ready(bool),
    SendPlan(SendPlan),
    Saved(Vec<Saved>),
    Failed(Error),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Plan {
    pub report: Report,
    /// Contents they still need, with sizes.
    pub need: Vec<Hash>,
    /// Large files that arrived in part, and how many bytes they have.
    pub partial: Vec<(Hash, u64)>,
    /// What the older versions of large files look like, by the new content.
    pub sketches: Vec<(Hash, Sketch)>,
    /// Commits they already have.
    pub have: Vec<String>,
    /// False when they already have every commit and staged file.
    pub wants_history: bool,
    /// False when there is nothing to do.
    pub changes: bool,
    pub link: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Transfer {
    /// Followed by data frames until `PackEnd`.
    PackStart,
    PackEnd,
    /// Git objects left out of the pack, because the files that follow have
    /// the same content.
    Blobs(Vec<Hash>),
    /// Small files, followed by one data frame with their contents joined.
    /// The flag says that `net::pack` compressed it.
    Batch(Vec<(Hash, u32)>, bool),
    /// How to build the rest of a large file, followed by its new bytes in data frames.
    File(Hash, Vec<Piece>),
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
    /// Same name except for upper and lower case: old and new.
    pub renamed: Vec<(String, String)>,
    pub conflicts: Vec<Conflict>,
    pub changed_there: Vec<String>,
    pub only_there: Vec<String>,
    pub deleted_there: Vec<String>,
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
