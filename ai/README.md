# ai

CLI toolkit for AI workflows, including running configured CLI commands inside an isolated container (`ai isolate`), running a single autonomous coding agent in a directory (`ai agent`), running an autonomous coding agent swarm (`ai swarm`), and running isolated read-only code reviews (`ai review`).

## Build

```bash
cargo build --release
```

The compiled binary is at `target/release/ai`.

## `ai build` and `ai rebuild`

Before running `ai isolate`, `ai agent`, `ai swarm`, or `ai review` with the default Docker backend, build the local `isolate` Docker image:

```bash
ai build
ai build --ubuntu 24.04
ai build --dry-run
ai rebuild
ai rebuild --ubuntu 26.04
```

- `ai build` creates the `isolate` Docker image from `ubuntu:<VERSION>` (default: `26.04`) with up-to-date `node`/`npm`, `bun`/`bunx`, Rust (`rustc`, `cargo`, `rustfmt`, `clippy`) toolchains, the `/usr/local/sbin/isolate-net-init` firewall helper, and the inter-agent communication server (`/usr/local/sbin/isolate-comms-server`) + CLI (`/usr/local/bin/comms`) pre-installed. If the `isolate` image already exists, `ai build` skips rebuilding and advises running `ai rebuild`.
- `ai rebuild` forcibly rebuilds the `isolate` image from scratch (`docker build --no-cache --pull -t isolate -`), pulling the latest Ubuntu base image and installing fresh toolchains.
- If `ai isolate`, `ai agent`, `ai swarm`, or `ai review` is run with the Docker backend before the `isolate` image exists (or if an older `isolate` image lacks local-network isolation or the communication server), it exits with an error advising you to run `ai build` or `ai rebuild`. If a configured non-`isolate` image lacks `/usr/local/sbin/isolate-net-init` (for example, from an older `~/.config/ai/isolate.yaml`), it exits with an error suggesting you delete the old config file and try again (without deleting it automatically).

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
- When running `agy` (via `ai isolate`, `ai agent`, `ai swarm`, or `ai review`), the container receives an ephemeral writable `$HOME` (`tmpfs`), and host config/credentials (`~/.gemini/config`, `~/.gemini/antigravity-cli`, `~/.config/antigravity`, `~/.config/gcloud/application_default_credentials.json`, plus `GEMINI_API_KEY` / `GOOGLE_API_KEY` / `AGY_ADC_AUTH` / `GOOGLE_APPLICATION_CREDENTIALS`) are staged read-only and copied into `$HOME` at container startup so `agy` cannot modify the host home directory directly. If the host stores `agy`'s OAuth token in the Linux Secret Service keyring (GNOME Keyring / KWallet) rather than on disk, `ai` automatically extracts it on the host into a temporary `0600` file under `$XDG_RUNTIME_DIR` (cleaned up on exit) and copies it into the container's `~/.gemini/antigravity-cli/` at startup.
- On Ubuntu 24.04+, `bwrap` may fail if `kernel.apparmor_restrict_unprivileged_userns=1` is active; `docker` is the default backend for this reason.

## `ai agent`

Runs a single AI coding agent autonomously inside an isolated container directly against a target directory, without needing a project YAML file or communication server.

Currently only `agy` is supported as an agent command (the default; passing `--command bash` or another command exits with an error).

### Usage

```bash
ai agent [OPTIONS] <DIR> <PROMPT...>
ai agent . "Add unit tests for the parser"
ai agent /path/to/repo fix the login bug
ai agent --command agy --max-iterations 5 . "Refactor error handling"
ai agent --readonly . "Audit error handling and summarize findings"
ai agent --dry-run . "Add unit tests"
ai agent --no-prompt --log-file /tmp/agent.log . "Add unit tests"
ai agent --backend bwrap . "Add unit tests"
```

### How it works

1. Reuses `~/.config/ai/isolate.yaml` and `ai isolate`'s container isolation (`isolate` Docker image, tmpfs `$HOME`, staged config/credential copies, `<DIR>` mount, `--readonly`, `--backend`, `--config`).
2. Runs `agy` non-interactively (`--dangerously-skip-permissions --output-format text --print <prompt>`) up to `--max-iterations` (default: 10), feeding host-side `git status` / `git diff --stat` and prior summaries into each iteration.
3. Streams a live per-iteration activity log prefixed with `[ai agent]` to `stderr` (and optionally `--log-file <PATH>`).
4. Displays the working-tree diff summary and prepared commit message, saves the message to `<git-dir>/AI_AGENT_COMMIT_MSG`, and (in an interactive terminal without `--no-prompt`) asks for approval before staging and committing under `<DIR>`.

