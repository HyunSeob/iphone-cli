//! Register a paired phone's direct address when usbmuxd discovery is empty.
//! Where lockdown refuses the address (a VPN), RemotePairing verifies it.

use std::{future::Future, path::Path};

use idevice::remote_pairing::RpPairingFile;
use serde::Deserialize;

use crate::{
    client,
    device::{
        address::{self, RemoteAddress, Verified, WifiAddress},
        conn,
        identity::{self, Identity},
        remote, remote_endpoint,
    },
    fields,
    i18n::t,
    paths,
    reply::{Fail, Res},
};

#[derive(Debug, Clone, clap::Args, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Args {
    /// The iPhone's IP address, shown in Settings > Wi-Fi > the network's info.
    #[arg(long)]
    pub ip: WifiAddress,
}

fn validate(udid: &str, _ip: WifiAddress) -> Res<()> {
    if !address::valid_udid(udid) {
        return Err(Fail::invalid(
            "UDID must contain only ASCII letters, digits and hyphens",
        ));
    }
    Ok(())
}

fn check_identity(udid: &str, identity: &Identity) -> Res<()> {
    if !identity.udid.eq_ignore_ascii_case(udid) {
        return Err(Fail::not_sent(
            "wifi_device_mismatch",
            "the address belongs to a different iPhone",
        )
        .with("expected_udid", udid)
        .with("observed_udid", identity.udid.as_str()));
    }
    Ok(())
}

/// Persist only after both the paired session and reported identity succeeded.
async fn register_at(
    state: &Path,
    udid: &str,
    ip: WifiAddress,
    by: Verified,
    probe: impl Future<Output = Res<Identity>>,
) -> Res {
    validate(udid, ip)?;
    let identity = probe.await?;
    check_identity(udid, &identity)?;
    save_verified(state, udid, ip, by, identity)
}

fn save_verified(
    state: &Path,
    udid: &str,
    ip: WifiAddress,
    by: Verified,
    identity: Identity,
) -> Res {
    address::save_as(state, udid, by, ip).map_err(|e| {
        Fail::not_sent(
            "connection_save_failed",
            format!("cannot save the verified address: {e}"),
        )
    })?;
    Ok(fields! {
        "udid": udid, "connection": "wifi",
        "source": if by == Verified::Lockdown { "direct_ip" } else { "remote_pairing" },
        "ip": ip.to_string(), "paired": true, "udid_verified": true, "address_saved": true,
        "ios_version": identity.ios_version, "model": identity.model,
        "hint": t("주소를 저장했습니다. 이후 같은 UDID로 read·doctor·MCP·스크립트를 실행할 수 있습니다. 개발자 서비스 준비 상태는 doctor로 확인하세요.",
                  "Address saved. Use the same UDID for read, doctor, MCP and scripts. Check developer-service readiness with doctor.")
    })
}

pub async fn run(udid: &str, args: Args) -> Res {
    let probe = async {
        let provider = conn::direct_provider(udid, args.ip).await.map_err(|e| {
            Fail::not_sent(
                "not_paired",
                format!("cannot get this phone's pairing record: {e:#}"),
            )
        })?;
        identity::identify(&provider).await.map_err(|f| f.hint(t(
            "아이폰을 깨워 잠금을 풀고 IP 주소를 확인하세요. 처음 연결한다면 USB로 연결해 이 컴퓨터를 신뢰해야 합니다.",
            "Wake and unlock the iPhone, confirm its IP address, and pair by USB first if needed.",
        )))
    };
    let state = paths::state_dir();
    let mut fields = match register_at(&state, udid, args.ip, Verified::Lockdown, probe).await {
        Ok(fields) => fields,
        Err(lockdown) if !remote_fallback(&lockdown) => {
            return Err(lockdown);
        }
        Err(lockdown) => {
            let port = remote_endpoint::configured_port()
                .map_err(|e| lockdown.clone().with("remote_pairing_error", e.to_string()))?;
            // Boxed so the MCP dispatcher's future stays small.
            Box::pin(register_remote(
                &state,
                udid,
                remote_endpoint::discover(udid, args.ip, port),
                async |saved| pair_local(&state, udid, saved).await,
                open_remote,
            ))
            .await
            .map_err(|r| {
                lockdown.with("remote_pairing_error", format!("{}: {}", r.code, r.message))
            })?
        }
    };
    // An existing daemon may still hold a tunnel to the previous address.
    fields.insert(
        "daemon_stopped".into(),
        client::stop_daemon(udid).await.is_some().into(),
    );
    Ok(fields)
}

