//! Connecting to a host: address resolution, fingerprint pinning, pairing.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use oriel_net::{
    ControlStream, Fingerprint, Identity, Paths, TrustStore, TrustedPeer, client_endpoint, pairing,
    peer_fingerprint,
};
use oriel_proto::{ClientMsg, DEFAULT_PORT, DisplayInfo, HostMsg, PROTOCOL_VERSION};

use crate::timeline::Timeline;

pub struct Connected {
    pub endpoint: quinn::Endpoint,
    pub conn: quinn::Connection,
    pub ctl: ControlStream,
    pub host_name: String,
    pub displays: Vec<DisplayInfo>,
    /// Codecs the host can encode.
    pub codecs: Vec<oriel_proto::Codec>,
    /// Host sound outputs the user can choose from.
    pub audio_devices: Vec<oriel_proto::AudioDevice>,
    /// The host can create virtual monitors.
    pub virtual_display: bool,
    /// The host's protocol version (another one than ours is worth a
    /// warning, not a refusal).
    pub host_protocol: u32,
    /// The stream was asked for already (see [`connect`]).
    pub started: bool,
    pub timeline: Timeline,
}

/// Resolve `host[:port]` (IPv6 addresses with a port go in brackets).
pub async fn resolve(address: &str) -> Result<SocketAddr> {
    let with_port = if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    } else if let Ok(ip) = address.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    } else if address
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
    {
        address.to_string()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    };
    tokio::net::lookup_host(&with_port)
        .await
        .with_context(|| format!("resolve {with_port}"))?
        .next()
        .with_context(|| format!("{with_port} did not resolve"))
}

type Opened = (quinn::Endpoint, quinn::Connection, Fingerprint);

async fn open(identity: &Identity, address: &str) -> Result<Opened> {
    open_within(identity, address, Duration::from_secs(8)).await
}

async fn open_within(identity: &Identity, address: &str, timeout: Duration) -> Result<Opened> {
    let addr = resolve(address).await?;
    let endpoint = client_endpoint(identity)?;
    handshake(endpoint, addr, timeout).await
}

/// Open the control stream and introduce this device.
async fn hello(conn: &quinn::Connection, pair: bool) -> Result<ControlStream> {
    let (send, recv) = conn.open_bi().await?;
    let mut ctl = ControlStream { send, recv };
    ctl.send(&ClientMsg::Hello {
        protocol: PROTOCOL_VERSION,
        name: device_name(),
        pair,
    })
    .await?;
    Ok(ctl)
}

/// Through the hub's relay: introduce this socket to the relay, then run
/// QUIC over it (still end to end with the host).
async fn open_relayed(identity: &Identity, relay: &oriel_proto::hub::Relay) -> Result<Opened> {
    use oriel_proto::hub::{RELAY_HELLO, RELAY_READY};
    let addr = resolve(&relay.address).await?;
    let mut hello = RELAY_HELLO.to_vec();
    hello.extend(hex::decode(&relay.token).context("relay token")?);
    let socket = tokio::task::spawn_blocking(move || -> Result<std::net::UdpSocket> {
        let socket = std::net::UdpSocket::bind(if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        socket.set_read_timeout(Some(Duration::from_millis(400)))?;
        let mut buf = [0u8; 64];
        for _ in 0..10 {
            socket.send_to(&hello, addr)?;
            if let Ok((n, from)) = socket.recv_from(&mut buf)
                && from == addr
                && &buf[..n] == RELAY_READY
            {
                return Ok(socket);
            }
        }
        anyhow::bail!("the hub's relay at {addr} does not answer")
    })
    .await??;
    let endpoint = oriel_net::client_endpoint_on(identity, socket)?;
    handshake(endpoint, addr, Duration::from_secs(8)).await
}

async fn handshake(
    endpoint: quinn::Endpoint,
    addr: SocketAddr,
    timeout: Duration,
) -> Result<Opened> {
    let conn = tokio::time::timeout(timeout, endpoint.connect(addr, "oriel")?)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "no answer from {addr}. Check that oriel is sharing there and that its \
                 firewall lets UDP port {} in",
                addr.port()
            )
        })?
        .with_context(|| format!("connect to {addr}"))?;
    let host_fp = peer_fingerprint(&conn)?;
    Ok((endpoint, conn, host_fp))
}

