use isolate::config::{
    default_config_path, expand_env_template, expand_tilde, load_config, resolve_host_binary,
    BackendKind, Config,
};
use isolate::runner::{build_invocation, HostContext};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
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
        expand_tilde("~/.config/isolate/isolate.yaml", home),
        PathBuf::from("/home/alice/.config/isolate/isolate.yaml")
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
        PathBuf::from("/home/rrw/.config/isolate/isolate.yaml")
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
  agy:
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
        "agy",
        &["-p".to_string(), "hello world".to_string()],
        None,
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

    let bin_mount = format!("{}:/usr/local/bin/agy:ro", fs::canonicalize(&agy_bin).unwrap().display());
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
        ["ubuntu:24.04", "/usr/local/bin/agy", "--sandbox", "-p", "hello world"]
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

    let docker_inv = build_invocation(&cfg, "agy", &[], None, &ctx).unwrap();
    assert!(!docker_inv.args.contains(&"-t".to_string()));
    let ro_cwd = format!("{}:{}:ro", ctx.cwd.display(), ctx.cwd.display());
    assert!(docker_inv.args.windows(2).any(|w| w == ["-v", &ro_cwd]));

    let bwrap_inv = build_invocation(&cfg, "agy", &["--help".to_string()], Some(BackendKind::Bwrap), &ctx).unwrap();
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

    let unknown = build_invocation(&cfg, "bash", &[], None, &ctx).unwrap_err();
    assert!(unknown.to_string().contains("available: agy"));

    let missing_mount = build_invocation(&cfg, "agy", &[], None, &ctx).unwrap_err();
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
    let inv = build_invocation(&cfg, "bash", &[], None, &ctx).unwrap();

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
