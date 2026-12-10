//! Register a paired phone's direct address when usbmuxd discovery is empty.
//! Where lockdown refuses the address (a VPN), RemotePairing verifies it.

use std::{future::Future, path::Path};

use serde::Deserialize;

use crate::{
    client,
    device::{
        address::{self, Verified, WifiAddress},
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
    if !identity.udid.eq_ignore_ascii_case(udid) {
        return Err(Fail::not_sent(
            "wifi_device_mismatch",
            "the address belongs to a different iPhone",
        )
        .with("expected_udid", udid)
        .with("observed_udid", identity.udid));
    }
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
            // Boxed so the MCP dispatcher's future stays small.
            let endpoint = Box::pin(remote_endpoint::discover(udid, args.ip))
                .await
                .map_err(|error| {
                    lockdown
                        .clone()
                        .with("remote_pairing_error", format!("{error:#}"))
                })?;
            let probe = Box::pin(remote_probe(udid, endpoint));
            register_at(
                &state,
                udid,
                args.ip,
                Verified::RemotePairing(endpoint.port.get()),
                probe,
            )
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

/// Pairs over USB or the same Wi-Fi the first time, or again when the phone
/// rejects the saved record, so run it there in those cases.
async fn remote_probe(udid: &str, endpoint: address::RemoteAddress) -> Res<Identity> {
    let failed = |code: &str, e: anyhow::Error| Fail::not_sent(code, format!("{e:#}"));
    let unreachable = |e| {
        failed("remote_pairing_failed", e).hint(t(
            "폰이 Wi-Fi(핫스팟 포함)에 붙어 있고 잠금이 풀려 있는지 확인하세요. 셀룰러만으로는 폰이 연결을 받지 않습니다.",
            "Check the phone is on some Wi-Fi (a hotspot works) and unlocked. On cellular alone the phone refuses the connection.",
        ))
    };
    let saved = remote::load_record(udid).await;
    let identifier = saved.as_ref().map(|r| r.identifier.clone());
    let first = match saved {
        Some(mut record) => Some(remote::open(endpoint, &mut record).await),
        None => None,
    };
    let tunnel = match first {
        Some(Ok(tunnel)) => tunnel,
        Some(Err(e)) if !remote::rejected(&e) => return Err(unreachable(e)),
        _ => {
            let route = conn::route(udid).await.map_err(|e| {
                failed("remote_pairing_unpaired", e).hint(t(
                    "VPN 주소는 폰이 USB나 같은 Wi-Fi에도 있을 때 `iph connect --ip`로 등록하세요. 처음 한 번과, 폰이 저장된 기록을 거절할 때입니다.",
                    "Register a VPN address while the phone is also on USB or the same Wi-Fi: once, and again when the phone rejects the saved record.",
                ))
            })?;
            let mut record = remote::pair(udid, &*route.provider, identifier)
                .await
                .map_err(|e| failed("remote_pairing_failed", e))?;
            remote::open(endpoint, &mut record)
                .await
                .map_err(unreachable)?
        }
    };
    remote::identity(&tunnel.rsd).ok_or_else(|| {
        Fail::not_sent(
            "wifi_identity_unavailable",
            "the RemotePairing tunnel did not report a device UDID",
        )
    })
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
