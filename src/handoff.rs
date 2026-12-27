//! Keeps a short summary in HANDOFF.md, so work can continue on another PC.
//!
//! Only the part between the two markers belongs to agentsend.

use crate::error::{Context, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::git::Git;
use crate::{paths, quick};
use std::path::PathBuf;

pub const FILE: &str = "HANDOFF.md";
const START: &str = "<!-- agentsend:start -->";
const END: &str = "<!-- agentsend:end -->";
const TIME: &str = "- Updated: ";

/// An update that is ready to be written.
pub struct Update {
    path: PathBuf,
    old: Option<String>,
    pub new: String,
}

impl Update {
    pub fn changed(&self) -> bool {
        self.old.as_ref() != Some(&self.new)
    }

    pub fn write(&self) -> Result<()> {
        if self.changed() { crate::config::write_atomic(&self.path, self.new.as_bytes()) } else { Ok(()) }
    }

    /// Puts the old version back, unless someone edited the file since.
    pub fn undo(&self) {
        if self.changed() && std::fs::read_to_string(&self.path).is_ok_and(|t| t == self.new) {
            let _ = match &self.old {
                Some(t) => crate::config::write_atomic(&self.path, t.as_bytes()),
                None => std::fs::remove_file(&self.path).context("cannot undo"),
            };
        }
    }
}

pub fn prepare(folder: &Folder, git: &Git, pc: &str, note: Option<&str>) -> Result<Update> {
    let path = folder.path.join(FILE);
    if paths::is_link(&path) || path.is_dir() {
        return err(Kind::Source, format!("{FILE} is a link or a folder, so it cannot be updated"));
    }
    if !git.ignored(&[FILE.into()])?.is_empty() {
        return err(Kind::Source, format!("{FILE} is covered by an ignore rule, so it would not arrive. Remove the rule first"));
    }
    let old = match std::fs::read(&path) {
        Ok(d) => Some(String::from_utf8(d).map_err(|_| Error::new(Kind::Source, format!("{FILE} is not UTF-8 text")))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context(format!("cannot read {FILE}")),
    };
    let new = merge(old.as_deref(), &summary(folder, git, pc, note)?)?;
    Ok(Update { path, old, new })
}

fn summary(folder: &Folder, git: &Git, pc: &str, note: Option<&str>) -> Result<String> {
    const MOST: usize = 20;
    let mut t = format!("## Latest handoff\n\n{TIME}{}\n- From: {pc}\n", crate::apply::now().1);
    let look = quick::look(folder, git)?.look;
    if let Some(state) = &look.state {
        t += &format!("- Branch: {}\n", state.head.label());
        if !state.stash.is_empty() {
            t += &format!("- Stashes: {}\n", state.stash.len());
        }
        if state.head.commit().is_some() {
            t += "\nLatest commits:\n\n";
            git.recent(5)?.iter().for_each(|l| t += &format!("- {l}\n"));
        }
        // This file is about to change in any case.
        let changes: Vec<_> = look.changes.iter().filter(|(_, p)| !p.eq_ignore_ascii_case(FILE)).collect();
        t += if changes.is_empty() { "\nNo uncommitted changes.\n" } else { "\nUncommitted changes:\n\n" };
        for (code, path) in changes.iter().take(MOST) {
            let what = match code.trim() {
                "??" => "new",
                c if c.contains('D') => "deleted",
                "A" | "AM" => "new, staged",
                _ => "changed",
            };
            t += &format!("- {path} ({what})\n");
        }
        if changes.len() > MOST {
            t += &format!("- ...and {} more\n", changes.len() - MOST);
        }
    }
    if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
        t += &format!("\n### Note\n\n{}\n", n.replace("\r\n", "\n"));
    }
    // Text from commits or the note must not look like our markers.
    Ok(t.replace("<!-- agentsend:", "<!- agentsend:"))
}

/// Replaces our part of the file, or adds it below the title.
fn merge(old: Option<&str>, summary: &str) -> Result<String> {
    let block = format!("{START}\n{summary}{END}");
    let Some(old) = old.filter(|t| !t.trim().is_empty()) else { return Ok(format!("# Handoff\n\n{block}\n")) };
    let crlf = old.contains("\r\n");
    let block = if crlf { block.replace('\n', "\r\n") } else { block };
    let (starts, ends) = (old.matches(START).count(), old.matches(END).count());
    if (starts, ends) == (1, 1)
        && let (Some(a), Some(b)) = (old.find(START), old.find(END))
        && a < b
    {
        let b = b + END.len();
        // The same state as last time keeps its time, so running again changes nothing.
        let timeless = |t: &str| t.lines().filter(|l| !l.starts_with(TIME)).collect::<Vec<_>>().join("\n");
        let block = if timeless(&old[a..b]) == timeless(&block) { &old[a..b] } else { &block };
        return Ok(format!("{}{block}{}", &old[..a], &old[b..]));
    }
    if starts + ends > 0 {
        return err(Kind::Source, format!("the agentsend markers in {FILE} are damaged. Remove those lines and try again"));
    }
    let gap = if crlf { "\r\n\r\n" } else { "\n\n" };
    let title = old.trim_start_matches('\u{feff}').starts_with("# ");
    let at = if title { old.find('\n').map_or(old.len(), |i| i + 1) } else { 0 };
    let (head, rest) = (old[..at].trim_end(), old[at..].trim_start_matches(['\r', '\n']));
    let head = if head.is_empty() { String::new() } else { format!("{head}{gap}") };
    Ok(format!("{head}{block}{gap}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "- Updated: 1\nfirst\n";

    #[test]
    fn text_around_our_part_is_kept() {
        for old in ["# Plan\n\nMy notes\n", "My notes\n", "# Plan", "# Plan\r\n\r\nMy notes\r\n", "\u{feff}# Plan\n\ntext\n"] {
            let a = merge(Some(old), ONE).unwrap();
            let b = merge(Some(&a), "- Updated: 2\nsecond\n").unwrap();
            assert!(b.contains("second") && !b.contains("first"), "{b:?}");
            assert_eq!(b.matches(START).count(), 1);
            for line in old.lines().filter(|l| !l.is_empty()) {
                assert!(b.contains(line), "{line:?} in {b:?}");
            }
            assert_eq!(old.contains('\r'), b.contains('\r'));
            assert_eq!(b.replace("\r\n", "").contains('\n'), !old.contains('\r'), "mixed line endings: {b:?}");
        }
    }

    #[test]
    fn same_state_changes_nothing() {
        let a = merge(None, ONE).unwrap();
        assert_eq!(merge(Some(&a), "- Updated: 2\nfirst\n").unwrap(), a);
    }

    #[test]
    fn damaged_markers_are_refused() {
        for old in [START.to_string(), format!("{END}\n{START}"), format!("{START}{END}{START}{END}")] {
            assert!(merge(Some(&old), ONE).is_err(), "{old}");
        }
    }
}
