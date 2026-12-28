//! The app found a newer release and asks to install it. The app is not
//! trusted: `segue-service`'s runner checks the signed release with the key
//! built into this helper, copies the installer to a folder only the system
//! can write, and checks that copy before it runs.

use segue_service::paths::Paths;
use segue_service::setup_run::{MAX_SETUP_BYTES, SetupRunner};

pub fn runner(
    paths: &Paths,
    publisher: Option<String>,
    file_name: (&'static str, &'static str),
) -> SetupRunner {
    SetupRunner {
        dir: paths.state_dir().join("setup"),
        keys: tono_lite_release::keys(),
        own_build: Some(tono_lite_release::build()),
        publisher,
        max_bytes: MAX_SETUP_BYTES,
        file_name,
    }
}
