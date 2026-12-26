//! `send` distinguishes refusal from durable queueing in its exit status.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Output, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn send(recipients: Value) -> Output {
    let home = Home(PathBuf::from("/tmp").join(format!("rn-send-{}", ulid::Ulid::generate())));
    fs::create_dir(&home.0).unwrap();
    let listener = UnixListener::bind(home.0.join("network.sock")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_reason-network"));
    cmd.env_clear()
        .env("HOME", &home.0)
        .env("REASON_NETWORK_HOME", &home.0)
        .env("REASON_NETWORK_NO_SERVICE", "1")
        .args(["send", "--from", "cli:sender", "recipient", "test mail"])
        .kill_on_drop(true);
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();
        let req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(req["op"], "send");
        let reply = json!({"id": req["id"], "ok": true, "result": {"ids": ["one"], "recipients": recipients}});
        wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
    };
    let (out, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(cmd.output(), server) })
        .await
        .expect("send test timed out");
    out.unwrap()
}

#[tokio::test]
async fn an_outright_refusal_exits_nonzero_and_keeps_the_receipt() {
    let out = send(json!([{"address": "me/recipient", "state": "refused", "note": "refused: loop guard"}])).await;
    assert!(String::from_utf8_lossy(&out.stdout).contains("refused: loop guard"));
    assert_eq!(out.status.code(), Some(1));
}

#[tokio::test]
async fn durable_queueing_is_success_even_if_another_recipient_refused() {
    let queued = json!({"address": "me/recipient", "state": "queued", "note": "queued for later"});
    let refused = json!({"address": "other/recipient", "state": "refused", "note": "refused: loop guard"});
    for recipients in [json!([queued]), json!([refused, queued])] {
        let out = send(recipients).await;
        assert!(String::from_utf8_lossy(&out.stdout).contains("queued for later"));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
}
