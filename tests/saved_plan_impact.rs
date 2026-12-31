//! The binary must run in a process with no display, tray or live account.
#[cfg(unix)]
#[path = "fixtures/impact.rs"]
mod fixture;
use std::process::Command;

#[cfg(unix)]
#[test]
fn saved_plan_impact_headless_folder_defaults_to_embedded_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let plan = r#"{"product_type_id":587,"quantity":1,"name":"Frigate job"}"#;
    std::fs::write(root.join("frigate.json"), plan).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_vardis"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("MIMIR_DEMO")
        .env("HOME", &root)
        .env("XDG_DATA_HOME", &root)
        .arg("--check-plans")
        .arg("--dir")
        .arg(&root)
        .args(["--format", "json"])
        .output()
        .unwrap();
    let (expected, valid) =
        mimir::sde::impact::check_plans(Some(vec![("json".into(), plan.into())]), None, true)
            .unwrap();
    assert!(valid && output.status.success());
    assert_eq!(format!("{expected}\n").as_bytes(), output.stdout);
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn saved_plan_impact_headless_matches_desktop_including_nonzero_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join("plans");
    std::fs::create_dir(&dir).unwrap();
    let snapshot = root.join("snapshot.json");
    let body = fixture::pair().to_string();
    std::fs::write(&snapshot, &body).unwrap();
    let mut plans = fixture::files();
    for (i, (ext, text)) in plans.iter().enumerate() {
        std::fs::write(dir.join(format!("{i}.{ext}")), text).unwrap();
    }
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_vardis"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("MIMIR_DEMO")
            .env("ALIDADE_DISABLE_TRAY", "1")
            .env("HOME", tmp.path())
            .env("XDG_DATA_HOME", tmp.path())
            .arg("--check-plans")
            .arg("--dir")
            .arg(&dir)
            .arg("--sde")
            .arg(&snapshot)
            .args(["--format", "json"])
            .output()
            .unwrap()
    };
    for broken in [true, false] {
        let (report, valid) =
            mimir::sde::impact::check_plans(Some(plans.clone()), Some(body.clone()), true).unwrap();
        let output = run();
        assert_eq!(valid, !broken, "{report}");
        assert_eq!(output.status.success(), valid);
        assert_eq!(output.stdout, format!("{report}\n").as_bytes());
        assert!(output.stderr.is_empty());
        assert!(!tmp.path().join("vardis").exists());
        if broken {
            plans.pop();
            std::fs::remove_file(dir.join("4.eft")).unwrap();
        }
    }
    std::fs::write(&snapshot, r#"{"release":"bad private input"}"#).unwrap();
    let invalid = run();
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("private"));
}

// Explicit inputs require descriptor-relative, no-follow file access. The
// non-Unix implementation must refuse them before reading any saved data.
#[cfg(not(unix))]
#[test]
fn saved_plan_impact_headless_rejects_explicit_paths_without_disclosing_them() {
    for flag in ["--dir", "--sde"] {
        let output = Command::new(env!("CARGO_BIN_EXE_vardis"))
            .env_remove("MIMIR_DEMO")
            .args(["--check-plans", flag, "private fixture", "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{flag}");
        assert!(output.stdout.is_empty(), "{flag}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim_end(),
            "Vardis plan check: explicit plan input paths are supported on Unix only",
            "{flag}"
        );
    }
}
