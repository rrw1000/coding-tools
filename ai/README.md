# ai

CLI toolkit for AI workflows, including running configured CLI commands inside an isolated container (`ai isolate`), running an autonomous coding agent loop (`ai agent`), and running isolated read-only code reviews (`ai review`).

## Build

```bash
cargo build --release
```

The compiled binary is at `target/release/ai`.

## `ai build` and `ai rebuild`

Before running `ai isolate` or `ai agent` with the default Docker backend, build the local `isolate` Docker image:

```bash
ai build
ai build --ubuntu 24.04
ai build --dry-run
ai rebuild
ai rebuild --ubuntu 26.04
```

- `ai build` creates the `isolate` Docker image from `ubuntu:<VERSION>` (default: `26.04`) with up-to-date `node`/`npm`, `bun`/`bunx`, Rust (`rustc`, `cargo`, `rustfmt`, `clippy`) toolchains, and the `/usr/local/sbin/isolate-net-init` firewall helper pre-installed. If the `isolate` image already exists, `ai build` skips rebuilding and advises running `ai rebuild`.
- `ai rebuild` forcibly rebuilds the `isolate` image from scratch (`docker build --no-cache --pull -t isolate -`), pulling the latest Ubuntu base image and installing fresh toolchains.
- If `ai isolate` or `ai agent` is run with the Docker backend before the `isolate` image exists (or if an older `isolate` image lacks local-network isolation support), it exits with an error advising you to run `ai build` or `ai rebuild`. If a configured non-`isolate` image lacks `/usr/local/sbin/isolate-net-init` (for example, from an older `~/.config/ai/isolate.yaml`), it exits with an error suggesting you delete the old config file and try again (without deleting it automatically).

## `ai isolate`

### Configuration

Configuration lives at `~/.config/ai/isolate.yaml` (override with `-c` / `--config`).
On first start, if `~/.config/ai/isolate.yaml` does not already exist, `ai isolate` writes the default configuration shown below.

Example / default configuration:

```yaml
backend: docker

docker:
  image: isolate
  block_local_network: true
  dns:
    - 1.1.1.1
    - 8.8.8.8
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
ai isolate --backend bwrap --dry-run . agy
```

Notes:
- Arguments after `<COMMAND>` are passed verbatim to `<COMMAND>` (including `--help` and `--version`).
- By default (`docker.block_local_network: true`), containers run `/usr/local/sbin/isolate-net-init` inside the container's network namespace to block outbound connections to the host machine and all local/private/link-local/CGNAT/multicast networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `169.254.0.0/16`, `fc00::/7`, `fe80::/10`, Docker bridge subnets/gateways, and any public IPs assigned directly to the host) while allowing public internet access and using public DNS (`1.1.1.1`, `8.8.8.8`), then drop all privileges and capabilities via `setpriv` before `exec`ing `<COMMAND>`. If firewall setup fails, container startup fails closed.
- When running `agy` (via `ai isolate`, `ai agent`, or `ai review`), the container receives an ephemeral writable `$HOME` (`tmpfs`), and host config/credentials (`~/.gemini/config`, `~/.gemini/antigravity-cli`, `~/.config/antigravity`, `~/.config/gcloud/application_default_credentials.json`, plus `GEMINI_API_KEY` / `GOOGLE_API_KEY` / `AGY_ADC_AUTH` / `GOOGLE_APPLICATION_CREDENTIALS`) are staged read-only and copied into `$HOME` at container startup so `agy` cannot modify the host home directory directly. If the host stores `agy`'s OAuth token in the Linux Secret Service keyring (GNOME Keyring / KWallet) rather than on disk, `ai` automatically extracts it on the host into a temporary `0600` file under `$XDG_RUNTIME_DIR` (cleaned up on exit) and copies it into the container's `~/.gemini/antigravity-cli/` at startup.
- On Ubuntu 24.04+, `bwrap` may fail if `kernel.apparmor_restrict_unprivileged_userns=1` is active; `docker` is the default backend for this reason.

## `ai agent`

Runs an AI coding agent autonomously inside the same isolated container that `ai isolate` builds for `<CWD>` and `<COMMAND>`, iterating until the agent reports that `<PROMPT>` is complete and preparing a single working-tree change with a git commit message ready for user approval.

Currently only `agy` is supported as `<COMMAND>` (using `bash` or other commands exits with an error).

