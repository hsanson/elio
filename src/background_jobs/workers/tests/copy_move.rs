use super::*;
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_path(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("elio-paste-{label}-{unique}"))
}

#[test]
fn duplicate_plain_name_uses_underscore_suffixes() {
    let dir = temp_path("plain");
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    fs::write(dir.join("example"), "data").expect("failed to write source");
    assert_eq!(
        unique_dest(&dir, std::ffi::OsStr::new("example"), None),
        dir.join("example_1")
    );
    fs::remove_dir_all(&dir).expect("failed to remove temp dir");
}

#[test]
fn duplicate_original_skips_to_next_available_suffix() {
    let dir = temp_path("next-available");
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    fs::write(dir.join("example"), "base").expect("failed to write base file");
    fs::write(dir.join("example_1"), "copy").expect("failed to write suffixed file");
    assert_eq!(
        unique_dest(&dir, std::ffi::OsStr::new("example"), None),
        dir.join("example_2")
    );
    fs::remove_dir_all(&dir).expect("failed to remove temp dir");
}

#[test]
fn duplicate_suffixed_name_stays_literal() {
    let dir = temp_path("nested-suffix");
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    fs::write(dir.join("aur_1"), "report").expect("failed to write source");
    assert_eq!(
        unique_dest(&dir, std::ffi::OsStr::new("aur_1"), None),
        dir.join("aur_1_1")
    );
    fs::remove_dir_all(&dir).expect("failed to remove temp dir");
}

#[test]
fn duplicate_suffixed_name_with_extension_stays_literal() {
    let dir = temp_path("nested-suffix-ext");
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    fs::write(dir.join("aur_1.txt"), "copy").expect("failed to write source");
    assert_eq!(
        unique_dest(&dir, std::ffi::OsStr::new("aur_1.txt"), None),
        dir.join("aur_1_1.txt")
    );
    fs::remove_dir_all(&dir).expect("failed to remove temp dir");
}

#[test]
fn copy_recursive_refuses_directory_into_itself() {
    let root = temp_path("copy-into-self");
    let source = root.join("source");
    let dest = source.join("source");
    fs::create_dir_all(&source).expect("failed to create source dir");
    fs::write(source.join("file.txt"), "data").expect("failed to write source file");
    let error = copy_recursive(&source, &dest, false).expect_err("copy should be rejected");
    assert!(
        error
            .to_string()
            .contains("Cannot paste a folder into itself"),
        "unexpected error: {error}"
    );
    assert!(!dest.exists());
    fs::remove_dir_all(&root).expect("failed to remove temp root");
}

#[test]
fn source_contains_destination_only_blocks_directory_descendants() {
    let root = temp_path("source-dest-check");
    let source_dir = root.join("source");
    let source_file = root.join("file.txt");
    fs::create_dir_all(&source_dir).expect("failed to create source dir");
    fs::write(&source_file, "data").expect("failed to write source file");
    assert!(source_contains_destination(
        &source_dir,
        &source_dir.join("child")
    ));
    assert!(!source_contains_destination(
        &source_dir,
        &root.join("source_copy")
    ));
    assert!(!source_contains_destination(
        &source_file,
        &source_file.join("child")
    ));
    fs::remove_dir_all(&root).expect("failed to remove temp root");
}

#[cfg(unix)]
#[test]
fn symbolic_directory_does_not_claim_target_descendants() {
    let root = temp_path("symlink-subtree");
    let target = root.join("target");
    let link = root.join("link");
    fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!source_contains_destination(&link, &link.join("child")));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn copy_recursive_for_move_keeps_symlinks_and_folder_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = temp_path("move-links");
    let source = root.join("source");
    let dest = root.join("dest");
    fs::create_dir_all(source.join("private")).expect("failed to create source dir");
    fs::write(source.join("real.txt"), "data").expect("failed to write source file");
    symlink("real.txt", source.join("link")).expect("failed to create symlink");
    fs::set_permissions(source.join("private"), fs::Permissions::from_mode(0o700))
        .expect("failed to set permissions");

    copy_recursive(&source, &dest, true).expect("copy should succeed");

    assert_eq!(
        fs::read_link(dest.join("link")).expect("link should stay a symlink"),
        PathBuf::from("real.txt")
    );
    let mode = fs::metadata(dest.join("private"))
        .expect("private dir should exist")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    fs::remove_dir_all(&root).expect("failed to remove temp root");
}

