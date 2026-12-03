#![cfg(any(unix, windows))]

mod support;

use serde_json::{Value, json};
use std::{
    fs,
    time::{Duration, Instant},
};
use support::{
    coordination::{Fixture, IpcClient},
    terminal::{Tui, connection_number, finish_operation, native_path, wait_for_tui_registration},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(1);

fn approve(client: &mut IpcClient, proposal: &Value) {
    client.send(json!({
        "version": 1,
        "type": "preflight_reply",
        "request_id": proposal["request_id"],
        "decision": "safe",
    }));
}

fn assert_visible_within(tui: &Tui, mark: usize, text: &str, started: Instant, failure: &str) {
    let remaining = CONVERGENCE_TIMEOUT.saturating_sub(started.elapsed());
    assert!(
        !remaining.is_zero() && tui.wait_for_screen_text(mark, text, remaining),
        "{failure}"
    );
}

fn assert_committed_operation(proposal: &Value, events: &[Value], terminal: &Value) {
    for event in events {
        assert_eq!(event["origin_id"], proposal["origin_id"]);
        assert_eq!(event["operation_id"], proposal["operation_id"]);
    }
    assert_eq!(terminal["origin_id"], proposal["origin_id"]);
    assert_eq!(terminal["operation_id"], proposal["operation_id"]);
    assert_eq!(terminal["request_id"], proposal["request_id"]);
    assert_eq!(terminal["status"], "committed");
}

#[test]
fn cut_paste_move_relocates_a_parked_subtree_tab_and_publishes_one_directory_event() {
    let fixture = Fixture::new();
    fs::write(
        fixture.config(),
        "[coordination]\npreflight_timeout_ms = 1000\n[keys]\nnew_tab = \"t\"\nswitch_tab_1 = \"1\"\n",
    )
    .unwrap();
    let mut observer = IpcClient::spawn(&fixture, "ui-move-observer", &["preflight", "events"]);
    let mut last_connection = connection_number(&observer.ready());
    let workspace = fixture.root().join("move-workspace");
    let source = workspace.join("a-moved-directory");
    let parked = source.join("parked-subdirectory");
    let parked_file = parked.join("parked-file.txt");
    let source_marker = source.join("source-level-marker.txt");
    let destination_directory = workspace.join("z-destination");
    let actual_destination = destination_directory.join("a-moved-directory");
    let destination_marker = destination_directory.join("destination-marker.txt");
    fs::create_dir_all(&parked).unwrap();
    fs::write(&parked_file, b"parked tab contents").unwrap();
    fs::write(&source_marker, b"source").unwrap();

    let mut first = Tui::spawn(&fixture, &workspace);
    last_connection = wait_for_tui_registration(&fixture, last_connection);
    assert!(first.wait_for_screen_text(0, "a-moved-directory", TIMEOUT));
    let first_preview_mark = first.mark();
    first.send(b"V");
    assert!(
        first.wait_for_screen_text(first_preview_mark, "a-moved-directory", TIMEOUT),
        "first UI did not close its preview pane"
    );
    let cut_mark = first.mark();
    first.send(b"x");
    assert!(
        first.wait_for_screen_text(cut_mark, "1 cut", TIMEOUT),
        "keyboard cut did not retain the directory"
    );

    let destination_appearance_mark = first.mark();
    fs::create_dir_all(&destination_directory).unwrap();
    fs::write(&destination_marker, b"destination").unwrap();
    assert!(
        first.wait_for_screen_text(destination_appearance_mark, "z-destination", TIMEOUT),
        "first UI did not observe the newly created destination"
    );
    let mut second = Tui::spawn(&fixture, &parked);
    wait_for_tui_registration(&fixture, last_connection);
    assert!(second.wait_for_screen_text(0, "parked-file.txt", TIMEOUT));
    let second_preview_mark = second.mark();
    second.send(b"V");
    assert!(
        second.wait_for_screen_text(second_preview_mark, "parked-file.txt", TIMEOUT),
        "second UI did not close its preview pane"
    );

    let new_tab_mark = second.mark();
    second.send(b"t");
    assert!(
        second.wait_for_screen_text(new_tab_mark, "parked-file.txt", TIMEOUT),
        "second UI did not open a second tab at the parked directory"
    );
    let source_mark = second.mark();
    second.send(b"\x7f");
    assert!(
        second.wait_for_screen_text(source_mark, "source-level-marker.txt", TIMEOUT),
        "second UI did not navigate the new tab to the moved directory"
    );
    let root_mark = second.mark();
    second.send(b"\x7f");
    assert!(
        second.wait_for_screen_text(root_mark, "z-destination", TIMEOUT),
        "second UI did not navigate its active tab to the workspace"
    );
    let destination_mark = second.mark();
    second.send(b"j\r");
    assert!(
        second.wait_for_screen_text(destination_mark, "destination-marker.txt", TIMEOUT),
        "second UI did not park its active tab at the move destination"
    );

    let first_destination_mark = first.mark();
    first.send(b"\x1b[Hj\r");
    assert!(
        first.wait_for_screen_text(first_destination_mark, "destination-marker.txt", TIMEOUT),
        "first UI did not enter the move destination"
    );

    let active_destination_mark = second.mark();
    let preflight_mark = first.mark();
    first.send(b"p");
    assert!(
        first.wait_for_screen_text(preflight_mark, "Checking other applications", TIMEOUT),
        "keyboard paste did not reach coordinated preflight"
    );
    let proposal = observer.wait_for("proposal");
    assert_eq!(proposal["operation"], "move");
    let targets = proposal["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0]["source"], native_path(&source));
    assert_eq!(
        targets[0]["proposed_destination"],
        native_path(&actual_destination)
    );
    assert_eq!(targets[0]["subtree"], true);
    let started = Instant::now();
    approve(&mut observer, &proposal);

    assert_visible_within(
        &second,
        active_destination_mark,
        "a-moved-directory",
        started,
        "second UI did not render the moved directory within one second",
    );
    let parked_tab_mark = second.mark();
    second.send(b"1");
    assert_visible_within(
        &second,
        parked_tab_mark,
        "parked-file.txt",
        started,
        "inactive tab beneath the moved directory was not relocated within one second",
    );

    let (events, terminal) = finish_operation(&observer, &proposal["operation_id"]);
    assert_eq!(
        events.len(),
        1,
        "moving one directory must not publish child-by-child events"
    );
    let event = &events[0];
    assert_eq!(event["item"]["kind"], "move");
    assert_eq!(event["item"]["source"], native_path(&source));
    assert_eq!(
        event["item"]["actual_destination"],
        native_path(&actual_destination)
    );
    assert_eq!(event["item"]["subtree"], true);
    assert_committed_operation(&proposal, &events, &terminal);
    assert!(!source.exists());
    assert!(
        actual_destination
            .join("parked-subdirectory/parked-file.txt")
            .is_file()
    );
}