## `ai project new`

Creates a default project YAML file defining `name`, `cwd`, `commdir`, optional `branch`, `prompt`, and an `agents` composition stanza for use with `ai swarm` and `ai review`:

```bash
ai project new <FILENAME>
ai project new project.yaml
ai project new my-project.yaml
ai project new --cwd /path/to/repo --commdir /tmp/comms --name coder-1 --branch feature/widgets --prompt "Add tests" coder.yaml
ai project new --force project.yaml
```

Example generated `project.yaml`:

```yaml
# AI project configuration
# Run with: ai swarm <this-file>   or   ai review <this-file>

name: my-project
cwd: .
commdir: ./comms
# branch: swarm/output  # Optional: git branch to merge completed swarm work into (created if missing)
prompt: |
  Describe the task for the agent here.

# Agent composition: define the mix of agents and instance counts to run.
# Remove or leave empty to run a single agent using the top-level name and prompt.
agents:
  - name: coder
    count: 1
    command: agy
    prompt: |
      Implement the requested changes cleanly with tests, and coordinate with teammates via the comms server.
  - name: reviewer
    count: 1
    command: agy
    readonly: true
    prompt: |
      Review teammate changes for style, logic, and security issues and share feedback via the comms server.
```

- Relative `cwd` and `commdir` paths are resolved relative to the directory containing the project YAML file, and `~` is expanded to `$HOME`.
- Optional `branch`: target git branch name into which `ai swarm` merges completed agent branches when the swarm finishes (created from the swarm's base commit if it does not yet exist; overridable via `ai swarm --branch <BRANCH>`).
- If `name` is omitted in a hand-written YAML file, it defaults to a sanitized form of the file stem (or parent directory for `project.yaml`).
- Each entry in `agents:` supports:
  - `name`: role base name (`count: 1` runs as `<name>`; `count > 1` spawns `<name>-1`, `<name>-2`, ..., `<name>-<count>` concurrently).
  - `count`: number of instances of this agent to launch (default: `1`).
  - `command`: agent command to run (default: `agy`).
  - `prompt`: role-specific prompt (combined with the top-level `prompt` when both are set).
  - `readonly`: mount `cwd` read-only for this role (default: `false`).
  - `max_iterations`: optional per-role override of `--max-iterations`.
- Omitting `agents:` (or setting `agents: []`) runs a single agent using the top-level `name` and `prompt`.
- `ai project new` refuses to overwrite an existing file unless `--force` is passed.

## `ai swarm`

Runs a swarm of one or more AI coding agents autonomously inside isolated containers built from `~/.config/ai/isolate.yaml` for the project's `cwd`, coordinating code changes via per-agent git worktrees/branches (sharing the repository's `.git` object store) and routing inter-agent messages through a dedicated containerized communication server that logs every message to `commdir`.

`cwd` **must** be inside a git repository with at least one commit; `ai swarm` exits with an error if it is not. Currently only `agy` is supported as an agent command (using `bash` or other commands exits with an error).

### Usage

```bash
ai swarm <PROJECT> [COMMAND] [PROMPT...]
ai swarm project.yaml
ai swarm project.yaml agy
ai swarm project.yaml agy "Override shared project prompt on the command line"
ai swarm --name coder-2 solo-project.yaml
ai swarm --branch feature/widgets project.yaml
ai swarm --max-iterations 5 project.yaml
ai swarm --dry-run project.yaml
ai swarm --no-prompt project.yaml
ai swarm --log-file /tmp/swarm.log project.yaml
ai swarm --backend bwrap project.yaml
```

### How it works

