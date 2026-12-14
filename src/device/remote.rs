//! RemotePairing: the same CDTunnel as CoreDeviceProxy, opened through the
//! phone's `remotepairingdeviced` instead of lockdown.
//!
//! Over a VPN interface (Tailscale, WireGuard) the phone's lockdownd (62078)
//! closes each connection right after accepting it, while
//! `remotepairingdeviced` (`_remotepairing._tcp`, usually 49152) serves it.
//! iph creates its own record once over a route lockdown already trusts
//! (USB or the same Wi-Fi; promptless there), then reaches the phone with
//! pair-verify → createListener → TLS-PSK.

use std::time::Instant;

use anyhow::{Context, Result, bail};
use idevice::{
    IdeviceError, IdeviceService, ReadWrite,
    provider::IdeviceProvider,
    remote_pairing::{
        RemotePairingClient, RemotePairingLockdownService, RpPairingFile, RpPairingSocket,
        connect_tls_psk_tunnel_native, errors::RemotePairingError,
    },
    rsd::RsdHandshake,
};
use tokio::net::TcpStream;

use super::{
    address::RemoteAddress,
    conn::{self, Heartbeat, Tunnel, step},
    identity::Identity,
};
use crate::paths;

async fn load_record(udid: &str) -> Option<RpPairingFile> {
    RpPairingFile::read_from_file(paths::remote_pairing_record(udid))
        .await
        .ok()
}

/// The phone no longer accepts the saved record, e.g. after its pairings were reset.
#[derive(Debug)]
pub(crate) struct RecordRejected;

impl std::fmt::Display for RecordRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the phone rejected the saved RemotePairing record")
    }
}

pub(crate) fn rejected(e: &anyhow::Error) -> bool {
    e.downcast_ref::<RecordRejected>().is_some()
}

/// A different VPN peer can reject a perfectly good key. Only a rejection
/// from the selected device's trusted lockdown service authorizes rotation.
pub(crate) fn require_local_rejection(result: Result<(), IdeviceError>) -> Result<()> {
    match result {
        Ok(()) => {
            bail!("the selected device still accepts the saved key; check the VPN address and port")
        }
        Err(IdeviceError::RemotePairing(RemotePairingError::PairVerifyFailed)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn pair(
    provider: &dyn IdeviceProvider,
    mut record: RpPairingFile,
) -> Result<RpPairingFile> {
    let service = step(
        "RemotePairing lockdown service",
        RemotePairingLockdownService::connect(provider),
    )
    .await?;
    let mut client = service.into_client(conn::LABEL)?;
    // connect() would run pair-setup on *any* verification error, including
    // transport errors. Only proceed on an explicit pair-verify rejection.
    step(
        "RemotePairing lockdown handshake",
        client.attempt_pair_verify(),
    )
    .await?;
    step("RemotePairing lockdown verify", async {
        require_local_rejection(client.validate_pairing(&mut record).await)
    })
    .await?;
    step(
        "RemotePairing pair",
        client.pair(&mut record, || async { "000000".to_string() }),
    )
    .await?;
    Ok(record)
}

async fn control(
    endpoint: RemoteAddress,
) -> Result<RemotePairingClient<RpPairingSocket<Box<dyn ReadWrite>>>> {
    let control = step(
        "RemotePairing connect",
        TcpStream::connect(endpoint.address.socket_addr(endpoint.port.get())),
    )
    .await?;
    let socket: Box<dyn ReadWrite> = Box::new(control);
    let mut client = RemotePairingClient::new(RpPairingSocket::new(socket), conn::LABEL);
    step("RemotePairing handshake", client.attempt_pair_verify()).await?;
    Ok(client)
}

pub(crate) async fn preflight(endpoint: RemoteAddress) -> Result<()> {
    control(endpoint).await?;
    Ok(())
}

fn verify_error(error: IdeviceError) -> anyhow::Error {
    match error {
        IdeviceError::RemotePairing(RemotePairingError::PairVerifyFailed) => {
            anyhow::Error::new(error).context(RecordRejected)
        }
        error => anyhow::Error::new(error),
    }
}

pub(crate) async fn open(endpoint: RemoteAddress, record: &mut RpPairingFile) -> Result<Tunnel> {
    let t0 = Instant::now();
    let mut client = control(endpoint).await?;
    // step formats dependency errors for diagnostics, so carry only the typed
    // rejection marker across that boundary; timeout and EOF stay transport errors.
    let mut rejection = false;
    let result = step("RemotePairing pair-verify", async {
        client.validate_pairing(record).await.map_err(|error| {
            let error = verify_error(error);
            rejection = rejected(&error);
            error
        })
    })
    .await;
    match result {
        Err(error) if rejection => return Err(error.context(RecordRejected)),
        result => result?,
    }
    let listener = step("RemotePairing createListener", client.create_tcp_listener()).await?;
    let stream = step(
        "RemotePairing tunnel connect",
        TcpStream::connect(endpoint.address.socket_addr(listener)),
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

pub(crate) async fn open_verified(udid: &str, address: RemoteAddress) -> Result<Tunnel> {
    let mut record = load_record(udid).await.context(
        "no RemotePairing record; run `iph connect --ip` once over USB or the same Wi-Fi",
    )?;
    let tunnel = open(address, &mut record).await.map_err(|e| {
        if rejected(&e) {
            e.context("run `iph connect --ip` again over USB or the same Wi-Fi to pair anew")
        } else {
            e
        }
    })?;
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

    #[tokio::test]
    async fn preflight_requires_a_remote_pairing_handshake_not_just_an_open_port() {
        use idevice::remote_pairing::RpPairingSocketProvider;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = RemoteAddress {
            address: "127.0.0.1".parse().unwrap(),
            port: listener.local_addr().unwrap().port().try_into().unwrap(),
        };
        for valid in [true, false] {
            let (probe, ()) = tokio::join!(preflight(endpoint), async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut peer = RpPairingSocket::new_device(stream);
                peer.recv_plain().await.unwrap();
                let response = if valid {
                    serde_json::json!({"response":{"_1":{"handshake":{"_0":{}}}}})
                } else {
                    serde_json::json!({"unrelated":"service"})
                };
                peer.send_plain(response, 0).await.unwrap();
            });
            assert_eq!(probe.is_ok(), valid);
        }
    }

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
    fn only_a_pair_verify_rejection_counts_as_a_stale_record() {
        assert!(require_local_rejection(Ok(())).is_err());
        assert!(require_local_rejection(Err(RemotePairingError::PairVerifyFailed.into())).is_ok());
        assert!(
            require_local_rejection(Err(IdeviceError::Socket(
                std::io::ErrorKind::TimedOut.into()
            )))
            .is_err()
        );
        let stale = verify_error(RemotePairingError::PairVerifyFailed.into()).context("open");
        assert!(rejected(&stale));
        for error in [
            IdeviceError::Socket(std::io::ErrorKind::TimedOut.into()),
            IdeviceError::Socket(std::io::ErrorKind::UnexpectedEof.into()),
            RemotePairingError::MalformedTlv.into(),
        ] {
            assert!(!rejected(&verify_error(error).context("open")));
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
