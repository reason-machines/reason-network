//! `listen` owns the mailbox until its output is acknowledged.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{fs, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        UnixListener,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::Command,
};

type Requests = tokio::io::Lines<BufReader<OwnedReadHalf>>;

struct Mailbox {
    home: PathBuf,
    listener: UnixListener,
}

impl Mailbox {
    fn new() -> Self {
        // Unix socket addresses must be short, including on macOS.
        let home = PathBuf::from("/tmp").join(format!("rn-listen-{}", ulid::Ulid::generate()));
        fs::create_dir(&home).unwrap();
        let listener = UnixListener::bind(home.join("network.sock")).unwrap();
        Self { home, listener }
    }

    fn listen(&self, name: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_reason-network"));
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("REASON_NETWORK_HOME", &self.home)
            .env("REASON_NETWORK_NO_SERVICE", "1")
            .args(["listen", "--as", name, "--wait", "0"])
            .kill_on_drop(true);
        cmd
    }

    async fn inbox(&self, name: &str, mail: bool) -> (Requests, OwnedWriteHalf) {
        let (stream, _) = self.listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();
        let hook = request(&mut lines, "hook").await;
        assert_eq!(hook["event"], "stop");
        assert_eq!(hook["session_id"], name);
        reply(&mut wr, &hook, json!({"address": format!("me/{name}")})).await;
        let peek = request(&mut lines, "inbox").await;
        assert_eq!(peek["key"], format!("cli:{name}"));
        assert_eq!(peek["peek"], true);
        let messages = if mail {
            json!([{"id": "one", "from": "me/sender", "to": format!("me/{name}"), "body": "test mail", "wake": false, "sent_at": 0}])
        } else {
            json!([])
        };
        reply(&mut wr, &peek, json!({"messages": messages, "text": "test mail"})).await;
        (lines, wr)
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

async fn request(lines: &mut Requests, op: &str) -> Value {
    let line = lines.next_line().await.unwrap().expect("CLI disconnected");
    let req: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(req["op"], op, "{req}");
    req
}

async fn reply(wr: &mut OwnedWriteHalf, req: &Value, result: Value) {
    let reply = json!({"id": req["id"], "ok": true, "result": result});
    wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
}

async fn finish(lines: &mut Requests, wr: &mut OwnedWriteHalf, ack: &Value) {
    assert_eq!(ack["ids"], json!(["one"]));
    reply(wr, ack, Value::Null).await;
    let prompt = request(lines, "hook").await;
    assert_eq!(prompt["event"], "prompt");
    reply(wr, &prompt, json!({})).await;
}

#[tokio::test]
async fn one_listener_per_slug_until_acknowledged() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mailbox = Mailbox::new();
        let first = mailbox.listen("My Inbox").stdout(Stdio::piped()).spawn().unwrap();
        let (mut lines, mut wr) = mailbox.inbox("my-inbox", true).await;
        let ack = request(&mut lines, "delivered").await;

        // Another mailbox can listen, but this one must not register or peek while we hold the ack.
        let other = mailbox.listen("other").stdout(Stdio::piped()).spawn().unwrap();
        let (_other_lines, _other_wr) = mailbox.inbox("other", false).await;
        assert!(other.wait_with_output().await.unwrap().status.success());
        let mut second = mailbox.listen("MY-inbox");
        let second = tokio::select! {
            out = second.output() => out.unwrap(),
            _ = mailbox.listener.accept() => panic!("a second listener reached the daemon before the first acknowledged"),
        };
        assert!(!second.status.success());
        assert!(second.stdout.is_empty());
        assert!(String::from_utf8_lossy(&second.stderr).contains("already listening"));

        finish(&mut lines, &mut wr, &ack).await;
        let first = first.wait_with_output().await.unwrap();
        assert!(first.status.success());
        assert_eq!(first.stdout, b"test mail\n");
    })
    .await
    .expect("listener test timed out");
}

#[tokio::test]
async fn failed_stdout_leaves_mail_for_the_next_listener() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mailbox = Mailbox::new();
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut first = mailbox.listen("inbox").stdout(Stdio::from(writer)).spawn().unwrap();
        let (mut lines, _wr) = mailbox.inbox("inbox", true).await;
        assert!(lines.next_line().await.unwrap().is_none(), "mail was acknowledged despite a failed write");
        assert!(!first.wait().await.unwrap().success());

        let next = mailbox.listen("inbox").stdout(Stdio::piped()).spawn().unwrap();
        let (mut lines, mut wr) = mailbox.inbox("inbox", true).await;
        let ack = request(&mut lines, "delivered").await;
        finish(&mut lines, &mut wr, &ack).await;
        let next = next.wait_with_output().await.unwrap();
        assert!(next.status.success());
        assert_eq!(next.stdout, b"test mail\n");
    })
    .await
    .expect("listener test timed out");
}