/// How long the direct addresses are tried alone before the hub is asked
/// to relay as well. On a LAN they answer within a few milliseconds.
const DIRECT_FIRST: Duration = Duration::from_millis(300);

/// This host as the hub knew it when its list was last fetched.
fn hub_device(paths: &Paths, fingerprint: Fingerprint) -> Option<oriel_proto::hub::Device> {
    oriel_net::hub::cached_devices(paths)
        .into_iter()
        .find(|d| oriel_net::hub::fingerprint(&d.fingerprint) == Some(fingerprint))
}

fn hub_addresses(device: Option<&oriel_proto::hub::Device>) -> Vec<String> {
    device
        .and_then(|d| d.host.as_ref())
        .map(|host| {
            host.addresses
                .iter()
                .map(|a| oriel_net::hub::join(a, host.port))
                .collect()
        })
        .unwrap_or_default()
}

/// Reach a host: its known address; with a hub login, also the other
/// addresses it reported (all at once), and soon after the hub's relay. The
/// first that answers with the host's identity wins. The device list is
/// refreshed meanwhile: nothing waits for the hub, but what it adds is
/// tried too.
/// Returns the address that answered (`None` when relayed).
async fn open_any(
    paths: &Paths,
    identity: Arc<Identity>,
    entry: Option<&oriel_net::TrustedPeer>,
    address: &str,
) -> Result<(Opened, Option<String>)> {
    let (Some(entry), Some(account)) = (entry, oriel_net::hub::account(paths)) else {
        let opened = open(&identity, address).await?;
        return Ok((opened, Some(address.to_string())));
    };
    let mut device = hub_device(paths, entry.fingerprint);
    // Debugging aid: ORIEL_DEBUG_FORCE_RELAY=1 goes through the hub.
    let force_relay = std::env::var_os("ORIEL_DEBUG_FORCE_RELAY").is_some();

    let mut tried: Vec<String> = Vec::new();
    let mut attempts: tokio::task::JoinSet<Result<(Opened, Option<String>)>> =
        tokio::task::JoinSet::new();
    let attempt_direct = |attempts: &mut tokio::task::JoinSet<_>,
                          tried: &mut Vec<String>,
                          addresses: Vec<String>| {
        for candidate in addresses {
            if force_relay || tried.contains(&candidate) {
                continue;
            }
            tried.push(candidate.clone());
            let identity = identity.clone();
            attempts.spawn(async move {
                open_within(&identity, &candidate, Duration::from_secs(4))
                    .await
                    .map(|o| (o, Some(candidate)))
            });
        }
    };
    let mut addresses = vec![address.to_string()];
    addresses.extend(hub_addresses(device.as_ref()));
    attempt_direct(&mut attempts, &mut tried, addresses);

    // On its own task, so that it completes even when a direct address
    // answers first.
    let mut refresh = {
        let paths = paths.clone();
        tokio::spawn(async move { refresh_hub(&paths).await })
    };
    let mut refreshed = false;
    let relay_after = tokio::time::sleep(DIRECT_FIRST);
    tokio::pin!(relay_after);
    let mut relay_due = force_relay;
    let mut relayed = false;
    let mut errors: Vec<anyhow::Error> = Vec::new();
    // Something else answered at one of the addresses.
    let mut stranger = None;
    loop {
        if (relay_due || attempts.is_empty())
            && !relayed
            && let Some(device) = &device
        {
            relayed = true;
            tracing::info!(host = %device.name, "no direct route yet; asking the hub to relay");
            let (account, id, identity) = (account.clone(), device.id.clone(), identity.clone());
            attempts.spawn(async move {
                let relay = tokio::task::spawn_blocking(move || account.relay(&id))
                    .await?
                    .context("the hub cannot relay")?;
                Ok((open_relayed(&identity, &relay).await?, None))
            });
        }
        if attempts.is_empty() && refreshed {
            break;
        }
        tokio::select! {
            Some(result) = attempts.join_next() => match result {
                Ok(Ok((opened, via))) if opened.2 == entry.fingerprint => {
                    return Ok((opened, via));
                }
                Ok(Ok(other)) => {
                    stranger.get_or_insert(other);
                }
                Ok(Err(e)) => errors.push(e),
                Err(_) => {}
            },
            _ = &mut refresh, if !refreshed => {
                refreshed = true;
                device = hub_device(paths, entry.fingerprint);
                attempt_direct(&mut attempts, &mut tried, hub_addresses(device.as_ref()));
            }
            _ = &mut relay_after, if !relay_due => relay_due = true,
        }
    }
    // The caller explains what a stranger means.
    if let Some(other) = stranger {
        return Ok(other);
    }
    let errors: Vec<String> = errors.iter().map(|e| format!("{e:#}")).collect();
    bail!("{}", errors.join("; "))
}

