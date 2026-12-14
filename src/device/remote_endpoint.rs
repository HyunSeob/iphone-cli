//! Find RemotePairing's advertised port while the phone is still on the LAN.

use std::{collections::BTreeSet, future::Future, num::NonZeroU16, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream::FuturesUnordered};
use mdns_sd::{ServiceDaemon, ServiceEvent};

use super::{
    address::{self, RemoteAddress, WifiAddress},
    remote,
};

const COMMON_PORT: NonZeroU16 = NonZeroU16::new(49152).unwrap();

/// mdns-sd's thread runs until it is told to exit, so stop it on every path,
/// including a cancelled `connect`. A failed stop request changes nothing
/// about the endpoint already found.
struct Browser(ServiceDaemon);

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

pub(crate) fn configured_port() -> Result<Option<NonZeroU16>> {
    std::env::var("IPH_REMOTE_PAIRING_PORT")
        .ok()
        .map(|value| value.parse().context("invalid RemotePairing port"))
        .transpose()
}

pub(crate) async fn discover(
    udid: &str,
    address: WifiAddress,
    port: Option<NonZeroU16>,
) -> Result<RemoteAddress> {
    if let Some(port) = port {
        let endpoint = RemoteAddress { address, port };
        remote::preflight(endpoint).await?;
        return Ok(endpoint);
    }
    if let Some(saved) = address::cached_remote(udid) {
        let endpoint = RemoteAddress { address, ..saved };
        if remote::preflight(endpoint).await.is_ok() {
            return Ok(endpoint);
        }
    }
    let daemon = Browser(ServiceDaemon::new()?);
    let result = async {
        let receiver = daemon.0.browse("_remotepairing._tcp.local.")?;
        let mut tried = BTreeSet::new();
        let mut probes = FuturesUnordered::new();
        // Most phones listen on the first dynamic port. Try it alongside
        // Bonjour, which finds nothing when the phone is on another network.
        tried.insert(COMMON_PORT.get());
        let common = RemoteAddress {
            address,
            port: COMMON_PORT,
        };
        probes.push(
            Box::pin(async move { remote::preflight(common).await.map(|()| common) })
                as std::pin::Pin<Box<dyn Future<Output = Result<RemoteAddress>> + Send>>,
        );
        loop {
            tokio::select! {
                event = receiver.recv_async() => {
                    if let ServiceEvent::ServiceResolved(service) = event?
                        && tried.insert(service.port)
                        && let Ok(port) = service.port.try_into()
                    {
                        let endpoint = RemoteAddress { address, port };
                        // Bonjour's instance ID is not the lockdown UDID. Check
                        // ports on the requested address, never another peer.
                        probes.push(Box::pin(async move {
                            remote::preflight(endpoint).await.map(|()| endpoint)
                        }));
                    }
                },
                Some(result) = probes.next(), if !probes.is_empty() => {
                    if let Ok(endpoint) = result {
                        return Ok(endpoint);
                    }
                }
            }
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(6), result).await;
    drop(daemon);
    match found {
        Ok(result) => result,
        Err(_) => bail!(
            "no RemotePairing endpoint answered; keep the phone on the same Wi-Fi for Bonjour discovery, or set IPH_REMOTE_PAIRING_PORT explicitly"
        ),
    }
}