1. Loads `cwd`, `commdir`, `prompt` (overridable with trailing `[PROMPT...]`), and the `agents:` composition stanza from `<PROJECT>` (falling back to single-agent mode if `agents:` is empty).
2. Validates that `cwd` is inside a git repository with at least one commit (exiting with an error otherwise) and creates an isolated temporary git worktree + branch (`swarm/<run-id>/<agent-name>`) branched from `HEAD` for each writable agent while mounting the repository read-only for `readonly: true` agents.
3. Starts a dedicated, network-isolated (`--network none` / `--unshare-net`) communication server container (`/usr/local/sbin/isolate-comms-server`) that mounts `commdir` read-write at `/comms` and listens on a private Unix domain socket (`/run/isolate-comms/comms.sock`).
4. Reuses `~/.config/ai/isolate.yaml` and `ai isolate`'s container isolation (`isolate` Docker image, tmpfs `$HOME`, staged config/credential copies, `--backend`, `--config`). Writable agents mount their isolated worktree plus the shared `.git` directory so commits made on one agent's branch are immediately visible to teammates via `git log`, `git diff`, `git cherry-pick`, and `git merge`. Agent containers mount **only** `/run/isolate-comms` (never `commdir` directly), so all inter-agent communication flows through the comms server, is echoed live to the console (`stderr` and `--log-file` if set), and is automatically logged to `commdir` as `<date>_<time>_<agent_name>.txt`.
5. Tells each agent its name, its branch, its teammates' branches, and how to coordinate via `git` and the built-in `comms` CLI (`comms announce`, `comms send [--to <agent>] [--reply-to <id>]`, `comms list`, `comms who`).
6. Runs all expanded agent instances concurrently, invoking `agy` non-interactively (`--dangerously-skip-permissions --output-format text --print <prompt>`) up to `max_iterations` (default: 10), feeding host-side worktree `git status` / `git diff --stat` and prior summaries into each iteration.
7. Streams a live per-iteration activity log to `stderr` (and optionally `--log-file <PATH>`), prefixed with `[ai swarm:<name>]` for multi-agent swarms.
8. Stops the communication server cleanly once all agents finish, auto-commits any leftover uncommitted edits in writable worktrees onto their branches, and removes the temporary worktrees (pruning empty branches with no commits).
9. If `branch` is configured in `<PROJECT>` (or passed via `--branch <BRANCH>`) and all agents succeeded with at least one commit, merges the completed agent branches into that target branch inside a temporary merge worktree (creating the target branch from the swarm base commit if it does not yet exist):
   - Attempts a fast host-side `git merge` for each branch first.
   - If a merge conflict occurs, launches an isolated merge-resolution agent in the merge worktree to resolve conflicts, verify, and complete the merge commit.
   - Once every branch is cleanly merged, updates (or creates) the target branch atomically and deletes the temporary `swarm/<run-id>/<agent>` branches. If any agent or merge fails, the target branch is left untouched and all committed `swarm/<run-id>/<agent>` branches are preserved.
   - If no target `branch` is configured, prints a summary of kept agent branches with ready-to-run `git diff` and `git merge` commands.

## `ai review`

Invokes the `agy` agent inside the same isolated container infrastructure used by `ai swarm` to perform a code review for **style, logic, and security** issues, with the project's `cwd` mounted **read-only** so the reviewer cannot modify your working tree and connected to the containerized communication server so all reviewer messages are logged to `commdir`.

### Usage

```bash
ai review <PROJECT> [FOCUS...]
ai review project.yaml
ai review --name reviewer-1 project.yaml
ai review --base main project.yaml
ai review --base HEAD~1 project.yaml "focus on concurrency and error handling"
ai review --dry-run project.yaml
ai review --output review.md --log-file review.log project.yaml
ai review --backend bwrap project.yaml
```

### How it works

1. Loads `cwd`, `commdir`, `name` (overridable with `--name`), and optional `prompt` (used as default review focus unless overridden by `[FOCUS...]`) from `<PROJECT>`.
2. Starts the containerized communication server (`commdir` mounted at `/comms` inside the server container only) and mounts `/run/isolate-comms` into the reviewer container while mounting `cwd` read-only (`-v <cwd>:<cwd>:ro` for Docker, `--ro-bind` for `bwrap`).
3. Automatically detects what to review on the host:
   - With `--base <REF>`: reviews committed and uncommitted changes since `<REF>` (using `git merge-base <REF> HEAD` when available).
   - Without `--base`: reviews uncommitted working tree changes if dirty, the latest commit (`HEAD`) if the working tree is clean, or the directory directly if not in a git repository.
4. Streams live per-iteration progress to `stderr` (and optionally `--log-file <PATH>`) while iterating up to `--max-iterations` (default: 3) until the reviewer emits a structured `<ai_review_status>` block with `<done>true</done>`, `<verdict>` (`approve`, `comment`, or `request_changes`), `<summary>`, and style/logic/security `<findings>`.
5. Stops the communication server, prints the formatted review report to `stdout`, and optionally saves it to `--output <PATH>`.
