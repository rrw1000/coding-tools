use ai::isolate::build_cache::{
    validate_cache_key, BuildCacheServer, AI_BUILD_CACHE_HELPER_PATH, AI_BUILD_CACHE_HELPER_SCRIPT,
    AI_BUILD_CACHE_TOKEN_ARG, AI_BUILD_CACHE_URL_ARG,
};
use ai::isolate::config::{
    apply_project_config_in_dir, default_cache_dir, default_config_path, ensure_default_config,
    expand_env_template, expand_tilde, format_config_guidance, format_mount_instructions,
    format_port_forward_stanza, load_config, merge_project_config_from_str, resolve_host_binary,
    ubuntu_image, BackendKind, Config, ConfigTarget, DockerConfig, DEFAULT_AGY_STANZA_YAML,
    DEFAULT_CONFIG_YAML, DEFAULT_DOCKER_SHM_SIZE, DEFAULT_FORWARD_HOST_PORTS,
    DEFAULT_ISOLATE_IMAGE, DEFAULT_PI_STANZA_YAML, DEFAULT_SHELL_STANZA_YAML,
    PROJECT_CONFIG_FILENAME,
};
use ai::isolate::image::{
    generate_dockerfile, plan_image_build, ANDROID_AVD_TEMPLATE_DIR, ANDROID_DEFAULT_API_LEVEL,
    ANDROID_DEFAULT_AVD_NAME, ANDROID_HOME_PATH, ISOLATE_ANDROID_EMU_CLI_PATH,
    ISOLATE_ANDROID_EMU_CLI_SCRIPT, ISOLATE_ANDROID_LABEL, ISOLATE_BROWSER_LABEL,
    ISOLATE_CHROME_WRAPPER_PATH, ISOLATE_CHROME_WRAPPER_SCRIPT, ISOLATE_NET_INIT_LABEL,
    ISOLATE_NET_INIT_PATH, ISOLATE_NET_INIT_SCRIPT, ISOLATE_RUST_ARM64_LABEL,
    ISOLATE_WEBCHECK_CLI_PATH, ISOLATE_WEBCHECK_CLI_SCRIPT, PLAYWRIGHT_BROWSERS_PATH,
    RUST_ARM64_GNU_TARGET, RUST_ARM64_LINKER, RUST_ARM64_MUSL_TARGET,
};
use ai::isolate::port_forward::{
    plan_host_port_forwarding_dry_run, prepare_host_port_forwarding, HostPortTunnelSpec,
    HOST_PORT_SOCKET_CONTAINER_DIR, HOST_PORT_TUNNEL_SCRIPT_CONTAINER_PATH,
};
use ai::isolate::runner::{
    build_invocation, is_statically_blocked_ipv4, is_statically_blocked_ipv6, resolve_docker_image,
    resolve_docker_target, resolve_forward_host_ports, resolve_workdir, HostContext,
    InvocationOverrides,
};
use ai::mcp::McpTunnelSpec;
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::PermissionsExt;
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
        host_non_private_ips: Vec::new(),
        kvm_gid: None,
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
    assert!(!inv.args.contains(&"--user".to_string()));
    assert!(inv.args.contains(&"--cap-drop=ALL".to_string()));
    assert!(inv.args.contains(&"--cap-add=NET_ADMIN".to_string()));
    assert!(inv.args.contains(&"--cap-add=SETUID".to_string()));
    assert!(inv.args.contains(&"--cap-add=SETGID".to_string()));
    assert!(inv.args.contains(&"--cap-add=SETPCAP".to_string()));
    assert!(inv
        .args
        .contains(&"--security-opt=no-new-privileges:true".to_string()));
    assert!(inv.args.windows(2).any(|w| w == ["--dns", "1.1.1.1"]));
    assert!(inv.args.windows(2).any(|w| w == ["--dns", "8.8.8.8"]));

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

    let tail: Vec<&str> = inv.args[inv.args.len() - 9..].iter().map(String::as_str).collect();
    assert_eq!(
        tail,
        [
            "ubuntu:24.04",
            ISOLATE_NET_INIT_PATH,
            "1000",
            "1000",
            "--",
            "/usr/local/bin/tool",
            "--sandbox",
            "-p",
            "hello world"
        ]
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
    assert!(docker_inv.args.contains(&DEFAULT_ISOLATE_IMAGE.to_string()));
    let ro_cwd = format!("{}:{}:ro", ctx.cwd.display(), ctx.cwd.display());
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &ro_cwd]));

    let bwrap_inv = build_invocation(
        &cfg,
        "agy",
        &["--help".to_string()],
        &InvocationOverrides {
            backend: Some(BackendKind::Bwrap),
            ..InvocationOverrides::default()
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
    assert!(inv.args.contains(&"--cap-add=NET_ADMIN".to_string()));
    let cwd_mount = format!("{}:{}", ctx.cwd.display(), ctx.cwd.display());
    assert!(inv.args.windows(2).any(|w| w == ["-v", &cwd_mount]));
    assert!(inv.args.ends_with(&[
        "ubuntu:24.04".to_string(),
        ISOLATE_NET_INIT_PATH.to_string(),
        "1000".to_string(),
        "1000".to_string(),
        "--".to_string(),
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
            ..InvocationOverrides::default()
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
    assert_eq!(DockerConfig::default().image, "isolate");
    assert!(DockerConfig::default().block_local_network);
    assert_eq!(DockerConfig::default().dns, vec!["1.1.1.1", "8.8.8.8"]);

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert_eq!(cfg.backend, BackendKind::Docker);
    assert_eq!(cfg.docker.image, "isolate");
    assert!(cfg.docker.block_local_network);
    assert_eq!(cfg.docker.dns, vec!["1.1.1.1", "8.8.8.8"]);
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
            docker_image: Some(ubuntu_image("26.04").unwrap()),
            ..InvocationOverrides::default()
        },
        &ctx,
    )
    .unwrap();
    assert!(inv.args.ends_with(&[
        "ubuntu:26.04".to_string(),
        ISOLATE_NET_INIT_PATH.to_string(),
        "1000".to_string(),
        "1000".to_string(),
        "--".to_string(),
        "/usr/local/bin/agy".to_string()
    ]));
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
            ..InvocationOverrides::default()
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
    assert!(dry_stdout.contains("--dns 1.1.1.1 --dns 8.8.8.8"));
    assert!(dry_stdout.contains(&format!("isolate {ISOLATE_NET_INIT_PATH} ")));
    assert!(dry_stdout.contains(&format!(":{HOST_PORT_SOCKET_CONTAINER_DIR}")));
    assert!(dry_stdout.contains("9931:/run/isolate-ports/9931.sock"));
    assert!(dry_stdout.contains("isolate-init /bin/bash -c 'echo hi'"));
    assert!(!dry_stdout.contains(":/bin/bash:ro"));

    // `--ubuntu` is no longer accepted on `isolate` (it belongs to `build` / `rebuild`).
    let ubuntu_on_isolate = Command::new(bin)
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
    assert!(!ubuntu_on_isolate.status.success());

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

fn install_fake_docker(dir: &Path, script: &str) -> String {
    let fake_bin = dir.join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let docker_path = fake_bin.join("docker");
    fs::write(&docker_path, script).unwrap();
    let mut perms = fs::metadata(&docker_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&docker_path, perms).unwrap();
    let existing_path = std::env::var("PATH").unwrap_or_default();
    format!("{}:{}", fake_bin.display(), existing_path)
}

#[test]
fn dockerfile_and_build_plans_include_ubuntu_node_bun_and_rust() {
    let df = generate_dockerfile("ubuntu:24.04");
    assert!(df.starts_with("FROM ubuntu:24.04\n"));
    assert!(df.contains("nodejs.org/dist/latest"));
    assert!(df.contains("bun.sh/install"));
    assert!(df.contains("sh.rustup.rs"));
    assert!(df.contains("RUSTUP_HOME=/usr/local/rustup"));
    assert!(df.contains("CARGO_HOME=/usr/local/cargo"));
    assert!(df.contains("BUN_INSTALL=/usr/local/bun"));
    assert!(df.contains(&format!("{ISOLATE_RUST_ARM64_LABEL}=\"1\"")));
    assert!(df.contains(&format!(
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER={RUST_ARM64_LINKER}"
    )));
    assert!(df.contains(&format!(
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER={RUST_ARM64_LINKER}"
    )));
    assert!(df.contains(&format!("CC_aarch64_unknown_linux_gnu={RUST_ARM64_LINKER}")));
    assert!(df.contains("CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++"));
    assert!(df.contains("AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar"));
    assert!(df.contains("PKG_CONFIG_ALLOW_CROSS=1"));
    assert!(df.contains("gcc-aarch64-linux-gnu"));
    assert!(df.contains("g++-aarch64-linux-gnu"));
    assert!(df.contains("libc6-dev-arm64-cross"));
    assert!(df.contains(&format!(
        "rustup target add {RUST_ARM64_GNU_TARGET} {RUST_ARM64_MUSL_TARGET}"
    )));
    assert!(df.contains("/usr/local/cargo/config.toml"));
    assert!(df.contains(&format!(
        "rustc --target {RUST_ARM64_GNU_TARGET} -C linker={RUST_ARM64_LINKER}"
    )));
    assert!(df.contains(&format!(
        "rustc --target {RUST_ARM64_MUSL_TARGET} -C linker={RUST_ARM64_LINKER}"
    )));

    let build_plan = plan_image_build(None, false).unwrap();
    assert_eq!(build_plan.image_tag, "isolate");
    assert_eq!(build_plan.base_image, "ubuntu:26.04");
    assert!(!build_plan.force_rebuild);
    assert_eq!(build_plan.program, "docker");
    assert_eq!(build_plan.args, vec!["build", "-t", "isolate", "-"]);
    assert!(build_plan.dockerfile.starts_with("FROM ubuntu:26.04\n"));

    let rebuild_plan = plan_image_build(Some("24.04"), true).unwrap();
    assert_eq!(rebuild_plan.image_tag, "isolate");
    assert_eq!(rebuild_plan.base_image, "ubuntu:24.04");
    assert!(rebuild_plan.force_rebuild);
    assert_eq!(
        rebuild_plan.args,
        vec!["build", "--no-cache", "--pull", "-t", "isolate", "-"]
    );
    assert!(rebuild_plan.dockerfile.starts_with("FROM ubuntu:24.04\n"));

    assert!(plan_image_build(Some("  "), false).is_err());

    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert_eq!(
        resolve_docker_image(&cfg, "bash", &InvocationOverrides::default()).unwrap(),
        Some("isolate".to_string())
    );
    assert_eq!(
        resolve_docker_image(
            &cfg,
            "bash",
            &InvocationOverrides {
                backend: Some(BackendKind::Bwrap),
                ..InvocationOverrides::default()
            }
        )
        .unwrap(),
        None
    );
}

#[test]
fn cli_build_rebuild_and_missing_image_error_e2e() {
    let tmp = TempDir::new("build-e2e");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let state_file = tmp.path().join("image-exists");
    let docker_log = tmp.path().join("docker.log");
    let dockerfile_dump = tmp.path().join("Dockerfile.captured");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    let fake_docker_script = format!(
        r#"#!/bin/sh
set -e
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    if [ -f {state} ] && [ "$3" = "isolate" ]; then
        exit 0
    fi
    echo "Error response from daemon: No such image: $3" >&2
    exit 1
fi
if [ "$1" = "build" ]; then
    cat > {df}
    touch {state}
    exit 0
fi
if [ "$1" = "run" ]; then
    echo "FAKE_DOCKER_RUN:$*"
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
        state = state_file.display(),
        df = dockerfile_dump.display(),
    );
    let path_env = install_fake_docker(tmp.path(), &fake_docker_script);
    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. `ai build --dry-run --ubuntu 24.04` prints docker build command and Dockerfile without calling docker.
    let dry_build = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["build", "--ubuntu", "24.04", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        dry_build.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_build.stderr)
    );
    let dry_build_out = String::from_utf8_lossy(&dry_build.stdout);
    assert!(dry_build_out.contains("docker build -t isolate -"));
    assert!(dry_build_out.contains("FROM ubuntu:24.04"));
    assert!(!docker_log.exists());

    // 2. `ai rebuild --dry-run` prints `--no-cache --pull`.
    let dry_rebuild = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["rebuild", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry_rebuild.status.success());
    let dry_rebuild_out = String::from_utf8_lossy(&dry_rebuild.stdout);
    assert!(dry_rebuild_out.contains("docker build --no-cache --pull -t isolate -"));
    assert!(dry_rebuild_out.contains("FROM ubuntu:26.04"));

    // 3. Running `ai isolate` before `ai build` returns an error advising `ai build` and never runs `docker run`.
    let missing_iso = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", target_dir.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(!missing_iso.status.success());
    let missing_err = String::from_utf8_lossy(&missing_iso.stderr);
    assert!(
        missing_err.contains("isolate") && missing_err.contains("ai build"),
        "unexpected stderr: {missing_err}"
    );
    let log_so_far = fs::read_to_string(&docker_log).unwrap();
    assert!(log_so_far.contains("image inspect isolate"));
    assert!(!log_so_far.contains("run "));

    // 4. `ai build --ubuntu 24.04` builds the `isolate` image from `ubuntu:24.04`.
    let build_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["build", "--ubuntu", "24.04"])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(state_file.exists());
    let captured_df = fs::read_to_string(&dockerfile_dump).unwrap();
    assert!(captured_df.starts_with("FROM ubuntu:24.04\n"));
    assert!(captured_df.contains("bun.sh/install"));
    assert!(captured_df.contains("sh.rustup.rs"));
    assert!(captured_df.contains("nodejs.org/dist/latest"));

    // 5. Running `ai build` again when `isolate` already exists skips building and mentions `ai rebuild`.
    let log_before_second_build = fs::read_to_string(&docker_log).unwrap();
    let second_build = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["build"])
        .output()
        .unwrap();
    assert!(second_build.status.success());
    let second_build_stdout = String::from_utf8_lossy(&second_build.stdout);
    assert!(
        second_build_stdout.contains("already exists") && second_build_stdout.contains("ai rebuild"),
        "unexpected stdout: {second_build_stdout}"
    );
    let log_after_second_build = fs::read_to_string(&docker_log).unwrap();
    let added = &log_after_second_build[log_before_second_build.len()..];
    assert!(added.contains("image inspect isolate"));
    assert!(!added.contains("build -t isolate"));

    // 6. Running `ai isolate` now succeeds and runs `docker run ... isolate ...`.
    let iso_ok = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", target_dir.to_str().unwrap(), "bash", "-c", "echo ok"])
        .output()
        .unwrap();
    assert!(
        iso_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&iso_ok.stderr)
    );
    let iso_stdout = String::from_utf8_lossy(&iso_ok.stdout);
    assert!(iso_stdout.contains("FAKE_DOCKER_RUN:"));
    assert!(iso_stdout.contains(&format!(" isolate {ISOLATE_NET_INIT_PATH} ")));
    assert!(iso_stdout.contains(&format!(":{HOST_PORT_SOCKET_CONTAINER_DIR}")));
    assert!(iso_stdout.contains("isolate-init /bin/bash -c echo ok"));

    // 7. `ai rebuild --ubuntu 26.04` forcibly rebuilds with `--no-cache --pull` and host cache args even though image exists.
    let rebuild_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["rebuild", "--ubuntu", "26.04"])
        .output()
        .unwrap();
    assert!(
        rebuild_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rebuild_out.stderr)
    );
    let final_log = fs::read_to_string(&docker_log).unwrap();
    assert!(
        final_log.contains("build --no-cache --pull --network=host --build-arg AI_BUILD_CACHE_URL=http://127.0.0.1:")
            && final_log.contains("--build-arg AI_BUILD_CACHE_TOKEN=")
            && final_log.contains("-t isolate -"),
        "unexpected docker log: {final_log}"
    );
    let rebuilt_df = fs::read_to_string(&dockerfile_dump).unwrap();
    assert!(rebuilt_df.starts_with("FROM ubuntu:26.04\n"));
}