/// Fetch the hub account's devices (a few seconds at most), adding its
/// hosts to the known hosts.
async fn refresh_hub(paths: &Paths) {
    let p = paths.clone();
    let fetch = tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(account) = oriel_net::hub::account(&p) {
            oriel_net::hub::store_devices(&p, &account.devices()?)?;
        }
        Ok(())
    });
    match tokio::time::timeout(Duration::from_secs(4), fetch).await {
        Ok(Ok(Err(e))) => tracing::warn!("cannot reach the hub: {e:#}"),
        Err(_) => tracing::warn!("the hub does not answer"),
        _ => {}
    }
}

/// Connect to a paired host. `target` is a known host's name or an address.
/// With `start`, the host is asked to stream right away, without waiting for
/// its answer first.
pub async fn connect(
    paths: &Paths,
    target: &str,
    start: Option<oriel_proto::StreamSettings>,
    timeline: Timeline,
) -> Result<Connected> {
    let identity = Identity::load_or_create(&paths.config_dir)?;
    let mut known = TrustStore::load(&paths.known_hosts())?;
    // A host of the hub account not seen yet.
    if known.lookup(target).is_none() && oriel_net::hub::account(paths).is_some() {
        refresh_hub(paths).await;
        known = TrustStore::load(&paths.known_hosts())?;
    }
    let entry = known.lookup(target).cloned();
    let address = entry
        .as_ref()
        .and_then(|e| {
            (e.name.eq_ignore_ascii_case(target))
                .then(|| e.address.clone())
                .flatten()
        })
        .unwrap_or_else(|| target.to_string());
    let ((endpoint, conn, host_fp), reached) =
        open_any(paths, Arc::new(identity), entry.as_ref(), &address).await?;
    timeline.mark("handshake");
    // Check the host before telling it anything or reading what it says.
    let Some(trusted) = known.by_fingerprint(&host_fp).cloned() else {
        conn.close(0u32.into(), b"unknown host");
        if entry.is_some() {
            bail!(
                "the host at {address} presented a different identity ({}) than when it was paired. \
                 If it was reinstalled, pair again with `oriel pair`",
                host_fp.short()
            );
        }
        bail!("{address} is not a paired host; pair first with `oriel pair {address} --pin <PIN>`");
    };
    let mut ctl = hello(&conn, false).await?;
    let started = start.is_some();
    if let Some(settings) = start {
        ctl.send(&ClientMsg::StartStream(settings)).await?;
    }
    let welcome = ctl.recv().await.map_err(|e| {
        if e.downcast_ref::<oriel_proto::ProtoError>().is_some() {
            anyhow::anyhow!(
                "cannot understand the host: it runs a version of oriel too different from \
                 this one (protocol {PROTOCOL_VERSION}); update both"
            )
        } else {
            e
        }
    })?;
    match welcome {
        HostMsg::Welcome {
            protocol,
            name,
            displays,
            codecs,
            audio_devices,
            virtual_display,
        } => {
            timeline.mark("welcome");
            if protocol != PROTOCOL_VERSION {
                tracing::warn!(
                    host = protocol,
                    client = PROTOCOL_VERSION,
                    "the host speaks another protocol version"
                );
            }
            let address = reached.unwrap_or_else(|| trusted.address.clone().unwrap_or_default());
            if trusted.address.as_deref() != Some(address.as_str()) || trusted.name != name {
                let mut updated = trusted.clone();
                updated.address = Some(address.clone());
                // The hub may have added hosts meanwhile.
                known = TrustStore::load(&paths.known_hosts())?;
                known.upsert(updated);
                known.save(&paths.known_hosts())?;
            }
            Ok(Connected {
                endpoint,
                conn,
                ctl,
                host_name: name,
                displays,
                codecs,
                audio_devices,
                virtual_display,
                host_protocol: protocol,
                started,
                timeline,
            })
        }
        HostMsg::Rejected { reason } => bail!("host refused the connection: {reason}"),
        other => bail!("unexpected reply from host: {other:?}"),
    }
}

