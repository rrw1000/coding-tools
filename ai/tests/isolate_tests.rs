use ai::isolate::config::{
    default_config_path, ensure_default_config, expand_env_template, expand_tilde, load_config,
    resolve_host_binary, ubuntu_image, BackendKind, Config, DockerConfig, DEFAULT_CONFIG_YAML,
};
use ai::isolate::runner::{build_invocation, resolve_workdir, HostContext, InvocationOverrides};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("isolate-test-{prefix}-{nanos}-{}", std::process::id()));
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

fn make_ctx(tmp: &Path, is_tty: bool) -> (HostContext, PathBuf, PathBuf) {
    let home = tmp.join("home");
    let cwd = home.join("work/project");
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let agy_bin = bin_dir.join("agy");
    fs::write(&agy_bin, "#!/bin/sh\necho hi\n").unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("HOME".to_string(), home.display().to_string());
    env_vars.insert("TERM".to_string(), "xterm-256color".to_string());

    let ctx = HostContext {
        uid: 1000,
        gid: 1000,
        home: home.clone(),
        cwd: fs::canonicalize(&cwd).unwrap(),
        is_tty,
        path_env: Some(bin_dir.into_os_string()),
        env_vars,
    };
    (ctx, home, agy_bin)
}

#[test]
fn expands_tilde_and_env_templates() {
    let home = Path::new("/home/alice");
    assert_eq!(expand_tilde("~", home), PathBuf::from("/home/alice"));
    assert_eq!(
        expand_tilde("~/.config/ai/isolate.yaml", home),
        PathBuf::from("/home/alice/.config/ai/isolate.yaml")
    );
    assert_eq!(expand_tilde("/etc/ssl", home), PathBuf::from("/etc/ssl"));

    let lookup = |k: &str| match k {
        "FOO" => Some("bar".to_string()),
        _ => None,
    };
    assert_eq!(expand_env_template("${FOO}", lookup), Some("bar".to_string()));
    assert_eq!(expand_env_template("${MISSING}", lookup), None);
    assert_eq!(
        expand_env_template("${MISSING:-fallback}", lookup),
        Some("fallback".to_string())
    );
    assert_eq!(
        expand_env_template("pre-${FOO}-${MISSING:-x}", lookup),
        Some("pre-bar-x".to_string())
    );
}

#[test]
fn default_config_path_matches_xdg_location() {
    assert_eq!(
        default_config_path(Path::new("/home/rrw")),
        PathBuf::from("/home/rrw/.config/ai/isolate.yaml")
    );
}

#[test]
fn resolves_host_binary_by_tilde_and_path() {
    let tmp = TempDir::new("resolve-bin");
    let (ctx, home, agy_bin) = make_ctx(tmp.path(), false);

    let from_tilde = resolve_host_binary("~/.local/bin/agy", &home, ctx.path_env.as_deref()).unwrap();
    assert_eq!(from_tilde, fs::canonicalize(&agy_bin).unwrap());

    let from_path = resolve_host_binary("agy", &home, ctx.path_env.as_deref()).unwrap();
    assert_eq!(from_path, fs::canonicalize(&agy_bin).unwrap());

    let err = resolve_host_binary("~/.local/bin", &home, None).unwrap_err();
    assert!(err.to_string().contains("directory"));
}

#[test]
fn loads_yaml_and_builds_docker_invocation() {
    let tmp = TempDir::new("docker");
    let (ctx, home, agy_bin) = make_ctx(tmp.path(), true);
    let auth_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&auth_dir).unwrap();
    let create_dir = home.join(".config/antigravity");

    let cfg_path = tmp.path().join("isolate.yaml");
    let yaml = r#"
backend: docker
docker:
  image: ubuntu:24.04
commands:
  tool:
    bin: ~/.local/bin/agy
    mounts:
      - source: ~/.gemini/antigravity-cli
      - source: ~/.config/antigravity
        create_if_missing: true
      - source: ~/.does-not-exist
        optional: true
    passthrough_env:
      - TERM
      - UNSET_VAR
    env:
      CUSTOM_FLAG: "1"
      FROM_TERM: "${TERM}"
      OMITTED: "${MISSING_VAR}"
    args:
      - "--sandbox"
