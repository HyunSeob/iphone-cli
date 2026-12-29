//! Exercise the CLI and MCP stdio transports against a private fake daemon.
//! The listener only records requests. No device connection is opened.
use std::{process::Stdio, time::Duration};

use iphone_cli::{daemon::Request, ipc};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn cli_and_mcp_send_the_same_multitouch_spec() {
    let id = format!("TEST-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let base = if cfg!(unix) { std::path::PathBuf::from("/tmp") } else { std::env::temp_dir() };
    let dir = base.join(format!("iph-multi-{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    // This test is alone in its process.
    unsafe {
        std::env::set_var("IPH_STATE_DIR", &dir);
    }
    let mut listener = ipc::Listener::bind(&id).unwrap();
    let spec = json!({"touches":[
        {"points":[{"at":"Map","ms":0},{"at":"Map","ms":200}]},
        {"points":[{"at":"80,500","ms":0},{"at":"80,500","ms":200}]}
    ]});
    let file = dir.join("touches.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    let rpc = json!({"jsonrpc":"2.0","method":"tools/call","id":1,
        "params":{"name":"iph_multitouch","arguments":spec}});
    for (args, stdin) in [
        (vec!["multitouch", "tap", "Map", "80,500", "--hold", "200"], String::new()),
        (vec!["multitouch", "run", file.to_str().unwrap()], String::new()),
        (vec!["multitouch", "run", "-"], spec["touches"].to_string()),
        (vec!["mcp"], format!("{rpc}\n")),
        (vec!["tap", "Map", "--fingers", "3", "--double"], String::new()),
        (vec!["swipe", "up", "--fingers", "4", "--drag"], String::new()),
        (vec!["pinch", "out", "--fingers", "5"], String::new()),
    ] {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iph"))
            .args(["--udid", &id])
            .args(&args)
            .env("IPH_STATE_DIR", &dir)
            .env("IPH_CONFIG_DIR", dir.join("config"))
            .env_remove("IPH_TRACE")
            .env_remove("IPH_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).await.unwrap();
        let accept = async {
            let mut stream = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            match args[0] {
                "multitouch" | "mcp" => {
                    assert_eq!(req.cmd, "multitouch");
                    assert_eq!(req.args, spec);
                }
                name => {
                    assert_eq!(req.cmd, name);
                    assert_eq!(req.args["fingers"], args[3].parse::<u8>().unwrap());
                    if name == "tap" {
                        assert_eq!(req.args["double"], true);
                    }
                    if name == "swipe" {
                        assert_eq!(req.args["drag"], true);
                    }
                }
            }
            stream.write_all(b"{\"ok\":true,\"outcome\":\"done\"}\n").await.unwrap();
        };
        let (output, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(child.wait_with_output(), accept) })
                .await
                .unwrap();
        let out = output.unwrap();
        assert!(out.status.success(), "{args:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        if args[0] == "mcp" {
            assert_eq!(value["result"]["isError"], false);
        } else {
            assert_eq!(value["ok"], true);
        }
    }
    drop(listener);
    ipc::cleanup(&id);
    std::fs::remove_dir_all(dir).unwrap();
}
