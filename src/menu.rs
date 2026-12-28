//! Adds paired PCs to the Send to menu in Explorer.
//!
//! Each PC is a normal Windows shortcut, so dropping files on a copy of it works too.

use crate::config::Config;
use crate::error::{Error, Kind, Result, err};
use crate::service::quiet;
use std::path::PathBuf;

/// Only shortcuts that end like this are ever changed or removed.
const END: &str = " (pcsend).lnk";

// Values arrive as environment variables, so none of them can be read as code.
const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$dir = $env:PCSEND_SENDTO
if (-not $dir) { $dir = [Environment]::GetFolderPath('SendTo') }
if (-not (Test-Path -LiteralPath $dir -PathType Container)) { exit 3 }
$names = @($env:PCSEND_MENU_NAMES -split '/' | Where-Object { $_ })
$keep = @($names | ForEach-Object { $_ + $env:PCSEND_MENU_END })
Get-ChildItem -LiteralPath $dir -File |
    Where-Object { $_.Name.EndsWith($env:PCSEND_MENU_END) -and $keep -notcontains $_.Name } |
    Remove-Item -Force
$shell = New-Object -ComObject WScript.Shell
foreach ($name in $names) {
    $link = $shell.CreateShortcut((Join-Path $dir ($name + $env:PCSEND_MENU_END)))
    $link.TargetPath = $env:PCSEND_MENU_EXE
    $link.Arguments = "send --window --to $name"
    $link.Description = "Send to $name with pcsend"
    $link.Save()
}
Write-Output $dir
"#;

/// Makes the menu show exactly these PCs. Returns the folder with the shortcuts.
fn show(names: &[String]) -> Result<String> {
    let exe = std::env::current_exe().map_err(|e| Error::new(Kind::Internal, e.to_string()))?;
    let out = quiet("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("PCSEND_MENU_EXE", exe)
        .env("PCSEND_MENU_END", END)
        .env("PCSEND_MENU_NAMES", names.join("/"))
        .output()
        .map_err(|e| Error::new(Kind::Setup, format!("cannot start PowerShell: {e}")))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.lines().next().unwrap_or("the Send to folder was not found");
        return err(Kind::Setup, format!("cannot change the Send to menu: {why}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

/// True if the menu shows any paired PC.
pub fn is_on() -> bool {
    let folder = std::env::var_os("PCSEND_SENDTO").map(PathBuf::from);
    let folder = folder.or_else(|| Some(PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\SendTo")));
    let files = folder.and_then(|f| std::fs::read_dir(f).ok());
    files.into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().ends_with(END))
}

pub fn add(config: &Config) -> Result<(Vec<String>, String)> {
    let names: Vec<String> = config.peers()?.into_iter().map(|p| p.name).collect();
    if names.is_empty() {
        return err(Kind::NotPaired, "no paired PCs yet. Run `pcsend pair` first");
    }
    let folder = show(&names)?;
    Ok((names, folder))
}

pub fn remove() -> Result<String> {
    show(&[])
}
