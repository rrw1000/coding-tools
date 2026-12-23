use ai::comms::{build_comms_server_plan, probe_health, COMMS_LOG_FILENAME, COMMS_SOCKET_FILENAME};
use ai::isolate::config::{BackendKind, Config, DEFAULT_CONFIG_YAML};
use ai::isolate::image::{
    generate_dockerfile, ISOLATE_COMMS_CLI_PATH, ISOLATE_COMMS_CLI_SCRIPT,
    ISOLATE_COMMS_SERVER_PATH, ISOLATE_COMMS_SERVER_SCRIPT,
};
use ai::isolate::runner::{HostContext, COMMS_CONTAINER_PATH, COMMS_SOCKET_CONTAINER_DIR};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "comms-test-{prefix}-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn make_ctx(tmp: &Path) -> HostContext {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    fs::create_dir_all(&cwd).unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());

    HostContext {
        uid: 1000,
        gid: 1000,
        home,
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty: false,
        path_env: None,
        env_vars,
        host_non_private_ips: Vec::new(),
        kvm_gid: None,
    }
}

fn extract_dockerfile_printf_block(df: &str, target_path: &str) -> String {
    let end_marker = format!("chmod 0755 {target_path}");
    let end = df
        .find(&end_marker)
        .map(|off| off + end_marker.len())
        .unwrap_or_else(|| panic!("missing chmod marker for {target_path}"));
    let prefix = &df[..end];
    let run_marker = "RUN printf '%s\\n' \\\n";
    let start = prefix
        .rfind(run_marker)
        .unwrap_or_else(|| panic!("missing RUN printf block for {target_path}"));
    df[start + 4..end].to_string()
}

fn wait_for_health(socket_path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if probe_health(socket_path) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("comms server did not become healthy at {}", socket_path.display());
}

