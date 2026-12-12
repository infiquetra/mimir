use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const FLAG: &str = "--check-plans";
const USAGE: &str =
    "usage: vardis --check-plans [--dir <PATH>] [--sde <SNAPSHOT>] [--format text|json]";

#[derive(Debug, PartialEq, Eq)]
struct Options {
    directory: Option<PathBuf>,
    snapshot: Option<PathBuf>,
    json: bool,
}

pub fn requested(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| arg == FLAG || arg.as_encoded_bytes().starts_with(b"--check-plans="))
}

fn parse(args: &[OsString]) -> Result<Options, &'static str> {
    let mut options = Options {
        directory: None,
        snapshot: None,
        json: false,
    };
    let mut mode_seen = false;
    let mut format_seen = false;
    let mut args = args.iter();

    while let Some(arg) = args.next() {
        let destination = match arg.to_str() {
            Some(FLAG) if !mode_seen => {
                mode_seen = true;
                continue;
            }
            Some("--demo") => return Err("demo mode cannot be combined with plan validation"),
            Some("--dir") if options.directory.is_none() => &mut options.directory,
            Some("--sde") if options.snapshot.is_none() => &mut options.snapshot,
            Some("--format") if !format_seen => {
                format_seen = true;
                options.json = match args.next().and_then(|value| value.to_str()) {
                    Some("text") => false,
                    Some("json") => true,
                    _ => return Err(USAGE),
                };
                continue;
            }
            _ => return Err(USAGE),
        };
        let value = args
            .next()
            .filter(|value| !value.is_empty() && !value.as_encoded_bytes().starts_with(b"--"))
            .ok_or(USAGE)?;
        *destination = Some(value.into());
    }

    mode_seen.then_some(options).ok_or(USAGE)
}

pub fn run(args: &[OsString]) -> ExitCode {
    match check(args) {
        Ok((report, success)) => {
            if writeln!(io::stdout().lock(), "{report}").is_err() {
                eprintln!("Vardis plan check: could not write the report");
                return ExitCode::FAILURE;
            }
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("Vardis plan check: {error}");
            ExitCode::FAILURE
        }
    }
}

fn check(args: &[OsString]) -> Result<(String, bool), &'static str> {
    let options = parse(args)?;
    if mimir::demo::data::is_demo_requested(&[], std::env::var("MIMIR_DEMO").ok().as_deref()) {
        return Err("demo mode cannot be combined with plan validation");
    }

    let plans = options
        .directory
        .as_deref()
        .map(files::read_directory)
        .transpose()?;
    let snapshot = options
        .snapshot
        .as_deref()
        .map(files::read_snapshot)
        .transpose()?;
    tracing::debug!(
        explicit_directory = plans.is_some(),
        explicit_snapshot = snapshot.is_some(),
        "[SDE] starting headless plan validation"
    );
    mimir::sde::impact::check_plans(plans, snapshot, options.json)
}

