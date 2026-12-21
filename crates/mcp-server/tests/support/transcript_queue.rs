//! A successful hook exit only guarantees the local write. Wait for the
//! detached sender before inspecting a mock server or changing its behavior.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub fn path(home: &Path, session: &str) -> PathBuf {
    home.join(".contextstream/transcript-hook-state")
        .join(format!(
            "{}.json",
            hex::encode(Sha256::digest(session.as_bytes()))
        ))
}

pub async fn wait_for(home: &Path, session: &str, ready: impl Fn(&Value) -> bool) {
    let path = path(home, session);
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let data = std::fs::read(&path).expect("the hook must enqueue before returning");
        let state: Value = serde_json::from_slice(&data).unwrap();
        if ready(&state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "sender did not finish for {session}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn drained(home: &Path, session: &str) {
    wait_for(home, session, |s| s["pending"] == serde_json::json!([])).await;
}