#[test]
fn cli_surfaces_docker_daemon_errors_without_false_missing_image_hint() {
    let tmp = TempDir::new("daemon-err");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    let fake_docker_script = r#"#!/bin/sh
echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?" >&2
exit 1
"#;
    let path_env = install_fake_docker(tmp.path(), fake_docker_script);
    let bin = env!("CARGO_BIN_EXE_ai");

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", target_dir.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Cannot connect to the Docker daemon"));
    assert!(!stderr.contains("Run 'ai build'"));
}

#[test]
fn static_ip_classification_and_docker_network_isolation_options() {
    // Private, loopback, link-local, CGNAT, and multicast IPv4 are blocked statically.
    for blocked in [
        "0.0.0.1",
        "10.0.0.1",
        "100.64.0.1",
        "100.127.255.254",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "172.17.0.1",
        "172.31.255.254",
        "192.168.1.1",
        "224.0.0.251",
        "255.255.255.255",
    ] {
        assert!(
            is_statically_blocked_ipv4(blocked.parse::<Ipv4Addr>().unwrap()),
            "expected {blocked} to be statically blocked"
        );
    }
    // Public internet IPv4 addresses are NOT statically blocked.
    for public in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "142.250.190.78"] {
        assert!(
            !is_statically_blocked_ipv4(public.parse::<Ipv4Addr>().unwrap()),
            "expected {public} to be allowed"
        );
    }

    // Local/private IPv6 ranges are blocked statically; public GUA is allowed.
    for blocked in [
        "::",
        "::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "fe80::1",
        "ff02::1",
        "::ffff:192.168.1.1",
        "::ffff:172.17.0.1",
    ] {
        assert!(
            is_statically_blocked_ipv6(blocked.parse::<Ipv6Addr>().unwrap()),
            "expected {blocked} to be statically blocked"
        );
    }
    for public in ["2606:4700:4700::1111", "2001:4860:4860::8888", "::ffff:1.1.1.1"] {
        assert!(
            !is_statically_blocked_ipv6(public.parse::<Ipv6Addr>().unwrap()),
            "expected {public} to be allowed"
        );
    }

    let tmp = TempDir::new("net-opts");
    let (mut ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    ctx.host_non_private_ips = vec![
        IpAddr::V4("198.51.101.42".parse().unwrap()),
        IpAddr::V6("2606:4700:10::5".parse().unwrap()),
    ];

    // 1. Default config passes host non-private IPs to isolate-net-init via --block-ip.
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let inv = build_invocation(&cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(inv
        .args
        .windows(2)
        .any(|w| w == ["--block-ip", "198.51.101.42"]));
    assert!(inv
        .args
        .windows(2)
        .any(|w| w == ["--block-ip", "2606:4700:10::5"]));

    // 2. Opting out via `block_local_network: false` restores direct `--user` execution.
    let disabled_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  block_local_network: false
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let disabled_inv =
        build_invocation(&disabled_cfg, "bash", &[], &InvocationOverrides::default(), &ctx)
            .unwrap();
    assert!(disabled_inv
        .args
        .windows(2)
        .any(|w| w == ["--user", "1000:1000"]));
    assert!(!disabled_inv.args.contains(&"--cap-add=NET_ADMIN".to_string()));
    assert!(!disabled_inv.args.contains(&ISOLATE_NET_INIT_PATH.to_string()));
    assert!(!disabled_inv.args.contains(&"--dns".to_string()));
    assert!(!resolve_docker_target(&disabled_cfg, "bash", &InvocationOverrides::default())
        .unwrap()
        .unwrap()
        .block_local_network);

    // 3. `network: none` skips isolate-net-init and DNS since there is no network interface.
    let none_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  network: none
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let none_inv =
        build_invocation(&none_cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(none_inv.args.windows(2).any(|w| w == ["--user", "1000:1000"]));
    assert!(none_inv.args.windows(2).any(|w| w == ["--network", "none"]));
    assert!(!none_inv.args.contains(&ISOLATE_NET_INIT_PATH.to_string()));

    // 4. `network: host` with `block_local_network: true` is explicitly rejected.
    let host_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  network: host
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let host_err =
        build_invocation(&host_cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap_err();
    assert!(host_err.to_string().contains("network 'host'"));
}

#[test]
fn isolate_net_init_script_is_valid_posix_sh_and_enforces_rules_or_fails_closed() {
    let tmp = TempDir::new("net-init-script");
    let df = generate_dockerfile("ubuntu:26.04");
    assert!(df.contains(&format!("LABEL {ISOLATE_NET_INIT_LABEL}=\"1\"")));
    assert!(df.contains(&format!("{}=\"1\"", ai::isolate::image::ISOLATE_COMMS_LABEL)));
    assert!(df.contains(ai::isolate::image::ISOLATE_COMMS_SERVER_PATH));
    assert!(df.contains(ai::isolate::image::ISOLATE_COMMS_CLI_PATH));
    assert!(df.contains("nftables"));
    assert!(df.contains("iptables"));
    assert!(df.contains("iproute2"));

    // 1. Verify the exact printf snippet inside the generated Dockerfile reproduces
    //    ISOLATE_NET_INIT_SCRIPT cleanly and passes `sh -n` syntax validation.
    let script_path = tmp.path().join("isolate-net-init");
    let snippet = extract_dockerfile_printf_block(&df, ISOLATE_NET_INIT_PATH)
        .replace(ISOLATE_NET_INIT_PATH, &script_path.display().to_string());
    let render_out = Command::new("/bin/sh")
        .args(["-c", &snippet])
        .output()
        .unwrap();
    assert!(
        render_out.status.success(),
        "failed to render net-init from Dockerfile: {}",
        String::from_utf8_lossy(&render_out.stderr)
    );
    let rendered = fs::read_to_string(&script_path).unwrap();
    assert_eq!(rendered, ISOLATE_NET_INIT_SCRIPT);

    let syntax = Command::new("/bin/sh")
        .args(["-n", script_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        syntax.status.success(),
        "sh -n failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    // Helper to build an isolated fake PATH containing only controlled tools.
    let make_fake_env = |name: &str, nft_body: &str, ipt_body: &str| {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        let nft_rules = dir.join("nft.rules");
        let ipt_log = dir.join("ipt.log");
        let setpriv_log = dir.join("setpriv.log");

        let write_exec = |fname: &str, content: &str| {
            let p = dir.join(fname);
            fs::write(&p, content).unwrap();
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
        };

        write_exec(
            "ip",
            r#"#!/bin/sh
if [ "$1" = "-4" ] && [ "$2" = "route" ] && [ "$3" = "show" ] && [ "$4" = "default" ]; then
    echo "default via 172.22.0.1 dev eth0"
elif [ "$1" = "-4" ] && [ "$2" = "route" ] && [ "$3" = "show" ] && [ "$4" = "scope" ]; then
    echo "172.22.0.0/16 dev eth0 proto kernel scope link src 172.22.0.2"
fi
"#,
        );
        write_exec("nft", &nft_body.replace("{NFT_RULES}", &nft_rules.display().to_string()));
        write_exec("iptables", &ipt_body.replace("{IPT_LOG}", &ipt_log.display().to_string()));
        write_exec("ip6tables", &ipt_body.replace("{IPT_LOG}", &ipt_log.display().to_string()));
        write_exec(
            "setpriv",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\nexit 0\n",
                setpriv_log.display()
            ),
        );
        // Symlink awk/cat/printf tools if needed from system PATH; keep fake dir first.
        let path = format!("{}:/usr/bin:/bin", dir.display());
        (path, nft_rules, ipt_log, setpriv_log)
    };

    // 2. Happy path: nft `reject` succeeds and setpriv drops all privileges before exec.
    let (path_ok, nft_rules, _, setpriv_log) = make_fake_env(
        "nft-ok",
        "#!/bin/sh\nif [ \"$1\" = \"-f\" ]; then cat > {NFT_RULES}; exit 0; fi\nexit 0\n",
        "#!/bin/sh\nexit 1\n",
    );
    let out_ok = Command::new(&script_path)
        .env("PATH", &path_ok)
        .args([
            "1000",
            "1000",
            "--block-ip",
            "198.51.101.42",
            "--block-ip",
            "2606:4700:10::5",
            "--",
            "/usr/local/bin/bash",
            "-c",
            "echo hi",
        ])
        .output()
        .unwrap();
    assert!(
        out_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let rules = fs::read_to_string(&nft_rules).unwrap();
    assert!(rules.contains("table inet isolate_net"));
    assert!(rules.contains("oifname \"lo\" accept"));
    assert!(rules.contains("ip daddr 10.0.0.0/8 reject"));
    assert!(rules.contains("ip daddr 172.16.0.0/12 reject"));
    assert!(rules.contains("ip daddr 192.168.0.0/16 reject"));
    assert!(rules.contains("ip daddr 100.64.0.0/10 reject"));
    assert!(rules.contains("ip daddr 169.254.0.0/16 reject"));
    assert!(rules.contains("ip daddr 172.22.0.1 reject"));
    assert!(rules.contains("ip daddr 172.22.0.0/16 reject"));
    assert!(rules.contains("ip daddr 198.51.101.42 reject"));
    assert!(rules.contains("ip6 daddr fc00::/7 reject"));
    assert!(rules.contains("ip6 daddr fe80::/10 reject"));
    assert!(rules.contains("ip6 daddr 2606:4700:10::5 reject"));

    let sp = fs::read_to_string(&setpriv_log).unwrap();
    assert!(sp.contains("--reuid=1000 --regid=1000 --clear-groups"));
    assert!(sp.contains("--inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs"));
    assert!(sp.contains("-- /usr/local/bin/bash -c echo hi"));

    // 3. Fallback: if nft fails, iptables/ip6tables rules are applied before setpriv.
    let (path_ipt, _, ipt_log, setpriv_ipt) = make_fake_env(
        "ipt-fallback",
        "#!/bin/sh\nexit 1\n",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {IPT_LOG}\nexit 0\n",
    );
    let out_ipt = Command::new(&script_path)
        .env("PATH", &path_ipt)
        .args(["1000", "1000", "--", "/bin/true"])
        .output()
        .unwrap();
    assert!(
        out_ipt.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ipt.stderr)
    );
    let ipt_logged = fs::read_to_string(&ipt_log).unwrap();
    assert!(ipt_logged.contains("-A OUTPUT -o lo -j ACCEPT"));
    assert!(ipt_logged.contains("-A OUTPUT -d 192.168.0.0/16 -j REJECT"));
    assert!(ipt_logged.contains("-A OUTPUT -d 172.22.0.1 -j REJECT"));
    assert!(setpriv_ipt.exists());

    // 4. Fail-closed: if BOTH nft and iptables fail, script exits non-zero and NEVER runs setpriv.
    let (path_fail, _, _, setpriv_fail) = make_fake_env(
        "fail-closed",
        "#!/bin/sh\nexit 1\n",
        "#!/bin/sh\nexit 1\n",
    );
    let out_fail = Command::new(&script_path)
        .env("PATH", &path_fail)
        .args(["1000", "1000", "--", "/bin/true"])
        .output()
        .unwrap();
    assert!(!out_fail.status.success());
    assert!(!setpriv_fail.exists());
}

#[test]
fn cli_detects_outdated_isolate_image_without_net_init_label() {
    let tmp = TempDir::new("outdated-image");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    // Simulate an older `isolate` image whose `docker image inspect` JSON lacks `ai.isolate.net_init`.
    let fake_docker_script = r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{"Id":"sha256:old","Config":{"Labels":null}}]'
    exit 0
fi
exit 1
"#;
    let path_env = install_fake_docker(tmp.path(), fake_docker_script);
    let bin = env!("CARGO_BIN_EXE_ai");

    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", target_dir.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("local-network isolation") && stderr.contains("ai rebuild"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_suggests_deleting_old_config_when_non_isolate_image_lacks_net_init() {
    let tmp = TempDir::new("old-config-net-init");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    let docker_log = tmp.path().join("docker.log");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    // Simulate an old ~/.config/ai/isolate.yaml written before `image: isolate` became the default.
    let cfg_path = default_config_path(&home);
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    let old_yaml = r#"backend: docker

docker:
  image: ubuntu:26.04
  cap_drop_all: true
  no_new_privileges: true
  read_only_rootfs: false

commands:
  bash:
    bin: /bin/bash
    workdir_access: read_write
"#;
    fs::write(&cfg_path, old_yaml).unwrap();

    // Simulate local Docker having `ubuntu:26.04` (which has no `ai.isolate.net_init` label).
    let fake_docker_script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo '[{{"Id":"sha256:ubuntu","Config":{{"Labels":{{"org.opencontainers.image.ref.name":"ubuntu"}}}}}}]'
    exit 0
fi
if [ "$1" = "run" ]; then
    echo "FAKE_DOCKER_RUN:$*"
    exit 0
fi
exit 1
"#,
        log = docker_log.display(),
    );
    let path_env = install_fake_docker(tmp.path(), &fake_docker_script);
    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Default old config fails on startup with a hint to delete the old config file and try again,
    //    never invoking `docker run` and never deleting the config file itself.
    let out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["isolate", target_dir.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(ISOLATE_NET_INIT_PATH),
        "expected stderr to mention {ISOLATE_NET_INIT_PATH}, got: {stderr}"
    );
    assert!(
        stderr.contains("old config file")
            && stderr.contains(&cfg_path.display().to_string())
            && stderr.contains("delete it and try again"),
        "unexpected stderr: {stderr}"
    );
    assert!(cfg_path.exists(), "ai must not delete the user's config file");
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), old_yaml);
    let log = fs::read_to_string(&docker_log).unwrap();
    assert!(log.contains("image inspect ubuntu:26.04"));
    assert!(!log.contains("run "));

    // 2. Explicit `--config` path is reported in the error and left untouched on disk.
    let custom_cfg = tmp.path().join("legacy-isolate.yaml");
    let custom_yaml = old_yaml.replace("ubuntu:26.04", "ubuntu:24.04");
    fs::write(&custom_cfg, &custom_yaml).unwrap();
    let custom_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "isolate",
            "-c",
            custom_cfg.to_str().unwrap(),
            target_dir.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(!custom_out.status.success());
    let custom_stderr = String::from_utf8_lossy(&custom_out.stderr);
    assert!(
        custom_stderr.contains(&custom_cfg.display().to_string())
            && custom_stderr.contains("old config file")
            && custom_stderr.contains("delete it and try again"),
        "unexpected stderr: {custom_stderr}"
    );
    assert!(custom_cfg.exists(), "ai must not delete custom config file");
    assert_eq!(fs::read_to_string(&custom_cfg).unwrap(), custom_yaml);

    // 3. Opting out with `block_local_network: false` allows non-isolate images without net-init.
    let opt_out_cfg = tmp.path().join("opt-out.yaml");
    fs::write(
        &opt_out_cfg,
        r#"backend: docker
docker:
  image: ubuntu:26.04
  block_local_network: false
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let opt_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "isolate",
            "-c",
            opt_out_cfg.to_str().unwrap(),
            target_dir.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(
        opt_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&opt_out.stderr)
    );
    assert!(String::from_utf8_lossy(&opt_out.stdout).contains("FAKE_DOCKER_RUN:"));
}

