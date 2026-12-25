//! Linux CI builds the shared parts and runs their tests.

use std::io;

use segue_helper::NrptRule;
use segue_helper::wfp::WfpPlan;
use segue_service::kernel::{KernelChild, KernelLauncher, LaunchRequest};
use segue_service::machine::{Machine, NrptState, WfpState};

use crate::Args;

pub const TUNNEL: &str = "Tono";
pub const DNS_LISTEN: (&str, u16) = ("127.83.0.2", 53);

pub struct Nothing;

fn unsupported() -> io::Error {
    io::Error::other("runs only on Windows and macOS")
}

pub fn prepare(_: &Args) -> io::Result<()> {
    Err(unsupported())
}

pub fn machine() -> io::Result<Nothing> {
    Err(unsupported())
}

pub fn launcher(_: &Args) -> io::Result<Nothing> {
    Err(unsupported())
}

pub fn tunnel() -> Option<u64> {
    None
}

pub fn listen(_: &Args, _: impl Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static) -> io::Result<()> {
    Err(unsupported())
}

impl KernelLauncher for Nothing {
    fn launch(&mut self, _: &LaunchRequest) -> io::Result<Box<dyn KernelChild>> {
        Err(unsupported())
    }
}

impl Machine for Nothing {
    fn wfp_read(&mut self) -> io::Result<WfpState> {
        Err(unsupported())
    }
    fn wfp_apply(&mut self, _: &WfpPlan) -> io::Result<()> {
        Err(unsupported())
    }
    fn nrpt_read(&mut self) -> io::Result<NrptState> {
        Err(unsupported())
    }
    fn nrpt_write(&mut self, _: &NrptRule) -> io::Result<()> {
        Err(unsupported())
    }
    fn nrpt_delete(&mut self, _: &str) -> io::Result<()> {
        Err(unsupported())
    }
    fn flush_resolver_cache(&mut self) -> io::Result<()> {
        Err(unsupported())
    }
    fn tunnel_luid(&mut self) -> Option<u64> {
        None
    }
    fn set_guard(&mut self, _: bool) -> io::Result<()> {
        Err(unsupported())
    }
}
