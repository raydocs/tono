//! What the light app does, without a window: read a profile, compile it to
//! the sing-box document, hand that to the privileged helper and arm it.
//!
//! The helper speaks Segue's service protocol, so `segue-app-core` supplies
//! the client, the generations and the state the window shows.

#![forbid(unsafe_code)]

mod profile;
mod session;

pub use profile::{Profile, ProfileError, default_path};
pub use segue_client::Phase;
pub use session::{SERVICE, Session, copy};

/// The tunnel interface `tono-core` names in the document it compiles.
pub const TUNNEL: &str = if cfg!(target_os = "macos") {
    "utun199"
} else {
    "Tono"
};