#[cfg(unix)]
mod files {
    use super::*;
    use rustix::fd::{AsFd, OwnedFd};
    use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, CWD};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    pub(super) const MAX_PLAN_BYTES: u64 = 256 * 1024;
    pub(super) const MAX_PLAN_FILES: usize = 256;
    pub(super) const MAX_BATCH_BYTES: u64 = 16 * 1024 * 1024;
    pub(super) const MAX_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;

    fn open_directory(path: &Path) -> Result<OwnedFd, &'static str> {
        if path.components().any(|part| part == Component::ParentDir) {
            return Err("parent path segments are not allowed");
        }

        // Walk one component at a time so NOFOLLOW applies to every ancestor.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let base = if path.is_absolute() { "/" } else { "." };
        let open_error = "input directory could not be opened without following links";
        let mut directory = fs::openat(CWD, base, flags, Mode::empty()).map_err(|_| open_error)?;
        for part in path.components() {
            if let Component::Normal(name) = part {
                directory =
                    fs::openat(&directory, name, flags, Mode::empty()).map_err(|_| open_error)?;
            }
        }
        Ok(directory)
    }

    fn read_file(parent: impl AsFd, name: &OsStr, limit: u64) -> Result<String, &'static str> {
        const FILE_ERROR: &str = "input must be a readable regular file without symbolic links";
        const SIZE_ERROR: &str = "input exceeds a file or batch size limit";

        let stat = fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| FILE_ERROR)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(FILE_ERROR);
        }

        // The entry may have changed since statat. Do not follow a replacement
        // link or block on a replacement pipe, and check the actual descriptor.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = fs::openat(parent, name, flags, Mode::empty()).map_err(|_| FILE_ERROR)?;
        let file = File::from(fd);
        let metadata = file.metadata().map_err(|_| FILE_ERROR)?;
        if !metadata.is_file() {
            return Err(FILE_ERROR);
        }
        if metadata.len() > limit {
            return Err(SIZE_ERROR);
        }
        let mut contents = String::new();
        file.take(limit + 1)
            .read_to_string(&mut contents)
            .map_err(|_| "input must be readable UTF-8")?;
        if contents.len() as u64 > limit {
            return Err(SIZE_ERROR);
        }
        Ok(contents)
    }

    pub(super) fn read_directory(path: &Path) -> Result<Vec<(String, String)>, &'static str> {
        const DIR_ERROR: &str = "could not list the input directory";
        let directory = open_directory(path)?;
        let entries = Dir::read_from(&directory).map_err(|_| DIR_ERROR)?;
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| DIR_ERROR)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if files.len() == MAX_PLAN_FILES {
                return Err("input directory exceeds the plan count limit");
            }
            let name = OsStr::from_bytes(name);
            let extension = Path::new(name)
                .extension()
                .and_then(OsStr::to_str)
                .map(str::to_ascii_lowercase)
                .filter(|extension| matches!(extension.as_str(), "eft" | "dna" | "json"))
                .ok_or("input directory contains an unexpected entry")?;
            files.push((name.to_owned(), extension));
        }
        if files.is_empty() {
            return Err("input directory contains no plan files");
        }
        files.sort_unstable();

        let mut remaining = MAX_BATCH_BYTES;
        let mut plans = Vec::with_capacity(files.len());
        for (name, extension) in files {
            let contents = read_file(&directory, &name, MAX_PLAN_BYTES.min(remaining))?;
            remaining -= contents.len() as u64;
            plans.push((extension, contents));
        }
        Ok(plans)
    }

    pub(super) fn read_snapshot(path: &Path) -> Result<String, &'static str> {
        // Path::file_name strips trailing separators and dots. A snapshot must
        // end in the actual filename so a directory-shaped path stays invalid.
        let name = path
            .file_name()
            .filter(|name| path.as_os_str().as_bytes().ends_with(name.as_bytes()))
            .ok_or("snapshot path must name a regular file")?;
        let parent = path
            .parent()
            .ok_or("snapshot path must name a regular file")?;
        let directory = open_directory(parent)?;
        read_file(&directory, name, MAX_SNAPSHOT_BYTES)
    }
}

#[cfg(not(unix))]
mod files {
    use super::Path;

    const UNSUPPORTED: &str = "explicit plan input paths are supported on Unix only";