### Usage

```bash
ai agent <CWD> <COMMDIR> <NAME> <COMMAND> <PROMPT>
ai agent . ./comms coder-1 agy "Add unit tests for config parsing"
ai agent /path/to/project /tmp/comms worker-a agy "Fix the login redirect bug"
ai agent --max-iterations 5 . ./comms refactorer agy "Refactor runner error handling"
ai agent --dry-run . ./comms docs-agent agy "Add a README"
ai agent --no-prompt . ./comms deps-agent agy "Update dependencies"
ai agent --log-file /tmp/agent.log . ./comms debugger agy "Investigate flaky test"
ai agent --backend bwrap . ./comms cli-agent agy "Improve CLI help text"
```

### How it works

1. Reuses `~/.config/ai/isolate.yaml` and `ai isolate`'s exact container isolation (`isolate` Docker image, tmpfs `$HOME`, staged config copies, `<CWD>` mount, `--backend`, `--config`), and mounts `<COMMDIR>` read-write as `/comms` (creating it on execution if missing).
2. Tells the agent its `<NAME>` and that it can drop files named `<date>_<time>_<NAME>.txt` into `/comms` (referencing other files in `/comms` as needed) to announce its existence and communicate with other agents.
3. Invokes `agy` non-interactively (`--dangerously-skip-permissions --add-dir /comms --output-format text --print <prompt>`) in a loop up to `--max-iterations` (default: 10), feeding host-side `git status` / `git diff --stat` and the previous iteration's summary/next steps into each subsequent iteration.
4. Outputs a live per-iteration activity log to `stderr` (and optionally to `--log-file <PATH>`) showing each iteration's focus, streamed agent narrative output, elapsed time, what the agent did, working-tree changes, and next steps.
5. Instructs the agent not to commit or push, leaving a single cohesive change in the working tree and emitting a structured `<ai_agent_status>` block with `<done>true</done>` and `<commit_message>...</commit_message>`.
6. On completion, displays the working-tree diff summary and prepared commit message, saves the message to `<git-dir>/AI_AGENT_COMMIT_MSG`, and (in an interactive terminal without `--no-prompt`) asks for approval before staging and committing under `<CWD>`. Declining leaves the change in the working tree along with the exact `git commit -F` command.

## `ai review`

Invokes the `agy` agent inside the same isolated container infrastructure used by `ai agent` to perform a code review for **style, logic, and security** issues, with `<CWD>` mounted **read-only** so the reviewer cannot modify your working tree and `<COMMDIR>` mounted **read-write** at `/comms` for inter-agent communication.

### Usage

```bash
ai review <CWD> <COMMDIR> <NAME> [FOCUS...]
ai review . ./comms reviewer-1
ai review --base main . ./comms pr-reviewer
ai review --base HEAD~1 . ./comms sec-reviewer "focus on concurrency and error handling"
ai review --dry-run . ./comms reviewer-1
ai review --output review.md --log-file review.log . ./comms reviewer-1
ai review --backend bwrap . ./comms reviewer-1
```

### How it works

1. Reuses `~/.config/ai/isolate.yaml`, pre-flight Docker image checks, tmpfs `$HOME`, staged config copies, and `agy` non-interactive invocation from `ai agent`, overriding `<CWD>` access to `read_only` (`-v <CWD>:<CWD>:ro` for Docker, `--ro-bind` for `bwrap`) while mounting `<COMMDIR>` read-write as `/comms` and telling the reviewer its `<NAME>` and the `<date>_<time>_<NAME>.txt` naming convention.
2. Automatically detects what to review on the host:
   - With `--base <REF>`: reviews committed and uncommitted changes since `<REF>` (using `git merge-base <REF> HEAD` when available).
   - Without `--base`: reviews uncommitted working tree changes if dirty, the latest commit (`HEAD`) if the working tree is clean, or the directory directly if not in a git repository.
3. Streams live per-iteration progress to `stderr` (and optionally `--log-file <PATH>`) while iterating up to `--max-iterations` (default: 3) until the reviewer emits a structured `<ai_review_status>` block with `<done>true</done>`, `<verdict>` (`approve`, `comment`, or `request_changes`), `<summary>`, and style/logic/security `<findings>`.
4. Prints the formatted review report to `stdout` and optionally saves it to `--output <PATH>`.
