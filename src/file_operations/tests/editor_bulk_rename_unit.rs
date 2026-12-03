use super::*;

fn item(path: &Path, is_dir: bool) -> BulkRenameItem {
    BulkRenameItem {
        path: path.to_path_buf(),
        original_name: path_name(path),
        is_dir,
    }
}

#[cfg(unix)]
#[test]
fn unresolved_elevation_cannot_prepare_editor_document() {
    assert!(
        editor_temp_owner(&crate::elevated_session::InvocationContext::ElevatedUnresolved).is_err()
    );
    assert!(
        editor_temp_owner(&crate::elevated_session::InvocationContext::Normal)
            .expect("normal session should be accepted")
            .is_none()
    );
    assert!(
        editor_temp_owner(&crate::elevated_session::InvocationContext::RootSession)
            .expect("root session should be accepted")
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn invoking_user_editor_document_is_private_and_readable() {
    use std::os::unix::fs::MetadataExt;

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let path = create_temp_file(&["alpha.txt".to_string()], Some((uid, gid)))
        .expect("failed to create invoking-user editor document");
    let metadata = fs::metadata(&path).expect("failed to stat editor document");

    assert!(path.is_absolute());
    assert_eq!(path.parent(), Some(Path::new("/tmp")));
    assert_eq!(metadata.uid(), uid);
    assert_eq!(metadata.gid(), gid);
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(
        read_editor_rename_file(&path, Some(uid)).expect("failed to read editor document"),
        "alpha.txt\n"
    );
    fs::remove_file(path).expect("failed to remove editor document");
}

#[cfg(unix)]
#[test]
fn invoking_user_editor_document_accepts_atomic_save_replacement() {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let path = create_temp_file(&["alpha.txt".to_string()], Some((uid, gid)))
        .expect("failed to create invoking-user editor document");
    let replacement = path.with_extension("replacement");
    fs::write(&replacement, "renamed.txt\n").expect("failed to write replacement document");
    fs::rename(&replacement, &path).expect("failed to replace editor document");

    assert_eq!(
        read_editor_rename_file(&path, Some(uid)).expect("failed to read replacement document"),
        "renamed.txt\n"
    );
    fs::remove_file(path).expect("failed to remove editor document");
}

#[cfg(unix)]
#[test]
fn invoking_user_editor_document_rejects_symlinks_and_oversized_files() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let path = create_temp_file(&["alpha.txt".to_string()], Some((uid, gid)))
        .expect("failed to create invoking-user editor document");
    let target = path.with_extension("target");
    fs::write(&target, "renamed.txt\n").expect("failed to write symlink target");
    fs::remove_file(&path).expect("failed to remove editor document");
    symlink(&target, &path).expect("failed to create editor document symlink");
    assert!(read_editor_rename_file(&path, Some(uid)).is_err());
    fs::remove_file(&path).expect("failed to remove editor document symlink");
    fs::remove_file(target).expect("failed to remove symlink target");

    let path = create_temp_file(&["alpha.txt".to_string()], Some((uid, gid)))
        .expect("failed to create invoking-user editor document");
    fs::write(&path, vec![b'a'; MAX_EDITOR_RENAME_BYTES as usize + 1])
        .expect("failed to write oversized editor document");
    assert!(read_editor_rename_file(&path, Some(uid)).is_err());
    fs::remove_file(path).expect("failed to remove oversized editor document");

    let path = create_temp_file(&["alpha.txt".to_string()], Some((uid, gid)))
        .expect("failed to create invoking-user editor document");
    fs::set_permissions(&path, std::fs::Permissions::from_mode(0o622))
        .expect("failed to make editor document world-writable");
    assert!(read_editor_rename_file(&path, Some(uid)).is_err());
    fs::remove_file(path).expect("failed to remove world-writable editor document");
}

#[test]
fn common_root_uses_parent_paths() {
    let paths = vec![
        PathBuf::from("/tmp/root/left/a.txt"),
        PathBuf::from("/tmp/root/right/b.txt"),
    ];
    assert_eq!(common_root(&paths), PathBuf::from("/tmp/root"));
}

#[test]
fn editor_plan_accepts_relative_paths_in_multiple_directories() {
    let root = std::env::temp_dir().join(format!("elio-editor-rename-plan-{}", std::process::id()));
    std::fs::create_dir_all(root.join("left")).expect("failed to create left dir");
    std::fs::create_dir_all(root.join("right")).expect("failed to create right dir");
    let items = vec![
        item(&root.join("left/a.txt"), false),
        item(&root.join("right/b.txt"), false),
    ];
    let names = vec![
        "left/renamed.txt".to_string(),
        "right/renamed.txt".to_string(),
    ];
    let plan = build_rename_plan(&items, &names, Some(&root)).expect("plan should build");
    assert_eq!(plan[0].destination, root.join("left/renamed.txt"));
    assert_eq!(plan[1].destination, root.join("right/renamed.txt"));
    std::fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[test]
fn editor_plan_rejects_parent_traversal() {
    let root = PathBuf::from("/tmp/root");
    let items = vec![item(&root.join("a.txt"), false)];
    let names = vec!["../outside.txt".to_string()];
    let errors = build_rename_plan(&items, &names, Some(&root)).expect_err("plan should fail");
    assert_eq!(errors[0].as_deref(), Some("Path cannot contain . or .."));
}

#[test]
fn rename_plan_is_exact_and_has_no_side_effect() {
    let root = std::env::temp_dir().join(format!(
        "elio-editor-rename-veto-ready-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("failed to create temp root");
    let source = root.join("source.txt");
    let destination = root.join("destination.txt");
    fs::write(&source, "source").expect("failed to write source");

    let plan = build_rename_plan(
        &[item(&source, false)],
        &["destination.txt".to_string()],
        None,
    )
    .expect("plan should build");

    assert_eq!(
        plan,
        vec![RenameOp {
            source: source.clone(),
            destination: destination.clone(),
            affects_subtree: false,
            original_label: "source.txt".to_string(),
            new_label: "destination.txt".to_string(),
        }]
    );
    assert!(source.is_file());
    assert!(!destination.exists());
    fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[test]
fn no_op_plan_has_no_settled_renames() {
    let root =
        std::env::temp_dir().join(format!("elio-editor-rename-no-op-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("failed to create temp root");
    let source = root.join("source.txt");
    fs::write(&source, "source").expect("failed to write source");

    let plan = build_rename_plan(&[item(&source, false)], &["source.txt".to_string()], None)
        .expect("plan should build");
    let completion = apply_rename_plan(&plan).expect("empty plan should apply");

    assert!(plan.is_empty());
    assert!(completion.settled_renames.is_empty());
    assert_eq!(completion.status, "No files renamed");
    assert!(source.is_file());
    fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[test]
fn applied_plan_reports_one_settled_rename() {
    let root =
        std::env::temp_dir().join(format!("elio-editor-rename-settled-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("failed to create temp root");
    let source = root.join("source.txt");
    let destination = root.join("destination.txt");
    fs::write(&source, "source").expect("failed to write source");
    let plan = build_rename_plan(
        &[item(&source, false)],
        &["destination.txt".to_string()],
        None,
    )
    .expect("plan should build");

    let completion = apply_rename_plan(&plan).expect("plan should apply");

    assert_eq!(completion.settled_renames, plan);
    assert!(!source.exists());
    assert_eq!(
        fs::read_to_string(&destination).expect("destination should exist"),
        "source"
    );
    fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[cfg(unix)]
#[test]
fn symlink_to_directory_does_not_tag_descendants() {
    use std::os::unix::fs::symlink;

    let root =
        std::env::temp_dir().join(format!("elio-editor-rename-symlink-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("target")).expect("failed to create target");
    let source = root.join("link");
    symlink(root.join("target"), &source).expect("failed to create symlink");

    let plan = build_rename_plan(&[item(&source, true)], &["renamed".to_string()], None)
        .expect("plan should build");

    assert!(!plan[0].affects_subtree);
    assert!(source.is_symlink());
    fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[test]
fn destination_drift_stops_before_staging() {
    let root = std::env::temp_dir().join(format!(
        "elio-editor-rename-destination-drift-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("failed to create temp root");
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let c = root.join("c.txt");
    std::fs::write(&a, "alpha").expect("failed to write a");
    std::fs::write(&b, "beta").expect("failed to write b");
    std::fs::create_dir(&c).expect("failed to create blocking directory");

    let ops = vec![
        RenameOp {
            source: a.clone(),
            destination: b.clone(),
            affects_subtree: false,
            original_label: "a.txt".to_string(),
            new_label: "b.txt".to_string(),
        },
        RenameOp {
            source: b.clone(),
            destination: c.clone(),
            affects_subtree: false,
            original_label: "b.txt".to_string(),
            new_label: "c.txt".to_string(),
        },
    ];

    let error = apply_rename_ops(&ops).expect_err("destination drift should fail");
    assert_eq!(error.status, "\"c.txt\" already exists");
    assert!(error.reconciliation_roots.is_empty());
    assert_eq!(
        std::fs::read_to_string(&a).expect("a should be untouched"),
        "alpha"
    );
    assert_eq!(
        std::fs::read_to_string(&b).expect("b should be untouched"),
        "beta"
    );
    assert!(c.is_dir());
    assert!(
        std::fs::read_dir(&root)
            .expect("root should be readable")
            .all(|entry| !entry
                .expect("entry should be readable")
                .file_name()
                .to_string_lossy()
                .starts_with(".elio-rename-"))
    );

    std::fs::remove_dir_all(root).expect("failed to remove temp root");
}

#[test]
fn failed_rollback_reports_reconciliation_root() {
    let root = std::env::temp_dir().join(format!(
        "elio-editor-rename-rollback-uncertain-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let temp_dir = root.join(".elio-rename-test");
    fs::create_dir_all(&temp_dir).expect("failed to create staging dir");
    let source = root.join("source.txt");
    let destination = root.join("destination.txt");
    let temp_path = temp_dir.join("source.txt");
    fs::create_dir(&source).expect("failed to block rollback");
    fs::write(&temp_path, "original").expect("failed to write staged source");
    let op = RenameOp {
        source: source.clone(),
        destination,
        affects_subtree: false,
        original_label: "source.txt".to_string(),
        new_label: "destination.txt".to_string(),
    };
    let staged = [StagedRename {
        op: &op,
        temp_path: temp_path.clone(),
        temp_dir,
    }];
    let mut reconciliation_roots = Vec::new();

    rollback_staged(&staged, &mut reconciliation_roots);

    assert_eq!(reconciliation_roots, vec![root.clone()]);
    assert!(temp_path.is_file());
    fs::remove_dir_all(root).expect("failed to remove temp root");
}
