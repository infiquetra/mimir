use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    // In a linked worktree HEAD lives in the worktree's git directory, but
    // the branch it points at lives in the common repository.
    println!("cargo:rerun-if-changed=build.rs");
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for name in ["HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            if name != "packed-refs" || std::path::Path::new(&path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
    let sha = git(&["rev-parse", "--verify", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=VARDIS_GIT_SHA={sha}");
    embed_windows_resources();
}

/// Explorer, the taskbar and the installer read the icon and the version from
/// the program file itself.
fn embed_windows_resources() {
    const ICON: &str = "assets/windows/vardis.ico";
    println!("cargo:rerun-if-changed={ICON}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon(ICON)
        .set("ProductName", "Vardis")
        .set("FileDescription", "Vardis")
        .set("CompanyName", "Infiquetra")
        .set("OriginalFilename", "vardis.exe");
    resource
        .compile()
        .expect("embed the Windows icon and version");
}
