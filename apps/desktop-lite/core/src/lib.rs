//! What the light app does, without a window: sign in, fetch the routes,
//! compile the chosen one to the sing-box document, hand that to the
//! privileged helper and arm it.
//!
//! `tono-core` supplies the account API and the catalog checks. The helper
//! speaks Segue's service protocol, so `segue-app-core` supplies the client,
//! the generations and the state the window shows.

#![forbid(unsafe_code)]

mod account;
mod cloud;
mod session;
mod vault;

pub use account::{Account, AccountView};
pub use segue_client::Phase;
pub use session::{SERVICE, Session, copy};

/// The tunnel interface `tono-core` names in the document it compiles.
pub const TUNNEL: &str = if cfg!(target_os = "macos") {
    "utun199"
} else {
    "Tono"
};
