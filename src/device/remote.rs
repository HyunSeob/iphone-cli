//! RemotePairing: the same CDTunnel as CoreDeviceProxy, opened through the
//! phone's `remotepairingdeviced` instead of lockdown.
//!
//! Over a VPN interface (Tailscale, WireGuard) the phone's lockdownd (62078)
//! closes each connection right after accepting it, while
//! `remotepairingdeviced` (`_remotepairing._tcp`, usually 49152) serves it.
//! iph creates its own record once over a route lockdown already trusts
//! (USB or the same Wi-Fi; promptless there), then reaches the phone with
//! pair-verify → createListener → TLS-PSK.

use std::{io::Write, time::Instant};

use anyhow::{Context, Result, bail};
use idevice::{
    IdeviceService, ReadWrite,
    provider::IdeviceProvider,
    remote_pairing::{
        RemotePairingClient, RemotePairingLockdownService, RpPairingFile, RpPairingSocket,
        connect_tls_psk_tunnel_native,
    },
    rsd::RsdHandshake,
};
use tokio::net::TcpStream;

use super::{
    address::WifiAddress,
    conn::{self, Heartbeat, Tunnel, step},
    identity::Identity,
};
use crate::paths;

/// Bonjour advertises the port, but Bonjour does not cross a VPN.
const DEFAULT_PORT: u16 = 49152;

fn port() -> u16 {
    std::env::var("IPH_REMOTE_PAIRING_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

pub(crate) async fn load_record(udid: &str) -> Option<RpPairingFile> {
    RpPairingFile::read_from_file(paths::remote_pairing_record(udid))
        .await
        .ok()
}

/// Pair over `provider` (USB or same-Wi-Fi lockdown) and save the record.
/// The identifier is random so two computers never share a slot on the phone.
pub(crate) async fn pair(udid: &str, provider: &dyn IdeviceProvider) -> Result<RpPairingFile> {
    let path = paths::remote_pairing_record(udid);
    let service = step(
        "RemotePairing lockdown service",
        RemotePairingLockdownService::connect(provider),
    )
    .await?;
    let mut client = service.into_client(conn::LABEL)?;
    let mut record = RpPairingFile::generate(conn::LABEL);
    record.identifier = uuid::Uuid::new_v4().to_string().to_uppercase();
    // The phone answers pair-setup only after a pair-verify attempt failed.
    // An iPhone shows no PIN here; SRP then uses the default one.
    step(
        "RemotePairing pair",
        client.connect(&mut record, || async { "000000".to_string() }),
    )
    .await?;
    paths::ensure_private_dir(&paths::state_dir())?;
    paths::private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .and_then(|mut f| f.write_all(&record.to_bytes()))
        .with_context(|| format!("cannot save {}", path.display()))?;
    Ok(record)
}

pub(crate) async fn open(address: WifiAddress, record: &mut RpPairingFile) -> Result<Tunnel> {
    let t0 = Instant::now();
    let control = step(
        "RemotePairing connect",
        TcpStream::connect(address.socket_addr(port())),
    )
    .await?;
    let socket: Box<dyn ReadWrite> = Box::new(control);
    let mut client = RemotePairingClient::new(RpPairingSocket::new(socket), conn::LABEL);
    step("RemotePairing handshake", client.attempt_pair_verify()).await?;
    step("RemotePairing pair-verify", client.validate_pairing(record)).await?;
    let listener = step("RemotePairing createListener", client.create_tcp_listener()).await?;
    let stream = step(
        "RemotePairing tunnel connect",
        TcpStream::connect(address.socket_addr(listener)),
    )
    .await?;
    let tunnel = step(
        "TLS-PSK CDTunnel",
        connect_tls_psk_tunnel_native(stream, client.encryption_key()),
    )
    .await?;
    let info = tunnel.info.clone();
    let mut tunnel = conn::finish_tunnel(tunnel.into_inner(), &info, "wifi", t0).await?;
    tunnel.heartbeat = Some(Heartbeat::hold(client));
    Ok(tunnel)
}

pub(crate) async fn open_verified(udid: &str, address: WifiAddress) -> Result<Tunnel> {
    let mut record = load_record(udid).await.context(
        "no RemotePairing record; run `iph connect --ip` once over USB or the same Wi-Fi",
    )?;
    let tunnel = open(address, &mut record).await?;
    match identity(&tunnel.rsd) {
        Some(found) if found.udid.eq_ignore_ascii_case(udid) => Ok(tunnel),
        Some(_) => bail!("the address belongs to a different iPhone"),
        None => bail!("the tunnel did not report a device UDID"),
    }
}

pub(crate) fn identity(rsd: &RsdHandshake) -> Option<Identity> {
    let get = |key: &str| {
        rsd.properties
            .get(key)
            .and_then(|v| v.as_string())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Some(Identity {
        udid: get("UniqueDeviceID")?,
        ios_version: get("OSVersion"),
        model: get("ProductType"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rsd(properties: &[(&str, &str)]) -> RsdHandshake {
        RsdHandshake {
            services: Default::default(),
            properties: properties
                .iter()
                .map(|(k, v)| (k.to_string(), plist::Value::from(*v)))
                .collect(),
            protocol_version: 1,
            uuid: "test".into(),
        }
    }

    #[test]
    fn identity_needs_the_udid_and_keeps_the_optional_metadata() {
        let found = identity(&rsd(&[
            ("UniqueDeviceID", "TEST-PHONE"),
            ("OSVersion", "27.2.1"),
            ("ProductType", "iPhone17,5"),
        ]))
        .unwrap();
        assert_eq!(found.udid, "TEST-PHONE");
        assert_eq!(found.ios_version.as_deref(), Some("27.2.1"));
        assert_eq!(found.model.as_deref(), Some("iPhone17,5"));
        assert!(identity(&rsd(&[("OSVersion", "27.2.1")])).is_none());
        assert!(identity(&rsd(&[("UniqueDeviceID", "")])).is_none());
    }
}
