//! `send photo.jpg laptop` is short for `pcsend send photo.jpg laptop`.

use std::process::{Command, exit};

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Only the pcsend next to this program, never another one from the PATH.
    let run = std::env::current_exe().and_then(|me| {
        let mut pcsend = Command::new(me.with_file_name("pcsend.exe"));
        // Without files, open the app.
        if !args.is_empty() {
            pcsend.arg("send").args(&args);
        }
        pcsend.status()
    });
    match run {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("error: cannot start pcsend.exe, which must be in the same folder as send.exe: {e}");
            exit(11);
        }
    }
}