"#;
    fs::write(&cfg_path, yaml).unwrap();
    let cfg: Config = load_config(&cfg_path).unwrap();

    let inv = build_invocation(
        &cfg,
        "tool",
        &["-p".to_string(), "hello world".to_string()],
        &InvocationOverrides::default(),
        &ctx,
    )
    .unwrap();

    assert_eq!(inv.program, "docker");
    assert_eq!(inv.create_dirs, vec![create_dir.clone()]);
    assert!(inv.args.contains(&"-t".to_string()));
    assert!(inv.args.windows(2).any(|w| w == ["--user", "1000:1000"]));
    assert!(inv.args.contains(&"--cap-drop=ALL".to_string()));
    assert!(inv
        .args
        .contains(&"--security-opt=no-new-privileges:true".to_string()));

    let cwd_mount = format!("{}:{}", ctx.cwd.display(), ctx.cwd.display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &cwd_mount]));
    assert!(inv
        .args
        .windows(2)
        .any(|w| w == ["-w", &ctx.cwd.display().to_string()]));

    let bin_mount = format!("{}:/usr/local/bin/tool:ro", fs::canonicalize(&agy_bin).unwrap().display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &bin_mount]));

    let auth_mount = format!(
        "{}:{}",
        fs::canonicalize(&auth_dir).unwrap().display(),
        auth_dir.display()
    );
    assert!(inv.args.windows(2).any(|w| w == ["-v", &auth_mount]));

    let create_mount = format!("{}:{}", create_dir.display(), create_dir.display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &create_mount]));

    assert!(inv.args.windows(2).any(|w| w == ["-e", "TERM=xterm-256color"]));
    assert!(inv.args.windows(2).any(|w| w == ["-e", "FROM_TERM=xterm-256color"]));
    assert!(inv.args.windows(2).any(|w| w == ["-e", "CUSTOM_FLAG=1"]));
    assert!(!inv.args.iter().any(|a| a.starts_with("UNSET_VAR=") || a.starts_with("OMITTED=")));

    let tail: Vec<&str> = inv.args[inv.args.len() - 5..].iter().map(String::as_str).collect();
    assert_eq!(
        tail,
        ["ubuntu:24.04", "/usr/local/bin/tool", "--sandbox", "-p", "hello world"]
    );
    assert!(inv.format_shell_command().contains("'hello world'"));
}

#[test]
fn non_tty_docker_omits_t_flag_and_supports_bwrap_override() {
    let tmp = TempDir::new("bwrap");
    let (ctx, _home, agy_bin) = make_ctx(tmp.path(), false);

    let yaml = r#"
backend: docker
bwrap:
  share_net: false
commands:
  agy:
    bin: ~/.local/bin/agy
    workdir_access: read_only
"#;
    let cfg: Config = serde_yaml::from_str(yaml).unwrap();

    let docker_inv =
        build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(!docker_inv.args.contains(&"-t".to_string()));
    assert!(docker_inv.args.contains(&"ubuntu:26.04".to_string()));
    let ro_cwd = format!("{}:{}:ro", ctx.cwd.display(), ctx.cwd.display());
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &ro_cwd]));

    let bwrap_inv = build_invocation(
        &cfg,
        "agy",
        &["--help".to_string()],
        &InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            docker_image: None,
        },
        &ctx,
    )
    .unwrap();
    assert_eq!(bwrap_inv.program, "bwrap");
    assert!(bwrap_inv.args.contains(&"--unshare-net".to_string()));
    assert!(bwrap_inv
        .args
        .windows(2)
        .any(|w| w == ["--tmpfs", &ctx.home.display().to_string()]));
    assert!(bwrap_inv
        .args
        .windows(3)
        .any(|w| w == ["--ro-bind", &ctx.cwd.display().to_string(), &ctx.cwd.display().to_string()]));
    assert!(bwrap_inv.args.windows(3).any(|w| {
        w == [
            "--ro-bind",
            &fs::canonicalize(&agy_bin).unwrap().display().to_string(),
            "/run/isolate-bin/agy",
        ]
    }));
    assert_eq!(
        bwrap_inv.args[bwrap_inv.args.len() - 3..],
        ["--", "/run/isolate-bin/agy", "--help"]
    );
}

#[test]
fn errors_on_unknown_command_or_missing_required_mount() {
    let tmp = TempDir::new("errors");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);

    let yaml = r#"
