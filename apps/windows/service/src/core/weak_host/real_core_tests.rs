//! The pinned sing-box.exe on a real Windows network stack, started and stopped by the Service's
//! own Core manager: a TUN that carries traffic, a recovery after a crash, and a disconnect that
//! leaves the physical adapter as it was. The probe goes out directly; no node is involved, and the
//! kill switch stays disarmed so that a failure cannot cut the runner off.
//!
//! It changes the host's routes, so it runs only where `TONO_REAL_SING_BOX` names the binary.
//! Windows CI sets that and refuses a run without this test.

use super::{Interface, native, record_path};
use crate::core::manager::CORE_MANAGER;
use crate::core::update::security::tunnel_rows;
use crate::direct_domains::{
    CLAUDE_HOME_DOMAINS, CLAUDE_HOME_IPV4_CIDRS, CLOUD_VIDEO_DOMAINS,
};
use crate::core::{ClashConfig, CoreConfig, OwnerIdentity, WriterConfig};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs as _};
use std::time::{Duration, Instant};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceIndexToLuid, GetBestInterface,
};
use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows_sys::Win32::Networking::WinSock::AF_INET;

const TUN_ADDRESS: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
const PROBE_HOST: &str = "github.com";

/// Looked up before connecting. Tono never sends a public resolver's address DIRECT, so the usual
/// 1.1.1.1 cannot be the probe.
fn probe_address() -> Result<Ipv4Addr> {
    (PROBE_HOST, 80)
        .to_socket_addrs()?
        .find_map(|address| match address.ip() {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        })
        .context("the probe host has no IPv4 address")
}

fn physical_interface(probe: Ipv4Addr) -> Result<Interface> {
    let mut index = 0;
    let mut luid = NET_LUID_LH::default();
    // SAFETY: valid out pointers; the address is in network byte order.
    unsafe {
        let status = GetBestInterface(u32::from_ne_bytes(probe.octets()), &mut index);
        ensure!(status == 0, "GetBestInterface failed: {status}");
        let status = ConvertInterfaceIndexToLuid(index, &mut luid);
        ensure!(status == 0, "ConvertInterfaceIndexToLuid failed: {status}");
        Ok(Interface { luid: luid.Value, family: AF_INET })
    }
}

fn weak_host_send(interface: Interface) -> Result<bool> {
    Ok(native::enabled()?.contains(&interface))
}

