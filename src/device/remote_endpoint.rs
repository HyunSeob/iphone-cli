//! Find RemotePairing's advertised port while the phone is still on the LAN.

use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream::FuturesUnordered};
use mdns_sd::{ServiceDaemon, ServiceEvent};

use super::{
    address::{self, RemoteAddress, WifiAddress},
    remote,
};

pub(crate) async fn discover(udid: &str, address: WifiAddress) -> Result<RemoteAddress> {
    if let Ok(value) = std::env::var("IPH_REMOTE_PAIRING_PORT") {
        let endpoint = RemoteAddress {
            address,
            port: value.parse().context("invalid RemotePairing port")?,
        };
        remote::preflight(endpoint).await?;
        return Ok(endpoint);
    }
    if let Some(saved) = address::cached_remote(udid) {
        let endpoint = RemoteAddress { address, ..saved };
        if remote::preflight(endpoint).await.is_ok() {
            return Ok(endpoint);
        }
    }
    let daemon = ServiceDaemon::new()?;
    let result = async {
        let receiver = daemon.browse("_remotepairing._tcp.local.")?;
        let mut tried = BTreeSet::new();
        let mut probes = FuturesUnordered::new();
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
                        probes.push(async move {
                            remote::preflight(endpoint).await.map(|()| endpoint)
                        });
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
    daemon.shutdown()?;
    match found {
        Ok(result) => result,
        Err(_) => bail!(
            "no RemotePairing endpoint answered; keep the phone on the same Wi-Fi for Bonjour discovery, or set IPH_REMOTE_PAIRING_PORT explicitly"
        ),
    }
}
