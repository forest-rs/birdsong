// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Exercise the native CLI against a pinned loopback peer, even on platforms
//! where the Unix collector cannot be built.

#![cfg(feature = "lan")]

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use wtransport::{Endpoint, Identity, ServerConfig};

struct Home(std::path::PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn antigravity_client_reports_a_relative_path_over_pinned_webtransport() {
    let root = std::env::temp_dir().join(format!("bs-lan-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let home = Home(root);
    fs::create_dir(home.0.join(".git")).unwrap();
    fs::create_dir(home.0.join("src")).unwrap();
    let key = home.0.join("lan.key");
    fs::write(&key, [42; 32]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home.0, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let tls = Identity::self_signed(["localhost"]).unwrap();
    let pin = tls.certificate_chain().as_slice()[0].hash();
    let config = ServerConfig::builder()
        .with_bind_address("127.0.0.1:0".parse().unwrap())
        .with_identity(tls)
        .build();
    let server = Endpoint::server(config).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_birdsong"))
        .env("BIRDSONG_HOME", &home.0)
        .env("BIRDSONG_DEVICE", "desktop")
        .env("BIRDSONG_REMOTE", server.local_addr().unwrap().to_string())
        .env("BIRDSONG_PIN", pin.to_string())
        .args(["hook", "antigravity", "--json", "--files"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = json!({
        "cwd": home.0, "conversationId":"secret-id", "hookEventName":"PostToolUse",
        "toolCall":{"name":"edit_file","args":{"Path":home.0.join("src").join("lib.rs"), "Replacement":"secret-code"}}
    });
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let exchange = async {
        let connection = server.accept().await.await.unwrap().accept().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let mut token = [0; 32];
        recv.read_exact(&mut token).await.unwrap();
        assert_eq!(
            &token,
            blake3::keyed_hash(&[42; 32], b"birdsong/webtransport/bearer/v1").as_bytes()
        );
        let mut size = [0; 4];
        recv.read_exact(&mut size).await.unwrap();
        let len = u32::from_be_bytes(size);
        assert!(len <= 128 * 1024);
        let mut bytes = vec![0; len as usize];
        recv.read_exact(&mut bytes).await.unwrap();
        let frame: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(frame["version"], 1);
        assert_eq!(frame["payload"]["birdsong_version"], 1);
        assert!(!frame.to_string().contains("secret-"));
        let report = &frame["payload"]["message"]["Report"];
        assert_eq!(report["edits"], json!(["src/lib.rs"]));
        assert_eq!(report["session"]["host"], "antigravity");
        assert_eq!(report["phase"], "working");
        let response = json!({"version":1,"payload":{"birdsong_version":1,"message":{"Received":{
            "session":report["session"],"phase":"working","edits":1,"removed":0,"sequence":2
        }}}})
        .to_string();
        let size = u32::try_from(response.len()).unwrap().to_be_bytes();
        send.write_all(&size).await.unwrap();
        send.write_all(response.as_bytes()).await.unwrap();
        // Keep the peer alive until the CLI consumes the framed response.
        // An exiting client need not acknowledge a separate stream FIN.
        (connection, send)
    };
    let mut peer = None;
    tokio::pin!(exchange);
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            result = &mut exchange, if peer.is_none() => peer = Some(result),
            () = tokio::time::sleep(Duration::from_millis(10)) => {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
            }
            () = &mut deadline => {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("report timed out (reply sent = {}): {output:?}", peer.is_some());
            }
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(peer.is_some(), "CLI exited without a reply");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["data"]["edits"], 1);
}
