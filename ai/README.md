# ai

CLI toolkit for AI workflows, including running configured CLI commands inside an isolated container (`ai isolate`) and running an autonomous coding agent loop inside that same container (`ai agent`).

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

## `ai agent`

Runs an AI coding agent autonomously inside the same isolated container that `ai isolate` builds for `<CWD>` and `<COMMAND>`, iterating until the agent reports that `<PROMPT>` is complete and preparing a single working-tree change with a git commit message ready for user approval.

Currently only `agy` is supported as `<COMMAND>` (using `bash` or other commands exits with an error).

### Usage

```bash
ai agent <CWD> <COMMAND> <PROMPT>
ai agent . agy "Add unit tests for config parsing"
ai agent /path/to/project agy "Fix the login redirect bug"
ai agent --max-iterations 5 . agy "Refactor runner error handling"
ai agent --dry-run . agy "Add a README"
ai agent --no-prompt . agy "Update dependencies"
ai agent --log-file /tmp/agent.log . agy "Investigate flaky test"
ai agent --ubuntu 24.04 . agy "Fix clippy warnings"
ai agent --backend bwrap . agy "Improve CLI help text"
```

### How it works

1. Reuses `~/.config/ai/isolate.yaml` and `ai isolate`'s exact container isolation (tmpfs `$HOME`, staged config copies, `<CWD>` mount, `--ubuntu`, `--backend`, `--config`).
2. Invokes `agy` non-interactively (`--dangerously-skip-permissions --output-format text --print <prompt>`) in a loop up to `--max-iterations` (default: 10), feeding host-side `git status` / `git diff --stat` and the previous iteration's summary/next steps into each subsequent iteration.
3. Outputs a live per-iteration activity log to `stderr` (and optionally to `--log-file <PATH>`) showing each iteration's focus, streamed agent narrative output, elapsed time, what the agent did, working-tree changes, and next steps.
4. Instructs the agent not to commit or push, leaving a single cohesive change in the working tree and emitting a structured `<ai_agent_status>` block with `<done>true</done>` and `<commit_message>...</commit_message>`.
5. On completion, displays the working-tree diff summary and prepared commit message, saves the message to `<git-dir>/AI_AGENT_COMMIT_MSG`, and (in an interactive terminal without `--no-prompt`) asks for approval before staging and committing under `<CWD>`. Declining leaves the change in the working tree along with the exact `git commit -F` command.
