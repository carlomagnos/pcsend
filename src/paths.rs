//! Rules for paths and names that arrive from another PC.

use crate::error::{Kind, Result, err};
use std::path::{Path, PathBuf};

/// Checks one file or folder name.
pub fn check_name(name: &str) -> Result<()> {
    let bad = |why: &str| err(Kind::Rejected, format!("unsafe name {name:?}: {why}"));
    if name.is_empty() || name == "." || name == ".." {
        return bad("empty or relative");
    }
    if name.encode_utf16().count() > 255 {
        return bad("too long");
    }
    if name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) {
        return bad("character not allowed on Windows");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return bad("ends in a dot or space");
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|n| matches!(n, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
        });
    if device {
        return bad("reserved by Windows");
    }
    let lower = name.to_lowercase();
    let short = |p: &str| lower.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    // The second form is the short 8.3 name Windows gives these folders.
    if lower == ".git" || lower == ".agentsend" || short("git~") || short("agents~") {
        return bad("internal folder");
    }
    Ok(())
}

/// Checks a relative path written with forward slashes.
pub fn check(rel: &str) -> Result<()> {
    if rel.len() > 32_000 {
        return err(Kind::Rejected, "path too long");
    }
    rel.split('/').try_for_each(check_name)
}

/// Case-insensitive key, since Windows treats `A.txt` and `a.txt` as one file.
pub fn key(rel: &str) -> String {
    rel.to_lowercase()
}

/// Joins a checked path, refusing to go through links or junctions.
pub fn join(root: &Path, rel: &str) -> Result<PathBuf> {
    check(rel)?;
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        if i + 1 < parts.len() && is_link(&path) {
            return err(Kind::Rejected, format!("{rel} goes through a link"));
        }
    }
    Ok(path)
}

pub fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// True for file names that usually hold secrets.
pub fn is_secret(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    if name.starts_with(".env") || name.ends_with(".env") {
        let safe = ["example", "sample", "template", "dist", "defaults"];
        let is_env = name.starts_with(".env.") || name == ".env" || name.ends_with(".env");
        return is_env && !safe.iter().any(|s| name.split('.').any(|p| p == *s));
    }
    let exts = ["pem", "key", "pfx", "p12", "ppk", "jks", "keystore", "kdbx"];
    let names = [
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".dev.vars",
        ".git-credentials",
        "credentials.json",
        "secrets.json",
    ];
    names.contains(&name.as_str()) || name.rsplit_once('.').is_some_and(|(_, e)| exts.contains(&e))
}

/// `app.ts` becomes `app.from-laptop.ts`; `n` above 1 adds a number.
pub fn conflict_name(rel: &str, pc: &str, n: usize) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), rel),
    };
    let num = if n > 1 { format!("-{n}") } else { String::new() };
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{dir}{stem}.from-{pc}{num}.{ext}"),
        _ => format!("{dir}{name}.from-{pc}{num}"),
    }
}

/// Reduces a PC name to characters that are safe in file and branch names.
pub fn clean_pc_name(name: &str) -> String {
    let s: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(40).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "pc".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_every_unsafe_path() {
        for p in [
            "",
            ".",
            "..",
            "../a",
            "a/../b",
            "a//b",
            "/a",
            "C:/a",
            "a\\b",
            "a:stream",
            "a.",
            "a ",
            "con",
            "NUL.txt",
            "com1",
            "LPT9.log",
            "a/aux/b",
            ".git/config",
            "x/.GIT/hooks/a",
            "GIT~1/config",
            ".agentsend/x",
            "AGENTS~1/x",
            "a\nb",
            "a\0b",
            "a?b",
            "CONIN$",
        ] {
            assert!(check(p).is_err(), "{p:?} should be rejected");
        }
    }

    #[test]
    fn accepts_normal_paths() {
        for p in ["a", "a/b.txt", ".gitignore", ".github/x.yml", "ñandú/日本.txt", "console.rs", "com10"] {
            assert!(check(p).is_ok(), "{p:?} should be accepted");
        }
    }

    #[test]
    fn spots_secret_names() {
        for p in [".env", "a/.env.local", ".ENV.production", "prod.env", "k/server.pem", "id_ed25519"] {
            assert!(is_secret(p), "{p}");
        }
        for p in [".env.example", ".env.local.sample", ".envrc.md", "env.ts", "monkey.ts", "a.pub"] {
            assert!(!is_secret(p), "{p}");
        }
    }

    #[test]
    fn names_conflict_copies() {
        assert_eq!(conflict_name("src/app.ts", "pc", 1), "src/app.from-pc.ts");
        assert_eq!(conflict_name(".gitignore", "pc", 2), ".gitignore.from-pc-2");
        assert_eq!(conflict_name("Makefile", "pc", 1), "Makefile.from-pc");
    }
}
