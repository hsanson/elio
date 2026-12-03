mod support;

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{path::Path, sync::Condvar};
use support::elio;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const OPERATION_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(unix)]
const UI_DELIVERY_LIMIT: Duration = Duration::from_secs(1);

struct Fixture {
    root: PathBuf,
    runtime: PathBuf,
    config_home: PathBuf,
    data_home: PathBuf,
    home: PathBuf,
    #[cfg(unix)]
    config_file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = support::temp_path("coordination");
        #[cfg(target_os = "macos")]
        let root = PathBuf::from("/private/tmp").join(root.file_name().unwrap());
        let runtime = root.join("runtime");
        let config_home = root.join("config");
        let data_home = root.join("data");
        let home = root.join("home");
        for directory in [&root, &runtime, &config_home, &data_home, &home] {
            fs::create_dir_all(directory).expect("isolated test directory should be created");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for directory in [&root, &runtime, &config_home, &data_home, &home] {
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                    .expect("isolated test directory should be private");
            }
        }
        #[cfg(unix)]
        let config_file = {
            let path = root.join("config.toml");
            fs::write(&path, "[coordination]\npreflight_timeout_ms = 1000\n")
                .expect("test config should be written");
            path
        };
        Self {
            root,
            runtime,
            config_home,
            data_home,
            home,
            #[cfg(unix)]
            config_file,
        }
    }

    fn configure(&self, command: &mut Command) {
        command
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("LOCALAPPDATA", &self.data_home)
            .env("TERM", "xterm-256color")
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("ELIO_IMAGE_PREVIEWS");
    }

    #[cfg(unix)]
    fn operation_dir(&self, name: &str) -> PathBuf {
        let path = self.root.join("operations").join(name);
        fs::create_dir_all(&path).expect("operation directory should be created");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct IpcProcess {
    child: Child,
    input: Option<ChildStdin>,
    frames: mpsc::Receiver<Result<Value, String>>,
    stdout_reader: Option<thread::JoinHandle<()>>,
    stderr_reader: Option<thread::JoinHandle<()>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl IpcProcess {
    fn spawn(fixture: &Fixture, client_name: &str, capabilities: &[&str]) -> Self {
        let mut command = elio();
        fixture.configure(&mut command);
        command
            .arg("ipc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("elio ipc should spawn");
        let input = child.stdin.take().expect("elio ipc stdin should be piped");
        let stdout = child
            .stdout
            .take()
            .expect("elio ipc stdout should be piped");
        let stderr_pipe = child
            .stderr
            .take()
            .expect("elio ipc stderr should be piped");
        let (frames_tx, frames) = mpsc::channel();
        let stdout_reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = frames_tx.send(Err("elio ipc stdout closed".into()));
                        return;
                    }
                    Ok(_) => match serde_json::from_str(&line) {
                        Ok(frame) => {
                            if frames_tx.send(Ok(frame)).is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            let _ = frames_tx.send(Err(format!(
                                "elio ipc wrote invalid JSON {line:?}: {error}"
                            )));
                            return;
                        }
                    },
                    Err(error) => {
                        let _ = frames_tx.send(Err(format!("elio ipc stdout failed: {error}")));
                        return;
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_copy = Arc::clone(&stderr);
        let stderr_reader = thread::spawn(move || {
            let mut reader = stderr_pipe;
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            *stderr_copy
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = bytes;
        });
        let mut process = Self {
            child,
            input: Some(input),
            frames,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
            stderr,
        };
        process.send(json!({
            "version": 1,
            "type": "hello",
            "client_name": client_name,
            "capabilities": capabilities,
        }));
        process
    }

    fn send(&mut self, frame: Value) {
        let input = self
            .input
            .as_mut()
            .expect("cannot write to a stopped elio ipc process");
        serde_json::to_writer(&mut *input, &frame).expect("protocol frame should serialize");
        input
            .write_all(b"\n")
            .expect("protocol newline should write");
        input.flush().expect("protocol frame should flush");
    }

    fn recv_for(&self, timeout: Duration) -> Option<Value> {
        match self.frames.recv_timeout(timeout) {
            Ok(Ok(frame)) => Some(frame),
            Ok(Err(error)) => panic!("{error}; stderr: {}", self.stderr_text()),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!(
                    "elio ipc output reader stopped; stderr: {}",
                    self.stderr_text()
                )
            }
        }
    }

    fn wait_for_type(&self, message_type: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for {message_type}");
            let frame = self
                .recv_for(remaining)
                .unwrap_or_else(|| panic!("timed out waiting for {message_type}"));
            if frame["type"] == message_type {
                return frame;
            }
            if frame["type"] == "error" {
                panic!("broker returned an error while waiting for {message_type}: {frame}");
            }
            assert_eq!(
                frame["type"], "reconciliation",
                "unexpected frame while waiting for {message_type}: {frame}"
            );
        }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(
            &self
                .stderr
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
        .into_owned()
    }

    fn stop(&mut self) {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                Err(_) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for IpcProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn register_client(fixture: &Fixture, name: &str, capabilities: &[&str]) -> (IpcProcess, Value) {
    let process = IpcProcess::spawn(fixture, name, capabilities);
    let ready = process.wait_for_type("ready", PROCESS_TIMEOUT);
    assert_eq!(ready["version"], 1);
    assert_eq!(ready["capabilities"], json!(capabilities));
    assert_eq!(
        ready["reconciliation_required"],
        capabilities.contains(&"events")
    );
    (process, ready)
}

#[cfg(unix)]
fn connection_number(ready: &Value) -> u64 {
    ready["connection_id"]
        .as_str()
        .and_then(|id| id.strip_prefix("connection-"))
        .and_then(|number| number.parse().ok())
        .expect("ready should contain a numbered connection identity")
}

#[cfg(unix)]
mod unix_acceptance {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::os::{
        fd::FromRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, PermissionsExt},
            process::CommandExt,
        },
    };

    type Transcript = Arc<(Mutex<Vec<u8>>, Condvar)>;

    struct TuiProcess {
        child: Child,
        terminal_input: Option<fs::File>,
        transcript: Transcript,
        terminal_reader: Option<thread::JoinHandle<()>>,
    }

    impl TuiProcess {
        fn spawn(fixture: &Fixture, directory: &Path) -> Self {
            let mut master = 0;
            let mut slave = 0;
            let size = libc::winsize {
                ws_row: 30,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            #[cfg(not(target_os = "linux"))]
            let mut size = size;
            #[cfg(target_os = "linux")]
            let size_ptr = &size as *const _;
            #[cfg(not(target_os = "linux"))]
            let size_ptr = &mut size as *mut _;
            unsafe {
                assert_eq!(
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        size_ptr,
                    ),
                    0,
                    "a PTY should be available for the real TUI"
                );
            }
            let controlling_tty = unsafe { libc::dup(slave) };
            assert!(controlling_tty >= 0, "PTY slave should duplicate");
            let slave_file = unsafe { fs::File::from_raw_fd(slave) };
            let slave_stdout = slave_file
                .try_clone()
                .expect("PTY slave should duplicate for stdout");
            let master_file = unsafe { fs::File::from_raw_fd(master) };
            let terminal_input = master_file
                .try_clone()
                .expect("PTY master should duplicate for input");

            let mut command = elio();
            fixture.configure(&mut command);
            command
                .arg("--config")
                .arg(&fixture.config_file)
                .arg(directory)
                .stdin(Stdio::from(slave_file))
                .stdout(Stdio::from(slave_stdout))
                .stderr(Stdio::null());
            unsafe {
                command.pre_exec(move || {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    #[cfg(target_os = "macos")]
                    let request = libc::TIOCSCTTY as u64;
                    #[cfg(not(target_os = "macos"))]
                    let request = libc::TIOCSCTTY;
                    if libc::ioctl(controlling_tty, request, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::close(controlling_tty);
                    Ok(())
                });
            }
            let spawned = command.spawn();
            unsafe {
                libc::close(controlling_tty);
            }
            let child = spawned.expect("elio TUI should spawn under a PTY");
            let transcript = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
            let transcript_copy = Arc::clone(&transcript);
            let terminal_reader = thread::spawn(move || {
                let mut reader = master_file;
                let mut chunk = [0_u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(count) => {
                            let (bytes, changed) = &*transcript_copy;
                            bytes
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .extend_from_slice(&chunk[..count]);
                            changed.notify_all();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => return,
                    }
                }
            });
            Self {
                child,
                terminal_input: Some(terminal_input),
                transcript,
                terminal_reader: Some(terminal_reader),
            }
        }

        fn send(&mut self, bytes: &[u8]) {
            let input = self
                .terminal_input
                .as_mut()
                .expect("cannot write to a stopped TUI");
            input.write_all(bytes).expect("PTY input should write");
            input.flush().expect("PTY input should flush");
        }

        fn mark(&self) -> usize {
            self.transcript
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len()
        }

        fn wait_for_activity(&self, mark: usize, timeout: Duration) -> bool {
            self.wait_for_output(mark, timeout, |bytes| !bytes.is_empty())
        }

        fn wait_for_text(&self, mark: usize, text: &[u8], timeout: Duration) -> bool {
            self.wait_for_output(mark, timeout, |bytes| {
                bytes.windows(text.len()).any(|window| window == text)
            })
        }

        fn wait_for_output(
            &self,
            mark: usize,
            timeout: Duration,
            predicate: impl Fn(&[u8]) -> bool,
        ) -> bool {
            let deadline = Instant::now() + timeout;
            let (bytes, changed) = &*self.transcript;
            let mut bytes = bytes.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                if mark <= bytes.len() && predicate(&bytes[mark..]) {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let waited = changed
                    .wait_timeout(bytes, remaining)
                    .unwrap_or_else(|error| error.into_inner());
                bytes = waited.0;
                if waited.1.timed_out() && !predicate(bytes.get(mark..).unwrap_or_default()) {
                    return false;
                }
            }
        }

        fn assert_running(&mut self) {
            assert!(
                self.child
                    .try_wait()
                    .expect("TUI status should be readable")
                    .is_none(),
                "TUI exited before registering with the broker"
            );
        }

        fn stop(&mut self) {
            self.terminal_input.take();
            if self
                .child
                .try_wait()
                .expect("TUI status should be readable")
                .is_none()
            {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
            if let Some(reader) = self.terminal_reader.take() {
                let _ = reader.join();
            }
        }
    }

    impl Drop for TuiProcess {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn native_path(path: &Path) -> Value {
        json!({
            "encoding": "unix_bytes",
            "data": STANDARD.encode(path.as_os_str().as_bytes()),
        })
    }

    fn wait_for_tui_registration(
        fixture: &Fixture,
        tui: &mut TuiProcess,
        last_connection: &mut u64,
        probe_capabilities: &[&str],
    ) -> IpcProcess {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        loop {
            let (mut probe, ready) = register_client(
                fixture,
                "coordination-registration-probe",
                probe_capabilities,
            );
            let connection = connection_number(&ready);
            assert!(
                connection > *last_connection,
                "broker connection identities should increase"
            );
            let tui_registered = connection > last_connection.saturating_add(1);
            *last_connection = connection;
            if tui_registered {
                let mark = tui.mark();
                let _ = tui.wait_for_activity(mark, Duration::from_millis(250));
                return probe;
            }
            probe.stop();
            tui.assert_running();
            assert!(
                Instant::now() < deadline,
                "TUI did not register with the coordination broker"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn launch_registered_tui(
        fixture: &Fixture,
        directory: &Path,
        last_connection: &mut u64,
    ) -> TuiProcess {
        let mut tui = TuiProcess::spawn(fixture, directory);
        let mut probe = wait_for_tui_registration(fixture, &mut tui, last_connection, &["events"]);
        probe.stop();
        tui
    }

    fn wait_for_proposal(preflight: &IpcProcess, operation: &str) -> Value {
        let proposal = preflight.wait_for_type("proposal", PROCESS_TIMEOUT);
        assert_eq!(proposal["operation"], operation);
        proposal
    }

    fn assert_single_target(
        proposal: &Value,
        source: &Path,
        destination: Option<&Path>,
        subtree: bool,
    ) {
        assert_eq!(proposal["deadline_ms"], 1000);
        assert_eq!(
            proposal["targets"],
            json!([{
                "source": native_path(source),
                "proposed_destination": destination.map(native_path),
                "subtree": subtree,
            }])
        );
    }

    fn operation_id(frame: &Value) -> &str {
        frame["operation_id"]
            .as_str()
            .expect("operation frame should have an operation id")
    }

    fn assert_no_operation_output(event_client: &IpcProcess, proposal: &Value, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Some(frame) = event_client.recv_for(remaining) else {
                return;
            };
            if frame["type"] == "error" {
                panic!("event client received broker error: {frame}");
            }
            if matches!(
                frame["type"].as_str(),
                Some("verified_event" | "terminal_outcome")
            ) && operation_id(&frame) == operation_id(proposal)
            {
                panic!("operation output arrived before its preflight decision: {frame}");
            }
            assert_eq!(
                frame["type"], "reconciliation",
                "unexpected event-client frame before decision: {frame}"
            );
        }
    }

    fn reply(preflight: &mut IpcProcess, proposal: &Value, decision: &str, reason: Option<&str>) {
        let mut frame = json!({
            "version": 1,
            "type": "preflight_reply",
            "decision": decision,
            "request_id": proposal["request_id"],
        });
        if decision != "safe" {
            frame["path"] = proposal["targets"][0]["source"].clone();
            frame["reason"] = json!(reason.expect("a veto reason is required"));
        }
        preflight.send(frame);
    }

    fn assert_terminal_correlation(terminal: &Value, proposal: &Value, status: &str) {
        assert_eq!(terminal["version"], 1);
        assert_eq!(terminal["type"], "terminal_outcome");
        assert_eq!(terminal["origin_id"], proposal["origin_id"]);
        assert_eq!(terminal["operation_id"], proposal["operation_id"]);
        assert_eq!(terminal["request_id"], proposal["request_id"]);
        assert_eq!(terminal["status"], status);
        if status != "committed" {
            assert!(
                terminal["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty()),
                "non-committed outcome should explain itself: {terminal}"
            );
        }
    }

    fn wait_for_event_outcome(
        event_client: &IpcProcess,
        proposal: &Value,
        status: &str,
        expected_events: usize,
        changed: impl Fn() -> bool,
    ) -> (Vec<Value>, Value) {
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        let mut mutation_at = None;
        let mut verified = Vec::new();
        let terminal = loop {
            if mutation_at.is_none() && changed() {
                mutation_at = Some(Instant::now());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for operation outcome"
            );
            let Some(frame) = event_client.recv_for(remaining.min(Duration::from_millis(10)))
            else {
                continue;
            };
            if frame["type"] == "error" {
                panic!("event client received broker error: {frame}");
            }
            if frame["type"] == "reconciliation" {
                continue;
            }
            assert_eq!(
                operation_id(&frame),
                operation_id(proposal),
                "event client received an outcome for another operation"
            );
            match frame["type"].as_str() {
                Some("verified_event") => {
                    assert!(
                        changed(),
                        "verified event arrived before the filesystem mutation: {frame}"
                    );
                    let now = Instant::now();
                    let mutation = *mutation_at.get_or_insert(now);
                    assert!(
                        now.duration_since(mutation) <= UI_DELIVERY_LIMIT,
                        "verified event was not delivered to an active UI within one second"
                    );
                    assert_eq!(frame["origin_id"], proposal["origin_id"]);
                    assert!(
                        frame["sequence"]
                            .as_u64()
                            .is_some_and(|sequence| sequence > 0)
                    );
                    assert!(frame["event_id"].as_str().is_some_and(|id| !id.is_empty()));
                    verified.push(frame);
                }
                Some("terminal_outcome") => break frame,
                _ => panic!("unexpected event-client frame: {frame}"),
            }
        };
        assert_eq!(
            verified.len(),
            expected_events,
            "each committed item should have exactly one verified event"
        );
        assert_terminal_correlation(&terminal, proposal, status);
        if expected_events > 0 {
            let mutation_at =
                mutation_at.expect("committed operation should mutate the filesystem");
            assert!(
                Instant::now().duration_since(mutation_at) <= UI_DELIVERY_LIMIT,
                "terminal outcome was not delivered to an active UI within one second"
            );
        }
        (verified, terminal)
    }

    fn wait_for_preflight_terminal(
        preflight: &IpcProcess,
        proposal: &Value,
        status: &str,
    ) -> Value {
        let terminal = preflight.wait_for_type("terminal_outcome", OPERATION_TIMEOUT);
        assert_terminal_correlation(&terminal, proposal, status);
        terminal
    }

    fn submit_rename(tui: &mut TuiProcess, replacement: &[u8]) {
        let mark = tui.mark();
        tui.send(b"r");
        assert!(
            tui.wait_for_text(mark, b"\x1b[?25h", PROCESS_TIMEOUT),
            "rename input cursor should appear before typing"
        );
        tui.send(replacement);
    }

    fn start_rename(tui: &mut TuiProcess, preflight: &IpcProcess, new_name: u8) -> Value {
        submit_rename(tui, &[0x7f, new_name, b'\r']);
        wait_for_proposal(preflight, "rename")
    }

    fn dismiss_rename(tui: &mut TuiProcess) {
        let mark = tui.mark();
        tui.send(&[0x1b]);
        assert!(
            tui.wait_for_text(mark, b"\x1b[?25l", PROCESS_TIMEOUT),
            "rename input cursor should disappear after Escape"
        );
    }

    fn exercise_rename_decisions(
        fixture: &Fixture,
        event_client: &IpcProcess,
        preflight: &mut IpcProcess,
        last_connection: &mut u64,
    ) {
        let directory = fixture.operation_dir("rename-decisions");
        let source = directory.join("a");
        fs::write(&source, b"rename me").expect("rename source should be written");
        let mut tui = launch_registered_tui(fixture, &directory, last_connection);

        let veto_destination = directory.join("b");
        let veto = start_rename(&mut tui, preflight, b'b');
        assert_single_target(&veto, &source, Some(&veto_destination), false);
        assert_no_operation_output(event_client, &veto, Duration::from_millis(25));
        assert!(source.exists() && !veto_destination.exists());
        reply(preflight, &veto, "unsafe", Some("unsaved buffer"));
        let (events, terminal) =
            wait_for_event_outcome(event_client, &veto, "aborted", 0, || false);
        assert!(events.is_empty());
        assert!(
            terminal["reason"]
                .as_str()
                .unwrap()
                .contains("unsaved buffer"),
            "veto reason should survive preflight: {terminal}"
        );
        wait_for_preflight_terminal(preflight, &veto, "aborted");
        assert!(source.exists() && !veto_destination.exists());
        dismiss_rename(&mut tui);

        let unable_destination = directory.join("c");
        let unable = start_rename(&mut tui, preflight, b'c');
        assert_single_target(&unable, &source, Some(&unable_destination), false);
        assert_no_operation_output(event_client, &unable, Duration::from_millis(25));
        reply(
            preflight,
            &unable,
            "unable_to_check",
            Some("path cannot be inspected"),
        );
        let (_, terminal) = wait_for_event_outcome(event_client, &unable, "aborted", 0, || false);
        assert!(
            terminal["reason"]
                .as_str()
                .unwrap()
                .contains("unable to check")
        );
        wait_for_preflight_terminal(preflight, &unable, "aborted");
        assert!(source.exists() && !unable_destination.exists());
        dismiss_rename(&mut tui);

        let disconnect_destination = directory.join("d");
        let disconnect = start_rename(&mut tui, preflight, b'd');
        assert_single_target(&disconnect, &source, Some(&disconnect_destination), false);
        assert_no_operation_output(event_client, &disconnect, Duration::from_millis(25));
        preflight.stop();
        let (_, terminal) =
            wait_for_event_outcome(event_client, &disconnect, "aborted", 0, || false);
        assert_eq!(terminal["reason"], "another application disconnected");
        assert!(source.exists() && !disconnect_destination.exists());
        dismiss_rename(&mut tui);

        let (replacement, replacement_ready) =
            register_client(fixture, "preflight-replacement", &["preflight"]);
        *last_connection = connection_number(&replacement_ready);
        *preflight = replacement;

        let timeout_destination = directory.join("e");
        let timeout = start_rename(&mut tui, preflight, b'e');
        assert_single_target(&timeout, &source, Some(&timeout_destination), false);
        let timeout_started = Instant::now();
        assert_no_operation_output(event_client, &timeout, Duration::from_millis(40));
        let (_, terminal) = wait_for_event_outcome(event_client, &timeout, "aborted", 0, || false);
        assert!(
            timeout_started.elapsed() <= Duration::from_secs(2),
            "one-second producer deadline should abort an active UI within two seconds"
        );
        assert_eq!(
            terminal["reason"],
            "safety check timed out or broker disconnected"
        );
        wait_for_preflight_terminal(preflight, &timeout, "aborted");
        assert!(source.exists() && !timeout_destination.exists());
        dismiss_rename(&mut tui);

        let destination = directory.join("f");
        let safe = start_rename(&mut tui, preflight, b'f');
        assert_single_target(&safe, &source, Some(&destination), false);
        assert_no_operation_output(event_client, &safe, Duration::from_millis(25));
        let decision_at = Instant::now();
        reply(preflight, &safe, "safe", None);
        let (events, _) = wait_for_event_outcome(event_client, &safe, "committed", 1, || {
            !source.exists() && destination.exists()
        });
        assert!(decision_at.elapsed() <= UI_DELIVERY_LIMIT);
        wait_for_preflight_terminal(preflight, &safe, "committed");
        assert_eq!(
            events[0]["item"],
            json!({
                "kind": "rename",
                "source": native_path(&source),
                "actual_destination": native_path(&destination),
                "subtree": false,
            })
        );
        assert_eq!(fs::read(&destination).unwrap(), b"rename me");
        tui.stop();
    }

    fn exercise_missing_source(
        fixture: &Fixture,
        event_client: &IpcProcess,
        preflight: &mut IpcProcess,
        last_connection: &mut u64,
    ) {
        let directory = fixture.operation_dir("missing-source");
        let source = directory.join("a");
        let destination = directory.join("b");
        fs::write(&source, b"vanishing source").unwrap();
        let mut tui = launch_registered_tui(fixture, &directory, last_connection);
        let proposal = start_rename(&mut tui, preflight, b'b');
        assert_single_target(&proposal, &source, Some(&destination), false);
        assert_no_operation_output(event_client, &proposal, Duration::from_millis(25));
        fs::remove_file(&source).expect("source should be removed behind the producer");
        reply(preflight, &proposal, "safe", None);
        wait_for_event_outcome(event_client, &proposal, "failed", 0, || false);
        wait_for_preflight_terminal(preflight, &proposal, "failed");
        assert!(!destination.exists());
        tui.stop();
    }

    fn exercise_move(
        fixture: &Fixture,
        event_client: &IpcProcess,
        preflight: &mut IpcProcess,
        last_connection: &mut u64,
    ) {
        let directory = fixture.operation_dir("move");
        let source_directory = directory.join("a-source");
        let destination_directory = directory.join("b-destination");
        fs::create_dir_all(&source_directory).unwrap();
        fs::create_dir_all(&destination_directory).unwrap();
        let source = source_directory.join("move-me");
        let destination = destination_directory.join("move-me");
        fs::write(&source, b"moved by the TUI").unwrap();
        fs::write(destination_directory.join("destination-marker"), b"ready").unwrap();
        let mut tui = launch_registered_tui(fixture, &source_directory, last_connection);

        let mark = tui.mark();
        tui.send(b"x");
        let _ = tui.wait_for_activity(mark, Duration::from_millis(250));
        let mark = tui.mark();
        tui.send(b"h");
        assert!(
            tui.wait_for_text(mark, b"b-destination", PROCESS_TIMEOUT),
            "parent directory should be visible after navigating left"
        );
        tui.send(b"G");
        let mark = tui.mark();
        tui.send(b"l");
        assert!(
            tui.wait_for_text(mark, b"/operations/move/b-destination", PROCESS_TIMEOUT),
            "destination directory should finish loading before paste"
        );
        tui.send(b"p");

        let proposal = wait_for_proposal(preflight, "move");
        assert_single_target(&proposal, &source, Some(&destination), false);
        assert_no_operation_output(event_client, &proposal, Duration::from_millis(25));
        assert!(source.exists() && !destination.exists());
        reply(preflight, &proposal, "safe", None);
        let (events, _) = wait_for_event_outcome(event_client, &proposal, "committed", 1, || {
            !source.exists() && destination.exists()
        });
        wait_for_preflight_terminal(preflight, &proposal, "committed");
        assert_eq!(
            events[0]["item"],
            json!({
                "kind": "move",
                "source": native_path(&source),
                "actual_destination": native_path(&destination),
                "subtree": false,
            })
        );
        assert_eq!(fs::read(&destination).unwrap(), b"moved by the TUI");
        tui.stop();
    }

    fn exercise_trash(
        fixture: &Fixture,
        event_client: &IpcProcess,
        preflight: &mut IpcProcess,
        last_connection: &mut u64,
    ) {
        let directory = fixture.operation_dir("trash");
        let source = directory.join("trash-me");
        fs::write(&source, b"trashed by the TUI").unwrap();
        let mut tui = launch_registered_tui(fixture, &directory, last_connection);
        tui.send(b"d\r");
        let proposal = wait_for_proposal(preflight, "trash");
        assert_single_target(&proposal, &source, None, false);
        assert_no_operation_output(event_client, &proposal, Duration::from_millis(25));
        assert!(source.exists());
        reply(preflight, &proposal, "safe", None);
        let (events, _) =
            wait_for_event_outcome(event_client, &proposal, "committed", 1, || !source.exists());
        wait_for_preflight_terminal(preflight, &proposal, "committed");
        assert_eq!(events[0]["item"]["kind"], "trash");
        assert_eq!(events[0]["item"]["source"], native_path(&source));
        assert_eq!(events[0]["item"]["subtree"], false);
        assert!(
            events[0]["item"]["actual_destination"].is_null()
                || events[0]["item"]["actual_destination"]["encoding"] == "unix_bytes"
        );
        tui.stop();
    }

    fn exercise_permanent_delete(
        fixture: &Fixture,
        event_client: &IpcProcess,
        preflight: &mut IpcProcess,
        last_connection: &mut u64,
    ) {
        let directory = fixture.operation_dir("permanent-delete");
        #[cfg(target_os = "macos")]
        let source = directory.join("delete-me");
        #[cfg(not(target_os = "macos"))]
        let source = directory.join(std::ffi::OsStr::from_bytes(b"delete-\xff"));
        fs::write(&source, b"deleted by the TUI").unwrap();
        let mut tui = launch_registered_tui(fixture, &directory, last_connection);
        tui.send(b"D\r");
        let proposal = wait_for_proposal(preflight, "permanent_delete");
        assert_single_target(&proposal, &source, None, false);
        assert_no_operation_output(event_client, &proposal, Duration::from_millis(25));
        assert!(source.exists());
        reply(preflight, &proposal, "safe", None);
        let (events, _) =
            wait_for_event_outcome(event_client, &proposal, "committed", 1, || !source.exists());
        wait_for_preflight_terminal(preflight, &proposal, "committed");
        assert_eq!(
            events[0]["item"],
            json!({
                "kind": "permanent_delete",
                "source": native_path(&source),
                "subtree": false,
            })
        );
        tui.stop();
    }

    #[test]
    fn a_second_elio_instance_updates_its_visible_directory() {
        let fixture = Fixture::new();
        let (events, ready) = register_client(&fixture, "peer-events", &["events"]);
        let mut last_connection = connection_number(&ready);
        let directory = fixture.operation_dir("peer-instance");
        let source = directory.join("peer-old");
        let destination = directory.join("peer-new");
        fs::write(&source, b"peer contents").unwrap();

        let mut peer = launch_registered_tui(&fixture, &directory, &mut last_connection);
        assert!(peer.wait_for_text(0, b"peer-old", PROCESS_TIMEOUT));
        let mut producer = launch_registered_tui(&fixture, &directory, &mut last_connection);
        let (mut preflight, _) = register_client(&fixture, "peer-safety", &["preflight"]);

        let mark = peer.mark();
        submit_rename(&mut producer, b"\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7fpeer-new\r");
        let proposal = wait_for_proposal(&preflight, "rename");
        assert_single_target(&proposal, &source, Some(&destination), false);
        reply(&mut preflight, &proposal, "safe", None);
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        while source.exists() {
            assert!(
                Instant::now() < deadline,
                "producer did not rename the file"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let changed_at = Instant::now();
        // Ratatui writes changed cells, so the unchanged "peer-" prefix is not re-emitted.
        assert!(
            peer.wait_for_text(mark, b"new", UI_DELIVERY_LIMIT),
            "peer TUI did not redraw the renamed file within one second"
        );
        assert!(changed_at.elapsed() <= UI_DELIVERY_LIMIT);
        wait_for_event_outcome(&events, &proposal, "committed", 1, || destination.exists());
        wait_for_preflight_terminal(&preflight, &proposal, "committed");
        producer.stop();
        peer.stop();
    }

    #[test]
    fn a_registered_producer_works_without_safety_peers() {
        let fixture = Fixture::new();
        let (events, ready) = register_client(&fixture, "no-peer-events", &["events"]);
        let mut last_connection = connection_number(&ready);
        let directory = fixture.operation_dir("no-safety-peer");
        let source = directory.join("abc");
        let destination = directory.join("xyz");
        fs::write(&source, b"no safety peer").unwrap();
        let mut producer = launch_registered_tui(&fixture, &directory, &mut last_connection);
        assert!(
            producer.wait_for_text(0, b"abc", PROCESS_TIMEOUT),
            "TUI never rendered the source entry: {:?}",
            String::from_utf8_lossy(
                &producer
                    .transcript
                    .0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            )
        );
        submit_rename(&mut producer, b"\x7f\x7f\x7fxyz\r");
        let event = events.wait_for_type("verified_event", OPERATION_TIMEOUT);
        assert_eq!(event["item"]["source"], native_path(&source));
        assert_eq!(
            event["item"]["actual_destination"],
            native_path(&destination)
        );
        assert!(!source.exists() && destination.exists());
        let terminal = events.wait_for_type("terminal_outcome", OPERATION_TIMEOUT);
        assert_eq!(terminal["operation_id"], event["operation_id"]);
        assert_eq!(terminal["status"], "committed");
        producer.stop();
    }

    #[test]
    fn unavailable_discovery_warns_and_keeps_local_rename_usable() {
        let fixture = Fixture::new();
        fs::remove_dir_all(&fixture.runtime).unwrap();
        fs::write(&fixture.runtime, b"not a runtime directory").unwrap();
        let directory = fixture.operation_dir("unavailable-discovery");
        let source = directory.join("abc");
        let destination = directory.join("xyz");
        fs::write(&source, b"unavailable broker").unwrap();
        let mut tui = TuiProcess::spawn(&fixture, &directory);
        assert!(tui.wait_for_text(0, b"abc", PROCESS_TIMEOUT));
        let mark = tui.mark();
        submit_rename(&mut tui, b"\x7f\x7f\x7fxyz\r");
        assert!(
            tui.wait_for_text(mark, b"Coordination unavailable", PROCESS_TIMEOUT),
            "a mutation without broker discovery must warn rather than claim safety"
        );
        assert!(!source.exists() && destination.exists());
        tui.stop();
    }

    #[test]
    fn independent_cli_clients_coordinate_real_tui_filesystem_operations() {
        let fixture = Fixture::new();
        let (event_client, event_ready) = register_client(&fixture, "event-observer", &["events"]);
        let coordination_root = fixture.runtime.join("elio").join("coordination");
        let root_metadata = fs::symlink_metadata(&coordination_root).unwrap();
        assert!(root_metadata.is_dir());
        assert_eq!(root_metadata.permissions().mode() & 0o777, 0o700);
        let socket_metadata = fs::symlink_metadata(coordination_root.join("broker.sock")).unwrap();
        assert!(socket_metadata.file_type().is_socket());
        assert_eq!(socket_metadata.permissions().mode() & 0o777, 0o600);
        let mut last_connection = connection_number(&event_ready);

        let bootstrap_directory = fixture.operation_dir("bootstrap");
        fs::write(bootstrap_directory.join("ready"), b"ready").unwrap();
        let mut bootstrap_tui = TuiProcess::spawn(&fixture, &bootstrap_directory);
        let mut preflight = wait_for_tui_registration(
            &fixture,
            &mut bootstrap_tui,
            &mut last_connection,
            &["preflight"],
        );
        bootstrap_tui.stop();

        exercise_rename_decisions(
            &fixture,
            &event_client,
            &mut preflight,
            &mut last_connection,
        );
        exercise_missing_source(
            &fixture,
            &event_client,
            &mut preflight,
            &mut last_connection,
        );
        exercise_move(
            &fixture,
            &event_client,
            &mut preflight,
            &mut last_connection,
        );
        exercise_trash(
            &fixture,
            &event_client,
            &mut preflight,
            &mut last_connection,
        );
        exercise_permanent_delete(
            &fixture,
            &event_client,
            &mut preflight,
            &mut last_connection,
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_cli_processes_negotiate_named_pipe_capabilities() {
    let fixture = Fixture::new();
    let (events, events_ready) = register_client(&fixture, "windows-events", &["events"]);
    let (preflight, preflight_ready) =
        register_client(&fixture, "windows-preflight", &["preflight"]);
    assert_ne!(
        events_ready["connection_id"], preflight_ready["connection_id"],
        "independent helpers need independent connection identities"
    );
    drop(preflight);
    drop(events);
}
