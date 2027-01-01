//! The whole daemon, as systemd runs it, against a fake Google (`LOKALDRIVE_TEST_GOOGLE`).
//! It uses a private D-Bus session bus and a temporary home. `mise run local:test-fuse` runs it.

// In a test module: clippy.toml then allows `expect()` and `unwrap()` in the helpers too.
#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    use std::fs::Permissions;
    use std::io;
    use std::io::BufRead as _;
    use std::io::BufReader;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixDatagram;
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Child;
    use std::process::Command;
    use std::process::ExitStatus;
    use std::process::Output;
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::sync::mpsc::Receiver;
    use std::sync::mpsc::RecvTimeoutError;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use futures_util::StreamExt as _;
    use tokio::runtime::Handle;
    use tokio::task;
    use tokio::time;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;
    use zbus::message::Body;
    use zbus::message::Type;

    /// A wait for the daemon gets this long only in a test that fails.
    const LIMIT: Duration = Duration::from_secs(30);
    const ROOT: &str = "root-id";

    struct DaemonSignal {
        body: Body,
        member: String,
    }

    /// A process stopped with the test, whatever happens to it.
    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            match self.0.kill() {
                Err(error) => {
                    report(&format!(
                        "cannot stop a process: {error}"
                    ));
                }
                Ok(()) => {}
            }
            match self.0.wait() {
                Err(error) => {
                    report(&format!(
                        "cannot wait for a process: {error}"
                    ));
                }
                Ok(_) => {}
            }
        }
    }

    /// The process stops with the test.
    struct SessionBus {
        _process: Process,
        address: String,
    }

    /// Detaches the mount when the test ends, even failed: a killed daemon leaves it dead.
    struct Unmount(PathBuf);

    impl Drop for Unmount {
        fn drop(&mut self) {
            if mounted(&self.0) {
                let detached = Command::new("fusermount3").args(["-u", "-z"]).arg(&self.0).status();
                match detached {
                    Err(error) => {
                        report(&format!(
                            "cannot run fusermount3: {error}"
                        ));
                    }
                    Ok(_) => {}
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn a_desktop_that_does_not_answer_blocks_neither_the_start_nor_the_stop() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let real_dir = fs::canonicalize(dir.path()).unwrap();
        let home = real_dir.join("home");
        let mount_point = real_dir.join("Drive");
        sign_in(&home);
        let SessionBus { _process, address } = session_bus(dir.path());
        // It has the name of the notification server, and it gives no answer.
        let desktop = zbus::connection::Builder::address(&*address).build().await.unwrap();
        desktop.request_name("org.freedesktop.Notifications").await.unwrap();

        let _unmount = Unmount(mount_point.clone());
        let mut signals = daemon_signals(&address).await;
        let daemon = lokaldrive(&address, &google.uri(), &home)
            .arg("mount")
            .arg(&mount_point)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Process(daemon);
        wait_for_mount(&mount_point, &mut signals).await;
        task::block_in_place(|| {
            // An eject shows a notification before the stop.
            let ejected = run(
                Command::new("fusermount3").arg("-u").arg(&mount_point),
                Duration::from_secs(20),
            );
            assert!(
                ejected.status.success(),
                "{}",
                text(&ejected)
            );
            let exit = wait_for_exit(&mut daemon);
            assert!(exit.success(), "stopped with {exit}");
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn a_folder_with_files_stops_the_daemon_for_good() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let mount_point = dir.path().join("Drive");
        sign_in(&home);
        fs::create_dir_all(&mount_point).unwrap();
        fs::write(mount_point.join("mine.txt"), "mine").unwrap();
        let SessionBus { _process, address } = session_bus(dir.path());

        let refused = task::block_in_place(|| {
            return run(
                lokaldrive(&address, &google.uri(), &home)
                    .arg("mount")
                    .arg(&mount_point),
                Duration::from_secs(20),
            );
        });
        // `RestartPreventExitStatus` of the service.
        assert_eq!(
            refused.status.code(),
            Some(78_i32),
            "{}",
            text(&refused)
        );
        assert!(
            text(&refused).contains("not empty"),
            "{}",
            text(&refused)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn an_upgrade_restarts_the_daemon_when_nothing_uses_the_folder() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let real_dir = fs::canonicalize(dir.path()).unwrap();
        let home = real_dir.join("home");
        let mount_point = real_dir.join("Drive");
        sign_in(&home);
        let SessionBus { _process, address } = session_bus(dir.path());

        // The program, as a package installs it, and a `systemctl` that writes its arguments.
        let bin = real_dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let program = bin.join("lokaldrive");
        // Not `fs::copy`: a process that another test starts at this moment inherits the open
        // file, and the program cannot start ("Text file busy").
        let copied = run(
            Command::new("cp").arg(env!("CARGO_BIN_EXE_lokaldrive")).arg(&program),
            Duration::from_secs(20),
        );
        assert!(
            copied.status.success(),
            "{}",
            text(&copied)
        );
        let calls = real_dir.join("calls");
        let systemctl = bin.join("systemctl");
        fs::write(
            &systemctl,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\n",
                calls.display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            &systemctl,
            Permissions::from_mode(0o755),
        )
        .unwrap();
        let path = env::var("PATH").unwrap();

        let _unmount = Unmount(mount_point.clone());
        let mut signals = daemon_signals(&address).await;
        let daemon = lokaldrive_at(&program, &address, &google.uri(), &home)
            .arg("mount")
            .arg(&mount_point)
            .env("LOKALDRIVE_TEST_UPGRADE_MS", "200")
            .env(
                "PATH",
                format!("{}:{path}", bin.display()),
            )
            .env("RUST_LOG", "lokaldrive=debug")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut daemon = Process(daemon);
        let log = log_lines(&mut daemon);
        wait_for_mount(&mount_point, &mut signals).await;
        task::block_in_place(|| {
            // A package manager writes the new file, then renames it. A file stays open.
            let open = fs::File::open(mount_point.join("hello.txt")).unwrap();
            let new = bin.join("lokaldrive;new");
            fs::copy(&program, &new).unwrap();
            fs::rename(&new, &program).unwrap();
            wait_for_line(
                &log,
                "the restart waits: cannot unmount the folder",
            );
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "a file is open"
            );
            assert!(mounted(&mount_point), "a file is open");
            assert!(!calls.exists(), "a file is open");
            assert_eq!(
                io::read_to_string(&open).unwrap(),
                "hello"
            );

            drop(open);
            let exit = wait_for_exit(&mut daemon);
            assert!(exit.success(), "stopped with {exit}");
            assert!(
                !mounted(&mount_point),
                "still mounted after the stop"
            );
            assert_eq!(
                fs::read_to_string(&calls).unwrap(),
                "--user daemon-reload\n--user --no-block restart lokaldrive.service\n"
            );
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn the_end_of_the_bus_restarts_the_daemon_when_nothing_uses_the_folder() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let real_dir = fs::canonicalize(dir.path()).unwrap();
        let home = real_dir.join("home");
        let mount_point = real_dir.join("Drive");
        sign_in(&home);
        let SessionBus { _process: bus, address } = session_bus(dir.path());

        let _unmount = Unmount(mount_point.clone());
        let mut signals = daemon_signals(&address).await;
        let daemon = lokaldrive(&address, &google.uri(), &home)
            .arg("mount")
            .arg(&mount_point)
            .env("LOKALDRIVE_TEST_UPGRADE_MS", "200")
            .env("RUST_LOG", "lokaldrive=debug")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut daemon = Process(daemon);
        let log = log_lines(&mut daemon);
        wait_for_mount(&mount_point, &mut signals).await;
        task::block_in_place(|| {
            let open = fs::File::open(mount_point.join("hello.txt")).unwrap();
            drop(bus);
            wait_for_line(
                &log,
                "the restart waits: cannot unmount the folder",
            );

            // The name on the new bus is free, but the first daemon still has the folder.
            let other_dir = real_dir.join("other");
            fs::create_dir_all(&other_dir).unwrap();
            let other = session_bus(&other_dir);
            let second = run(
                lokaldrive(&other.address, &google.uri(), &home)
                    .arg("mount")
                    .arg(&mount_point),
                Duration::from_secs(20),
            );
            assert!(
                text(&second).contains("already running"),
                "{}",
                text(&second)
            );
            assert!(mounted(&mount_point), "a file is open");
            assert_eq!(
                io::read_to_string(&open).unwrap(),
                "hello"
            );

            drop(open);
            let exit = wait_for_exit(&mut daemon);
            assert_eq!(
                exit.code(),
                Some(1_i32),
                "systemd starts it again"
            );
            assert!(
                !mounted(&mount_point),
                "still mounted after the stop"
            );
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn the_text_of_systemd_follows_a_change_without_a_poll() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let real_dir = fs::canonicalize(dir.path()).unwrap();
        let home = real_dir.join("home");
        let mount_point = real_dir.join("Drive");
        sign_in(&home);
        // The next poll comes after the end of the test.
        fs::write(
            home.join("config/lokaldrive/config.toml"),
            "poll_interval = \"1h\"\nread_only = false\n",
        )
        .unwrap();
        let SessionBus { _process, address } = session_bus(dir.path());
        let notify_path = real_dir.join("notify");
        let systemd = UnixDatagram::bind(&notify_path).unwrap();

        let _unmount = Unmount(mount_point.clone());
        let daemon = lokaldrive(&address, &google.uri(), &home)
            .arg("mount")
            .arg(&mount_point)
            .env("NOTIFY_SOCKET", &notify_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _daemon = Process(daemon);
        task::block_in_place(|| {
            wait_for_notice(
                "STATUS=online, 0 local changes to send",
                &systemd,
            );
            // This Google takes no upload: the change stays.
            fs::write(mount_point.join("new.txt"), "new").unwrap();
            wait_for_notice(
                "STATUS=online, 1 local changes to send",
                &systemd,
            );
        });
    }

    /// The signals of the daemon on the bus at `address`.
    async fn daemon_signals(address: &str) -> zbus::MessageStream {
        let bus = zbus::connection::Builder::address(address).build().await.unwrap();
        let rule = zbus::MatchRule::builder()
            .msg_type(Type::Signal)
            .interface("me.kevinlot.LokalDrive.Daemon1")
            .build()
            .unwrap();
        return zbus::MessageStream::for_match_rule(rule, &bus, None).await.unwrap();
    }

    /// Google, as far as the daemon goes at start: a token, the root, one file in it, no change.
    async fn fake_google() -> MockServer {
        let google = MockServer::start().await;
        let json = |body: serde_json::Value| return ResponseTemplate::new(200).set_body_json(body);
        let mocks = [
            Mock::given(method("POST")).and(path("/token")).respond_with(json(
                serde_json::json!({ "access_token": "at", "expires_in": 3599_i32 }),
            )),
            Mock::given(path("/drive/v3/files/root")).respond_with(json(serde_json::json!({ "id": ROOT }))),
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
            Mock::given(path("/drive/v3/changes/startPageToken")).respond_with(json(
                serde_json::json!({ "startPageToken": "1" }),
            )),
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
        return google;
    }

    /// The lines that the daemon writes on its error output.
    fn log_lines(daemon: &mut Process) -> Receiver<String> {
        let output = BufReader::new(daemon.0.stderr.take().unwrap());
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines() {
                // The test no longer listens: the output is still read, or the daemon blocks.
                sender.send(line.unwrap()).unwrap_or_default();
            }
        });
        return receiver;
    }

    /// `lokaldrive` with the test's home, bus and Google.
    fn lokaldrive(
        bus: &str,
        google: &str,
        home: &Path,
    ) -> Command {
        return lokaldrive_at(
            Path::new(env!("CARGO_BIN_EXE_lokaldrive")),
            bus,
            google,
            home,
        );
    }

    /// The same with another copy of the program.
    fn lokaldrive_at(
        program: &Path,
        bus: &str,
        google: &str,
        home: &Path,
    ) -> Command {
        let mut command = Command::new(program);
        command
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .env("HOME", home)
            .env("LOKALDRIVE_TEST_GOOGLE", google)
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env_remove("NOTIFY_SOCKET");
        return command;
    }

    fn mounted(mount_point: &Path) -> bool {
        return fs::read_to_string("/proc/self/mountinfo").is_ok_and(|table| {
            return table.lines().any(|line| {
                return line.split(' ').nth(4) == Some(&*mount_point.to_string_lossy())
                    && line.contains(" - fuse.lokaldrive ");
            });
        });
    }

    async fn next_signal(signals: &mut zbus::MessageStream) -> DaemonSignal {
        let message = time::timeout(Duration::from_secs(20), signals.next())
            .await
            .expect("no signal of the daemon")
            .unwrap()
            .unwrap();
        return DaemonSignal {
            body: message.body(),
            member: message.header().member().unwrap().to_string(),
        };
    }

    /// Tells a failure of the cleanup. A panic there would stop the whole test program.
    fn report(message: &str) {
        writeln!(io::stderr(), "{message}").unwrap_or_default();
    }

    /// Runs `command` to the end, failing after `limit`: a stuck D-Bus call must fail the test,
    /// not hang it.
    fn run(
        command: &mut Command,
        limit: Duration,
    ) -> Output {
        let child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let pid = child.id();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || return sender.send(child.wait_with_output()));
        let output = match receiver.recv_timeout(limit) {
            Err(_) => {
                let killed = Command::new("kill")
                    .args(["--signal", "KILL"])
                    .arg(pid.to_string())
                    .status();
                panic!("{command:?} did not answer within {limit:?} (kill: {killed:?})");
            }
            Ok(output) => output,
        };
        return output.unwrap();
    }

    /// A private session bus (`dbus-daemon`), so the test never meets a running Lokal Drive.
    fn session_bus(dir: &Path) -> SessionBus {
        let mut bus = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                "--print-address=1",
            ])
            .arg(format!(
                "--address=unix:path={}",
                dir.join("bus").display()
            ))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon (package dbus)");
        let mut address = String::new();
        BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        return SessionBus {
            _process: Process(bus),
            address: address.trim().to_owned(),
        };
    }

    /// No keyring on the private bus: the login is read from the file.
    fn sign_in(home: &Path) {
        fs::create_dir_all(home.join("config/lokaldrive")).unwrap();
        fs::write(
            home.join("config/lokaldrive/credentials.json"),
            r#"{"client":{"client_id":"id.apps.googleusercontent.com","client_secret":"cs"},"refresh_token":"rt"}"#,
        )
        .unwrap();
    }

    fn signal(
        name: &str,
        process: &Process,
    ) {
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(process.0.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success(), "kill -{name}");
    }

    fn text(output: &Output) -> String {
        return format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "mounts a FUSE filesystem"]
    async fn the_daemon_mounts_answers_and_stops_cleanly() {
        let google = fake_google().await;
        let dir = tempfile::tempdir().unwrap();
        let real_dir = fs::canonicalize(dir.path()).unwrap();
        let home = real_dir.join("home");
        let mount_point: PathBuf = real_dir.join("Drive");
        sign_in(&home);
        fs::create_dir_all(&mount_point).unwrap();
        // The daemon gets the folder through a symbolic link, and works with its real path.
        let link = real_dir.join("link");
        symlink(&real_dir, &link).unwrap();
        let typed_mount_point = link.join("Drive");
        let SessionBus { _process, address } = session_bus(dir.path());
        let google_url = google.uri();

        let _unmount = Unmount(mount_point.clone());
        // Before the start: the first status comes without a request.
        let mut signals = daemon_signals(&address).await;
        let daemon = lokaldrive(&address, &google_url, &home)
            .arg("mount")
            .arg(&typed_mount_point)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Process(daemon);
        wait_for_mount(&mount_point, &mut signals).await;
        task::block_in_place(|| {
            let runtime = Handle::current();
            // The folder serves Drive's content.
            let content = fs::read_to_string(mount_point.join("hello.txt")).unwrap();
            assert_eq!(content, "hello");

            // The D-Bus interface answers, with the real path.
            let status = run(
                lokaldrive(&address, &google_url, &home).arg("status"),
                Duration::from_secs(20),
            );
            assert!(
                status.status.success(),
                "{}",
                text(&status)
            );
            let shown = text(&status);
            assert!(
                shown.contains(&*mount_point.to_string_lossy()),
                "{shown}"
            );

            // A change sends the real path of the file and the new status, without a request.
            // The path through the link works too.
            let pin = run(
                lokaldrive(&address, &google_url, &home)
                    .arg("pin")
                    .arg(typed_mount_point.join("hello.txt")),
                Duration::from_secs(20),
            );
            assert!(pin.status.success(), "{}", text(&pin));
            let hello = mount_point.join("hello.txt").display().to_string();
            runtime.block_on(wait_for_pin_signals(
                &hello,
                &mut signals,
            ));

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
            let exit = wait_for_exit(&mut daemon);
            assert!(exit.success(), "stopped with {exit}");
            assert!(
                !mounted(&mount_point),
                "still mounted after the stop"
            );
        });
    }

    /// Waits for the end of the daemon. One that does not stop is killed, and the test fails.
    fn wait_for_exit(daemon: &mut Process) -> ExitStatus {
        let pid = daemon.0.id().to_string();
        let (running, ended) = mpsc::channel::<()>();
        return thread::scope(|scope| {
            let killer = scope.spawn(move || {
                let late = ended.recv_timeout(LIMIT) == Err(RecvTimeoutError::Timeout);
                if late {
                    Command::new("kill").args(["-KILL", &pid]).status().unwrap();
                }
                return late;
            });
            let exit = daemon.0.wait().unwrap();
            drop(running);
            assert!(
                !killer.join().unwrap(),
                "the daemon did not stop"
            );
            return exit;
        });
    }

    /// Waits for a line of the log of the daemon that contains `part`.
    fn wait_for_line(
        log: &Receiver<String>,
        part: &str,
    ) {
        let start = Instant::now();
        loop {
            let left = LIMIT.saturating_sub(start.elapsed());
            let line = log
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no log line with {part:?}: {error}"));
            if line.contains(part) {
                return;
            }
        }
    }

    /// The first signal of the daemon says that the folder is ready.
    async fn wait_for_mount(
        mount_point: &Path,
        signals: &mut zbus::MessageStream,
    ) {
        let first = next_signal(signals).await;
        assert_eq!(first.member, "StatusChanged");
        assert!(
            mounted(mount_point),
            "the folder is ready"
        );
    }

    /// Waits for a message of the daemon to systemd that contains `part`.
    fn wait_for_notice(
        part: &str,
        systemd: &UnixDatagram,
    ) {
        systemd.set_read_timeout(Some(LIMIT)).unwrap();
        let mut buffer = [0_u8; 4096];
        loop {
            let size = systemd
                .recv(&mut buffer)
                .unwrap_or_else(|error| panic!("no message with {part:?}: {error}"));
            if String::from_utf8_lossy(&buffer[..size]).contains(part) {
                return;
            }
        }
    }

    /// Waits for `StatesChanged` with `hello` and a status with one kept file.
    async fn wait_for_pin_signals(
        hello: &str,
        signals: &mut zbus::MessageStream,
    ) {
        let (mut path_sent, mut status_sent) = (false, false);
        while !(path_sent && status_sent) {
            let DaemonSignal { body, member } = next_signal(signals).await;
            match member.as_str() {
                "StatesChanged" => {
                    let paths = body.deserialize::<Vec<String>>().unwrap();
                    path_sent |= paths.iter().any(|path| return path == hello);
                }
                "StatusChanged" => {
                    let status: serde_json::Value = serde_json::from_str(body.deserialize::<&str>().unwrap()).unwrap();
                    status_sent |= status["pinned_files"] == 1_i32;
                }
                other => panic!("unknown signal {other}"),
            }
        }
        return;
    }
}