    pub(super) fn read_directory(_: &Path) -> Result<Vec<(String, String)>, &'static str> {
        Err(UNSUPPORTED)
    }

    pub(super) fn read_snapshot(_: &Path) -> Result<String, &'static str> {
        Err(UNSUPPORTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use files::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn saved_plan_impact_cli_accepts_default_and_explicit_options() {
        assert!(!requested(&args(&["--demo", "--view", "fittings"])));
        assert!(requested(&args(&["--demo", "--check-plans"])));
        assert!(requested(&args(&["--check-plans=invalid"])));
        assert_eq!(
            parse(&args(&["--check-plans"])),
            Ok(Options {
                directory: None,
                snapshot: None,
                json: false,
            })
        );
        assert!(
            !parse(&args(&["--check-plans", "--format", "text"]))
                .unwrap()
                .json
        );
        assert_eq!(
            parse(&args(&[
                "--check-plans",
                "--dir",
                "a plan folder",
                "--format",
                "json",
                "--sde",
                "releases/candidate.json",
            ])),
            Ok(Options {
                directory: Some("a plan folder".into()),
                snapshot: Some("releases/candidate.json".into()),
                json: true,
            })
        );
    }

    #[test]
    fn saved_plan_impact_cli_rejects_incompatible_and_malformed_options() {
        for invalid in [
            vec!["--check-plans", "--demo"],
            vec!["--demo", "--check-plans"],
            vec!["--check-plans", "--version"],
            vec!["--check-plans", "--view", "fittings"],
            vec!["--check-plans", "positional"],
            vec!["--check-plans", "--check-plans"],
            vec!["--check-plans=invalid"],
            vec!["--check-plans", "--dir"],
            vec!["--check-plans", "--sde", ""],
            vec!["--check-plans", "--dir", "--demo"],
            vec!["--check-plans", "--dir", "fixtures", "--dir", "other"],
            vec!["--check-plans", "--format", "xml"],
            vec!["--check-plans", "--format", "json", "--format", "text"],
        ] {
            assert!(parse(&args(&invalid)).is_err(), "{invalid:?}");
        }
    }

    #[cfg(unix)]
    fn fixture_directory() -> (tempfile::TempDir, PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().canonicalize().unwrap();
        (temporary, path)
    }

    #[cfg(unix)]
    #[test]
    fn saved_plan_impact_cli_reads_sorted_top_level_plan_files() {
        let (_temporary, path) = fixture_directory();
        std::fs::write(path.join("c.JSON"), "third").unwrap();
        std::fs::write(path.join("a.EFT"), "first").unwrap();
        std::fs::write(path.join("b.dna"), "second").unwrap();
        assert_eq!(
            read_directory(&path).unwrap(),
            vec![
                ("eft".into(), "first".into()),
                ("dna".into(), "second".into()),
                ("json".into(), "third".into()),
            ]
        );
        assert_eq!(read_snapshot(&path.join("c.JSON")), Ok("third".into()));
        std::fs::write(path.join("unexpected.txt"), "unexpected").unwrap();
        assert!(read_directory(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn saved_plan_impact_cli_rejects_traversal_links_and_nonregular_files() {
        use std::os::unix::fs::symlink;

        let (_temporary, path) = fixture_directory();
        let plans = path.join("plans");
        let linked_directory = path.join("linked");
        let snapshot = plans.join("snapshot.json");
        let linked_snapshot = path.join("linked.json");
        std::fs::create_dir(&plans).unwrap();
        std::fs::write(&snapshot, "snapshot").unwrap();
        symlink(&plans, &linked_directory).unwrap();
        symlink(&snapshot, &linked_snapshot).unwrap();
        assert!(read_directory(&linked_directory).is_err());
        assert!(read_directory(&path.join("plans/../plans")).is_err());
        assert!(read_snapshot(&linked_directory.join("snapshot.json")).is_err());
        assert!(read_snapshot(&linked_snapshot).is_err());
        assert!(read_snapshot(&path.join("plans/../plans/snapshot.json")).is_err());
        assert!(read_snapshot(&plans.join("snapshot.json/.")).is_err());
        assert!(read_snapshot(&plans.join("snapshot.json/")).is_err());
        symlink(&snapshot, plans.join("linked-plan.eft")).unwrap();
        assert!(read_directory(&plans).is_err());
        std::fs::remove_file(plans.join("linked-plan.eft")).unwrap();
        std::fs::create_dir(plans.join("nested.eft")).unwrap();
        assert!(read_directory(&plans).is_err());
        std::fs::remove_dir(plans.join("nested.eft")).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(plans.join("pipe.eft"))
            .status()
            .unwrap()
            .success());
        assert!(read_directory(&plans).is_err());
        assert!(read_snapshot(&plans.join("pipe.eft")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn saved_plan_impact_cli_rejects_out_of_bounds_and_invalid_inputs() {
        let (_temporary, path) = fixture_directory();
        let oversized = path.join("oversized.eft");
        assert!(read_directory(&path).is_err());
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_PLAN_BYTES + 1)
            .unwrap();
        assert!(read_directory(&path).is_err());
        std::fs::remove_file(oversized).unwrap();
        let invalid_utf8 = path.join("invalid.eft");
        std::fs::write(&invalid_utf8, [0xff]).unwrap();
        assert!(read_directory(&path).is_err());
        std::fs::remove_file(invalid_utf8).unwrap();
        for index in 0..=MAX_PLAN_FILES {
            std::fs::write(path.join(format!("{index:03}.eft")), "plan").unwrap();
        }
        assert!(read_directory(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn saved_plan_impact_cli_bounds_total_batch_and_snapshot_sizes() {
        let (_temporary, path) = fixture_directory();
        let count = MAX_BATCH_BYTES / MAX_PLAN_BYTES;
        for index in 0..=count {
            std::fs::File::create(path.join(format!("{index:03}.eft")))
                .unwrap()
                .set_len(MAX_PLAN_BYTES)
                .unwrap();
        }
        assert!(read_directory(&path).is_err());
        std::fs::remove_file(path.join(format!("{count:03}.eft"))).unwrap();
        assert_eq!(read_directory(&path).unwrap().len() as u64, count);

        let snapshot = path.join("snapshot.json");
        std::fs::File::create(&snapshot)
            .unwrap()
            .set_len(MAX_SNAPSHOT_BYTES + 1)
            .unwrap();
        assert!(read_snapshot(&snapshot).is_err());
    }
}