fn remote_fallback(error: &Fail) -> bool {
    matches!(
        error.code.as_str(),
        "wifi_connect_failed" | "wifi_session_failed"
    )
}

async fn register_remote(
    state: &Path,
    udid: &str,
    discover: impl Future<Output = anyhow::Result<RemoteAddress>>,
    pair: impl AsyncFnOnce(Option<RpPairingFile>) -> Res<RpPairingFile>,
    mut open: impl AsyncFnMut(RemoteAddress, &mut RpPairingFile) -> anyhow::Result<Identity>,
) -> Res {
    let failed = |code: &str, e: anyhow::Error| Fail::not_sent(code, format!("{e:#}"));
    let unreachable = |e| {
        failed("remote_pairing_failed", e).hint(t(
            "폰이 Wi-Fi(핫스팟 포함)에 붙어 있고 잠금이 풀려 있는지 확인하세요. 셀룰러만으로는 폰이 연결을 받지 않습니다.",
            "Check the phone is on some Wi-Fi (a hotspot works) and unlocked. On cellular alone the phone refuses the connection.",
        ))
    };
    let name = format!("{udid}.rppair");
    let path = state.join(&name);
    let previous = match tokio::fs::read(&path).await {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed("remote_pairing_failed", e.into())),
    };
    // Some devices reset even discovery's handshake until lockdown has paired.
    // Keep discovery lazy, including when the caller supplied an explicit port.
    // A malformed plist can be repaired over trusted lockdown. Keep its
    // original bytes until both the tunnel and the address commit succeed.
    let saved = previous
        .as_deref()
        .and_then(|bytes| RpPairingFile::from_bytes(bytes).ok());
    let (endpoint, identity, pending) = if let Some(mut record) = saved {
        let endpoint = discover.await.map_err(unreachable)?;
        match open(endpoint, &mut record).await {
            Ok(identity) => (endpoint, identity, None),
            Err(e) if remote::rejected(&e) => {
                let mut replacement = pair(Some(record)).await?;
                let identity = open(endpoint, &mut replacement)
                    .await
                    .map_err(unreachable)?;
                (endpoint, identity, Some(replacement))
            }
            Err(e) => return Err(unreachable(e)),
        }
    } else {
        let mut record = pair(None).await?;
        let endpoint = discover.await.map_err(unreachable)?;
        let identity = open(endpoint, &mut record).await.map_err(unreachable)?;
        (endpoint, identity, Some(record))
    };
    check_identity(udid, &identity)?;
    let by = Verified::RemotePairing(endpoint.port.get());
    if let Some(ref record) = pending {
        paths::write_private_atomic(state, &name, &record.to_bytes())
            .map_err(|e| failed("connection_save_failed", e.into()))?;
    }
    let result = save_verified(state, udid, endpoint.address, by, identity);
    // Undo the key change if the atomic address replacement fails.
    if pending.is_some()
        && let Err(error) = result
    {
        let restore = match previous {
            Some(bytes) => paths::write_private_atomic(state, &name, &bytes),
            None => std::fs::remove_file(path),
        };
        return Err(match restore {
            Ok(()) => error,
            Err(e) => Fail::not_sent(
                "connection_save_failed",
                format!("{}; cannot restore pairing record: {e}", error.message),
            ),
        });
    }
    if pending.is_some() {
        let _ = std::fs::remove_file(state.join(format!("{name}.pending-id")));
    }
    result
}