commands:
  agy:
    bin: ~/.local/bin/agy
    mounts:
      - source: ~/.must-exist
"#;
    let cfg: Config = serde_yaml::from_str(yaml).unwrap();

    let unknown =
        build_invocation(&cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap_err();
    assert!(unknown.to_string().contains("available: agy"));

    let missing_mount =
        build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap_err();
    assert!(missing_mount.to_string().contains("does not exist"));
}

#[test]
fn builds_bash_invocation_with_same_isolation_as_agy() {
    let tmp = TempDir::new("bash");
    let (ctx, home, _agy_bin) = make_ctx(tmp.path(), true);
    let auth_dir = home.join(".gemini/antigravity-cli");
    let cfg_dir = home.join(".config/antigravity");
    fs::create_dir_all(&auth_dir).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();

    let yaml = r#"
backend: docker
docker:
  image: ubuntu:24.04
commands:
  bash:
    bin: /bin/bash
    workdir_access: read_write
    mounts:
      - source: ~/.gemini/antigravity-cli
      - source: ~/.config/antigravity
    passthrough_env:
      - TERM
"#;
    let cfg: Config = serde_yaml::from_str(yaml).unwrap();
    let inv = build_invocation(&cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();

    assert_eq!(inv.program, "docker");
    assert!(inv.args.contains(&"-t".to_string()));
    assert!(inv.args.windows(2).any(|w| w == ["--user", "1000:1000"]));
    let cwd_mount = format!("{}:{}", ctx.cwd.display(), ctx.cwd.display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &cwd_mount]));
    assert!(inv.args.ends_with(&[
        "ubuntu:24.04".to_string(),
        "/usr/local/bin/bash".to_string()
    ]));
}

#[test]
fn agy_gets_writable_tmpfs_home_and_copies_gemini_config_without_direct_home_access() {
    let tmp = TempDir::new("agy-home");
    let (ctx, home, _agy_bin) = make_ctx(tmp.path(), false);

    // Host has a ~/.gemini/config directory and legacy RW mount entries in config.
    let gemini_config = home.join(".gemini/config");
    fs::create_dir_all(&gemini_config).unwrap();
    fs::write(gemini_config.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();

    let legacy_auth = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&legacy_auth).unwrap();

    // Even a legacy config that doesn't list ~/.gemini/config and mounts ~/.gemini/antigravity-cli RW
    // must keep host $HOME untouched and copy both into the container's writable tmpfs $HOME.
    let cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
commands:
  agy:
    bin: ~/.local/bin/agy
    mounts:
      - source: ~/.gemini/antigravity-cli
        readonly: false
      - source: ~/.config/antigravity
        readonly: false
        create_if_missing: true
"#,
    )
    .unwrap();

    let docker_inv =
        build_invocation(&cfg, "agy", &["--help".to_string()], &InvocationOverrides::default(), &ctx)
            .unwrap();

    // Must not queue creating host $HOME directories.
    assert!(docker_inv.create_dirs.is_empty());

    // Must mount an ephemeral writable tmpfs at $HOME owned by uid:gid.
    let expected_tmpfs = format!("{}:rw,uid=1000,gid=1000,mode=0700", home.display());
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["--tmpfs", &expected_tmpfs]));

    // Must mount host configs read-only to staging paths, never directly RW to $HOME targets.
    let auth_ro_seed = format!(
        "{}:/run/isolate-seed/0:ro",
        fs::canonicalize(&legacy_auth).unwrap().display()
    );
    let config_ro_seed = format!(
        "{}:/run/isolate-seed/1:ro",
        fs::canonicalize(&gemini_config).unwrap().display()
    );
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-v", &auth_ro_seed]));
    assert!(docker_inv
        .args
        .windows(2)
        .any(|w| w == ["-v", &config_ro_seed]));

    let direct_auth_rw = format!(
        "{}:{}",
        fs::canonicalize(&legacy_auth).unwrap().display(),
        legacy_auth.display()
    );
    let direct_cfg_rw = format!(
        "{}:{}",
        fs::canonicalize(&gemini_config).unwrap().display(),
        gemini_config.display()
    );
    assert!(!docker_inv.args.contains(&direct_auth_rw));
    assert!(!docker_inv.args.contains(&direct_cfg_rw));

    // Must copy staged configs at startup and exec /usr/local/bin/agy with args verbatim.
    let sh_idx = docker_inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected startup /bin/sh wrapper");
    assert_eq!(docker_inv.args[sh_idx + 1], "-c");
    let script = &docker_inv.args[sh_idx + 2];
    assert!(script.contains("/run/isolate-seed/0/."));
    assert!(script.contains(&legacy_auth.display().to_string()));
    assert!(script.contains("/run/isolate-seed/1/."));
    assert!(script.contains(&gemini_config.display().to_string()));
    assert!(script.contains("exec \"$@\""));
    assert_eq!(
        &docker_inv.args[sh_idx + 3..],
        ["isolate-init", "/usr/local/bin/agy", "--help"]
    );

    // Same copy-at-startup behavior on bwrap backend.
    let bwrap_inv = build_invocation(
        &cfg,
        "agy",
        &["-p".to_string(), "hi".to_string()],
        &InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            docker_image: None,
        },
        &ctx,
    )
    .unwrap();
    assert!(bwrap_inv
        .args
        .windows(2)
        .any(|w| w == ["--tmpfs", &home.display().to_string()]));
    assert!(bwrap_inv
        .args
        .windows(2)
        .any(|w| w == ["--tmpfs", "/run/isolate-seed"]));
    assert!(bwrap_inv.args.windows(3).any(|w| {
        w == [
            "--ro-bind",
            &fs::canonicalize(&gemini_config).unwrap().display().to_string(),
            "/run/isolate-seed/1",
        ]
    }));
    let bwrap_sh_idx = bwrap_inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected startup /bin/sh wrapper for bwrap");
    assert_eq!(
        &bwrap_inv.args[bwrap_sh_idx + 3..],
        ["isolate-init", "/run/isolate-bin/agy", "-p", "hi"]
    );
}

