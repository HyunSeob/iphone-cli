//! A caller with a time limit of its own kills `iph` and asks again. The
//! daemon must see that client leave on the channel it really uses, a Unix
//! socket or a named pipe, and must not take one that is still waiting for
//! one that left.
use std::time::Duration;

use iphone_cli::{
    daemon::{Request, turn},
    ipc,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::Mutex,
};

#[tokio::test]
async fn a_killed_client_loses_its_turn_and_a_waiting_one_keeps_it() {
    let id = format!("TEST-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let base = if cfg!(unix) {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let dir = base.join(format!("iph-left-{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    // This test is the only test in this process. The child gets its own
    // environment; no user daemon or phone is involved.
    unsafe {
        std::env::set_var("IPH_STATE_DIR", &dir);
    }
    let mut listener = ipc::Listener::bind(&id).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iph"))
        .args(["--udid", &id, "tap", "1,1"])
        .env("IPH_STATE_DIR", &dir)
        .env("IPH_CONFIG_DIR", dir.join("config"))
        .env_remove("IPH_TRACE")
        .env_remove("IPH_LOG")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // As `handle` does: one request line, then the wait for the session.
    let stream = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let (read, _write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);
    let mut line = String::new();
    read.read_line(&mut line).await.unwrap();
    let request: Request = serde_json::from_str(&line).unwrap();
    assert_eq!(request.cmd, "tap");

    let session = Mutex::new(());
    let running = session.lock().await;
    {
        let waiting = turn(&mut read, &session);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut waiting).await.is_err(),
            "a client that is waiting was taken for one that left"
        );
        child.kill().await.unwrap();
        let turn = tokio::time::timeout(Duration::from_secs(10), &mut waiting).await;
        assert!(matches!(turn, Ok(None)), "the killed client kept its place in the queue");
    }
    drop(running);

    drop(listener);
    ipc::cleanup(&id);
    std::fs::remove_dir_all(dir).unwrap();
}