// Reserve only a random identifier, never an unverified signing key. Failed
// registrations can reuse the same device slot without sharing it across hosts.
fn first_record(state: &Path, udid: &str) -> anyhow::Result<RpPairingFile> {
    let name = format!("{udid}.rppair.pending-id");
    let id = match std::fs::read_to_string(state.join(&name)) {
        Ok(value) => uuid::Uuid::parse_str(&value)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = uuid::Uuid::new_v4();
            paths::write_private_atomic(state, &name, id.to_string().as_bytes())?;
            id
        }
        Err(e) => return Err(e.into()),
    };
    let mut record = RpPairingFile::generate(conn::LABEL);
    record.identifier = id.to_string().to_uppercase();
    Ok(record)
}

async fn pair_local(state: &Path, udid: &str, saved: Option<RpPairingFile>) -> Res<RpPairingFile> {
    let failed = |code: &str, e: anyhow::Error| Fail::not_sent(code, format!("{e:#}"));
    let route = conn::route(udid).await.map_err(|e| {
        failed("remote_pairing_unpaired", e).hint(t(
            "VPN 주소는 폰이 USB나 같은 Wi-Fi에도 있을 때 `iph connect --ip`로 등록하세요. 처음 한 번과, 폰이 저장된 기록을 거절할 때입니다.",
            "Register a VPN address while the phone is also on USB or the same Wi-Fi: once, and again when the phone rejects the saved record.",
        ))
    })?;
    let local = match route.identity {
        Some(identity) => identity,
        None => identity::identify(&*route.provider).await?,
    };
    check_identity(udid, &local)?;
    let record = match saved {
        Some(record) => record,
        None => first_record(state, udid).map_err(|e| failed("connection_save_failed", e))?,
    };
    remote::pair(&*route.provider, record)
        .await
        .map_err(|e| failed("remote_pairing_failed", e))
}