/// Whether a paired host answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Online,
    Offline,
    /// Something answers at the address, but with another identity.
    Changed,
}

/// Check every known host with a bare handshake (no session, nothing shown
/// on the host). Each result is passed to `found` as it comes in, so a host
/// that is off does not hold up the others.
pub async fn probe(
    paths: &Paths,
    hosts: &[TrustedPeer],
    found: impl Fn(&str, Reach) + Send + Sync + 'static,
) -> Result<()> {
    let identity = Identity::load_or_create(&paths.config_dir)?;
    let endpoint = client_endpoint(&identity)?;
    let found = Arc::new(found);
    let mut checks = tokio::task::JoinSet::new();
    for host in hosts.iter().cloned() {
        let (endpoint, found) = (endpoint.clone(), found.clone());
        checks.spawn(async move {
            let attempt = async {
                let address = host.address.as_ref().context("no address")?;
                let addr = resolve(address).await?;
                let conn = endpoint.connect(addr, "oriel")?.await?;
                let fingerprint = peer_fingerprint(&conn)?;
                conn.close(0u32.into(), PROBE_REASON);
                anyhow::Ok(fingerprint)
            };
            let reach = match tokio::time::timeout(Duration::from_secs(3), attempt).await {
                Ok(Ok(fp)) if fp == host.fingerprint => Reach::Online,
                Ok(Ok(_)) => Reach::Changed,
                _ => Reach::Offline,
            };
            found(&host.name, reach);
        });
    }
    while checks.join_next().await.is_some() {}
    endpoint.wait_idle().await;
    Ok(())
}

/// The close reason of a reachability check, which hosts don't log.
pub const PROBE_REASON: &[u8] = oriel_proto::PROBE_REASON;

/// Pair with the host at `address` using the PIN it shows. Returns its name.
pub async fn pair(paths: &Paths, address: &str, pin: &str, name: Option<&str>) -> Result<String> {
    let identity = Identity::load_or_create(&paths.config_dir)?;
    let (_endpoint, conn, host_fp) = open(&identity, address).await?;
    let mut ctl = hello(&conn, true).await?;
    let host_name = match ctl.recv().await? {
        HostMsg::Welcome { name, .. } => name,
        HostMsg::Rejected { reason } => bail!("host refused pairing: {reason}"),
        other => bail!("unexpected reply from host: {other:?}"),
    };
    pairing::pair_as_client(&mut ctl, pin, &identity.fingerprint, &host_fp).await?;
    let name = name.map(str::to_string).unwrap_or(host_name);
    let mut known = TrustStore::load(&paths.known_hosts())?;
    known.upsert(TrustedPeer {
        name: name.clone(),
        fingerprint: host_fp,
        address: Some(address.to_string()),
    });
    known.save(&paths.known_hosts())?;
    conn.close(0u32.into(), b"paired");
    Ok(name)
}