#[test]
fn agy_copies_single_file_gemini_config_and_refuses_direct_home_workdir() {
    let tmp = TempDir::new("agy-file-cfg");
    let (ctx, home, _agy_bin) = make_ctx(tmp.path(), false);

    // ~/.gemini/config as a regular file instead of a directory.
    fs::create_dir_all(home.join(".gemini")).unwrap();
    let gemini_config_file = home.join(".gemini/config");
    fs::write(&gemini_config_file, "key=value\n").unwrap();

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let inv =
        build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap();

    let sh_idx = inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected startup /bin/sh wrapper");
    let script = &inv.args[sh_idx + 2];
    assert!(script.contains("cp -L /run/isolate-seed/0 "));
    assert!(script.contains(&gemini_config_file.display().to_string()));
    assert!(!script.contains("/run/isolate-seed/0/."));

    // Passing $HOME directly as <DIR> must be rejected for agy.
    let home_ctx = ctx.with_workdir(&home).unwrap();
    let err = build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &home_ctx)
        .unwrap_err();
    assert!(err.to_string().contains("cannot use HOME"));
}

#[test]
fn default_config_yaml_parses_with_expected_defaults() {
    assert_eq!(DockerConfig::default().image, "ubuntu:26.04");

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert_eq!(cfg.backend, BackendKind::Docker);
    assert_eq!(cfg.docker.image, "ubuntu:26.04");
    assert!(cfg.bwrap.share_net);
    assert!(cfg.commands.contains_key("agy"));
    assert!(cfg.commands.contains_key("bash"));
}

#[test]
fn ubuntu_version_formatting_and_docker_image_override() {
    assert_eq!(ubuntu_image("26.04").unwrap(), "ubuntu:26.04");
    assert_eq!(ubuntu_image("24.04").unwrap(), "ubuntu:24.04");
    assert_eq!(ubuntu_image("ubuntu:22.04").unwrap(), "ubuntu:22.04");
    assert!(ubuntu_image("").is_err());
    assert!(ubuntu_image("   ").is_err());
    assert!(ubuntu_image("ubuntu:").is_err());

    let tmp = TempDir::new("ubuntu-override");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  image: ubuntu:22.04
commands:
  agy:
    bin: ~/.local/bin/agy
    docker:
      image: ubuntu:24.04
"#,
    )
    .unwrap();

    let inv = build_invocation(
        &cfg,
        "agy",
        &[],
        &InvocationOverrides {
            backend: None,
            docker_image: Some(ubuntu_image("26.04").unwrap()),
        },
        &ctx,
    )
    .unwrap();
    assert!(inv
        .args
        .ends_with(&["ubuntu:26.04".to_string(), "/usr/local/bin/agy".to_string()]));
}