async fn open_remote(
    endpoint: RemoteAddress,
    record: &mut RpPairingFile,
) -> anyhow::Result<Identity> {
    let tunnel = Box::pin(remote::open(endpoint, record)).await?;
    remote::identity(&tunnel.rsd)
        .ok_or_else(|| anyhow::anyhow!("the RemotePairing tunnel did not report a device UDID"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(udid: &str) -> Identity {
        Identity {
            udid: udid.into(),
            ios_version: Some("27.2.1".into()),
            model: Some("iPhone14,2".into()),
        }
    }

    #[tokio::test]
    async fn first_vpn_handshake_resets_until_lockdown_pairs() {
        for port in [49152, 55744] {
            let dir = std::env::temp_dir().join(format!("iph-first-{}", uuid::Uuid::new_v4()));
            let paired = std::cell::Cell::new(false);
            let endpoint = RemoteAddress {
                address: "100.64.0.7".parse().unwrap(),
                port: port.try_into().unwrap(),
            };
            let result = register_remote(
                &dir,
                "TEST",
                async {
                    anyhow::ensure!(
                        paired.get(),
                        "RemotePairing handshake: Connection reset by peer"
                    );
                    Ok(endpoint)
                },
                async |id| {
                    assert!(id.is_none());
                    assert!(!paired.replace(true));
                    Ok(RpPairingFile::generate("test"))
                },
                async |target, _| {
                    assert_eq!(target, endpoint);
                    Ok(identity("TEST"))
                },
            )
            .await
            .unwrap();
            assert_eq!(result["source"], "remote_pairing");
            assert!(dir.join("TEST.rppair").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn explicit_port_handshake_only_answers_after_local_pairing() {
        use idevice::remote_pairing::{RpPairingSocket, RpPairingSocketProvider};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = "127.0.0.1".parse().unwrap();
        let port = listener.local_addr().unwrap().port().try_into().unwrap();
        let paired = std::cell::Cell::new(false);
        let serve = async || {
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = RpPairingSocket::new_device(stream);
            peer.recv_plain().await.unwrap();
            if paired.get() {
                let reply = serde_json::json!({"response":{"_1":{"handshake":{"_0":{}}}}});
                peer.send_plain(reply, 0).await.unwrap();
            }
        };
        let discover = || remote_endpoint::discover("TEST", ip, Some(port));
        let timeout = std::time::Duration::from_secs(5);
        let (before, ()) =
            tokio::time::timeout(timeout, async { tokio::join!(discover(), serve()) })
                .await
                .unwrap();
        assert!(before.is_err());

        let dir = std::env::temp_dir().join(format!("iph-port-{}", uuid::Uuid::new_v4()));
        let registration = register_remote(
            &dir,
            "TEST",
            discover(),
            async |_| {
                paired.set(true);
                Ok(RpPairingFile::generate("test"))
            },
            async |endpoint, _| {
                assert_eq!(endpoint.port, port);
                Ok(identity("TEST"))
            },
        );
        let (result, ()) =
            tokio::time::timeout(timeout, async { tokio::join!(registration, serve()) })
                .await
                .unwrap();
        result.unwrap();
        let saved: RemoteAddress = std::fs::read_to_string(dir.join("TEST.remote"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(saved.port, port);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn vpn() -> RemoteAddress {
        "100.64.0.7".parse().unwrap()
    }

    #[tokio::test]
    async fn first_pair_requires_trust_and_remote_identity_before_saving() {
        let dir = std::env::temp_dir().join(format!("iph-first-{}", uuid::Uuid::new_v4()));
        for failure in ["untrusted", "discovery", "tunnel", "mismatch"] {
            let result = register_remote(
                &dir,
                "TEST",
                async {
                    assert_ne!(failure, "untrusted");
                    anyhow::ensure!(failure != "discovery", "no endpoint answered");
                    Ok(vpn())
                },
                async |_| {
                    if failure == "untrusted" {
                        return Err(Fail::not_sent(
                            "remote_pairing_unpaired",
                            "no trusted route",
                        ));
                    }
                    Ok(RpPairingFile::generate("test"))
                },
                async |_, _| {
                    anyhow::ensure!(failure != "tunnel", "no tunnel");
                    Ok(identity("OTHER"))
                },
            )
            .await;
            assert!(result.is_err(), "{failure}");
            assert!(!dir.exists(), "{failure}");
        }
    }

    #[tokio::test]
    async fn existing_record_survives_transport_errors_and_does_not_need_lockdown() {
        let dir = std::env::temp_dir().join(format!("iph-saved-{}", uuid::Uuid::new_v4()));
        let bytes = RpPairingFile::generate("test").to_bytes();
        let path = dir.join("TEST.rppair");
        paths::write_private_atomic(&dir, "TEST.rppair", &bytes).unwrap();
        for scenario in ["discovery", "timeout", "success"] {
            let before = std::fs::read(&path).unwrap();
            let result = register_remote(
                &dir,
                "TEST",
                async {
                    anyhow::ensure!(scenario != "discovery", "reset");
                    Ok(vpn())
                },
                async |_| panic!("must not re-pair"),
                async |_, _| {
                    anyhow::ensure!(scenario != "timeout", "timeout");
                    Ok(identity("TEST"))
                },
            )
            .await;
            assert_eq!(result.is_ok(), scenario == "success");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_vpn_peer_cannot_rotate_the_trusted_devices_key() {
        use idevice::remote_pairing::errors::RemotePairingError;
        let dir = std::env::temp_dir().join(format!("iph-wrong-{}", uuid::Uuid::new_v4()));
        let old = RpPairingFile::generate("test");
        paths::write_private_atomic(&dir, "TEST.rppair", &old.to_bytes()).unwrap();
        let mut device_key = old.public_key_bytes();
        let address = dir.join("TEST.remote");
        std::fs::write(&address, "192.0.2.1").unwrap();

        let result = register_remote(
            &dir,
            "TEST",
            async { Ok(vpn()) },
            async |saved| {
                let record = saved.unwrap();
                assert_eq!(record.identifier, old.identifier);
                let verify = if device_key == record.public_key_bytes() {
                    Ok(())
                } else {
                    Err(RemotePairingError::PairVerifyFailed.into())
                };
                remote::require_local_rejection(verify)
                    .map_err(|e| Fail::not_sent("remote_pairing_failed", e.to_string()))?;
                let replacement = RpPairingFile::generate("test");
                device_key = replacement.public_key_bytes();
                Ok(replacement)
            },
            async |_, _| Err(anyhow::anyhow!("wrong peer").context(remote::RecordRejected)),
        )
        .await
        .unwrap_err();
        assert!(result.message.contains("still accepts"));
        let saved = RpPairingFile::read_from_file(dir.join("TEST.rppair"))
            .await
            .unwrap();
        assert_eq!(saved.public_key_bytes(), device_key);
        assert_eq!(device_key, old.public_key_bytes());
        assert_eq!(std::fs::read_to_string(address).unwrap(), "192.0.2.1");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn failed_bootstrap_reuses_the_slot_and_preserves_missing_or_corrupt_records() {
        for corrupt in [false, true] {
            let dir = std::env::temp_dir().join(format!("iph-retry-{}", uuid::Uuid::new_v4()));
            let path = dir.join("TEST.rppair");
            if corrupt {
                paths::write_private_atomic(&dir, "TEST.rppair", b"truncated").unwrap();
            }
            let mut ids = Vec::new();
            for success in [false, true] {
                let result = register_remote(
                    &dir,
                    "TEST",
                    async {
                        anyhow::ensure!(success, "no endpoint");
                        Ok(vpn())
                    },
                    async |saved| {
                        assert!(saved.is_none());
                        let record = first_record(&dir, "TEST").unwrap();
                        ids.push(record.identifier.clone());
                        Ok(record)
                    },
                    async |_, _| Ok(identity("TEST")),
                )
                .await;
                assert_eq!(result.is_ok(), success);
                if !success {
                    assert_eq!(
                        std::fs::read(&path).ok(),
                        corrupt.then(|| b"truncated".to_vec())
                    );
                    assert!(!dir.join("TEST.remote").exists());
                }
            }
            assert_eq!(ids[0], ids[1]);
            assert_eq!(
                RpPairingFile::read_from_file(path)
                    .await
                    .unwrap()
                    .identifier,
                ids[0]
            );
            assert!(!dir.join("TEST.rppair.pending-id").exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn rejected_record_is_replaced_only_after_verified_registration() {
        for scenario in ["mismatch", "save_failure", "success"] {
            let dir = std::env::temp_dir().join(format!("iph-replace-{}", uuid::Uuid::new_v4()));
            let old = RpPairingFile::generate("test");
            paths::write_private_atomic(&dir, "TEST.rppair", &old.to_bytes()).unwrap();
            let address = dir.join("TEST.remote");
            if scenario == "save_failure" {
                std::fs::create_dir(&address).unwrap();
            } else {
                std::fs::write(&address, "192.0.2.1").unwrap();
            }
            let result = register_remote(
                &dir,
                "TEST",
                async { Ok(vpn()) },
                async |id| {
                    assert_eq!(id.unwrap().public_key_bytes(), old.public_key_bytes());
                    Ok(RpPairingFile::generate("test"))
                },
                async |_, record| {
                    if record.public_key_bytes() == old.public_key_bytes() {
                        return Err(anyhow::anyhow!("rejected").context(remote::RecordRejected));
                    }
                    Ok(identity(if scenario == "mismatch" {
                        "OTHER"
                    } else {
                        "TEST"
                    }))
                },
            )
            .await;
            let success = scenario == "success";
            assert_eq!(result.is_ok(), success);
            assert_eq!(
                std::fs::read(dir.join("TEST.rppair")).unwrap() != old.to_bytes(),
                success
            );
            if scenario == "mismatch" {
                assert_eq!(std::fs::read_to_string(address).unwrap(), "192.0.2.1");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn only_a_matching_paired_probe_replaces_the_saved_address() {
        let dir = std::env::temp_dir().join(format!("iph-direct-{}", uuid::Uuid::new_v4()));
        let udid = "TEST-PHONE";
        let old: WifiAddress = "192.0.2.1".parse().unwrap();
        let new: WifiAddress = "192.0.2.2".parse().unwrap();
        let saved = dir.join(format!("{udid}.addr"));
        let v = register_at(&dir, udid, old, Verified::Lockdown, async {
            Ok(identity(udid))
        })
        .await
        .unwrap();
        assert_eq!(v["address_saved"], true);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), old.to_string());

        for result in [
            Err(Fail::not_sent("wifi_session_failed", "rejected")),
            Err(Fail::not_sent("wifi_identity_unavailable", "unreadable")),
            Ok(identity("OTHER-PHONE")),
        ] {
            assert!(
                register_at(&dir, udid, new, Verified::Lockdown, async { result })
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), old.to_string());
        }
        register_at(&dir, udid, new, Verified::Lockdown, async {
            Ok(identity(udid))
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), new.to_string());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_remote_pairing_address_is_kept_apart_from_the_lockdown_one() {
        let dir = std::env::temp_dir().join(format!("iph-direct-{}", uuid::Uuid::new_v4()));
        let udid = "TEST-PHONE";
        let lan: WifiAddress = "192.0.2.1".parse().unwrap();
        let vpn: WifiAddress = "198.51.100.7".parse().unwrap();
        register_at(&dir, udid, lan, Verified::Lockdown, async {
            Ok(identity(udid))
        })
        .await
        .unwrap();
        let v = register_at(&dir, udid, vpn, Verified::RemotePairing(55744), async {
            Ok(identity(udid))
        })
        .await
        .unwrap();
        assert_eq!(v["source"], "remote_pairing");
        let read = |ext: &str| std::fs::read_to_string(dir.join(format!("{udid}.{ext}"))).unwrap();
        assert_eq!(read("addr"), lan.to_string());
        let endpoint: address::RemoteAddress = read("remote").parse().unwrap();
        assert_eq!(endpoint.address, vpn);
        assert_eq!(endpoint.port.get(), 55744);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_lockdown_transport_or_session_failures_try_remote_pairing() {
        for (code, expected) in [
            ("wifi_connect_failed", true),
            ("wifi_session_failed", true),
            ("invalid_argument", false),
            ("not_paired", false),
            ("wifi_device_mismatch", false),
            ("connection_save_failed", false),
            ("wifi_identity_unavailable", false),
        ] {
            assert_eq!(
                remote_fallback(&Fail::not_sent(code, "test")),
                expected,
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_target_is_rejected_before_probing_or_creating_files() {
        let dir = std::env::temp_dir().join(format!("iph-direct-{}", uuid::Uuid::new_v4()));
        let result = register_at(
            &dir,
            "../escape",
            "192.0.2.1".parse().unwrap(),
            Verified::Lockdown,
            async { panic!("must not probe") },
        )
        .await;
        assert_eq!(result.unwrap_err().code, "invalid_argument");
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn failed_cache_commit_preserves_existing_data_and_removes_the_temporary_file() {
        let dir = std::env::temp_dir().join(format!("iph-direct-{}", uuid::Uuid::new_v4()));
        let destination = dir.join("TEST-PHONE.addr");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("keep"), "previous data").unwrap();
        let result = register_at(
            &dir,
            "TEST-PHONE",
            "192.0.2.1".parse().unwrap(),
            Verified::Lockdown,
            async { Ok(identity("TEST-PHONE")) },
        )
        .await;
        assert_eq!(result.unwrap_err().code, "connection_save_failed");
        assert_eq!(
            std::fs::read_to_string(destination.join("keep")).unwrap(),
            "previous data"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
