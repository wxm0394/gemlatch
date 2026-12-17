//! Keep process-terminating regressions outside the test runner process.
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn advisory_payload(layers: usize) -> String {
    let mut nested = "1".to_owned();
    for _ in 0..layers {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    nested
}

#[test]
fn json_advisory_child() {
    if std::env::var_os("GEMLATCH_JSON_ADVISORY_CHILD").is_none() {
        return;
    }
    // The advisory's exact raw_value feature reproducer. A successful parse
    // or controlled error is acceptable; abort/stack overflow never is.
    let input = advisory_payload(400);
    assert!(input.len() > 1_000_000);
    let _ = serde_json::from_str::<serde_json::Value>(&input);
    let truncated = &input[..input.len() - 1];
    assert!(serde_json::from_str::<serde_json::Value>(truncated).is_err());
    assert!(serde_json::from_str::<serde_json::Value>(&"[".repeat(100_000)).is_err());
}

#[test]
fn rustsec_2026_0650_cannot_terminate_parser_process() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "json_advisory_child", "--nocapture"])
        .env("GEMLATCH_JSON_ADVISORY_CHILD", "1")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "JSON regression child exited {status}");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("JSON regression child exceeded its parsing deadline");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sha256_persisted_hashes_keep_standard_encoding() {
    use sha2::{Digest, Sha256};
    fn hex(bytes: impl AsRef<[u8]>) -> String {
        bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
    assert_eq!(
        hex(Sha256::digest(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(Sha256::digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let mut digest = Sha256::new();
    for _ in 0..1000 {
        digest.update([b'a'; 1000]);
    }
    assert_eq!(
        hex(digest.finalize()),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}
