//! The whole daemon, as systemd runs it, against a fake Google (`LOKALDRIVE_TEST_GOOGLE`).
//! It uses a private D-Bus session bus and a temporary home. `mise run test-fuse` runs it.

// In a test module: clippy.toml then allows `expect()` and `unwrap()` in the helpers too.
#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    use futures_util::StreamExt as _;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ROOT: &str = "root-id";

    /// A process stopped with the test, whatever happens to it.
    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Detaches the mount when the test ends, even failed: a killed daemon leaves it dead.
    struct Unmount(PathBuf);

    impl Drop for Unmount {
        fn drop(&mut self) {
            if mounted(&self.0) {
                let _ = Command::new("fusermount3")
                    .args(["-u", "-z"])
                    .arg(&self.0)
                    .status();
            }
        }
    }

    /// The signals of the daemon on the bus at `address`.
    async fn daemon_signals(address: &str) -> zbus::MessageStream {
        let bus = zbus::connection::Builder::address(address)
            .build()
            .await
            .unwrap();
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.lokaldrive.Daemon1")
            .build()
            .unwrap();
        zbus::MessageStream::for_match_rule(rule, &bus, None)
            .await
            .unwrap()
    }

    /// Google, as far as the daemon goes at start: a token, the root, one file in it, no change.
    async fn fake_google() -> MockServer {
        let google = MockServer::start().await;
        let json = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
        let mocks = [
            Mock::given(method("POST"))
                .and(path("/token"))
                .respond_with(json(
                    serde_json::json!({ "access_token": "at", "expires_in": 3599 }),
                )),
            Mock::given(path("/drive/v3/files/root"))
                .respond_with(json(serde_json::json!({ "id": ROOT }))),
            // Every window of the parallel listing gets it: the listing deduplicates.
            Mock::given(path("/drive/v3/files")).respond_with(json(serde_json::json!({
                "files": [{
                    "id": "hello", "name": "hello.txt", "mimeType": "text/plain",
                    "parents": [ROOT], "size": "5", "version": "1",
                    "modifiedTime": "2026-11-01T10:00:00.000Z",
                    "createdTime": "2026-11-01T10:00:00.000Z",
                }]
            }))),
            Mock::given(path("/drive/v3/files/hello"))
                .and(query_param("alt", "media"))
                .respond_with(ResponseTemplate::new(200).set_body_string("hello")),
            Mock::given(path("/drive/v3/changes/startPageToken"))
                .respond_with(json(serde_json::json!({ "startPageToken": "1" }))),
            Mock::given(path("/drive/v3/changes")).respond_with(json(
                serde_json::json!({ "changes": [], "newStartPageToken": "1" }),
            )),
            Mock::given(path("/drive/v3/about")).respond_with(json(serde_json::json!({
                "storageQuota": { "limit": "1000000", "usage": "5" },
                "user": { "emailAddress": "test@example.com" },
            }))),
        ];
        for mock in mocks {
            mock.mount(&google).await;
        }
        google
    }

    /// `lokaldrive` with the test's home, bus and Google.
    fn lokaldrive(bus: &str, google: &str, home: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lokaldrive"));
        command
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .env("HOME", home)
            .env("LOKALDRIVE_TEST_GOOGLE", google)
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env_remove("NOTIFY_SOCKET");
        command
    }

    fn mounted(mount_point: &Path) -> bool {
        std::fs::read_to_string("/proc/self/mountinfo").is_ok_and(|table| {
            table.lines().any(|line| {
                line.split(' ').nth(4) == Some(&*mount_point.to_string_lossy())
                    && line.contains(" - fuse.lokaldrive ")
            })
        })
    }

    /// Runs `command` to the end, failing after `limit`: a stuck D-Bus call must fail the test,
    /// not hang it.
    fn run(command: &mut Command, limit: Duration) -> Output {
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(child.wait_with_output()));
        let output = match receiver.recv_timeout(limit) {
            Err(_) => {
                let _ = Command::new("kill")
                    .args(["--signal", "KILL"])
                    .arg(pid.to_string())
                    .status();
                panic!("{command:?} did not answer within {limit:?}");
            }
            Ok(output) => output,
        };
        output.unwrap()
    }

    /// A private session bus (`dbus-daemon`), so the test never meets a running Lokal Drive.
    fn session_bus(dir: &Path) -> (Process, String) {
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address=unix:path={}", dir.join("bus").display()))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon (package dbus)");
        let mut address = String::new();
        BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        (Process(bus), address.trim().to_owned())
    }

    fn signal(name: &str, process: &Process) {
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(process.0.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success(), "kill -{name}");
    }

    fn text(output: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn the_daemon_mounts_answers_and_stops_cleanly() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let mount_point: PathBuf = dir.path().join("Drive");
        std::fs::create_dir_all(home.join("config/lokaldrive")).unwrap();
        std::fs::create_dir(&mount_point).unwrap();
        // No keyring on the private bus: the login is read from the file.
        std::fs::write(
            home.join("config/lokaldrive/credentials.json"),
            r#"{"client":{"client_id":"id","client_secret":"cs"},"refresh_token":"rt"}"#,
        )
        .unwrap();
        let (_bus, address) = session_bus(dir.path());
        let google_url = google.uri();

        let _unmount = Unmount(mount_point.clone());
        let daemon = lokaldrive(&address, &google_url, &home)
            .arg("mount")
            .arg(&mount_point)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Process(daemon);
        tokio::task::block_in_place(|| {
            wait_for(&mut daemon, || mounted(&mount_point), "the mount");

            // The folder serves Drive's content.
            let content = std::fs::read_to_string(mount_point.join("hello.txt")).unwrap();
            assert_eq!(content, "hello");

            // The D-Bus interface answers.
            let status = run(
                lokaldrive(&address, &google_url, &home).arg("status"),
                Duration::from_secs(20),
            );
            assert!(status.status.success(), "{}", text(&status));
            let shown = text(&status);
            assert!(shown.contains(&*mount_point.to_string_lossy()), "{shown}");

            // A change sends the path of the file and the new status, without a request.
            let runtime = tokio::runtime::Handle::current();
            let mut signals = runtime.block_on(daemon_signals(&address));
            let pin = run(
                lokaldrive(&address, &google_url, &home)
                    .arg("pin")
                    .arg(mount_point.join("hello.txt")),
                Duration::from_secs(20),
            );
            assert!(pin.status.success(), "{}", text(&pin));
            let hello = mount_point.join("hello.txt").display().to_string();
            runtime.block_on(async {
                let (mut path_sent, mut status_sent) = (false, false);
                while !(path_sent && status_sent) {
                    let message = tokio::time::timeout(Duration::from_secs(20), signals.next())
                        .await
                        .expect("no signal after the pin")
                        .unwrap()
                        .unwrap();
                    let member = message.header().member().unwrap().to_string();
                    let body = message.body();
                    match member.as_str() {
                        "StatesChanged" => {
                            path_sent |=
                                body.deserialize::<Vec<String>>().unwrap().contains(&hello);
                        }
                        "StatusChanged" => {
                            let status: serde_json::Value =
                                serde_json::from_str(body.deserialize::<&str>().unwrap()).unwrap();
                            status_sent |= status["pinned_files"] == 1;
                        }
                        other => panic!("unknown signal {other}"),
                    }
                }
            });

            // A daemon that does not answer (here: frozen) gives a clear error, not a hang.
            signal("STOP", &daemon);
            let frozen = run(
                lokaldrive(&address, &google_url, &home)
                    .arg("status")
                    .env("LOKALDRIVE_TEST_CALL_TIMEOUT_MS", "500"),
                Duration::from_secs(20),
            );
            signal("CONT", &daemon);
            assert!(!frozen.status.success());
            assert!(
                text(&frozen).contains("not responding"),
                "{}",
                text(&frozen)
            );

            // SIGTERM, as systemd stops it: a normal exit, the folder released.
            signal("TERM", &daemon);
            let deadline = Instant::now() + Duration::from_secs(30);
            let exit = loop {
                if let Some(status) = daemon.0.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "the daemon did not stop");
                std::thread::sleep(Duration::from_millis(100));
            };
            assert!(exit.success(), "stopped with {exit}");
            assert!(!mounted(&mount_point), "still mounted after the stop");
        });
    }

    /// Waits for `done`, failing with the daemon's output if it exits or takes too long.
    fn wait_for(daemon: &mut Process, done: impl Fn() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            if let Some(status) = daemon.0.try_wait().unwrap() {
                panic!("the daemon exited ({status}) before {what}");
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
