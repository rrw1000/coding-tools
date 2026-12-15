# isolate

Run configured CLI commands inside an isolated container restricted to a target directory.

## Build

```bash
cargo build --release
```

The compiled binary is at `target/release/isolate`.

## Configuration

Configuration lives at `~/.config/isolate/isolate.yaml` (override with `-c` / `--config`).
On first start, if `~/.config/isolate/isolate.yaml` does not already exist, `isolate` writes the default configuration shown below.

Example / default configuration:

```yaml
backend: docker

docker:
  image: ubuntu:24.04
  cap_drop_all: true
  no_new_privileges: true
  read_only_rootfs: false

bwrap:
  share_net: true

commands:
  agy:
    bin: ~/.local/bin/agy
    workdir_access: read_write
    mounts:
      - source: ~/.gemini/antigravity-cli
        target: ~/.gemini/antigravity-cli
        readonly: false
        create_if_missing: true
      - source: ~/.config/antigravity
        target: ~/.config/antigravity
        readonly: false
        create_if_missing: true
      - source: /etc/ssl/certs/ca-certificates.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
        optional: true
    passthrough_env:
      - TERM
      - COLORTERM
      - LANG
      - LC_ALL
  bash:
    bin: /bin/bash
    workdir_access: read_write
    mounts:
      - source: ~/.gemini/antigravity-cli
        target: ~/.gemini/antigravity-cli
        readonly: false
        create_if_missing: true
      - source: ~/.config/antigravity
        target: ~/.config/antigravity
        readonly: false
        create_if_missing: true
      - source: /etc/ssl/certs/ca-certificates.crt
        target: /etc/ssl/certs/ca-certificates.crt
        readonly: true
        optional: true
    passthrough_env:
      - TERM
      - COLORTERM
      - LANG
      - LC_ALL
```

## Usage

```bash
isolate <DIR> <COMMAND> [ARGS...]
isolate . agy [ARGS...]
isolate /path/to/project bash [ARGS...]
isolate --list
isolate --dry-run . agy --help
isolate --backend bwrap --dry-run . agy
```

Notes:
- Arguments after `<COMMAND>` are passed verbatim to `<COMMAND>` (including `--help` and `--version`).
- On Ubuntu 24.04+, `bwrap` may fail if `kernel.apparmor_restrict_unprivileged_userns=1` is active; `docker` is the default backend for this reason.
