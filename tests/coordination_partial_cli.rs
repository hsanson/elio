#![cfg(any(unix, windows))]

mod support;

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use support::{
    coordination::{Fixture, IpcClient},
    terminal::{Tui, connection_number, finish_operation, native_path, wait_for_tui_registration},
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn approve(client: &mut IpcClient, proposal: &Value) {
    client.send(json!({
        "version": 1,
        "type": "preflight_reply",
        "request_id": proposal["request_id"],
        "decision": "safe",
    }));
}

fn begin_parent_move(tui: &mut Tui, observer: &IpcClient, count: usize) -> Value {
    tui.send(b"\x01x");
    assert!(tui.wait_for_screen_text(0, &format!("{count} cut"), TIMEOUT));
    let mark = tui.mark();
    tui.send(b"h");
    assert!(tui.wait_for_screen_text(mark, "inside-destination", TIMEOUT));
    std::thread::sleep(Duration::from_millis(100));
    tui.send(b"p");
    observer.wait_for("proposal")
}

#[test]
fn approved_move_keeps_an_unapproved_collision_after_an_earlier_success() {
    let fixture = Fixture::new();
    let mut observer =
        IpcClient::spawn(&fixture, "partial-move-observer", &["preflight", "events"]);
    let connection = connection_number(&observer.ready());
    let workspace = fixture.root().join("collision-workspace");
    let source_dir = workspace.join("source");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(workspace.join("inside-destination"), b"marker").unwrap();
    let first = source_dir.join("a.txt");
    let second = source_dir.join("b.txt");
    let first_destination = workspace.join("a.txt");
    let collision = workspace.join("b.txt");
    fs::write(&first, b"first").unwrap();
    fs::write(&second, b"second").unwrap();

    let mut tui = Tui::spawn(&fixture, &source_dir);
    wait_for_tui_registration(&fixture, connection);
    assert!(tui.wait_for_screen_text(0, "a.txt", TIMEOUT));
    assert!(tui.wait_for_screen_text(0, "b.txt", TIMEOUT));

    let proposal = begin_parent_move(&mut tui, &observer, 2);
    assert_eq!(proposal["operation"], "move");
    assert_eq!(proposal["targets"].as_array().unwrap().len(), 2);
    assert_eq!(proposal["targets"][0]["source"], native_path(&first));
    assert_eq!(
        proposal["targets"][0]["proposed_destination"],
        native_path(&first_destination)
    );
    assert_eq!(proposal["targets"][1]["source"], native_path(&second));
    assert_eq!(
        proposal["targets"][1]["proposed_destination"],
        native_path(&collision)
    );

    fs::write(&collision, b"unapproved").unwrap();
    let mark = tui.mark();
    approve(&mut observer, &proposal);
    let (events, terminal) = finish_operation(&observer, &proposal["operation_id"]);

    assert_eq!(terminal["status"], "partial", "{terminal}");
    assert_eq!(events.len(), 1, "only the settled first move is verified");
    assert_eq!(events[0]["item"]["kind"], "move");
    assert_eq!(events[0]["item"]["source"], native_path(&first));
    assert_eq!(
        events[0]["item"]["actual_destination"],
        native_path(&first_destination)
    );
    assert!(!first.exists());
    assert_eq!(fs::read(&first_destination).unwrap(), b"first");
    assert_eq!(fs::read(&second).unwrap(), b"second");
    assert_eq!(fs::read(&collision).unwrap(), b"unapproved");
    assert!(!workspace.join("b_1.txt").exists());
    assert!(tui.wait_for_screen_text(mark, "destination changed after approval", TIMEOUT));
}

#[cfg(unix)]
struct RestorePermissions(PathBuf);

#[cfg(unix)]
impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;

        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

struct RemoveDirectory(PathBuf);

impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn copied_but_unremoved_cross_device_move_reconciles_both_roots_without_an_event() {
    use std::os::unix::{fs::MetadataExt as _, fs::PermissionsExt as _};

    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root bypasses the source-directory permission failure");
        return;
    }

    let fixture = Fixture::new();
    let destination_dir = fixture.root().join("home");
    fs::write(destination_dir.join("inside-destination"), b"marker").unwrap();
    let backing = Path::new("/dev/shm").join(format!(
        "elio-partial-{}",
        fixture.root().file_name().unwrap().to_string_lossy()
    ));
    let Err(error) = fs::create_dir(&backing) else {
        let _cleanup = RemoveDirectory(backing.clone());
        if fs::metadata(&destination_dir).unwrap().dev() == fs::metadata(&backing).unwrap().dev() {
            eprintln!("skipped: /dev/shm is not a separate filesystem");
            return;
        }
        let source_dir = backing.clone();
        let source = source_dir.join("payload");
        let destination = destination_dir.join("payload");
        fs::write(&source, b"copy survives").unwrap();

        let mut observer =
            IpcClient::spawn(&fixture, "cross-device-observer", &["preflight", "events"]);
        let connection = connection_number(&observer.ready());
        let mut tui = Tui::spawn(&fixture, &source_dir);
        wait_for_tui_registration(&fixture, connection);
        assert!(tui.wait_for_screen_text(0, "payload", TIMEOUT));

        tui.send(b"\x01x");
        assert!(tui.wait_for_screen_text(0, "1 cut", TIMEOUT));
        tui.send(b"g");
        let goto_mark = tui.mark();
        assert!(tui.wait_for_screen_text(goto_mark, "Go to", TIMEOUT));
        tui.send(b"h");
        assert!(tui.wait_for_screen_text(goto_mark, "inside-destination", TIMEOUT));
        std::thread::sleep(Duration::from_millis(100));
        tui.send(b"p");
        let proposal = observer.wait_for("proposal");
        assert_eq!(proposal["targets"][0]["source"], native_path(&source));
        assert_eq!(
            proposal["targets"][0]["proposed_destination"],
            native_path(&destination)
        );

        let _restore = RestorePermissions(source_dir.clone());
        fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let mark = tui.mark();
        approve(&mut observer, &proposal);
        let reconciliation = observer.wait_for("reconciliation");
        assert_eq!(reconciliation["reason"]["kind"], "uncertain_outcome");
        assert_eq!(
            reconciliation["reason"]["operation_id"],
            proposal["operation_id"]
        );
        assert_eq!(
            reconciliation["roots"],
            Value::Array(vec![
                native_path(&source_dir),
                native_path(&destination_dir)
            ])
        );
        let (events, terminal) = finish_operation(&observer, &proposal["operation_id"]);

        assert!(events.is_empty(), "copied-only is not a verified move");
        assert_eq!(terminal["status"], "uncertain", "{terminal}");
        assert_eq!(fs::read(&source).unwrap(), b"copy survives");
        assert_eq!(fs::read(&destination).unwrap(), b"copy survives");
        assert!(tui.wait_for_screen_text(mark, "copied but source could not be removed", TIMEOUT));
        return;
    };

    eprintln!("skipped: /dev/shm is unavailable: {error}");
}