fn extract_dockerfile_printf_block(df: &str, dest_path: &str) -> String {
    let end_marker = format!("chmod 0755 {dest_path}");
    let end_pos = df
        .find(&end_marker)
        .unwrap_or_else(|| panic!("expected '{end_marker}' in Dockerfile"));
    let prefix = &df[..end_pos];
    let run_marker = "RUN printf '%s\\n' \\\n";
    let start_pos = prefix
        .rfind(run_marker)
        .unwrap_or_else(|| panic!("expected RUN printf block before '{end_marker}'"));
    df[start_pos + 4..end_pos + end_marker.len()].to_string()
}

#[test]
fn docker_shm_size_defaults_and_supports_per_command_override() {
    let tmp = TempDir::new("shm-size");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);

    assert_eq!(
        DockerConfig::default().shm_size.as_deref(),
        Some(DEFAULT_DOCKER_SHM_SIZE)
    );
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert_eq!(cfg.docker.shm_size.as_deref(), Some("512m"));

    let inv = build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(inv.args.windows(2).any(|w| w == ["--shm-size", "512m"]));

    let custom_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  shm_size: 1g
commands:
  agy:
    bin: ~/.local/bin/agy
  bash:
    bin: /bin/bash
    docker:
      shm_size: ""
"#,
    )
    .unwrap();
    let agy_inv =
        build_invocation(&custom_cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(agy_inv.args.windows(2).any(|w| w == ["--shm-size", "1g"]));

    let bash_inv =
        build_invocation(&custom_cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(!bash_inv.args.contains(&"--shm-size".to_string()));
}

#[test]
fn dockerfile_includes_captive_chromium_playwright_and_visual_check_tools() {
    let tmp = TempDir::new("browser-image");
    let df = generate_dockerfile("ubuntu:26.04");

    assert!(df.contains(&format!("{ISOLATE_BROWSER_LABEL}=\"1\"")));
    assert!(df.contains(&format!("PLAYWRIGHT_BROWSERS_PATH={PLAYWRIGHT_BROWSERS_PATH}")));
    assert!(df.contains("NODE_PATH=/usr/local/lib/node_modules"));
    assert!(df.contains(&format!("CHROME_BIN={ISOLATE_CHROME_WRAPPER_PATH}")));
    assert!(df.contains(&format!("CHROMIUM_PATH={ISOLATE_CHROME_WRAPPER_PATH}")));
    assert!(df.contains(&format!("PUPPETEER_EXECUTABLE_PATH={ISOLATE_CHROME_WRAPPER_PATH}")));
    assert!(df.contains("PUPPETEER_SKIP_DOWNLOAD=true"));
    for pkg in [
        "fontconfig",
        "fonts-dejavu-core",
        "fonts-liberation",
        "fonts-noto-color-emoji",
        "imagemagick",
        "jq",
        "xvfb",
    ] {
        assert!(df.contains(pkg), "expected apt package '{pkg}' in Dockerfile");
    }
    assert!(df.contains("npm install -g playwright@latest @playwright/test@latest"));
    assert!(df.contains("playwright install --with-deps chromium"));
    assert!(df.contains("PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=ubuntu24"));
    assert!(df.contains("--no-sandbox --disable-setuid-sandbox --disable-dev-shm-usage"));
    assert!(df.contains("/usr/local/bin/google-chrome"));
    assert!(df.contains("/usr/local/bin/chromium-browser"));
    assert!(df.contains("/usr/local/bin/chrome"));

    // 1. Render captive chromium wrapper straight from Dockerfile, validate with `sh -n`, and test execution.
    let wrapper_path = tmp.path().join("chromium");
    let wrapper_snippet = extract_dockerfile_printf_block(&df, ISOLATE_CHROME_WRAPPER_PATH)
        .replace(ISOLATE_CHROME_WRAPPER_PATH, &wrapper_path.display().to_string());
    let render_wrapper = Command::new("/bin/sh")
        .args(["-c", &wrapper_snippet])
        .output()
        .unwrap();
    assert!(
        render_wrapper.status.success(),
        "failed to render chromium wrapper: {}",
        String::from_utf8_lossy(&render_wrapper.stderr)
    );
    assert_eq!(
        fs::read_to_string(&wrapper_path).unwrap(),
        ISOLATE_CHROME_WRAPPER_SCRIPT
    );
    let sh_check = Command::new("/bin/sh")
        .args(["-n", wrapper_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        sh_check.status.success(),
        "sh -n failed: {}",
        String::from_utf8_lossy(&sh_check.stderr)
    );

    let fake_browsers = tmp.path().join("ms-playwright");
    let fake_chrome_dir = fake_browsers.join("chromium-1200/chrome-linux64");
    fs::create_dir_all(&fake_chrome_dir).unwrap();
    let fake_chrome = fake_chrome_dir.join("chrome");
    fs::write(&fake_chrome, "#!/bin/sh\nprintf 'CHROME_ARGS:%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&fake_chrome, fs::Permissions::from_mode(0o755)).unwrap();

    let chrome_run = Command::new(&wrapper_path)
        .env("PLAYWRIGHT_BROWSERS_PATH", &fake_browsers)
        .env("NODE_PATH", tmp.path().join("empty-node-modules"))
        .args(["--headless", "--screenshot=/tmp/out.png", "http://127.0.0.1:8080"])
        .output()
        .unwrap();
    assert!(
        chrome_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&chrome_run.stderr)
    );
    let chrome_stdout = String::from_utf8_lossy(&chrome_run.stdout);
    assert!(chrome_stdout.contains("--no-sandbox"));
    assert!(chrome_stdout.contains("--disable-setuid-sandbox"));
    assert!(chrome_stdout.contains("--disable-dev-shm-usage"));
    assert!(chrome_stdout.contains("--disable-gpu"));
    assert!(chrome_stdout.contains("--headless --screenshot=/tmp/out.png http://127.0.0.1:8080"));

    // 2. Render `webcheck` CLI straight from Dockerfile, validate with `node --check`, and run end-to-end tests.
    let webcheck_path = tmp.path().join("webcheck");
    let webcheck_snippet = extract_dockerfile_printf_block(&df, ISOLATE_WEBCHECK_CLI_PATH)
        .replace(ISOLATE_WEBCHECK_CLI_PATH, &webcheck_path.display().to_string());
    let render_webcheck = Command::new("/bin/sh")
        .args(["-c", &webcheck_snippet])
        .output()
        .unwrap();
    assert!(
        render_webcheck.status.success(),
        "failed to render webcheck: {}",
        String::from_utf8_lossy(&render_webcheck.stderr)
    );
    assert_eq!(
        fs::read_to_string(&webcheck_path).unwrap(),
        ISOLATE_WEBCHECK_CLI_SCRIPT
    );

    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let node_check = Command::new("node")
        .args(["--check", webcheck_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        node_check.status.success(),
        "node --check failed: {}",
        String::from_utf8_lossy(&node_check.stderr)
    );

    // Mock playwright module in NODE_PATH that fetches the live static server over HTTP!
    let mock_node_modules = tmp.path().join("node_modules");
    let mock_pw_dir = mock_node_modules.join("playwright");
    fs::create_dir_all(&mock_pw_dir).unwrap();
    fs::write(
        mock_pw_dir.join("index.js"),
        format!(
            r#"const fs = require('fs');
const http = require('http');
function fetchUrl(url) {{
  return new Promise((resolve, reject) => {{
    http.get(url, (res) => {{
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({{ status: res.statusCode, body: Buffer.concat(chunks).toString('utf8') }}));
    }}).on('error', reject);
  }});
}}
module.exports = {{
  chromium: {{
    executablePath: () => {chrome_json},
    async launch(opts) {{
      if (!opts.args || !opts.args.includes('--no-sandbox')) {{
        throw new Error('expected --no-sandbox');
      }}
      return {{
        async newContext(ctxOpts) {{
          return {{
            async newPage() {{
              let lastUrl = '';
              let lastHtml = '';
              const handlers = {{}};
              return {{
                setDefaultTimeout() {{}},
                on(ev, fn) {{ handlers[ev] = fn; }},
                async goto(url) {{
                  lastUrl = url;
                  const res = await fetchUrl(url);
                  lastHtml = res.body;
                  return {{ status: () => res.status }};
                }},
                url() {{ return lastUrl; }},
                async content() {{ return lastHtml; }},
                async screenshot(opts) {{
                  fs.writeFileSync(opts.path, Buffer.from('FAKEPNG:' + ctxOpts.viewport.width + 'x' + ctxOpts.viewport.height));
                }},
                async evaluate() {{
                  return {{
                    title: 'Mock App',
                    innerWidth: ctxOpts.viewport.width,
                    innerHeight: ctxOpts.viewport.height,
                    scrollWidth: ctxOpts.viewport.width,
                    scrollHeight: 900,
                    horizontalOverflow: false,
                    imageCount: 0,
                    brokenImages: [],
                    textPreview: 'Hello Visual World',
                  }};
                }},
              }};
            }},
            async close() {{}},
          }};
        }},
        async close() {{}},
      }};
    }},
  }},
}};
"#,
            chrome_json = serde_json::to_string(&fake_chrome.display().to_string()).unwrap(),
        ),
    )
    .unwrap();

    // Create a static site directory to serve via `--serve-dir`.
    let site_dir = tmp.path().join("site");
    fs::create_dir_all(&site_dir).unwrap();
    fs::write(
        site_dir.join("index.html"),
        "<!doctype html><html><head><title>Mock App</title></head><body><h1>Hello Visual World</h1></body></html>",
    )
    .unwrap();

    let shot_base = tmp.path().join("out/preview.png");
    let dom_out = tmp.path().join("out/dom.html");
    let capture_out = Command::new("node")
        .env("NODE_PATH", &mock_node_modules)
        .env("PLAYWRIGHT_BROWSERS_PATH", &fake_browsers)
        .args([
            webcheck_path.to_str().unwrap(),
            "capture",
            "--serve-dir",
            site_dir.to_str().unwrap(),
            "/",
            "--viewport",
            "1280x800",
            "--viewport",
            "390x844",
            "--out",
            shot_base.to_str().unwrap(),
            "--dump-dom",
            dom_out.to_str().unwrap(),
            "--dump-text",
            "--fail-on-error",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        capture_out.status.success(),
        "webcheck capture failed: {}",
        String::from_utf8_lossy(&capture_out.stderr)
    );
    let capture_json: serde_json::Value =
        serde_json::from_slice(&capture_out.stdout).expect("expected valid JSON from webcheck");
    assert_eq!(capture_json["ok"], true);
    let captures = capture_json["captures"].as_array().unwrap();
    assert_eq!(captures.len(), 2);
    assert_eq!(captures[0]["viewport"], "1280x800");
    assert_eq!(captures[0]["status"], 200);
    assert_eq!(captures[0]["title"], "Mock App");
    assert_eq!(captures[0]["textPreview"], "Hello Visual World");
    assert_eq!(captures[1]["viewport"], "390x844");
    assert!(tmp.path().join("out/preview-1280x800.png").exists());
    assert!(tmp.path().join("out/preview-390x844.png").exists());
    assert!(fs::read_to_string(&dom_out)
        .unwrap()
        .contains("<h1>Hello Visual World</h1>"));

    // Verify `webcheck doctor --json` succeeds with mock playwright & fake chromium.
    let doctor_out = Command::new("node")
        .env("NODE_PATH", &mock_node_modules)
        .env("PLAYWRIGHT_BROWSERS_PATH", &fake_browsers)
        .args([webcheck_path.to_str().unwrap(), "doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        doctor_out.status.success(),
        "webcheck doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_json: serde_json::Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    assert_eq!(doctor_json["ok"], true);
    assert_eq!(doctor_json["playwright"], true);
    assert_eq!(
        doctor_json["chromiumExecutable"],
        fake_chrome.display().to_string()
    );

    // Verify `webcheck diff --json` handles ImageMagick compare exit code 1 (differing pixels).
    let fake_im_bin = tmp.path().join("fake-im-bin");
    fs::create_dir_all(&fake_im_bin).unwrap();
    let fake_identify = fake_im_bin.join("identify");
    fs::write(&fake_identify, "#!/bin/sh\necho '100 50'\n").unwrap();
    fs::set_permissions(&fake_identify, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_compare = fake_im_bin.join("compare");
    fs::write(
        &fake_compare,
        "#!/bin/sh\nfor last; do :; done\nprintf 'DIFFIMG' > \"$last\"\necho '25' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake_compare, fs::Permissions::from_mode(0o755)).unwrap();

    let img_a = tmp.path().join("a.png");
    let img_b = tmp.path().join("b.png");
    let img_diff = tmp.path().join("diff.png");
    fs::write(&img_a, "A").unwrap();
    fs::write(&img_b, "B").unwrap();
    let existing_path = std::env::var("PATH").unwrap_or_default();
    let diff_out = Command::new("node")
        .env("PATH", format!("{}:{existing_path}", fake_im_bin.display()))
        .args([
            webcheck_path.to_str().unwrap(),
            "diff",
            img_a.to_str().unwrap(),
            img_b.to_str().unwrap(),
            "--out",
            img_diff.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        diff_out.status.success(),
        "webcheck diff failed: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_json["identical"], false);
    assert_eq!(diff_json["diffPixels"], 25);
    assert_eq!(diff_json["diffPercent"], 0.5);
    assert!(img_diff.exists());
}

#[test]
fn docker_kvm_passthrough_and_net_init_extra_group() {
    let tmp = TempDir::new("kvm-passthrough");
    let (mut ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);
    ctx.kvm_gid = Some(108);

    // 1. Default config with `enable_kvm: true` passes `/dev/kvm` and `--extra-group 108` to isolate-net-init.
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert!(cfg.docker.enable_kvm);
    let inv = build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(inv
        .args
        .windows(2)
        .any(|w| w == ["--device", "/dev/kvm:/dev/kvm"]));
    assert!(inv.args.windows(2).any(|w| w == ["--extra-group", "108"]));
    assert!(!inv.args.contains(&"--group-add".to_string()));

    // 2. With `block_local_network: false`, Docker passes `--group-add 108` alongside `--user`.
    let no_net_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  block_local_network: false
  enable_kvm: true
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let no_net_inv =
        build_invocation(&no_net_cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(no_net_inv
        .args
        .windows(2)
        .any(|w| w == ["--device", "/dev/kvm:/dev/kvm"]));
    assert!(no_net_inv
        .args
        .windows(2)
        .any(|w| w == ["--group-add", "108"]));
    assert!(!no_net_inv.args.contains(&"--extra-group".to_string()));

    // 3. Opting out with `enable_kvm: false` omits `/dev/kvm` and group forwarding.
    let no_kvm_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
docker:
  enable_kvm: false
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let no_kvm_inv =
        build_invocation(&no_kvm_cfg, "bash", &[], &InvocationOverrides::default(), &ctx).unwrap();
    assert!(!no_kvm_inv.args.contains(&"/dev/kvm:/dev/kvm".to_string()));
    assert!(!no_kvm_inv.args.contains(&"--extra-group".to_string()));
    assert!(!no_kvm_inv.args.contains(&"--group-add".to_string()));

    // 4. Verify `isolate-net-init --extra-group 108` invokes `setpriv --groups=1000,108` (without --clear-groups).
    let net_init_path = tmp.path().join("isolate-net-init");
    fs::write(&net_init_path, ISOLATE_NET_INIT_SCRIPT).unwrap();
    fs::set_permissions(&net_init_path, fs::Permissions::from_mode(0o755)).unwrap();

    let fake_bin = tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let setpriv_log = tmp.path().join("setpriv.log");
    for (name, body) in [
        ("ip", "#!/bin/sh\nexit 0\n".to_string()),
        ("nft", "#!/bin/sh\ncat >/dev/null\nexit 0\n".to_string()),
        (
            "setpriv",
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\nexit 0\n",
                setpriv_log.display()
            ),
        ),
    ] {
        let p = fake_bin.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = Command::new(&net_init_path)
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .args([
            "1000",
            "1000",
            "--extra-group",
            "108",
            "--",
            "/bin/true",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sp = fs::read_to_string(&setpriv_log).unwrap();
    assert!(
        sp.contains("--reuid=1000 --regid=1000 --groups=1000,108 --inh-caps=-all"),
        "unexpected setpriv args: {sp}"
    );
    assert!(!sp.contains("--clear-groups"));
}

#[test]
fn dockerfile_includes_android_sdk_emulator_avd_and_android_emu_cli() {
    let tmp = TempDir::new("android-image");
    let df = generate_dockerfile("ubuntu:26.04");

    assert!(df.contains(&format!("{ISOLATE_ANDROID_LABEL}=\"1\"")));
    assert!(df.contains(&format!("ANDROID_HOME={ANDROID_HOME_PATH}")));
    assert!(df.contains(&format!("ANDROID_SDK_ROOT={ANDROID_HOME_PATH}")));
    assert!(df.contains(&format!(
        "ANDROID_AVD_TEMPLATE_DIR={ANDROID_AVD_TEMPLATE_DIR}"
    )));
    assert!(df.contains(&format!("ANDROID_DEFAULT_AVD={ANDROID_DEFAULT_AVD_NAME}")));
    for pkg in [
        "openjdk-17-jdk-headless",
        "libgl1",
        "libglu1-mesa",
        "libnss3",
        "libpulse0",
        "libxcomposite1",
        "libxcursor1",
        "libxi6",
        "libxkbfile1",
        "libxtst6",
    ] {
        assert!(df.contains(pkg), "expected apt package '{pkg}' in Dockerfile");
    }
    assert!(df.contains("dl.google.com/android/repository/repository2-3.xml"));
    assert!(df.contains(&format!("\"platforms;android-{ANDROID_DEFAULT_API_LEVEL}\"")));
    assert!(df.contains(&format!(
        "\"build-tools;{ANDROID_DEFAULT_API_LEVEL}.0.0\""
    )));
    assert!(df.contains(&format!(
        "\"system-images;android-{ANDROID_DEFAULT_API_LEVEL};google_apis;${{android_abi}}\""
    )));
    assert!(df.contains("avdmanager create avd"));
    assert!(df.contains("hw.gpu.mode=swiftshader_indirect"));
    assert!(df.contains(ISOLATE_ANDROID_EMU_CLI_PATH));

    // Render `android-emu` CLI directly from Dockerfile and validate syntax.
    let emu_cli_path = tmp.path().join("android-emu");
    let snippet = extract_dockerfile_printf_block(&df, ISOLATE_ANDROID_EMU_CLI_PATH)
        .replace(ISOLATE_ANDROID_EMU_CLI_PATH, &emu_cli_path.display().to_string());
    let render = Command::new("/bin/sh")
        .args(["-c", &snippet])
        .output()
        .unwrap();
    assert!(
        render.status.success(),
        "failed to render android-emu: {}",
        String::from_utf8_lossy(&render.stderr)
    );
    assert_eq!(
        fs::read_to_string(&emu_cli_path).unwrap(),
        ISOLATE_ANDROID_EMU_CLI_SCRIPT
    );

    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let check = Command::new("node")
        .args(["--check", emu_cli_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "node --check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // Prepare fake AVD template + fake `adb`/`emulator`/`java`/`sdkmanager`/`avdmanager`.
    let template_dir = tmp.path().join("avd-template");
    let avd_dir = template_dir.join(format!("{ANDROID_DEFAULT_AVD_NAME}.avd"));
    fs::create_dir_all(&avd_dir).unwrap();
    fs::write(
        template_dir.join(format!("{ANDROID_DEFAULT_AVD_NAME}.ini")),
        format!(
            "avd.ini.encoding=UTF-8\npath={}\npath.rel=avd/{ANDROID_DEFAULT_AVD_NAME}.avd\ntarget=android-35\n",
            avd_dir.display()
        ),
    )
    .unwrap();
    fs::write(avd_dir.join("config.ini"), "hw.gpu.mode=swiftshader_indirect\n").unwrap();

    let writable_avd_home = tmp.path().join("writable-avd");
    let fake_bin = tmp.path().join("fake-android-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let adb_log = tmp.path().join("adb.log");
    let emu_log = tmp.path().join("emu-args.log");
    let booted_flag = tmp.path().join("booted");

    let write_fake = |name: &str, body: &str| {
        let p = fake_bin.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_fake("java", "#!/bin/sh\necho 'openjdk 17'\n");
    write_fake("sdkmanager", "#!/bin/sh\necho 'sdkmanager ok'\n");
    write_fake("avdmanager", "#!/bin/sh\necho 'avdmanager ok'\n");
    write_fake(
        "emulator",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\ntouch {}\nsleep 30\n",
            emu_log.display(),
            booted_flag.display()
        ),
    );
    write_fake(
        "adb",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {adb_log}
if [ "$1" = "start-server" ]; then
    exit 0
fi
if [ "$1" = "devices" ]; then
    echo "List of devices attached"
    if [ -f {booted} ]; then
        echo "emulator-5556	device"
    fi
    exit 0
fi
if [ "$1" = "-s" ]; then
    shift 2
fi
case "$*" in
    "shell getprop sys.boot_completed")
        if [ -f {booted} ]; then echo "1"; else echo "0"; fi
        exit 0
        ;;
    "exec-out screencap -p")
        printf 'FAKE_ANDROID_PNG'
        exit 0
        ;;
    "shell uiautomator dump /sdcard/window_dump.xml")
        echo "UI hierchary dumped to: /sdcard/window_dump.xml"
        exit 0
        ;;
    "exec-out cat /sdcard/window_dump.xml")
        printf '<hierarchy><node text="Hello Android" bounds="[0,0][1080,2400]"/></hierarchy>\n'
        exit 0
        ;;
    "shell pidof -s com.example.app")
        echo "4242"
        exit 0
        ;;
    "logcat -d -t 50 --pid=4242")
        echo "I/ExampleApp( 4242): Activity started"
        exit 0
        ;;
    "emu kill")
        rm -f {booted}
        exit 0
        ;;
esac
exit 0
"#,
            adb_log = adb_log.display(),
            booted = booted_flag.display(),
        ),
    );

    let existing_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{existing_path}", fake_bin.display());

    let run_emu = |args: &[&str]| {
        Command::new("node")
            .env("PATH", &path_env)
            .env("ANDROID_HOME", tmp.path())
            .env("ANDROID_AVD_TEMPLATE_DIR", &template_dir)
            .env("ANDROID_AVD_HOME", &writable_avd_home)
            .arg(&emu_cli_path)
            .args(args)
            .output()
            .unwrap()
    };

    // 1. `doctor --json`
    let doc_out = run_emu(&["doctor", "--json"]);
    assert!(
        doc_out.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert_eq!(doc_json["ok"], true);
    assert_eq!(doc_json["avdTemplateReady"], true);

    // 2. `start` copies AVD template to writable AVD home, rewrites path=, boots, disables animations.
    let start_out = run_emu(&["start", "--port", "5556", "--timeout", "10"]);
    assert!(
        start_out.status.success(),
        "start stderr: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    assert!(String::from_utf8_lossy(&start_out.stdout).contains("emulator-5556"));
    let copied_ini =
        fs::read_to_string(writable_avd_home.join(format!("{ANDROID_DEFAULT_AVD_NAME}.ini")))
            .unwrap();
    assert!(copied_ini.contains(&format!(
        "path={}",
        writable_avd_home
            .join(format!("{ANDROID_DEFAULT_AVD_NAME}.avd"))
            .display()
    )));
    let emu_args = fs::read_to_string(&emu_log).unwrap();
    assert!(emu_args.contains("-no-window"));
    assert!(emu_args.contains("-gpu swiftshader_indirect"));
    assert!(emu_args.contains("-port 5556"));

    // 3. `install`, `screenshot`, `ui-dump`, `tap`, `text`, `key`, `logcat`, `stop`.
    let fake_apk = tmp.path().join("app-debug.apk");
    fs::write(&fake_apk, "APK").unwrap();
    let inst_out = run_emu(&[
        "install",
        fake_apk.to_str().unwrap(),
        "--launch",
        "com.example.app",
    ]);
    assert!(inst_out.status.success());

    let shot_out_path = tmp.path().join("shots/screen.png");
    let shot_out = run_emu(&["screenshot", "--out", shot_out_path.to_str().unwrap()]);
    assert!(shot_out.status.success());
    assert_eq!(fs::read(&shot_out_path).unwrap(), b"FAKE_ANDROID_PNG");

    let ui_out_path = tmp.path().join("shots/ui.xml");
    let ui_out = run_emu(&["ui-dump", "--out", ui_out_path.to_str().unwrap()]);
    assert!(ui_out.status.success());
    assert!(fs::read_to_string(&ui_out_path)
        .unwrap()
        .contains("Hello Android"));

    assert!(run_emu(&["tap", "540", "1200"]).status.success());
    assert!(run_emu(&["text", "hello world"]).status.success());
    assert!(run_emu(&["key", "KEYCODE_HOME"]).status.success());

    let logcat_out = run_emu(&["logcat", "--package", "com.example.app", "--lines", "50"]);
    assert!(logcat_out.status.success());
    assert!(String::from_utf8_lossy(&logcat_out.stdout).contains("Activity started"));

    let stop_out = run_emu(&["stop", "--port", "5556"]);
    assert!(stop_out.status.success());

    let adb_history = fs::read_to_string(&adb_log).unwrap();
    assert!(adb_history.contains("settings put global window_animation_scale 0"));
    assert!(adb_history.contains("install -r -g"));
    assert!(adb_history.contains("monkey -p com.example.app"));
    assert!(adb_history.contains("shell input tap 540 1200"));
    assert!(adb_history.contains("shell input text hello%sworld"));
    assert!(adb_history.contains("shell input keyevent KEYCODE_HOME"));
    assert!(adb_history.contains("-s emulator-5556 emu kill"));
}

#[test]
fn config_errors_report_actual_file_path_read() {
    let tmp = TempDir::new("config-error-paths");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);

    // 1. Unknown command with non-empty commands reports the actual config file path.
    let custom_cfg_path = tmp.path().join("my-custom-config.yaml");
    fs::write(
        &custom_cfg_path,
        r#"
backend: docker
commands:
  agy:
    bin: ~/.local/bin/agy
    mounts:
      - source: ~/.missing-required-mount
  badbin:
    bin: /nonexistent/path/to/badbin
  hostnet:
    bin: /bin/bash
    docker:
      network: host
"#,
    )
    .unwrap();
    let cfg = load_config(&custom_cfg_path).unwrap();
    let expected_path = custom_cfg_path.display().to_string();
    assert_eq!(cfg.source_path.as_deref(), Some(custom_cfg_path.as_path()));

    let err_resolve = resolve_docker_target(&cfg, "unknown", &InvocationOverrides::default())
        .unwrap_err()
        .to_string();
    assert!(
        err_resolve.contains(&expected_path) && !err_resolve.contains("in isolate.yaml"),
        "expected resolve_docker_target error to report '{expected_path}', got: {err_resolve}"
    );

    let err_build = build_invocation(&cfg, "unknown", &[], &InvocationOverrides::default(), &ctx)
        .unwrap_err()
        .to_string();
    assert!(
        err_build.contains(&expected_path) && !err_build.contains("in isolate.yaml"),
        "expected build_invocation unknown command error to report '{expected_path}', got: {err_build}"
    );

    // 2. Empty commands reports the actual config file path.
    let empty_cfg_path = tmp.path().join("empty-cmds.yaml");
    fs::write(&empty_cfg_path, "backend: docker\ncommands: {}\n").unwrap();
    let empty_cfg = load_config(&empty_cfg_path).unwrap();
    let empty_expected = empty_cfg_path.display().to_string();
    let err_empty =
        build_invocation(&empty_cfg, "bash", &[], &InvocationOverrides::default(), &ctx)
            .unwrap_err()
            .to_string();
    assert!(
        err_empty.contains(&empty_expected) && !err_empty.contains("in isolate.yaml"),
        "expected empty commands error to report '{empty_expected}', got: {err_empty}"
    );

    // 3. Missing required mount reports the actual config file path.
    let err_mount = build_invocation(&cfg, "agy", &[], &InvocationOverrides::default(), &ctx)
        .unwrap_err()
        .to_string();
    assert!(
        err_mount.contains(&expected_path) && err_mount.contains("does not exist"),
        "expected missing mount error to report '{expected_path}', got: {err_mount}"
    );

    // 4. Invalid configured binary reports the actual config file path.
    let err_bin = format!(
        "{:#}",
        build_invocation(&cfg, "badbin", &[], &InvocationOverrides::default(), &ctx).unwrap_err()
    );
    assert!(
        err_bin.contains(&expected_path) && err_bin.contains("does not exist"),
        "expected invalid binary error to report '{expected_path}', got: {err_bin}"
    );

    // 5. Invalid Docker network: host + block_local_network reports the actual config file path.
    let err_host = build_invocation(&cfg, "hostnet", &[], &InvocationOverrides::default(), &ctx)
        .unwrap_err()
        .to_string();
    assert!(
        err_host.contains(&expected_path) && err_host.contains("network 'host'"),
        "expected host network error to report '{expected_path}', got: {err_host}"
    );
}

#[test]
fn cli_reports_actual_config_file_path_on_errors() {
    let tmp = TempDir::new("cli-config-error-paths");
    let home = tmp.path().join("home");
    let target_dir = tmp.path().join("workspace");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&target_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Custom config file via `-c`: unconfigured command error reports the custom path.
    let custom_cfg = tmp.path().join("custom-iso.yaml");
    fs::write(
        &custom_cfg,
        r#"backend: docker
docker:
  image: missing-custom-image:99
commands:
  bash:
    bin: /bin/bash
"#,
    )
    .unwrap();
    let custom_path_str = custom_cfg.display().to_string();

    let out_unknown = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "-c",
            &custom_path_str,
            "--dry-run",
            target_dir.to_str().unwrap(),
            "not-defined",
        ])
        .output()
        .unwrap();
    assert!(!out_unknown.status.success());
    let stderr_unknown = String::from_utf8_lossy(&out_unknown.stderr);
    assert!(
        stderr_unknown.contains(&custom_path_str)
            && !stderr_unknown.contains("in isolate.yaml")
            && stderr_unknown.contains("available: bash"),
        "unexpected stderr for custom config unknown command: {stderr_unknown}"
    );

    // 2. Default config file: unconfigured command error reports the full default path, not bare `isolate.yaml`.
    let default_path = default_config_path(&home);
    let default_path_str = default_path.display().to_string();
    let out_default = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--dry-run",
            target_dir.to_str().unwrap(),
            "not-defined",
        ])
        .output()
        .unwrap();
    assert!(!out_default.status.success());
    let stderr_default = String::from_utf8_lossy(&out_default.stderr);
    assert!(
        stderr_default.contains(&default_path_str),
        "expected stderr to contain full default path '{default_path_str}', got: {stderr_default}"
    );

    // 3. Custom config file with missing Docker image reports the custom config path.
    let fake_docker_missing = r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    exit 1
fi
exit 1
"#;
    let path_env = install_fake_docker(tmp.path(), fake_docker_missing);
    let out_missing_img = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "isolate",
            "-c",
            &custom_path_str,
            target_dir.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(!out_missing_img.status.success());
    let stderr_missing_img = String::from_utf8_lossy(&out_missing_img.stderr);
    assert!(
        stderr_missing_img.contains(&custom_path_str)
            && stderr_missing_img.contains("missing-custom-image:99"),
        "expected stderr for missing custom image to contain '{custom_path_str}', got: {stderr_missing_img}"
    );
}

#[test]
fn config_target_stanzas_share_source_with_default_config_yaml_and_paste_cleanly() {
    let default_cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();

    assert_eq!(ConfigTarget::Agy.default_stanza(), DEFAULT_AGY_STANZA_YAML);
    assert_eq!(ConfigTarget::Pi.default_stanza(), DEFAULT_PI_STANZA_YAML);
    assert_eq!(
        ConfigTarget::Shell.default_stanza(),
        DEFAULT_SHELL_STANZA_YAML
    );

    for (target, cmd_key) in [
        (ConfigTarget::Agy, "agy"),
        (ConfigTarget::Pi, "pi"),
        (ConfigTarget::Shell, "bash"),
    ] {
        let stanza = target.default_stanza();
        assert!(
            DEFAULT_CONFIG_YAML.contains(stanza),
            "DEFAULT_CONFIG_YAML must contain exact stanza for {cmd_key}"
        );
        let parsed: Config = serde_yaml::from_str(&format!("commands:\n{stanza}")).unwrap();
        assert_eq!(parsed.commands.len(), 1);
        assert_eq!(
            parsed.commands.get(cmd_key),
            default_cfg.commands.get(cmd_key),
            "parsed stanza for {cmd_key} must match default config"
        );
    }

    // Verify pasting a stanza directly under `commands:` in an existing config file works as-is.
    let tmp = TempDir::new("config-paste");
    let cfg_path = tmp.path().join("isolate.yaml");
    let existing = format!(
        "backend: docker\ncommands:\n{}{}",
        ConfigTarget::Shell.default_stanza(),
        ConfigTarget::Pi.default_stanza()
    );
    fs::write(&cfg_path, existing).unwrap();
    let loaded = load_config(&cfg_path).unwrap();
    assert_eq!(loaded.commands.get("bash"), default_cfg.commands.get("bash"));
    assert_eq!(loaded.commands.get("pi"), default_cfg.commands.get("pi"));
}

#[test]
fn cli_config_show_and_file_subcommands() {
    let tmp = TempDir::new("cli-config");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let expected_cfg_path = default_config_path(&home);
    let bin = env!("CARGO_BIN_EXE_ai");

    // `ai config file` reports the config file path without creating it.
    let file_out = Command::new(bin)
        .env("HOME", &home)
        .args(["config", "file"])
        .output()
        .unwrap();
    assert!(
        file_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&file_out.stdout),
        format!("{}\n", expected_cfg_path.display())
    );
    assert!(!expected_cfg_path.exists());

    // `ai config file` fails cleanly if HOME is unset.
    let no_home_out = Command::new(bin)
        .env_remove("HOME")
        .args(["config", "file"])
        .output()
        .unwrap();
    assert!(!no_home_out.status.success());
    assert!(String::from_utf8_lossy(&no_home_out.stderr).contains("HOME"));

    // `ai config show <tgt>` prints the exact stanza from DEFAULT_CONFIG_YAML without creating files.
    for (arg, expected_stanza) in [
        ("shell", DEFAULT_SHELL_STANZA_YAML),
        ("agy", DEFAULT_AGY_STANZA_YAML),
        ("pi", DEFAULT_PI_STANZA_YAML),
    ] {
        let out = Command::new(bin)
            .env("HOME", &home)
            .args(["config", "show", arg])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ai config show {arg} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout, expected_stanza);
        assert!(DEFAULT_CONFIG_YAML.contains(stdout.as_ref()));
    }
    assert!(!expected_cfg_path.exists());

    // Invalid target is rejected cleanly.
    let bad_target = Command::new(bin)
        .env("HOME", &home)
        .args(["config", "show", "invalid"])
        .output()
        .unwrap();
    assert!(!bad_target.status.success());
}

#[test]
fn build_cache_key_validation_and_default_cache_dir() {
    assert_eq!(
        default_cache_dir(Path::new("/home/alice")),
        PathBuf::from("/home/alice/.cache/ai")
    );

    assert_eq!(
        validate_cache_key("android/sdk-api35-x86_64.tar").unwrap(),
        PathBuf::from("android/sdk-api35-x86_64.tar")
    );
    assert_eq!(
        validate_cache_key("node/node-v25.1.0-linux-x64.tar.xz").unwrap(),
        PathBuf::from("node/node-v25.1.0-linux-x64.tar.xz")
    );

    for bad in [
        "",
        "/abs/path",
        "trailing/",
        "a//b",
        "../escape",
        "android/../../etc/passwd",
        "./foo",
        "bad\\slash",
        "space in name.tar",
    ] {
        assert!(
            validate_cache_key(bad).is_err(),
            "expected cache key '{bad}' to be rejected"
        );
    }

    let plan = plan_image_build(Some("26.04"), true)
        .unwrap()
        .with_build_cache("http://127.0.0.1:42424", "secret-token");
    assert_eq!(
        plan.args,
        vec![
            "build",
            "--no-cache",
            "--pull",
            "--network=host",
            "--build-arg",
            "AI_BUILD_CACHE_URL=http://127.0.0.1:42424",
            "--build-arg",
            "AI_BUILD_CACHE_TOKEN=secret-token",
            "-t",
            "isolate",
            "-",
        ]
    );
    assert!(plan
        .dockerfile
        .contains(&format!("ARG {AI_BUILD_CACHE_URL_ARG}=\"\"")));
    assert!(plan
        .dockerfile
        .contains(&format!("ARG {AI_BUILD_CACHE_TOKEN_ARG}=\"\"")));
    assert!(plan.dockerfile.contains(AI_BUILD_CACHE_HELPER_PATH));
    assert!(plan.dockerfile.contains("android/sdk-api35-"));
    assert!(plan.dockerfile.contains("playwright/chromium-"));
    assert!(plan.dockerfile.contains("rust/toolchain-"));
    assert!(plan.dockerfile.contains("bun/bun-"));
    assert!(plan.dockerfile.contains("node/${node_tarball}"));
}

#[test]
fn build_cache_server_and_shell_helper_stream_put_get_and_enforce_auth() {
    let tmp = TempDir::new("build-cache-live");
    let cache_dir = tmp.path().join("cache");
    let helper_path = tmp.path().join("ai-build-cache.sh");
    fs::write(&helper_path, AI_BUILD_CACHE_HELPER_SCRIPT).unwrap();

    // Helper script must be valid POSIX sh.
    let syntax = Command::new("sh")
        .args(["-n", helper_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        syntax.status.success(),
        "helper script syntax error: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let server = BuildCacheServer::start(&cache_dir).unwrap();
    assert!(cache_dir.is_dir());

    // Wrong token must be rejected with 403.
    let bad_tok = Command::new("curl")
        .args([
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-H",
            "X-AI-Cache-Token: wrong-token",
            &format!("{}/cache/android/test.bin", server.url()),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&bad_tok.stdout), "403");

    // Path traversal key must be rejected with 400.
    let traversal = Command::new("curl")
        .args([
            "-sS",
            "--path-as-is",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-H",
            &format!("X-AI-Cache-Token: {}", server.token()),
            &format!("{}/cache/android/../../escape.txt", server.url()),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&traversal.stdout), "400");

    // Empty PUT must be rejected (400) and leave no file on disk.
    let empty_file = tmp.path().join("empty.bin");
    fs::write(&empty_file, b"").unwrap();
    let empty_put = Command::new("curl")
        .args([
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-X",
            "PUT",
            "-H",
            &format!("X-AI-Cache-Token: {}", server.token()),
            "-T",
            empty_file.to_str().unwrap(),
            &format!("{}/cache/android/empty.bin", server.url()),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&empty_put.stdout), "400");
    assert!(!cache_dir.join("android/empty.bin").exists());

    // Exercise the actual POSIX shell helper (file PUT/GET + chunked tar store/extract).
    let src_dir = tmp.path().join("android-src");
    let dst_dir = tmp.path().join("android-dst");
    fs::create_dir_all(src_dir.join("platform-tools")).unwrap();
    fs::write(src_dir.join("platform-tools/adb"), "FAKE-ADB-BINARY\n").unwrap();
    let single_src = tmp.path().join("cmdtools.zip");
    let single_dst = tmp.path().join("cmdtools-out.zip");
    fs::write(&single_src, "FAKE-CMDTOOLS-ZIP-PAYLOAD\n").unwrap();

    let script = format!(
        r#"set -eu
. "{helper}"
if ai_cache_has "android/cmdtools.zip"; then exit 11; fi
ai_cache_put "android/cmdtools.zip" "{single_src}"
ai_cache_has "android/cmdtools.zip"
ai_cache_get "android/cmdtools.zip" "{single_dst}"

if ai_cache_has "android/sdk-api35-x86_64.tar"; then exit 12; fi
ai_cache_store_dir "android/sdk-api35-x86_64.tar" "{src_dir}"
ai_cache_has "android/sdk-api35-x86_64.tar"
ai_cache_extract "android/sdk-api35-x86_64.tar" "{dst_dir}"
"#,
        helper = helper_path.display(),
        single_src = single_src.display(),
        single_dst = single_dst.display(),
        src_dir = src_dir.display(),
        dst_dir = dst_dir.display(),
    );
    let run = Command::new("sh")
        .env(AI_BUILD_CACHE_URL_ARG, server.url())
        .env(AI_BUILD_CACHE_TOKEN_ARG, server.token())
        .args(["-c", &script])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "helper script failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    assert_eq!(
        fs::read_to_string(&single_dst).unwrap(),
        "FAKE-CMDTOOLS-ZIP-PAYLOAD\n"
    );
    assert_eq!(
        fs::read_to_string(dst_dir.join("platform-tools/adb")).unwrap(),
        "FAKE-ADB-BINARY\n"
    );
    assert!(cache_dir.join("android/cmdtools.zip").is_file());
    assert!(cache_dir.join("android/sdk-api35-x86_64.tar").is_file());
}

#[test]
fn cli_build_and_rebuild_persist_and_reuse_host_download_cache_in_dot_cache_ai() {
    let tmp = TempDir::new("cli-build-cache");
    let home = tmp.path().join("home");
    let state_file = tmp.path().join("image-exists");
    let cache_events = tmp.path().join("cache-events.log");
    fs::create_dir_all(&home).unwrap();

    // Fake docker script extracts AI_BUILD_CACHE_URL and AI_BUILD_CACHE_TOKEN from `--build-arg`,
    // checks cache for `android/sdk-api35-x86_64.tar`, uploads on miss, and verifies hit on rebuild.
    let fake_docker_script = format!(
        r#"#!/bin/sh
set -eu
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    if [ -f "{state}" ] && [ "$3" = "isolate" ]; then
        exit 0
    fi
    echo "No such image: $3" >&2
    exit 1
fi
if [ "$1" = "build" ]; then
    cat >/dev/null
    cache_url=""
    cache_tok=""
    while [ "$#" -gt 0 ]; do
        if [ "$1" = "--build-arg" ]; then
            shift
            case "$1" in
                AI_BUILD_CACHE_URL=*) cache_url="${{1#AI_BUILD_CACHE_URL=}}" ;;
                AI_BUILD_CACHE_TOKEN=*) cache_tok="${{1#AI_BUILD_CACHE_TOKEN=}}" ;;
            esac
        fi
        shift
    done
    test -n "$cache_url"
    test -n "$cache_tok"
    if curl -fsS -H "X-AI-Cache-Token: $cache_tok" "$cache_url/cache/android/sdk-api35-x86_64.tar" >/tmp/ai-test-hit-$$ 2>/dev/null; then
        printf 'HIT:%s\n' "$(cat /tmp/ai-test-hit-$$)" >> "{events}"
        rm -f /tmp/ai-test-hit-$$
    else
        printf 'MISS\n' >> "{events}"
        printf 'CACHED-ANDROID-SDK-DATA' | curl -fsS -X PUT -H "Expect:" -H "X-AI-Cache-Token: $cache_tok" -T - "$cache_url/cache/android/sdk-api35-x86_64.tar"
    fi
    touch "{state}"
    exit 0
fi
exit 1
"#,
        state = state_file.display(),
        events = cache_events.display(),
    );
    let path_env = install_fake_docker(tmp.path(), &fake_docker_script);
    let bin = env!("CARGO_BIN_EXE_ai");
    let expected_cache_dir = default_cache_dir(&home);

    // 1. `--dry-run` mentions ~/.cache/ai without creating it.
    let dry = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["build", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout)
        .contains(&expected_cache_dir.display().to_string()));
    assert!(!expected_cache_dir.exists());

    // 2. First `ai build`: cache miss -> stores artifact in ~/.cache/ai/android/sdk-api35-x86_64.tar.
    let build1 = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["build"])
        .output()
        .unwrap();
    assert!(
        build1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&build1.stderr)
    );
    let cached_file = expected_cache_dir.join("android/sdk-api35-x86_64.tar");
    assert_eq!(
        fs::read_to_string(&cached_file).unwrap(),
        "CACHED-ANDROID-SDK-DATA"
    );

    // 3. Subsequent `ai rebuild`: cache HIT -> reads artifact straight back from ~/.cache/ai!
    let rebuild1 = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args(["rebuild"])
        .output()
        .unwrap();
    assert!(
        rebuild1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rebuild1.stderr)
    );
    assert_eq!(
        fs::read_to_string(&cache_events).unwrap(),
        "MISS\nHIT:CACHED-ANDROID-SDK-DATA\n"
    );
}

