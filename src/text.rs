//! Text that is sent to be pasted. It stays in memory until pcsend closes, unless the person saves it.

use crate::config::{Config, Peer, random_hex};
use crate::error::{Context, Error, Kind, Result, err};
use crate::net::Conn;
use crate::proto::{Reply, Request};
use crate::{net, send, staging};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// The most that one text can have, with its formatting. It fits one message from a phone.
pub const LONGEST: usize = 2_000_000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Text {
    pub plain: String,
    /// The same with its formatting, if it had any. It is only handed on, never shown.
    pub html: Option<String>,
}

/// A text that arrived.
pub struct Got {
    pub id: u64,
    pub from: String,
    pub when: SystemTime,
    pub text: Text,
}

impl Text {
    pub fn new(plain: String, html: Option<String>) -> Text {
        let mut plain = if plain.contains('\r') { plain.replace("\r\n", "\n").replace('\r', "\n") } else { plain };
        if plain.is_empty() {
            plain = html.as_deref().map(markdown).unwrap_or_default();
        }
        Text { plain, html }
    }

    fn size(&self) -> usize {
        self.plain.len() + self.html.as_ref().map_or(0, String::len)
    }

    /// Leaves the formatting out if it is too much.
    pub fn fit(mut self) -> Result<Text> {
        if self.size() > LONGEST {
            self.html = None;
        }
        self.check().map(|_| self)
    }

    pub fn check(&self) -> Result<()> {
        if self.plain.is_empty() {
            return err(Kind::Usage, "there is no text to send");
        }
        if self.size() > LONGEST {
            return err(Kind::Usage, "this is more than 2 MB of text. Save it as a file and send that");
        }
        Ok(())
    }

    /// The first line that says something, without characters that a terminal would act on.
    pub fn first_line(&self) -> String {
        let line = self.plain.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        line.chars().take(300).map(|c| if c.is_control() { ' ' } else { c }).collect()
    }
}

/// Headings, lists, links and bold as Markdown. Colors and fonts have no place there.
fn markdown(html: &str) -> String {
    let skip = vec!["head", "style", "script", "title", "meta", "link"];
    let options = htmd::options::Options {
        bullet_list_marker: htmd::options::BulletListMarker::Dash,
        ul_bullet_spacing: 1,
        ol_number_spacing: 1,
        ..Default::default()
    };
    let made = htmd::HtmlToMarkdown::builder().options(options).skip_tags(skip).build().convert(html);
    made.unwrap_or_default().trim().replace('\u{a0}', " ")
}

/// Keeps it as a new file in the inbox.
pub fn save(config: &Config, got: &Got) -> Result<PathBuf> {
    let content = match &got.text.html {
        Some(html) => Some(markdown(html)).filter(|m| !m.is_empty()).map(|m| m + "\n"),
        None => None,
    };
    let content = content.as_ref().unwrap_or(&got.text.plain);
    let inbox = config.inbox()?;
    let folder = staging::create(&inbox, "text")?;
    let path = folder.join(random_hex(16));
    let done = std::fs::write(&path, content)
        .context("cannot save the text")
        .and_then(|_| send::place(config, &inbox, &path, &format!("Text from {}.md", got.from), false));
    if done.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    staging::tidy(&inbox, "text");
    done
}

/// Sends to a connected PC, and returns its name and the network it went over.
pub fn send(config: &Config, text: &Text, device: &str, address: Option<&str>) -> Result<(String, String)> {
    text.check()?;
    let peer = config.find_peer(device)?;
    let (mut conn, via) = net::dial(config, &config.identity()?, &peer, address)?;
    conn.set_timeout(Some(Duration::from_secs(30)))?;
    conn.send(&Request::Text(text.clone()))?;
    match conn.recv() {
        Ok(Reply::GotText) => Ok((peer.name, via.to_string())),
        Ok(Reply::Failed(e)) => Err(Error::new(e.kind, format!("{}: {}", peer.name, e.message))),
        // Versions before 0.9 end the connection.
        _ => err(Kind::Rejected, format!("{} did not take the text. Does it have the newest pcsend?", peer.name)),
    }
}

pub fn receive(conn: &mut Conn, config: &Config, peer: &Peer, text: Text) -> Result<()> {
    text.check()?;
    config.add_text(&peer.name, text);
    conn.send(&Reply::GotText)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORD: &str = "<html><head><style>p{color:red}</style></head><body><!--StartFragment--><h2>Compras</h2>\
        <ul><li><b>Leche</b></li><li>Pan <a href=\"https://example.com/\">aquí</a><ul><li>integral</li></ul></li></ul>\
        <ol><li>uno</li><li>dos</li></ol><!--EndFragment--></body></html>";

    #[test]
    fn saving_keeps_headings_lists_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().into());
        let settings = crate::config::Settings { inbox: Some(dir.path().join("in")), ..Default::default() };
        config.save_settings(&settings).unwrap();
        config.add_text("iPhone", Text::new("plain".into(), Some(WORD.into())));
        config.add_text("iPhone", Text::new("- a\r\n  -  b\n\n".into(), None));
        let all = config.texts();
        let path = save(&config, &all[1]).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        for part in ["## Compras", "- **Leche**", "[aquí](https://example.com/)", "integral", "1. ", "2. "] {
            assert!(saved.contains(part), "{part}:\n{saved}");
        }
        assert!(!saved.contains("color") && path.ends_with("Text from iPhone.md"), "{saved}");
        // Text without formatting stays as it was, and nothing is replaced.
        let second = save(&config, &all[0]).unwrap();
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "- a\n  -  b\n\n");
        assert!(second.ends_with("Text from iPhone (2).md") && !dir.path().join("in/.pcsend").exists());
    }

    #[test]
    fn too_much_formatting_is_left_out_and_too_much_text_is_refused() {
        let t = Text::new("a".into(), Some("b".repeat(LONGEST))).fit().unwrap();
        assert_eq!((t.plain.as_str(), t.html), ("a", None));
        assert!(Text::new("a".repeat(LONGEST + 1), None).fit().is_err() && Text::default().fit().is_err());
        assert_eq!(Text::new(String::new(), Some("<b>x</b>".into())).plain, "**x**");
        assert_eq!(Text::new("\n \x1b[31mhi".into(), None).first_line(), " [31mhi");
    }
}