/// What the platform calls this device, where the environment does not
/// say: macOS has no /etc/hostname (and shells do not export HOSTNAME), and
/// Android has neither.
fn platform_name() -> Option<String> {
    #[cfg(target_os = "macos")]
    return std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    // The name shown in Settings → About phone, else the model.
    #[cfg(target_os = "android")]
    return crate::android::device_name().or_else(|| {
        android_system_properties::AndroidSystemProperties::new()
            .get("ro.product.model")
            .filter(|s| !s.is_empty())
    });
    #[allow(unreachable_code)]
    None
}

pub fn device_name() -> String {
    std::env::var("ORIEL_NAME")
        .ok()
        .or_else(platform_name)
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .or_else(system_hostname)
        .unwrap_or_else(|| "oriel-client".into())
}

/// The kernel's hostname (Linux without /etc/hostname, macOS without a
/// computer name).
fn system_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most buf.len() bytes.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
        let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        let name = String::from_utf8_lossy(&buf[..len]).trim().to_string();
        // Android reports "localhost".
        return (ok && !name.is_empty() && name != "localhost").then_some(name);
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(name: &str) -> Paths {
        let config_dir =
            std::env::temp_dir().join(format!("oriel-connect-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&config_dir).unwrap();
        Paths { config_dir }
    }

    /// Accepts connections until dropped.
    fn listen(name: &str) -> (quinn::Endpoint, Fingerprint, u16) {
        let identity = Identity::load_or_create(&paths(name).config_dir).unwrap();
        let endpoint = oriel_net::server_endpoint(&identity, ([127, 0, 0, 1], 0).into()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let accepting = endpoint.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        conn.closed().await;
                    }
                });
            }
        });
        (endpoint, identity.fingerprint, port)
    }

    /// The paired address now belongs to another computer, and the hub
    /// takes requests without ever answering: the address the hub reported
    /// earlier is used at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn neither_a_stranger_nor_a_silent_hub_holds_up_connecting() {
        let hub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (_stranger, _, wrong_port) = listen("stranger");
        let (_host, fingerprint, port) = listen("host");
        let paths = paths("client");
        let account = oriel_net::hub::Account {
            url: format!("http://{}", hub.local_addr().unwrap()),
            token: "t".into(),
            device_id: "me".into(),
            user: "me".into(),
        };
        oriel_net::hub::save_account(&paths.hub_account(), &account).unwrap();
        let devices = oriel_proto::hub::Devices {
            devices: vec![oriel_proto::hub::Device {
                id: "host".into(),
                name: "host".into(),
                fingerprint: hex::encode(fingerprint.0),
                platform: "linux".into(),
                host: Some(oriel_proto::hub::HostInfo {
                    port,
                    addresses: vec!["127.0.0.1".into()],
                }),
                online: true,
                last_seen: 0,
                this_device: false,
                wakeable: false,
            }],
            user: "me".into(),
        };
        oriel_net::hub::store_devices(&paths, &devices).unwrap();
        let entry = TrustedPeer {
            name: "host".into(),
            fingerprint,
            address: Some(format!("127.0.0.1:{wrong_port}")),
        };
        let identity = Arc::new(Identity::load_or_create(&paths.config_dir).unwrap());
        let address = entry.address.clone().unwrap();
        let connecting = open_any(&paths, identity, Some(&entry), &address);
        // The hub's own time limit is several seconds.
        let ((_, _, found), via) = tokio::time::timeout(Duration::from_secs(2), connecting)
            .await
            .expect("connecting waited for the hub")
            .unwrap();
        assert_eq!(found, fingerprint);
        assert_eq!(via, Some(format!("127.0.0.1:{port}")));
        let _ = std::fs::remove_dir_all(&paths.config_dir);
    }
}