#[test]
fn ensure_default_config_writes_once_and_preserves_existing() {
    let tmp = TempDir::new("default-cfg");
    let cfg_path = default_config_path(tmp.path());
    assert!(!cfg_path.exists());

    let created = ensure_default_config(&cfg_path).unwrap();
    assert!(created);
    assert!(cfg_path.exists());
    let loaded = load_config(&cfg_path).unwrap();
    assert!(loaded.commands.contains_key("agy"));
    assert!(loaded.commands.contains_key("bash"));

    let custom_yaml = "backend: bwrap\ncommands: {}\n";
    fs::write(&cfg_path, custom_yaml).unwrap();
    let created_again = ensure_default_config(&cfg_path).unwrap();
    assert!(!created_again);
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), custom_yaml);
}

#[test]
fn resolve_workdir_and_with_workdir_validate_directory() {
    let tmp = TempDir::new("workdir");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    let target_dir = tmp.path().join("other-project");
    fs::create_dir_all(&target_dir).unwrap();
    let regular_file = tmp.path().join("not-a-dir.txt");
    fs::write(&regular_file, "hello").unwrap();

    let resolved = resolve_workdir(&target_dir).unwrap();
    assert_eq!(resolved, fs::canonicalize(&target_dir).unwrap());

    assert!(resolve_workdir(&tmp.path().join("missing")).is_err());
    let file_err = resolve_workdir(&regular_file).unwrap_err();
    assert!(file_err.to_string().contains("not a directory"));

    let updated_ctx = ctx.with_workdir(&target_dir).unwrap();
    assert_eq!(updated_ctx.cwd, resolved);

    let cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
commands:
  agy:
    bin: ~/.local/bin/agy
"#,
    )
    .unwrap();
    let inv = build_invocation(
        &cfg,
        "agy",
        &[],
        &InvocationOverrides::default(),
        &updated_ctx,
    )
    .unwrap();
    let dir_mount = format!("{}:{}", resolved.display(), resolved.display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &dir_mount]));
    assert!(inv
        .args
        .windows(2)
        .any(|w| w == ["-w", &resolved.display().to_string()]));

    let bwrap_inv = build_invocation(
        &cfg,
        "agy",
        &[],
        &InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            docker_image: None,
        },
        &updated_ctx,
    )
    .unwrap();
    let resolved_str = resolved.display().to_string();
    assert!(bwrap_inv
        .args
        .windows(3)
        .any(|w| w == ["--bind", &resolved_str, &resolved_str]));
    assert!(bwrap_inv
        .args
        .windows(2)
        .any(|w| w == ["--chdir", &resolved_str]));
}

