# ai

CLI toolkit for AI workflows, including running configured CLI commands inside an isolated container restricted to a target directory (`ai isolate`).

## Build

```bash
cargo build --release
```

The compiled binary is at `target/release/ai`.

## `ai isolate`

### Configuration

Configuration lives at `~/.config/ai/isolate.yaml` (override with `-c` / `--config`).
On first start, if `~/.config/ai/isolate.yaml` does not already exist, `ai isolate` writes the default configuration shown below.

Example / default configuration:

```yaml
backend: docker

docker:
  image: ubuntu:26.04
  cap_drop_all: true
  no_new_privileges: true
  read_only_rootfs: false

bwrap:
  share_net: true

commands:
  agy:
    bin: ~/.local/bin/agy
    workdir_access: read_write
    writable_home: true
    mounts:
      - source: ~/.gemini/config
        target: ~/.gemini/config
        copy: true
        optional: true
      - source: ~/.gemini/antigravity-cli
        target: ~/.gemini/antigravity-cli
        copy: true
        optional: true
      - source: ~/.config/antigravity
        target: ~/.config/antigravity
        copy: true
        optional: true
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

### Usage

```bash
ai isolate <DIR> <COMMAND> [ARGS...]
ai isolate . agy [ARGS...]
ai isolate /path/to/project bash [ARGS...]
ai isolate --list
ai isolate --dry-run . agy --help
ai isolate --ubuntu 24.04 --dry-run . bash
ai isolate --backend bwrap --dry-run . agy
```

Notes:
- Arguments after `<COMMAND>` are passed verbatim to `<COMMAND>` (including `--help` and `--version`).
- When running `agy`, the container receives an ephemeral writable `$HOME` (`tmpfs`), and host config (including `~/.gemini/config`) is mounted read-only and copied into `$HOME` at container startup so `agy` cannot modify the host home directory directly.
- On Ubuntu 24.04+, `bwrap` may fail if `kernel.apparmor_restrict_unprivileged_userns=1` is active; `docker` is the default backend for this reason.