#[test]
fn comms_server_and_cli_scripts_render_from_dockerfile_and_pass_node_syntax_check() {
    let tmp = TempDir::new("dockerfile-scripts");
    let df = generate_dockerfile("ubuntu:26.04");

    for (container_path, expected_script, local_name) in [
        (
            ISOLATE_COMMS_SERVER_PATH,
            ISOLATE_COMMS_SERVER_SCRIPT,
            "isolate-comms-server",
        ),
        (ISOLATE_COMMS_CLI_PATH, ISOLATE_COMMS_CLI_SCRIPT, "comms"),
    ] {
        let local_path = tmp.path().join(local_name);
        let snippet = extract_dockerfile_printf_block(&df, container_path)
            .replace(container_path, &local_path.display().to_string());
        let render = Command::new("/bin/sh")
            .args(["-c", &snippet])
            .output()
            .unwrap();
        assert!(
            render.status.success(),
            "failed rendering {local_name}: {}",
            String::from_utf8_lossy(&render.stderr)
        );
        assert_eq!(fs::read_to_string(&local_path).unwrap(), expected_script);

        let check = Command::new("node")
            .args(["--check", local_path.to_str().unwrap()])
            .output()
            .expect("node must be installed for comms script syntax check");
        assert!(
            check.status.success(),
            "node --check failed for {local_name}: {}",
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

#[test]
fn comms_server_live_end_to_end_logging_filtering_validation_and_reload() {
    let tmp = TempDir::new("live-server");
    let sock_dir = tmp.path().join("sock");
    let comm_dir = tmp.path().join("comms");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::create_dir_all(&comm_dir).unwrap();

    let server_script = tmp.path().join("isolate-comms-server.js");
    let cli_script = tmp.path().join("comms.js");
    fs::write(&server_script, ISOLATE_COMMS_SERVER_SCRIPT).unwrap();
    fs::write(&cli_script, ISOLATE_COMMS_CLI_SCRIPT).unwrap();
    fs::set_permissions(&server_script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&cli_script, fs::Permissions::from_mode(0o755)).unwrap();

    let socket_path = sock_dir.join(COMMS_SOCKET_FILENAME);

    let spawn_server = || {
        ChildGuard(
            Command::new("node")
                .args([
                    server_script.to_str().unwrap(),
                    "--socket",
                    socket_path.to_str().unwrap(),
                    "--log-dir",
                    comm_dir.to_str().unwrap(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("failed to spawn node comms server"),
        )
    };

    let run_cli = |agent: &str, args: &[&str]| {
        let out = Command::new("node")
            .arg(&cli_script)
            .args(args)
            .env("ISOLATE_COMMS_SOCKET", &socket_path)
            .env("ISOLATE_AGENT_NAME", agent)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "comms {:?} failed for {agent}: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    {
        let mut server = spawn_server();
        wait_for_health(&socket_path);

        assert_eq!(run_cli("coder-1", &["health"]).trim(), "ok");

        let log_file = comm_dir.join(COMMS_LOG_FILENAME);
        // Server initializes a valid empty JSON log file on startup.
        let initial_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log_file).unwrap()).unwrap();
        assert_eq!(initial_doc["messages"].as_array().unwrap().len(), 0);
        assert_eq!(initial_doc["agents"].as_array().unwrap().len(), 0);

        // 1. Announce and exchange messages from multiple agents, checking progressive JSON writes
        //    after each communication while the server is still running.
        let ann1 = run_cli("coder-1", &["announce", "starting auth refactor"]);
        assert!(ann1.contains("coder-1"));
        let after_1: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log_file).unwrap()).unwrap();
        assert_eq!(after_1["messages"].as_array().unwrap().len(), 1);
        assert_eq!(after_1["messages"][0]["from"], "coder-1");
        assert_eq!(after_1["messages"][0]["kind"], "announce");
        assert_eq!(after_1["messages"][0]["body"], "starting auth refactor");

        let ann2 = run_cli("reviewer", &["announce", "standing by for review"]);
        assert!(ann2.contains("reviewer"));
        let after_2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log_file).unwrap()).unwrap();
        assert_eq!(after_2["messages"].as_array().unwrap().len(), 2);

        let who_json = run_cli("coder-1", &["who", "--json"]);
        assert!(who_json.contains("\"coder-1\""));
        assert!(who_json.contains("\"reviewer\""));

        let msg3 = run_cli(
            "coder-1",
            &["send", "--to", "reviewer", "please review auth.rs"],
        );
        assert!(msg3.contains("#3"));
        let msg4 = run_cli(
            "reviewer",
            &["send", "--to", "coder-1", "--reply-to", "3", "LGTM on auth.rs"],
        );
        assert!(msg4.contains("#4"));
        let msg5 = run_cli("coder-2", &["send", "ready to merge\nall tests pass"]);
        assert!(msg5.contains("#5"));

        // 2. Listing & filtering work over the server API.
        let all = run_cli("reviewer", &["list", "--json"]);
        assert!(all.contains("starting auth refactor"));
        assert!(all.contains("please review auth.rs"));
        assert!(all.contains("LGTM on auth.rs"));
        assert!(all.contains("ready to merge"));

        let from_coder1 = run_cli("reviewer", &["list", "--from", "coder-1", "--json"]);
        assert!(from_coder1.contains("starting auth refactor"));
        assert!(from_coder1.contains("please review auth.rs"));
        assert!(!from_coder1.contains("LGTM on auth.rs"));

        let since_3 = run_cli("coder-1", &["list", "--since", "3", "--json"]);
        assert!(!since_3.contains("please review auth.rs"));
        assert!(since_3.contains("LGTM on auth.rs"));
        assert!(since_3.contains("ready to merge"));

        // 3. Path traversal or invalid agent names are rejected with HTTP 400.
        let mut stream = UnixStream::connect(&socket_path).unwrap();
        let bad_body = r#"{"from":"../evil","body":"hack"}"#;
        let req = format!(
            "POST /messages HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            bad_body.len(),
            bad_body
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 400"),
            "expected HTTP 400 for invalid agent name, got: {resp}"
        );

        // 4. All accepted announcements/messages are logged into a single `comms.json` file
        //    (no per-message `.txt` files or leftover `.tmp` files).
        let dir_entries: Vec<String> = fs::read_dir(&comm_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dir_entries,
            vec![COMMS_LOG_FILENAME.to_string()],
            "expected only comms.json in comm_dir, got: {dir_entries:?}"
        );

        let log_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log_file).unwrap()).unwrap();
        let logged_msgs = log_doc["messages"].as_array().unwrap();
        assert_eq!(logged_msgs.len(), 5, "expected 5 logged messages in comms.json");
        assert_eq!(logged_msgs[2]["from"], "coder-1");
        assert_eq!(logged_msgs[2]["to"], "reviewer");
        assert_eq!(logged_msgs[3]["reply_to"], "3");
        assert_eq!(logged_msgs[3]["body"], "LGTM on auth.rs");
        assert_eq!(logged_msgs[4]["body"], "ready to merge\nall tests pass");
        assert_eq!(log_doc["agents"].as_array().unwrap().len(), 3);

        // 4b. Every accepted message is also logged to the server's console (`stdout`),
        //     while rejected messages are not. Abruptly killing (SIGKILL) the server leaves
        //     `comms.json` intact with all 5 messages.
        let mut server_stdout = server.0.stdout.take().unwrap();
        drop(server);
        let after_kill_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&log_file).unwrap()).unwrap();
        assert_eq!(after_kill_doc["messages"].as_array().unwrap().len(), 5);

        let mut console_out = String::new();
        server_stdout.read_to_string(&mut console_out).unwrap();
        assert!(
            console_out.contains("coder-1 -> all (announce): starting auth refactor"),
            "expected announce #1 on console, got:\n{console_out}"
        );
        assert!(
            console_out.contains("reviewer -> all (announce): standing by for review"),
            "expected announce #2 on console, got:\n{console_out}"
        );
        assert!(
            console_out.contains("coder-1 -> reviewer (message): please review auth.rs"),
            "expected message #3 on console, got:\n{console_out}"
        );
        assert!(
            console_out.contains("reviewer -> coder-1 (message reply_to=3): LGTM on auth.rs"),
            "expected reply #4 on console, got:\n{console_out}"
        );
        assert!(
            console_out.contains("coder-2 -> all (message):\n  ready to merge\n  all tests pass\n"),
            "expected multiline message #5 on console, got:\n{console_out}"
        );
        assert!(
            !console_out.contains("../evil") && !console_out.contains("hack"),
            "rejected messages must not be logged to console:\n{console_out}"
        );
    }

    // 5. Restarting the comms server against the same `comm_dir` reloads existing history from
    //    `comms.json` without re-logging old messages to console, and continues sequence numbering from #6.
    {
        let mut restarted = spawn_server();
        wait_for_health(&socket_path);

        let reloaded = run_cli("coder-1", &["list", "--json"]);
        assert!(reloaded.contains("starting auth refactor"));
        assert!(reloaded.contains("ready to merge"));

        let next_msg = run_cli("coder-1", &["send", "after restart"]);
        assert!(
            next_msg.contains("#6"),
            "expected sequence #6 after reload, got: {next_msg}"
        );

        let after_restart_doc: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(comm_dir.join(COMMS_LOG_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(after_restart_doc["messages"].as_array().unwrap().len(), 6);
        assert_eq!(after_restart_doc["messages"][5]["id"], 6);
        assert_eq!(after_restart_doc["messages"][5]["body"], "after restart");

        let mut restarted_stdout = restarted.0.stdout.take().unwrap();
        drop(restarted);
        let mut console_after_restart = String::new();
        restarted_stdout
            .read_to_string(&mut console_after_restart)
            .unwrap();
        assert!(
            console_after_restart.contains("[comms #6 ")
                && console_after_restart.contains("coder-1 -> all (message): after restart"),
            "expected post-restart message #6 on console, got:\n{console_after_restart}"
        );
        assert!(
            !console_after_restart.contains("starting auth refactor"),
            "reloaded history should not be re-logged to console:\n{console_after_restart}"
        );
    }
}

#[test]
fn builds_comms_server_plan_for_docker_and_bwrap() {
    let tmp = TempDir::new("plan");
    let ctx = make_ctx(tmp.path());
    let comm_dir = tmp.path().join("comms");
    let sock_dir = tmp.path().join("sock");
    fs::create_dir_all(&comm_dir).unwrap();
    fs::create_dir_all(&sock_dir).unwrap();
    let canonical_comm = fs::canonicalize(&comm_dir).unwrap();
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    // Docker plan
    let docker_plan =
        build_comms_server_plan(&cfg, Some(BackendKind::Docker), None, &comm_dir, &sock_dir, &ctx)
            .unwrap();
    assert_eq!(docker_plan.invocation.program, "docker");
    assert!(docker_plan.container_name.is_some());
    assert!(docker_plan
        .invocation
        .args
        .windows(2)
        .any(|w| w == ["--network", "none"]));
    assert!(docker_plan
        .invocation
        .args
        .contains(&"--cap-drop=ALL".to_string()));
    assert!(docker_plan
        .invocation
        .args
        .windows(2)
        .any(|w| w == ["-v", &format!("{}:{COMMS_CONTAINER_PATH}", canonical_comm.display())]));
    assert!(docker_plan.invocation.args.windows(2).any(|w| {
        w == [
            "-v",
            &format!("{}:{COMMS_SOCKET_CONTAINER_DIR}", sock_dir.display()),
        ]
    }));
    assert!(docker_plan
        .invocation
        .args
        .contains(&ISOLATE_COMMS_SERVER_PATH.to_string()));

    // Bubblewrap plan
    let bwrap_plan =
        build_comms_server_plan(&cfg, Some(BackendKind::Bwrap), None, &comm_dir, &sock_dir, &ctx)
            .unwrap();
    assert_eq!(bwrap_plan.invocation.program, "bwrap");
    assert!(bwrap_plan.container_name.is_none());
    assert!(bwrap_plan
        .invocation
        .args
        .contains(&"--unshare-net".to_string()));
    assert!(bwrap_plan.invocation.args.windows(3).any(|w| {
        w == [
            "--bind",
            &canonical_comm.display().to_string(),
            COMMS_CONTAINER_PATH,
        ]
    }));
    assert!(bwrap_plan.invocation.args.windows(3).any(|w| {
        w == [
            "--bind",
            &sock_dir.display().to_string(),
            COMMS_SOCKET_CONTAINER_DIR,
        ]
    }));
    assert!(bwrap_plan
        .invocation
        .args
        .contains(&format!("{COMMS_SOCKET_CONTAINER_DIR}/isolate-comms-server")));
}
