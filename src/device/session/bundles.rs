//! Optional metadata for read. AX labels are localized, so match by executable.
use super::{
    AppListEntry, AppServiceClient, Duration, ReadWrite, RsdService, Session, Tunnel, bounded, fetch_apps, plain_path,
    streams_apps,
};
use crate::ax::tree::AppInfo;
use idevice::core_device::ProcessToken;
use tokio::time::Instant;

const CACHE_FOR: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Cache(Vec<(AppInfo, Instant)>);

impl Cache {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    async fn fill<'a>(
        &mut self,
        visible: &mut [AppInfo],
        lookup: impl Future<Output = Result<(&'a [AppListEntry], Vec<ProcessToken>), String>>,
    ) {
        let now = Instant::now();
        self.0.retain(|(_, until)| *until > now);
        let mut missing = Vec::new();
        for app in visible {
            if let Some((hit, _)) = self.0.iter().find(|(a, _)| a.pid == app.pid && a.name == app.name) {
                app.bundle_id.clone_from(&hit.bundle_id);
            } else {
                self.0.retain(|(a, _)| a.pid != app.pid);
                missing.push(app);
            }
        }
        if missing.is_empty() {
            return;
        }
        let (installed, processes) = match bounded("read bundle ids", 2, lookup).await {
            Ok(processes) => processes,
            Err(why) => {
                crate::device::ax::trace(|| format!("bundle ids omitted ({why})"));
                (&[][..], Vec::new())
            }
        };
        for app in missing {
            app.bundle_id = processes
                .iter()
                .find(|p| i64::from(p.pid) == app.pid)
                .and_then(|p| p.executable_url.as_ref())
                .and_then(|url| bundle_for(installed, &url.relative));
            let ttl = if app.bundle_id.is_some() { CACHE_FOR } else { RETRY_AFTER };
            self.0.push((app.clone(), Instant::now() + ttl));
        }
    }
}

// Open only on the existing tunnel. The normal service retry can reset AX,
// input and recording, which a failed metadata lookup must never do.
async fn connect(tunnel: &Tunnel) -> Result<AppServiceClient<Box<dyn ReadWrite>>, String> {
    AppServiceClient::connect_rsd(&mut tunnel.adapter.clone(), &mut tunnel.rsd.clone())
        .await
        .map_err(|e| format!("app service: {e:?}"))
}

impl Session {
    pub(crate) async fn fill_bundle_ids(&mut self, visible: &mut [AppInfo]) {
        let Some(tunnel) = self.tunnel.as_ref() else { return };
        let lookup = async {
            if self.apps.is_none() {
                self.apps = Some(fetch_apps(connect(tunnel).await?, streams_apps(tunnel)).await?);
            }
            let processes =
                connect(tunnel).await?.list_processes().await.map_err(|e| format!("list processes: {e:?}"))?;
            Ok((self.apps.as_deref().unwrap_or_default(), processes))
        };
        self.bundle_ids.fill(visible, lookup).await;
    }
}

fn bundle_for(apps: &[AppListEntry], executable: &str) -> Option<String> {
    let exe = plain_path(executable);
    let mut longest = 0;
    let mut found = None;
    for app in apps {
        let dir = plain_path(&app.path);
        if !dir.starts_with('/')
            || dir.len() < longest
            || !exe.strip_prefix(&dir).is_some_and(|rest| rest.starts_with('/'))
        {
            continue;
        }
        if dir.len() > longest {
            longest = dir.len();
            found = Some(&app.bundle_identifier);
        } else if found != Some(&app.bundle_identifier) {
            found = None;
        }
    }
    found.filter(|id| !id.is_empty()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::ExecutableUrl;
    use serde_json::json;

    fn listed(path: &str, id: &str) -> AppListEntry {
        serde_json::from_value(json!({
            "isRemovable": true, "name": "English", "isFirstParty": false, "path": path,
            "bundleIdentifier": id, "isDeveloperApp": false, "isInternal": false,
            "isHidden": false, "isAppClip": false
        }))
        .unwrap()
    }

    fn visible(pid: i64, name: &str) -> AppInfo {
        AppInfo { pid, name: Some(name.into()), bundle_id: None }
    }

    #[test]
    fn match_the_deepest_unambiguous_directory_after_decoding_both_paths() {
        let mut apps =
            vec![listed("file:///private/var/My%20App.app/", "app"), listed("/var/My App.app/A.app", "child")];
        assert_eq!(bundle_for(&apps, "/var/My App.app/main").as_deref(), Some("app"));
        assert_eq!(bundle_for(&apps, "file:///private/var/My%20App.app/A.app/main").as_deref(), Some("child"));
        assert_eq!(bundle_for(&apps, "/var/My App.appx/main"), None);
        assert_eq!(bundle_for(&apps, "/System/SpringBoard.app/main"), None);
        apps.push(listed("/private/var/My App.app/A.app", "other"));
        assert_eq!(bundle_for(&apps, "/var/My App.app/A.app/main"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn cached_ids_survive_a_timeout_and_misses_expire() {
        let apps = [listed("/Applications/Preferences.app", "com.apple.Preferences")];
        let lookup = async || {
            Ok((
                &apps[..],
                vec![ProcessToken {
                    pid: 42,
                    executable_url: Some(ExecutableUrl {
                        relative: "/Applications/Preferences.app/Preferences".into(),
                    }),
                }],
            ))
        };
        let mut cache = Cache::default();
        let mut first = [visible(42, "설정")];
        cache.fill(&mut first, lookup()).await;
        assert_eq!(first[0].bundle_id.as_deref(), Some("com.apple.Preferences"));
        let mut next = [visible(42, "설정"), visible(7, "Unknown")];
        let start = tokio::time::Instant::now();
        cache.fill(&mut next, std::future::pending()).await;
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(next[0], first[0]);
        assert_eq!(serde_json::to_value(&next[1]).unwrap(), json!({"pid":7,"name":"Unknown"}));
        cache.fill(&mut next, async { panic!("cached hits and misses should not query") }).await;
        tokio::time::advance(RETRY_AFTER).await;
        cache.fill(&mut next, async { Err("offline".into()) }).await;
        assert_eq!(next[0], first[0]);
        tokio::time::advance(CACHE_FOR).await;
        cache.fill(&mut next, async { Err("offline".into()) }).await;
        assert!(next[0].bundle_id.is_none());
        cache.clear();
        cache.fill(&mut next, lookup()).await;
        assert_eq!(next[0], first[0]);
        let mut reused = [visible(42, "Other")];
        cache.fill(&mut reused, async { Err("offline".into()) }).await;
        assert!(reused[0].bundle_id.is_none());
    }
}
