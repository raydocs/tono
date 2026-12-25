//! The pinned sing-box.exe on a real Windows network stack, started and stopped by the Service's
//! own Core manager: a TUN that carries traffic, a recovery after a crash, and a disconnect that
//! leaves the physical adapter as it was. Traffic goes out directly; no node is involved, and the
//! kill switch stays disarmed so that a failure cannot cut the runner off.
//!
//! It changes the host's routes, so it runs only where `TONO_REAL_SING_BOX` names the binary.
//! Windows CI sets that and refuses a run without this test.

use super::{Interface, native, record_path};
use crate::core::manager::CORE_MANAGER;
use crate::core::{ClashConfig, CoreConfig, OwnerIdentity, WriterConfig};
use anyhow::{Context as _, Result, ensure};
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceAliasToLuid, ConvertInterfaceIndexToLuid, GetBestInterface,
};
use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows_sys::Win32::Networking::WinSock::AF_INET;

const TUN_ADDRESS: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
const PROBE: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);

fn physical_interface() -> Result<Interface> {
    let mut index = 0;
    let mut luid = NET_LUID_LH::default();
    // SAFETY: valid out pointers; the address is in network byte order.
    unsafe {
        let status = GetBestInterface(u32::from_ne_bytes(PROBE.octets()), &mut index);
        ensure!(status == 0, "GetBestInterface failed: {status}");
        let status = ConvertInterfaceIndexToLuid(index, &mut luid);
        ensure!(status == 0, "ConvertInterfaceIndexToLuid failed: {status}");
        Ok(Interface { luid: luid.Value, family: AF_INET })
    }
}

fn tun_present() -> bool {
    let alias: Vec<u16> = "Tono".encode_utf16().chain(std::iter::once(0)).collect();
    let mut luid = NET_LUID_LH::default();
    // SAFETY: NUL-terminated alias and a valid out pointer.
    unsafe { ConvertInterfaceAliasToLuid(alias.as_ptr(), &mut luid) == 0 }
}

fn weak_host_send(interface: Interface) -> Result<bool> {
    Ok(native::enabled()?.contains(&interface))
}

/// The local address of a connection that got a real HTTP answer.
fn answered_from() -> Result<IpAddr> {
    let timeout = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&SocketAddr::from((PROBE, 80)), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: 1.1.1.1\r\nConnection: close\r\n\r\n")?;
    let mut head = [0_u8; 5];
    stream.read_exact(&mut head)?;
    ensure!(&head == b"HTTP/", "not an HTTP answer: {head:?}");
    Ok(stream.local_addr()?.ip())
}

async fn eventually(what: &str, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let last = tokio::task::block_in_place(&mut check);
        if matches!(last, Ok(true)) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "{what}: last check was {last:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn core_pid() -> Option<u32> {
    let manager = CORE_MANAGER.lock().await;
    manager.running_core_config().await.map(|(instance, _)| instance.pid)
}

async fn session(physical: Interface, config: ClashConfig, owner: OwnerIdentity) -> Result<()> {
    CORE_MANAGER.lock().await.start_core(config, owner).await.context("connect")?;
    eventually("traffic goes through the TUN", || Ok(answered_from()? == TUN_ADDRESS)).await?;
    // The behavior this record exists for. If a later core stops doing it, this says so.
    eventually("sing-box turned weak host send off", || Ok(!weak_host_send(physical)?)).await?;
    ensure!(record_path().exists(), "the original setting must be on disk while connected");

    let crashed = core_pid().await.context("the core has a PID")?;
    let killed = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &crashed.to_string()])
        .status()?;
    ensure!(killed.success(), "taskkill failed: {killed}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while core_pid().await.is_none_or(|pid| pid == crashed) {
        ensure!(Instant::now() < deadline, "the watchdog did not restart the core");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eventually("traffic goes through the TUN again", || Ok(answered_from()? == TUN_ADDRESS)).await?;
    ensure!(!weak_host_send(physical)?, "a restarted core still has the setting off");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_recover_and_disconnect_leave_the_adapter_as_it_was() -> Result<()> {
    let Ok(core) = std::env::var("TONO_REAL_SING_BOX") else {
        eprintln!("skipping: TONO_REAL_SING_BOX is not set");
        return Ok(());
    };
    let root = std::env::temp_dir().join(format!("tono-real-core-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let config_path = root.join("config.json");
    // Tono's own TUN settings, with a direct exit in place of a node.
    let document = serde_json::json!({
        "log": { "level": "info" },
        "inbounds": [{
            "type": "tun", "tag": "Tono-TUN", "interface_name": "Tono",
            "address": ["198.18.0.1/30"], "dns_address": ["198.18.0.2"], "dns_mode": "disabled",
            "auto_route": true, "strict_route": false, "mtu": 1500, "multi_queue": false
        }],
        "outbounds": [{ "type": "direct", "tag": "direct" }],
        "route": { "auto_detect_interface": true, "final": "direct" }
    });
    std::fs::write(&config_path, serde_json::to_vec_pretty(&document)?)?;
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let config = ClashConfig {
        core_config: CoreConfig {
            core_path: core,
            core_ipc_path: r"\\.\pipe\tono-real-core-test".to_owned(),
            config_path: text(&config_path),
            config_dir: text(&root),
        },
        log_config: WriterConfig {
            directory: text(&root),
            max_log_size: 1_000_000,
            max_log_files: 1,
        },
    };
    let owner = OwnerIdentity::Windows { sid: "S-1-5-32-544".to_owned() };

    ensure!(!tun_present(), "a Tono adapter already exists");
    let direct = answered_from().context("the runner must be online before the test")?;
    let physical = physical_interface()?;
    let original = weak_host_send(physical)?;
    native::set(physical, true)?;

    let connected = session(physical, config, owner).await;
    let stopped = CORE_MANAGER.lock().await.stop_core().await;
    let restored = weak_host_send(physical);
    let forgotten = !record_path().exists();
    // Whatever happened, leave the machine as it was before judging.
    native::set(physical, original)?;
    for entry in std::fs::read_dir(&root)?.flatten() {
        if entry.path().extension().is_some_and(|extension| extension == "log") {
            eprintln!("{}", std::fs::read_to_string(entry.path()).unwrap_or_default());
        }
    }
    connected?;
    stopped.context("disconnect")?;
    ensure!(restored?, "disconnect must turn weak host send back on");
    ensure!(forgotten, "a restored setting must not stay recorded");
    eventually("the TUN is gone and the network works", || {
        Ok(!tun_present() && answered_from()? == direct)
    })
    .await?;
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