#[test]
fn cli_creates_default_config_on_first_start_and_uses_dir_arg() {
    let tmp = TempDir::new("cli-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // First run: `ai isolate --list` should initialize ~/.config/ai/isolate.yaml and list default commands.
    let list_out = Command::new(bin)
        .env("HOME", &home)
        .args(["isolate", "--list"])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let cfg_path = default_config_path(&home);
    assert!(cfg_path.exists());
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(stdout.contains("agy\t(docker)"));
    assert!(stdout.contains("bash\t(docker)"));

    // Second run: existing config is preserved, and `ai isolate <dir> <cmd>` mounts <dir> and passes args verbatim.
    let sentinel_marker = "# keep-user-edits\n";
    let existing = fs::read_to_string(&cfg_path).unwrap();
    fs::write(&cfg_path, format!("{sentinel_marker}{existing}")).unwrap();

    let dry_run = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--dry-run",
            target_dir.to_str().unwrap(),
            "bash",
            "-c",
            "echo hi",
        ])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    assert!(fs::read_to_string(&cfg_path)
        .unwrap()
        .starts_with(sentinel_marker));

    let dry_stdout = String::from_utf8_lossy(&dry_run.stdout);
    let canonical_target = fs::canonicalize(&target_dir).unwrap();
    let expected_mount = format!(
        "{}:{}",
        canonical_target.display(),
        canonical_target.display()
    );
    assert!(dry_stdout.contains(&expected_mount));
    assert!(dry_stdout.contains(&format!("-w {}", canonical_target.display())));
    assert!(dry_stdout.contains("ubuntu:26.04 /usr/local/bin/bash -c 'echo hi'"));

    // `--ubuntu` overrides the Docker image tag.
    let ubuntu_dry_run = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--ubuntu",
            "24.04",
            "--dry-run",
            target_dir.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(
        ubuntu_dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ubuntu_dry_run.stderr)
    );
    assert!(String::from_utf8_lossy(&ubuntu_dry_run.stdout)
        .contains("ubuntu:24.04 /usr/local/bin/bash"));

    // `ai isolate <dir> agy` gets a writable tmpfs $HOME and copies ~/.gemini/config at startup.
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();
    let host_gemini_cfg = home.join(".gemini/config");
    fs::create_dir_all(&host_gemini_cfg).unwrap();
    fs::write(host_gemini_cfg.join("prefs.yaml"), "foo: bar\n").unwrap();

    let agy_dry_run = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--dry-run",
            target_dir.to_str().unwrap(),
            "agy",
            "--help",
        ])
        .output()
        .unwrap();
    assert!(
        agy_dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&agy_dry_run.stderr)
    );
    let agy_stdout = String::from_utf8_lossy(&agy_dry_run.stdout);
    assert!(agy_stdout.contains(&format!("--tmpfs '{}:rw,", home.display())));
    assert!(agy_stdout.contains(&format!(
        "-v {}:/run/isolate-seed/0:ro",
        fs::canonicalize(&host_gemini_cfg).unwrap().display()
    )));
    assert!(agy_stdout.contains("/bin/sh -c "));
    assert!(agy_stdout.contains("isolate-init /usr/local/bin/agy --help"));

    // Missing or invalid directory fails cleanly.
    let bad_dir = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--dry-run",
            tmp.path().join("does-not-exist").to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(!bad_dir.status.success());

    let regular_file = tmp.path().join("not-a-dir");
    fs::write(&regular_file, "x").unwrap();
    let file_dir = Command::new(bin)
        .env("HOME", &home)
        .args(["isolate", "--dry-run", regular_file.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(!file_dir.status.success());
    assert!(String::from_utf8_lossy(&file_dir.stderr).contains("not a directory"));

    // Relative <DIR> resolves from process cwd, and bwrap backend binds and chdirs to it.
    let bwrap_dry_run = Command::new(bin)
        .env("HOME", &home)
        .current_dir(&target_dir)
        .args([
            "isolate",
            "--backend",
            "bwrap",
            "--dry-run",
            ".",
            "bash",
            "-c",
            "pwd",
        ])
        .output()
        .unwrap();
    assert!(
        bwrap_dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bwrap_dry_run.stderr)
    );
    let bwrap_stdout = String::from_utf8_lossy(&bwrap_dry_run.stdout);
    assert!(bwrap_stdout.contains(&format!(
        "--bind {} {}",
        canonical_target.display(),
        canonical_target.display()
    )));
    assert!(bwrap_stdout.contains(&format!("--chdir {}", canonical_target.display())));
    assert!(bwrap_stdout.contains("-- /run/isolate-bin/bash -c pwd"));

    // Explicit --config path does not auto-create a missing config file.
    let missing_cfg = tmp.path().join("custom-missing.yaml");
    let custom_cfg_out = Command::new(bin)
        .env("HOME", &home)
        .args(["isolate", "-c", missing_cfg.to_str().unwrap(), "--list"])
        .output()
        .unwrap();
    assert!(!custom_cfg_out.status.success());
    assert!(!missing_cfg.exists());

    // Missing subcommand, DIR, or COMMAND fails cleanly.
    let no_subcmd = Command::new(bin).env("HOME", &home).output().unwrap();
    assert!(!no_subcmd.status.success());
    let no_args = Command::new(bin)
        .env("HOME", &home)
        .arg("isolate")
        .output()
        .unwrap();
    assert!(!no_args.status.success());
    assert!(String::from_utf8_lossy(&no_args.stdout).contains("Usage: ai isolate"));
    let no_cmd = Command::new(bin)
        .env("HOME", &home)
        .args(["isolate", target_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!no_cmd.status.success());
}