fn cut_request(paths: Vec<PathBuf>, dest_dir: PathBuf, destinations: Vec<PathBuf>) -> PasteRequest {
    PasteRequest {
        token: 1,
        dest_dir,
        paths,
        op: ClipOp::Cut,
        origin: PasteOrigin::Clipboard,
        planned_destinations: Some(destinations.into_iter().map(Some).collect()),
    }
}

fn run_test_paste(request: &PasteRequest) -> (PasteRunResult, Vec<PasteBuild>) {
    let (sender, receiver) = mpsc::channel();
    let result = run_paste(
        request,
        &sender,
        &AtomicBool::new(false),
        &AtomicU64::new(0),
    );
    let progress = receiver
        .try_iter()
        .map(|result| match result {
            JobResult::Paste(build) => build,
            _ => panic!("paste worker sent a different result kind"),
        })
        .collect();
    (result, progress)
}

fn assert_progress_has_no_outcomes(progress: &[PasteBuild]) {
    assert!(!progress.is_empty());
    assert!(progress.iter().all(|build| {
        !build.done
            && build.status.is_none()
            && build.destination_paths.is_empty()
            && build.committed.is_empty()
            && build.uncertain_roots.is_empty()
    }));
}

#[test]
fn cut_reports_only_verified_partial_moves() {
    let root = temp_path("partial-outcomes");
    let sources = root.join("sources");
    let destination = root.join("destination");
    let moved_source = sources.join("moved");
    let blocked_source = sources.join("blocked.txt");
    let no_op_source = destination.join("already-here.txt");
    let moved_destination = destination.join("moved");
    let blocked_destination = destination.join("blocked.txt");
    fs::create_dir_all(&moved_source).unwrap();
    fs::create_dir_all(&destination).unwrap();
    fs::write(moved_source.join("child.txt"), "data").unwrap();
    fs::write(&blocked_source, "source").unwrap();
    fs::write(&blocked_destination, "occupied").unwrap();
    fs::write(&no_op_source, "same").unwrap();

    let request = cut_request(
        vec![
            moved_source.clone(),
            blocked_source.clone(),
            no_op_source.clone(),
        ],
        destination.clone(),
        vec![
            moved_destination.clone(),
            blocked_destination,
            no_op_source.clone(),
        ],
    );
    let (result, progress) = run_test_paste(&request);

    assert_eq!(result.completed, 1);
    assert_eq!(result.already_here, 1);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.destination_paths, vec![moved_destination.clone()]);
    assert_eq!(
        result.committed,
        vec![PasteCommit {
            source: moved_source.clone(),
            destination: moved_destination.clone(),
            subtree: true,
        }]
    );
    assert!(result.uncertain_roots.is_empty());
    assert!(!moved_source.exists());
    assert!(moved_destination.exists());
    assert!(blocked_source.exists());
    assert_progress_has_no_outcomes(&progress);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copied_source_removal_failure_is_uncertain_not_committed() {
    let root = temp_path("source-removal-failure");
    let source_dir = root.join("sources");
    let destination_dir = root.join("destination");
    let source = source_dir.join("report.txt");
    let destination = destination_dir.join("report.txt");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&destination_dir).unwrap();
    fs::write(&source, "report").unwrap();
    let request = cut_request(
        vec![source.clone()],
        destination_dir.clone(),
        vec![destination.clone()],
    );
    let (sender, receiver) = mpsc::channel();

    let result = run_paste_with(
        &request,
        &sender,
        &AtomicBool::new(false),
        &AtomicU64::new(0),
        |src, dest, subtree| {
            move_across_devices_with(src, dest, subtree, |_, _| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected removal failure",
                ))
            })
        },
    );
    let progress: Vec<_> = receiver
        .try_iter()
        .map(|result| match result {
            JobResult::Paste(build) => build,
            _ => panic!("paste worker sent a different result kind"),
        })
        .collect();

    assert_eq!(result.completed, 0);
    assert!(result.destination_paths.is_empty());
    assert!(result.committed.is_empty());
    assert_eq!(
        result.uncertain_roots,
        vec![source_dir.clone(), destination_dir.clone()]
    );
    assert_eq!(result.errors.len(), 1);
    assert!(source.exists());
    assert_eq!(fs::read_to_string(&destination).unwrap(), "report");
    assert_progress_has_no_outcomes(&progress);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn failed_move_with_ambiguous_rollback_reconciles_both_parents() {
    let root = temp_path("rollback-ambiguity");
    let source_dir = root.join("sources");
    let destination_dir = root.join("destination");
    let source = source_dir.join("report.txt");
    let destination = destination_dir.join("report.txt");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&destination_dir).unwrap();
    fs::write(&source, "report").unwrap();
    let request = cut_request(
        vec![source.clone()],
        destination_dir.clone(),
        vec![destination.clone()],
    );
    let (sender, _) = mpsc::channel();

    let result = run_paste_with(
        &request,
        &sender,
        &AtomicBool::new(false),
        &AtomicU64::new(0),
        |_, dest, _| {
            fs::write(dest, "partial").unwrap();
            Err(CutMoveError::Failed(anyhow::anyhow!(
                "injected copy failure"
            )))
        },
    );

    assert_eq!(result.completed, 0);
    assert!(result.committed.is_empty());
    assert_eq!(
        result.uncertain_roots,
        vec![source_dir.clone(), destination_dir]
    );
    assert!(source.exists());
    assert!(destination.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copy_never_reports_move_outcomes() {
    let root = temp_path("copy-outcomes");
    let source_dir = root.join("sources");
    let destination_dir = root.join("destination");
    let source = source_dir.join("report.txt");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&destination_dir).unwrap();
    fs::write(&source, "report").unwrap();
    let request = PasteRequest {
        token: 1,
        dest_dir: destination_dir,
        paths: vec![source],
        op: ClipOp::Yank,
        origin: PasteOrigin::Clipboard,
        planned_destinations: None,
    };

    let (result, progress) = run_test_paste(&request);

    assert_eq!(result.completed, 1);
    assert!(result.committed.is_empty());
    assert!(result.uncertain_roots.is_empty());
    assert_progress_has_no_outcomes(&progress);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn cut_symlink_uses_non_utf8_paths_without_following_its_target() {
    use std::os::unix::{ffi::OsStringExt, fs::symlink};

    let root = temp_path("non-utf8-symlink");
    let source_dir = root.join("sources");
    let destination_dir = root.join("destination");
    let target = root.join("target");
    let name = std::ffi::OsString::from_vec(b"link-\xff".to_vec());
    let source = source_dir.join(&name);
    let destination = destination_dir.join(&name);
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&destination_dir).unwrap();
    fs::create_dir_all(&target).unwrap();
    symlink(&target, &source).unwrap();
    let request = cut_request(
        vec![source.clone()],
        destination_dir,
        vec![destination.clone()],
    );

    let (result, _) = run_test_paste(&request);

    assert_eq!(
        result.committed,
        vec![PasteCommit {
            source: source.clone(),
            destination: destination.clone(),
            subtree: false,
        }]
    );
    assert!(fs::symlink_metadata(source).is_err());
    assert!(
        fs::symlink_metadata(destination)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(target.is_dir());
    fs::remove_dir_all(root).unwrap();
}
