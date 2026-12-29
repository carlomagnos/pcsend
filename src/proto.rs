//! Messages between the two PCs.

use crate::delta::Piece;
use crate::error::Error;
use crate::files::Hash;
use crate::send::{Offer, Saved, SendPlan};
use crate::text::Text;
use serde::{Deserialize, Serialize};

/// Goes up whenever the messages for files change. Both PCs need the same one.
/// New messages go last, so the others still work with older versions.
pub const VERSION: u32 = 10;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Sent at once, so a refusal is noticed before files are listed.
    Hello,
    Send(Offer),
    /// This PC closes pcsend or disconnects, so the other one can forget it.
    Bye,
    Text(Text),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Welcome,
    /// True if small files can come before the list.
    Ready(bool),
    SendPlan(SendPlan),
    Saved(Vec<Saved>),
    Failed(Error),
    GotText,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Transfer {
    /// Small files, followed by one data frame with their contents joined.
    /// The flag says that `net::pack` compressed it.
    Batch(Vec<(Hash, u32)>, bool),
    /// How to build the rest of a large file, followed by its new bytes in data frames.
    File(Hash, Vec<Piece>),
    /// Everything was sent.
    Commit,
    Cancel(Error),
}