/// The local address of a connection that got a real HTTP answer.
fn answered_from(probe: Ipv4Addr) -> Result<IpAddr> {
    let timeout = Duration::from_secs(3);
    let mut stream = TcpStream::connect_timeout(&SocketAddr::from((probe, 80)), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    write!(stream, "GET / HTTP/1.1\r\nHost: {PROBE_HOST}\r\nConnection: close\r\n\r\n")?;
    let mut head = [0_u8; 5];
    stream.read_exact(&mut head)?;
    ensure!(&head == b"HTTP/", "not an HTTP answer: {head:?}");
    Ok(stream.local_addr()?.ip())
}

/// The compiler's template with an exit that is never dialed: the probe takes the DIRECT rule.
fn document(probe: Ipv4Addr) -> Value {
    let mut runtime: Value = serde_json::from_str(include_str!(
        "../../../../../../tooling/scripts/sing-box/runtime-template.json"
    ))
    .expect("the runtime template is JSON");
    runtime["log"]["level"] = json!("info");
    runtime["inbounds"][0]["interface_name"] = json!("Tono");
    runtime["experimental"]["clash_api"]["external_controller"] = json!("127.0.0.1:9097");
    runtime["experimental"]["clash_api"]["secret"] = json!("ab".repeat(32));
    runtime["outbounds"] = json!([
        {"type": "hysteria2", "tag": "Unused", "server": "203.0.113.7", "server_port": 443,
         "password": "unused", "tls": {"enabled": true, "server_name": "example.com"}},
        {"type": "selector", "tag": "Tono-Exit", "outbounds": ["Unused"], "default": "Unused"},
        {"type": "direct", "tag": "Tono-China-Direct"}
    ]);
    // A DIRECT address is admitted only after every protected destination is pinned to the exit.
    runtime["route"]["rules"].as_array_mut().expect("the template has rules").extend([
        json!({"network": "tcp", "domain_suffix": CLOUD_VIDEO_DOMAINS.as_slice(),
               "action": "route", "outbound": "Tono-Exit"}),
        json!({"network": "tcp", "domain_suffix": CLAUDE_HOME_DOMAINS.as_slice(),
               "action": "route", "outbound": "Tono-Exit"}),
        json!({"network": "tcp", "ip_cidr": CLAUDE_HOME_IPV4_CIDRS.as_slice(),
               "action": "route", "outbound": "Tono-Exit"}),
        json!({"network": "tcp", "ip_cidr": [format!("{probe}/32")], "port": 80,
               "action": "route", "outbound": "Tono-China-Direct"}),
    ]);
    runtime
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

async fn session(
    probe: Ipv4Addr,
    physical: Interface,
    config: ClashConfig,
    owner: OwnerIdentity,
) -> Result<()> {
    CORE_MANAGER.lock().await.start_core(config, owner).await.context("connect")?;
    eventually("traffic goes through the TUN", || Ok(answered_from(probe)? == TUN_ADDRESS)).await?;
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
    eventually("traffic goes through the TUN again", || Ok(answered_from(probe)? == TUN_ADDRESS)).await?;
    ensure!(!weak_host_send(physical)?, "a restarted core still has the setting off");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_recover_and_disconnect_leave_the_adapter_as_it_was() -> Result<()> {
    let Ok(core) = std::env::var("TONO_REAL_SING_BOX") else {
        eprintln!("skipping: TONO_REAL_SING_BOX is not set");
        return Ok(());
    };
    // The watchdog's reasons for not restarting go only to the log.
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let probe = probe_address().context("the runner must be online before the test")?;
    let root = std::env::temp_dir().join(format!("tono-real-core-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    let config_path = root.join("config.json");
    let document = document(probe);
    // The watchdog admits the document again before a restart and only logs a refusal.
    crate::core::sing_box_runtime::admit_owned_runtime(&document.to_string())
        .map_err(|error| anyhow::anyhow!("the test document is not one Tono starts: {error}"))?;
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

    ensure!(tunnel_rows("Tono")?.0.is_empty(), "a Tono adapter already exists");
    let direct = answered_from(probe).context("the runner must be online before the test")?;
    let physical = physical_interface(probe)?;
    let original = weak_host_send(physical)?;
    native::set(physical, true)?;

    let connected = session(probe, physical, config, owner).await;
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
        // A killed core leaves its interface row registered, but not present.
        let (present, _) = tunnel_rows("Tono")?;
        ensure!(present.is_empty(), "still present: {present:?}");
        let source = answered_from(probe)?;
        ensure!(source == direct, "traffic leaves from {source}, not {direct}");
        Ok(true)
    })
    .await?;
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

/// Temporary diagnosis.
#[test]
fn row_facts() -> Result<()> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetIfEntry2, GetIpInterfaceEntry, MIB_IF_ROW2, MIB_IPINTERFACE_ROW,
    };
    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Locate_DevNodeW(node: *mut u32, id: *const u16, flags: u32) -> u32;
    }
    let (present, not_present) = tunnel_rows("Tono")?;
    println!("FACT rows present={present:?} not_present={not_present:?}");
    for row in present.iter().chain(&not_present) {
        let id: Vec<u16> = format!("SWD\\Wintun\\{}", row.guid)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let mut entry: MIB_IF_ROW2 = std::mem::zeroed();
            entry.InterfaceLuid.Value = row.luid;
            let entry_status = GetIfEntry2(&mut entry);
            let mut ip = Vec::new();
            for family in [2_u16, 23] {
                let mut interface: MIB_IPINTERFACE_ROW = std::mem::zeroed();
                interface.Family = family;
                interface.InterfaceLuid.Value = row.luid;
                ip.push((family, GetIpInterfaceEntry(&mut interface), interface.Connected));
            }
            let mut node = 0;
            let located = CM_Locate_DevNodeW(&mut node, id.as_ptr(), 0);
            let phantom = CM_Locate_DevNodeW(&mut node, id.as_ptr(), 1);
            println!(
                "FACT luid={} entry={entry_status} oper={} admin={} flags={:#x} ip={ip:?} devnode={located} phantom={phantom}",
                row.luid,
                entry.OperStatus,
                entry.AdminStatus,
                entry.InterfaceAndOperStatusFlags._bitfield,
            );
        }
    }
    Ok(())
}