#[test]
fn forward_host_ports_defaults_to_9931_supports_overrides_and_rejects_invalid_or_colliding_ports() {
    let tmp = TempDir::new("fwd-ports-cfg");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);

    assert_eq!(DEFAULT_FORWARD_HOST_PORTS, &[9931]);
    assert_eq!(DockerConfig::default().forward_host_ports, vec![9931]);

    // Default config YAML forwards port 9931 for Docker containers.
    let cfg: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    assert_eq!(cfg.docker.forward_host_ports, vec![9931]);
    assert_eq!(
        resolve_forward_host_ports(&cfg, "bash", &InvocationOverrides::default()).unwrap(),
        vec![9931]
    );
    assert_eq!(
        resolve_forward_host_ports(&cfg, "agy", &InvocationOverrides::default()).unwrap(),
        vec![9931]
    );
    assert_eq!(
        resolve_forward_host_ports(&cfg, "pi", &InvocationOverrides::default()).unwrap(),
        vec![9931]
    );

    // Bwrap shares host network by default, so no host port tunnel is needed.
    assert!(
        resolve_forward_host_ports(
            &cfg,
            "bash",
            &InvocationOverrides {
                backend: Some(BackendKind::Bwrap),
                ..InvocationOverrides::default()
            }
        )
        .unwrap()
        .is_empty()
    );

    // Legacy isolate.yaml without `forward_host_ports` automatically inherits default `[9931]`,
    // per-command overrides work (including opting out with `[]` or adding ports),
    // and `network: host` / `network: none` skip tunneling.
    let custom_cfg: Config = serde_yaml::from_str(
        r#"
backend: docker
commands:
  default_cmd:
    bin: /bin/bash
  multi_cmd:
    bin: /bin/bash
    docker:
      forward_host_ports:
        - 9931
        - 11434
        - 9931
  disabled_cmd:
    bin: /bin/bash
    docker:
      forward_host_ports: []
  hostnet_cmd:
    bin: /bin/bash
    docker:
      block_local_network: false
      network: host
  nonet_cmd:
    bin: /bin/bash
    docker:
      network: none
  zero_port_cmd:
    bin: /bin/bash
    docker:
      forward_host_ports:
        - 0
"#,
    )
    .unwrap();
    assert_eq!(
        resolve_forward_host_ports(&custom_cfg, "default_cmd", &InvocationOverrides::default())
            .unwrap(),
        vec![9931]
    );
    assert_eq!(
        resolve_forward_host_ports(&custom_cfg, "multi_cmd", &InvocationOverrides::default())
            .unwrap(),
        vec![9931, 11434]
    );
    assert!(
        resolve_forward_host_ports(&custom_cfg, "disabled_cmd", &InvocationOverrides::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        resolve_forward_host_ports(&custom_cfg, "hostnet_cmd", &InvocationOverrides::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        resolve_forward_host_ports(&custom_cfg, "nonet_cmd", &InvocationOverrides::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        resolve_forward_host_ports(&custom_cfg, "zero_port_cmd", &InvocationOverrides::default())
            .is_err()
    );

    // Dry-run plan applies `/run/isolate-ports` mount and `port-tunnel.js` startup script.
    let mut overrides = InvocationOverrides::default();
    let dry_plan = plan_host_port_forwarding_dry_run(&[9931], &ctx).unwrap();
    assert_eq!(
        dry_plan.summary_line().as_deref(),
        Some("127.0.0.1:9931 -> host:9931")
    );
    dry_plan.apply_to_overrides(&mut overrides);
    let inv = build_invocation(&cfg, "bash", &[], &overrides, &ctx).unwrap();
    assert!(inv
        .args
        .windows(2)
        .any(|w| w[0] == "-v" && w[1].ends_with(&format!(":{HOST_PORT_SOCKET_CONTAINER_DIR}"))));
    let sh_idx = inv
        .args
        .iter()
        .position(|a| a == "/bin/sh")
        .expect("expected /bin/sh startup wrapper");
    let script = &inv.args[sh_idx + 2];
    assert!(script.contains(HOST_PORT_TUNNEL_SCRIPT_CONTAINER_PATH));
    assert!(script.contains("9931:/run/isolate-ports/9931.sock"));
    assert_eq!(&inv.args[sh_idx + 3..], ["isolate-init", "/bin/bash"]);

    // Verify the generated Dockerfile explicitly installs bash (SHELL=/bin/bash), make, openssh-client, python3, and ripgrep (rg).
    let df = generate_dockerfile("ubuntu:26.04");
    assert!(df.contains("SHELL=/bin/bash"));
    assert!(df.contains("        bash \\\n"));
    assert!(df.contains("bash --version"));
    assert!(df.contains("        make \\\n"));
    assert!(df.contains("make --version"));
    assert!(df.contains("        openssh-client \\\n"));
    assert!(df.contains("ssh -V"));
    assert!(df.contains("        python3 \\\n"));
    assert!(df.contains("python3 --version"));
    assert!(df.contains("        ripgrep \\\n"));
    assert!(df.contains("rg --version"));

    // Port collision between host_port_tunnels and mcp_tunnels is rejected cleanly.
    let collide_overrides = InvocationOverrides {
        mcp_tunnels: vec![McpTunnelSpec {
            local_port: 9931,
            socket_path: PathBuf::from("/run/isolate-mcp/0.sock"),
        }],
        host_port_tunnels: vec![HostPortTunnelSpec {
            local_port: 9931,
            socket_path: PathBuf::from("/run/isolate-ports/9931.sock"),
        }],
        ..InvocationOverrides::default()
    };
    let collide_err = build_invocation(&cfg, "bash", &[], &collide_overrides, &ctx).unwrap_err();
    assert!(collide_err.to_string().contains("9931"));
}

#[test]
fn host_port_forwarding_proxies_live_tcp_traffic_through_unix_socket_and_node_tunnel() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new("fwd-ports-live");
    let (ctx, _home, _agy_bin) = make_ctx(tmp.path(), false);

    // Start a mock host llama-cpp HTTP server on an ephemeral loopback port.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_host_port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_thread = std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_srv.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = incoming else {
                continue;
            };
            if stop_srv.load(Ordering::SeqCst) {
                break;
            }
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /health ") {
                r#"{"status":"ok","server":"llama-cpp"}"#
            } else {
                r#"{"choices":[{"message":{"content":"hello from host llama-cpp"}}]}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    // Also reserve an unused port where nothing is listening to verify lazy dialing.
    let unused_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    // 1. Start host-side port forwarder for both the live mock server and the unused port.
    let staged = prepare_host_port_forwarding(&[mock_host_port, unused_port], &ctx)
        .unwrap()
        .expect("expected staged host port forwards");
    let sock_dir = staged.sockets_dir().to_path_buf();
    assert_eq!(staged.ports(), &[mock_host_port, unused_port]);

    let dir_mode = fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "socket dir must be 0700");

    let host_sock = sock_dir.join(format!("{mock_host_port}.sock"));
    assert!(host_sock.exists());
    let sock_mode = fs::metadata(&host_sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o660, "unix socket must be 0660");

    let script_path = sock_dir.join("port-tunnel.js");
    assert!(script_path.exists());
    let script_mode = fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(script_mode, 0o755, "port-tunnel.js must be 0755");

    // 2. Direct Unix socket connection proxies cleanly to the host TCP server.
    let mut u = UnixStream::connect(&host_sock).unwrap();
    u.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    u.flush().unwrap();
    let mut resp = String::new();
    u.read_to_string(&mut resp).unwrap();
    assert!(
        resp.contains(r#""server":"llama-cpp""#),
        "unexpected direct unix proxy response: {resp}"
    );

    // 3. Connecting to the unused port closes cleanly without crashing the forwarder.
    let unused_sock = sock_dir.join(format!("{unused_port}.sock"));
    let mut u_unused = UnixStream::connect(&unused_sock).unwrap();
    let _ = u_unused.write_all(b"GET /health HTTP/1.1\r\n\r\n");
    let mut unused_resp = Vec::new();
    let _ = u_unused.read_to_end(&mut unused_resp);
    assert!(unused_resp.is_empty());

    // 4. End-to-end test through the container-side `port-tunnel.js` Node script!
    if Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        let ready_file = tmp.path().join("ports.ready");
        let container_listen_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut child = Command::new("node")
            .arg(&script_path)
            .arg(&ready_file)
            .arg(format!("{container_listen_port}:{}", host_sock.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(ready_file.exists(), "port-tunnel.js did not signal ready");

        let mut client = TcpStream::connect(("127.0.0.1", container_listen_port)).unwrap();
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .unwrap();
        client.flush().unwrap();
        let mut tunnel_resp = String::new();
        client.read_to_string(&mut tunnel_resp).unwrap();
        assert!(
            tunnel_resp.contains("hello from host llama-cpp"),
            "unexpected node tunnel response: {tunnel_resp}"
        );

        // Also test half-closed client (`shutdown(Write)` before reading) to verify `allowHalfOpen`.
        let mut half_client = TcpStream::connect(("127.0.0.1", container_listen_port)).unwrap();
        half_client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        half_client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut half_resp = String::new();
        half_client.read_to_string(&mut half_resp).unwrap();
        assert!(
            half_resp.contains(r#""status":"ok""#),
            "half-closed tunnel response failed: {half_resp}"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    // 5. Dropping `StagedHostPortForwards` stops threads and deletes the temporary socket dir.
    drop(staged);
    assert!(
        !sock_dir.exists(),
        "staging socket directory should be removed on drop"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", mock_host_port));
    let _ = srv_thread.join();
}

#[test]
fn cli_e2e_forwards_host_port_9931_across_isolate_agent_swarm_and_review_and_cleans_up() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let tmp = TempDir::new("cli-fwd-ports-e2e");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    fs::write(local_bin.join("agy"), "#!/bin/sh\necho agy\n").unwrap();

    // Initialize a git repository with a swarm.yaml so we can check isolate, agent, swarm, and review.
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join("README.md"), "# port forward test\n").unwrap();
    fs::write(
        repo.join("swarm.yaml"),
        "name: fwd-demo\ncwd: .\ncommdir: ./comms\nprompt: test host llama-cpp\n",
    )
    .unwrap();
    run_git(&["add", "README.md", "swarm.yaml"]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

    let bin = env!("CARGO_BIN_EXE_ai");

    // 1. Default `--dry-run` for `isolate`, `agent`, `swarm`, and `review` all forward port 9931.
    for (label, args) in [
        (
            "isolate",
            vec!["isolate", "--dry-run", repo.to_str().unwrap(), "bash"],
        ),
        (
            "agent",
            vec!["agent", "--dry-run", repo.to_str().unwrap(), "hello"],
        ),
        (
            "swarm",
            vec!["swarm", "--dry-run", repo.to_str().unwrap(), "feature/fwd"],
        ),
        (
            "review",
            vec!["review", "--dry-run", repo.to_str().unwrap()],
        ),
    ] {
        let out = Command::new(bin)
            .env("HOME", &home)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{label} --dry-run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!(":{HOST_PORT_SOCKET_CONTAINER_DIR}")),
            "{label} --dry-run missing {HOST_PORT_SOCKET_CONTAINER_DIR} mount:\n{stdout}"
        );
        assert!(
            stdout.contains("9931:/run/isolate-ports/9931.sock"),
            "{label} --dry-run missing 9931 tunnel spec:\n{stdout}"
        );
        if matches!(label, "swarm" | "review") {
            assert!(
                stdout.contains("# Forwarded host ports: 127.0.0.1:9931 -> host:9931"),
                "{label} --dry-run missing forwarded ports summary:\n{stdout}"
            );
        }
    }

    // 2. `--backend bwrap --dry-run` does not mount `/run/isolate-ports` (shares host network).
    let bwrap_dry = Command::new(bin)
        .env("HOME", &home)
        .args([
            "isolate",
            "--backend",
            "bwrap",
            "--dry-run",
            repo.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(bwrap_dry.status.success());
    assert!(!String::from_utf8_lossy(&bwrap_dry.stdout).contains(HOST_PORT_SOCKET_CONTAINER_DIR));

    // 3. Live `ai isolate` with a mock host HTTP server (on an ephemeral port configured in a
    //    custom isolate.yaml) + fake `docker` that actually dials the mounted host Unix socket
    //    while `ai isolate` is running, then verifies cleanup after exit!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let test_port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_handle = std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_srv.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = incoming else {
                continue;
            };
            if stop_srv.load(Ordering::SeqCst) {
                break;
            }
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = "LLAMA_CPP_HOST_OK";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let custom_cfg = tmp.path().join("custom-isolate.yaml");
    fs::write(
        &custom_cfg,
        format!(
            r#"backend: docker
docker:
  image: isolate
  block_local_network: true
  forward_host_ports:
    - {test_port}
commands:
  bash:
    bin: /bin/bash
"#
        ),
    )
    .unwrap();

    let sock_dir_record = tmp.path().join("recorded-sock-dir.txt");
    let fake_docker_script = format!(
        r#"#!/usr/bin/env node
'use strict';
const fs = require('fs');
const http = require('http');
const path = require('path');

const args = process.argv.slice(2);
if (args[0] === 'image' && args[1] === 'inspect') {{
  process.stdout.write('[{{"Config":{{"Labels":{{"ai.isolate.net_init":"1"}}}}}}]\n');
  process.exit(0);
}}
if (args[0] !== 'run') {{
  process.exit(0);
}}

let hostPortDir = null;
for (let i = 0; i < args.length; i++) {{
  if (args[i] === '-v' && args[i + 1] && args[i + 1].endsWith(':/run/isolate-ports')) {{
    hostPortDir = args[i + 1].slice(0, -':/run/isolate-ports'.length);
  }}
}}
if (!hostPortDir) {{
  process.stderr.write('missing /run/isolate-ports mount\n');
  process.exit(2);
}}
fs.writeFileSync({record:?}, hostPortDir);

const sockPath = path.join(hostPortDir, '{test_port}.sock');
const req = http.request({{ socketPath: sockPath, path: '/health', method: 'GET' }}, (res) => {{
  const chunks = [];
  res.on('data', (c) => chunks.push(c));
  res.on('end', () => {{
    process.stdout.write(Buffer.concat(chunks).toString('utf8'));
    process.exit(0);
  }});
}});
req.on('error', (err) => {{
  process.stderr.write(`socket request failed: ${{err.message}}\n`);
  process.exit(3);
}});
req.end();
"#,
        record = sock_dir_record.display().to_string(),
        test_port = test_port
    );
    let path_env = install_fake_docker(tmp.path(), &fake_docker_script);

    let live_out = Command::new(bin)
        .env("HOME", &home)
        .env("PATH", &path_env)
        .args([
            "isolate",
            "-c",
            custom_cfg.to_str().unwrap(),
            repo.to_str().unwrap(),
            "bash",
        ])
        .output()
        .unwrap();
    assert!(
        live_out.status.success(),
        "live isolate failed: {}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&live_out.stdout),
        "LLAMA_CPP_HOST_OK"
    );

    let recorded_dir = PathBuf::from(fs::read_to_string(&sock_dir_record).unwrap());
    assert!(
        !recorded_dir.exists(),
        "temporary host port socket dir '{}' must be cleaned up after ai isolate exits",
        recorded_dir.display()
    );

    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", test_port));
    let _ = srv_handle.join();
}

#[test]
fn coding_tools_yaml_merges_over_isolate_config_and_validates_errors() {
    let base: Config = serde_yaml::from_str(DEFAULT_CONFIG_YAML).unwrap();
    let base_pi_mounts = base.commands["pi"].mounts.len();
    let base_pi_bin = base.commands["pi"].bin.clone();

    // Empty / comment-only coding_tools.yaml is a no-op overlay.
    let noop = merge_project_config_from_str(
        &base,
        "# just a comment\n",
        Path::new("/proj/coding_tools.yaml"),
    )
    .unwrap();
    assert_eq!(noop.docker, base.docker);
    assert_eq!(noop.commands["pi"].mounts, base.commands["pi"].mounts);
    assert_eq!(
        noop.project_override_path.as_deref(),
        Some(Path::new("/proj/coding_tools.yaml"))
    );

    // Partial override preserves base command fields, appends mounts (replacing same target),
    // merges env, deduplicates passthrough_env, and cumulatively merges list fields while
    // overriding scalars.
    let mut base_with_lists = base.clone();
    base_with_lists.pi.permissions.deny_commands = vec!["sudo *".to_string()];
    base_with_lists.docker.dns = vec!["1.1.1.1".to_string(), "8.8.8.8".to_string()];
    base_with_lists.commands.get_mut("pi").unwrap().env.insert("GLOBAL_KEY".to_string(), "g".to_string());
    base_with_lists.commands.get_mut("pi").unwrap().env.insert("MY_FLAG".to_string(), "0".to_string());

    let raw = r#"
docker:
  shm_size: 1g
  forward_host_ports:
    - 8080
  dns:
    - 9.9.9.9
    - 1.1.1.1
  extra_args:
    - --cpus=2
pi:
  permissions:
    default_project_trust: ask
    deny_commands:
      - "rm -rf /*"
      - "sudo *"
commands:
  pi:
    mounts:
      - source: /host/shared
        target: /mnt/shared
        readonly: true
      - source: /custom/ca.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
    env:
      MY_FLAG: "1"
    passthrough_env:
      - TERM
      - CUSTOM_PROJECT_TOKEN
    args:
      - --verbose
"#;
    let merged = merge_project_config_from_str(
        &base_with_lists,
        raw,
        Path::new("/proj/coding_tools.yaml"),
    )
    .unwrap();
    // Scalar overrides:
    assert_eq!(merged.docker.shm_size.as_deref(), Some("1g"));
    assert_eq!(
        merged.pi.permissions.default_project_trust,
        ai::isolate::config::PiProjectTrust::Ask
    );
    // Cumulative lists (with deduplication):
    assert_eq!(merged.docker.forward_host_ports, vec![9931, 8080]);
    assert_eq!(merged.docker.dns, vec!["1.1.1.1", "8.8.8.8", "9.9.9.9"]);
    assert_eq!(merged.docker.extra_args, vec!["--cpus=2"]);
    assert_eq!(
        merged.pi.permissions.deny_commands,
        vec!["sudo *", "rm -rf /*"]
    );
    assert_eq!(merged.commands["pi"].bin, base_pi_bin);
    assert_eq!(merged.commands["pi"].mounts.len(), base_pi_mounts + 1);
    assert!(merged.commands["pi"]
        .mounts
        .iter()
        .any(|m| m.source == "/host/shared" && m.target.as_deref() == Some("/mnt/shared") && m.readonly));
    assert_eq!(
        merged.commands["pi"]
            .mounts
            .iter()
            .find(|m| m.target.as_deref() == Some("/etc/ssl/certs/ca-certificates.crt"))
            .unwrap()
            .source,
        "/custom/ca.crt"
    );
    // Cumulative env map (project overrides matching keys, preserves global keys):
    assert_eq!(
        merged.commands["pi"].env.get("GLOBAL_KEY").map(String::as_str),
        Some("g")
    );
    assert_eq!(merged.commands["pi"].env.get("MY_FLAG").map(String::as_str), Some("1"));
    assert_eq!(
        merged.commands["pi"]
            .passthrough_env
            .iter()
            .filter(|v| v.as_str() == "TERM")
            .count(),
        1
    );
    assert!(merged.commands["pi"]
        .passthrough_env
        .contains(&"CUSTOM_PROJECT_TOKEN".to_string()));
    assert_eq!(merged.commands["pi"].args, vec!["--verbose"]);

    // New command without `bin` fails with an error mentioning coding_tools.yaml.
    let err = merge_project_config_from_str(
        &base,
        "commands:\n  custom:\n    args: [\"--help\"]\n",
        Path::new("/proj/coding_tools.yaml"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("coding_tools.yaml"));

    // apply_project_config_in_dir is a no-op when coding_tools.yaml is absent.
    let tmp = TempDir::new("coding-tools-absent");
    let unchanged = apply_project_config_in_dir(base.clone(), tmp.path()).unwrap();
    assert_eq!(unchanged.project_override_path, None);
    assert_eq!(unchanged.docker, base.docker);
}

#[test]
fn cli_config_format_mount_and_port_subcommands() {
    let bin = env!("CARGO_BIN_EXE_ai");

    let format_out = Command::new(bin).args(["config", "format"]).output().unwrap();
    assert!(format_out.status.success());
    let format_stdout = String::from_utf8_lossy(&format_out.stdout);
    assert_eq!(format_stdout, format_config_guidance());
    assert!(format_stdout.contains(PROJECT_CONFIG_FILENAME));
    assert!(format_stdout.contains("forward_host_ports"));
    assert!(format_stdout.contains("mounts"));

    let mount_out = Command::new(bin)
        .args(["config", "mount", "/host/my data", "/mnt/data"])
        .output()
        .unwrap();
    assert!(mount_out.status.success());
    let mount_stdout = String::from_utf8_lossy(&mount_out.stdout);
    assert_eq!(
        mount_stdout,
        format_mount_instructions("/host/my data", "/mnt/data")
    );
    assert!(mount_stdout.contains("source: /host/my data"));
    assert!(mount_stdout.contains("target: /mnt/data"));
    assert!(mount_stdout.contains(PROJECT_CONFIG_FILENAME));

    let port_out = Command::new(bin)
        .args(["config", "port", "8080"])
        .output()
        .unwrap();
    assert!(port_out.status.success());
    let port_stdout = String::from_utf8_lossy(&port_out.stdout);
    assert_eq!(port_stdout, format_port_forward_stanza(8080).unwrap());
    assert!(port_stdout.contains("- 9931"));
    assert!(port_stdout.contains("- 8080"));
    assert!(port_stdout.contains(PROJECT_CONFIG_FILENAME));

    let port_9931 = format_port_forward_stanza(9931).unwrap();
    assert_eq!(port_9931.matches("\n    - 9931\n").count(), 1);
    assert!(format_port_forward_stanza(0).is_err());

    let port_zero_out = Command::new(bin).args(["config", "port", "0"]).output().unwrap();
    assert!(!port_zero_out.status.success());
}

#[test]
fn cli_isolate_and_swarm_read_project_coding_tools_yaml() {
    let tmp = TempDir::new("cli-coding-tools-yaml");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let shared_dir = tmp.path().join("shared-data");
    let agy_bin = home.join(".local/bin/agy");
    fs::create_dir_all(agy_bin.parent().unwrap()).unwrap();
    fs::write(&agy_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&shared_dir).unwrap();

    // Initialize a minimal git repo for `ai swarm --dry-run`.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-m", "init"]);

    fs::write(
        repo.join("swarm.yaml"),
        "cwd: .\ncommdir: ../comms\nname: coder\nprompt: do work\n",
    )
    .unwrap();
    fs::write(
        repo.join(PROJECT_CONFIG_FILENAME),
        format!(
            "docker:\n  forward_host_ports:\n    - 9931\n    - 8123\ncommands:\n  bash:\n    mounts:\n      - source: {}\n        target: /mnt/shared\n        readonly: true\n  agy:\n    mounts:\n      - source: {}\n        target: /mnt/shared\n        readonly: true\n",
            shared_dir.display(),
            shared_dir.display()
        ),
    )
    .unwrap();

    let cfg_path = default_config_path(&home);
    ensure_default_config(&cfg_path).unwrap();

    let bin = env!("CARGO_BIN_EXE_ai");
    let iso_out = Command::new(bin)
        .env("HOME", &home)
        .args(["isolate", "--dry-run", repo.to_str().unwrap(), "bash"])
        .output()
        .unwrap();
    assert!(
        iso_out.status.success(),
        "ai isolate --dry-run failed: {}",
        String::from_utf8_lossy(&iso_out.stderr)
    );
    let iso_stdout = String::from_utf8_lossy(&iso_out.stdout);
    assert!(
        iso_stdout.contains(&format!("{}:/mnt/shared:ro", shared_dir.display())),
        "expected coding_tools.yaml mount in isolate output:\n{iso_stdout}"
    );
    assert!(
        iso_stdout.contains("8123:/run/isolate-ports/8123.sock"),
        "expected coding_tools.yaml forwarded port 8123 in isolate output:\n{iso_stdout}"
    );

    let swarm_out = Command::new(bin)
        .env("HOME", &home)
        .args(["swarm", "--dry-run", repo.to_str().unwrap(), "feat"])
        .output()
        .unwrap();
    assert!(
        swarm_out.status.success(),
        "ai swarm --dry-run failed: {}",
        String::from_utf8_lossy(&swarm_out.stderr)
    );
    let swarm_stdout = String::from_utf8_lossy(&swarm_out.stdout);
    assert!(
        swarm_stdout.contains(&format!("{}:/mnt/shared:ro", shared_dir.display())),
        "expected coding_tools.yaml mount in swarm output:\n{swarm_stdout}"
    );
    assert!(
        swarm_stdout.contains("8123:/run/isolate-ports/8123.sock"),
        "expected coding_tools.yaml forwarded port 8123 in swarm output:\n{swarm_stdout}"
    );
}
