//! Kill a CLI while its command holds the real daemon's session. Use only
//! sleeps and status queries, so neither a phone nor a user daemon is involved.
use std::{fs, time::Duration};

use serde_json::Value;
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

#[tokio::test]
async fn a_killed_client_releases_the_running_batch_or_script_for_the_next_request() {
    let id = format!("TEST-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let base = if cfg!(unix) {
        "/tmp".into()
    } else {
        std::env::temp_dir()
    };
    let dir = base.join(format!("iph-running-{id}"));
    fs::create_dir_all(&dir).unwrap();
    let iph = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iph"));
        cmd.args(["--udid", &id])
            .env("IPH_STATE_DIR", &dir)
            .env("IPH_CONFIG_DIR", dir.join("config"))
            .env_remove("IPH_TRACE")
            .env_remove("IPH_LOG")
            .kill_on_drop(true);
        cmd
    };
    let mut daemon = iph().arg("daemon").spawn().unwrap();
    let pid = daemon.id().unwrap();
    let limit = Duration::from_secs(10);
    timeout(limit, async {
        while !dir.join(format!("{id}.pid")).exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let log = dir.join("events").join(format!("{pid}.jsonl"));
    for (cmd, body) in [("batch", r#"[{"sleep":60000}]"#), ("script", "sleep(60000)")] {
        let file = dir.join(cmd);
        fs::write(&file, body).unwrap();
        let mut caller = iph().arg(cmd).arg(file).spawn().unwrap();
        let recorded = |status: &str| {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|e| e["stage"] == "daemon.command" && e["details"]["command"] == cmd && e["status"] == status)
        };
        timeout(limit, async {
            while !recorded("started") {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let mut next = iph();
        let status = next.args(["debug", "status"]).output();
        tokio::pin!(status);
        assert!(timeout(Duration::from_millis(300), &mut status).await.is_err());
        caller.kill().await.unwrap();
        let out = timeout(limit, status).await.expect("session still locked").unwrap();
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["pid"], pid, "{reply}");
        assert!(recorded("abandoned"));
    }
    daemon.kill().await.unwrap();
    fs::remove_dir_all(dir).unwrap();
}
