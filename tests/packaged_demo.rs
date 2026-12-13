//! Exercise the same offline download checks on macOS and Linux.
#![cfg(unix)]

use sha2::{Digest, Sha256};
use std::{fs, process::Command};

const TAG: &str = concat!("vardis-v", env!("CARGO_PKG_VERSION"));
const IMAGE: &str = concat!("Vardis-", env!("CARGO_PKG_VERSION"), "-arm64.dmg");

fn succeeds(args: &[&str]) -> bool {
    Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/release-macos.sh"
        ))
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn packaged_demo_rejects_data_tags_and_stale_application_versions() {
    assert!(succeeds(&["validate-tag", TAG]));
    for tag in [
        "sde-2026-12-12",
        "latest",
        "vardis-v0.0.0",
        "vardis-v1.2.3/../stale",
    ] {
        assert!(!succeeds(&["validate-tag", tag]));
    }
}

#[test]
fn packaged_demo_expired_or_tampered_download_is_refused_before_mounting() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("Pilot Name/Downloads with spaces");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(IMAGE);
    let path = file.to_str().unwrap();
    let original = b"local download fixture";
    let sha = format!("{:x}", Sha256::digest(original));
    fs::write(&file, original).unwrap();
    assert!(succeeds(&["verify-download", TAG, path, &sha]));
    for expiry in ["1", "invalid", "-1"] {
        assert!(!succeeds(&["verify-download", TAG, path, &sha, expiry]));
    }
    assert!(!succeeds(&["verify-download", TAG, path, &"0".repeat(64)]));
    assert!(!succeeds(&["verify-download", "vardis-v0.0.0", path, &sha]));
    fs::write(&file, b"<html>Expired download</html>").unwrap();
    assert!(!succeeds(&["verify-download", TAG, path, &sha]));
    fs::remove_file(&file).unwrap();
    assert!(!succeeds(&["verify-download", TAG, path, &sha]));
}
