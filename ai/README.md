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

- `ai build` creates the `isolate` Docker image from `ubuntu:<VERSION>` (default: `26.04`) with up-to-date `node`/`npm`, `bun`/`bunx`, Rust (`rustc`, `cargo`, `rustfmt`, `clippy`) toolchains, captive Chromium + Playwright (`playwright`, `@playwright/test`, `chromium`/`google-chrome` wrapper, `/usr/local/bin/webcheck`, ImageMagick, `xvfb`, fonts, `jq`) for visual web-app verification, the `/usr/local/sbin/isolate-net-init` firewall helper, and the inter-agent communication server (`/usr/local/sbin/isolate-comms-server`) + CLI (`/usr/local/bin/comms`) pre-installed. If the `isolate` image already exists, `ai build` skips rebuilding and advises running `ai rebuild`.
- `ai rebuild` forcibly rebuilds the `isolate` image from scratch (`docker build --no-cache --pull -t isolate -`), pulling the latest Ubuntu base image and installing fresh toolchains and captive browser binaries.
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
  shm_size: 512m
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
- **Visual web-app verification inside the container**: The `isolate` image pre-installs Playwright (`playwright` and `@playwright/test` globally with `NODE_PATH=/usr/local/lib/node_modules`), a captive Chromium browser (`PLAYWRIGHT_BROWSERS_PATH=/usr/local/share/ms-playwright`, wrapped for `--cap-drop=ALL --security-opt=no-new-privileges:true` and aliased at `chromium` / `google-chrome` / `chrome` with `CHROME_BIN` and `PUPPETEER_EXECUTABLE_PATH`), `docker.shm_size: 512m`, fonts (`fonts-liberation`, `fonts-dejavu-core`, `fonts-noto-color-emoji`), ImageMagick (`compare`, `identify`), `xvfb-run`, `jq`, and the `/usr/local/bin/webcheck` helper (`webcheck capture`, `webcheck diff`, `webcheck doctor`). Loopback (`127.0.0.1`/`localhost`) inside the container is allowed while host/LAN access remains blocked, so agents can start local dev servers or serve static directories, capture desktop/mobile screenshots, inspect console/network/broken-image/overflow errors, and view screenshots directly.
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
2. Runs `agy` non-interactively (`--dangerously-skip-permissions --output-format stream-json --print <prompt>`) up to `--max-iterations` (default: 10), feeding host-side `git status` / `git diff --stat` and prior summaries into each iteration.
3. Streams a live per-iteration activity log prefixed with `[ai agent]` to `stderr` (and optionally `--log-file <PATH>`), including per-invocation token usage (`input`, `output`, `thinking`, `cache_read`, and `total` tokens).
4. Displays the working-tree diff summary and prepared commit message, saves the message to `<git-dir>/AI_AGENT_COMMIT_MSG`, and (in an interactive terminal without `--no-prompt`) asks for approval before staging and committing under `<DIR>`.

## `ai project new`

Creates a default project YAML file defining `name`, `cwd`, `commdir`, `branch` (default: `main`), `prompt`, `limits`, `coordinator`, and an `agents` composition stanza for use with `ai swarm` and `ai review`:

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
branch: main
prompt: |
  Describe the task for the agent here.

# Swarm limits (communicated to the coordinator and enforced programmatically):
limits:
  max_concurrent_agents: 2
  max_total_agents: 6

# Coordinator agent responsible for orchestrating worker roles:
coordinator:
  name: coordinator
  command: agy
  max_iterations: 20
  prompt: |
    Break down the project goal, launch coder and reviewer workers within limits, track progress via comms and git, and finish once changes are verified.

# Agent composition: define worker roles and per-role limits managed by the coordinator.
# `count` caps concurrent instances of each role; optional `max_total` caps total starts.
# Remove or leave empty to run a single worker role using the top-level name and prompt.
agents:
  - name: coder
    count: 1
    # max_total: 4
    command: agy
    prompt: |
      Implement the requested changes cleanly with tests, and coordinate with teammates via the comms server.
  - name: reviewer
    count: 1
    # max_total: 2
    command: agy
    readonly: true
    prompt: |
      Review teammate changes for style, logic, and security issues and share feedback via the comms server.
```

- Relative `cwd` and `commdir` paths are resolved relative to the directory containing the project YAML file, and `~` is expanded to `$HOME`.
- `branch`: target git branch name into which `ai swarm` merges completed worker branches when the swarm finishes (defaults to `main` in newly created templates; created from the swarm's base commit if it does not yet exist; remove/omit to keep per-agent `swarm/*` branches unmerged, or override via `ai swarm --branch <BRANCH>`).
- Optional `limits:` stanza (communicated to the coordinator and enforced programmatically by the host orchestrator independent of the coordinator):
  - `max_concurrent_agents`: maximum number of worker agents allowed to run simultaneously across all roles (defaults to the sum of per-role `count` limits).
  - `max_total_agents`: optional maximum total number of worker agent starts allowed across the entire swarm run.
- Optional `coordinator:` stanza:
  - `name`: coordinator agent name (default: `coordinator`; must not collide with any worker role name).
  - `command`: coordinator command (default: `agy`).
  - `max_iterations`: maximum number of coordinator turns (default: `20`; overridable via `ai swarm --coordinator-max-iterations <N>`).
  - `prompt`: optional extra coordination instructions appended to the coordinator prompt.
- If `name` is omitted in a hand-written YAML file, it defaults to a sanitized form of the file stem (or parent directory for `project.yaml`).
- Each entry in `agents:` defines a worker role that the coordinator can start and stop within its configured limits:
  - `name`: worker role name (must be unique and not collide with `coordinator.name`).
  - `count` (alias `max_concurrent`): maximum concurrent instances of this role allowed to run at once (default: `1`).
  - `max_total`: optional maximum total starts of this role across the entire swarm run.
  - `command`: agent command to run (default: `agy`).
  - `prompt`: role-specific prompt (combined with the top-level `prompt` when both are set).
  - `readonly`: mount `cwd` read-only for this role (default: `false`; enforced strictly by the host).
  - `max_iterations`: optional per-role cap on iterations per worker instance (default: `--max-iterations`).
- Omitting `agents:` (or setting `agents: []`) defines a single worker role using the top-level `name` and `prompt` (`count: 1`).
- `ai project new` refuses to overwrite an existing file unless `--force` is passed.

## `ai swarm`

Runs a coordinator-managed swarm of AI coding agents autonomously inside isolated containers built from `~/.config/ai/isolate.yaml` for the project's `cwd`, coordinating code changes via per-agent git worktrees/branches (sharing the repository's `.git` object store) and routing inter-agent messages through a dedicated containerized communication server that progressively logs all communications into `<commdir>/comms.json`.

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
ai swarm --coordinator-max-iterations 15 project.yaml
ai swarm --dry-run project.yaml
ai swarm --no-prompt project.yaml
ai swarm --log-file /tmp/swarm.log project.yaml
ai swarm --token-report /tmp/swarm-tokens.json project.yaml
ai swarm --backend bwrap project.yaml
```

### How it works

1. Loads `cwd`, `commdir`, `prompt` (overridable with trailing `[PROMPT...]`), `limits:`, `coordinator:`, and the `agents:` worker role catalog from `<PROJECT>` (falling back to a single worker role if `agents:` is empty).
2. Validates that `cwd` is inside a git repository with at least one commit (exiting with an error otherwise).
3. Starts a dedicated, network-isolated (`--network none` / `--unshare-net`) communication server container (`/usr/local/sbin/isolate-comms-server`) that mounts `commdir` read-write at `/comms`, progressively persists every announcement and message atomically into `<commdir>/comms.json` (so interrupted runs preserve all communications shared before termination), and listens on a private Unix domain socket (`/run/isolate-comms/comms.sock`).
4. Launches the **coordinator agent** (`coordinator` by default) inside a read-only isolated container mounted on the repository and connected to the comms server. On each turn, the coordinator is informed of the project goal, available worker roles, live worker statuses/branches, and all project file limits (`max_concurrent_agents`, `max_total_agents`, per-role `count`/`max_concurrent`, per-role `max_total`, `readonly`, and `max_iterations`).
5. The coordinator manages worker lifetimes by emitting structured `start` and `stop` actions (plus a `<wait>` mode: `any`, `all`, `step`, or `none`) in `<ai_coordinator_status>`.
6. **Programmatic limit enforcement**: Before starting any worker, the host orchestrator validates the request independently of the coordinator against all project limits (allowed roles, global & per-role concurrency caps, global & per-role total-start caps, per-role `max_iterations` cap, `readonly` immutability, and unique/non-reserved agent names). Any action that would exceed a limit is rejected and reported back to the coordinator on its next turn.
7. For each approved `start`, the host dynamically creates an isolated temporary git worktree + branch (`swarm/<run-id>/<agent-name>`) branched from `HEAD` for writable roles (or mounts the repository read-only for `readonly: true` roles) and spawns the worker container concurrently. For each `stop`, the host immediately cancels and terminates the worker's running container (`docker stop` / signal kill), frees its active concurrency slot, and marks it stopped.
8. Streams a live activity log for the coordinator, workers, and comms server to `stderr` (and optionally `--log-file <PATH>`), prefixed with `[ai swarm:<name>]`, including per-invocation token usage from `agy --output-format stream-json`.
9. Stops the communication server cleanly once the coordinator finishes (`<done>true</done>` with no running workers), auto-commits any leftover uncommitted edits in completed writable worktrees onto their branches, and removes temporary worktrees (pruning empty branches with no commits).
10. If `branch` is configured in `<PROJECT>` (or passed via `--branch <BRANCH>`) and the coordinator succeeds, merges all **completed** worker branches with commits into that target branch inside a temporary merge worktree (excluding stopped or failed worker branches; creating the target branch from the swarm base commit if it does not yet exist):
    - Attempts a fast host-side `git merge` for each branch first.
    - If a merge conflict occurs, launches an isolated merge-resolution agent in the merge worktree to resolve conflicts, verify, and complete the merge commit.
    - Once every branch is cleanly merged, updates (or creates) the target branch atomically and deletes the merged temporary `swarm/<run-id>/<agent>` branches. If the coordinator or merge fails, the target branch is left untouched and committed `swarm/<run-id>/<agent>` branches are preserved.
    - If no target `branch` is configured, prints a summary of kept agent branches with ready-to-run `git diff` and `git merge` commands.
11. When `ai swarm` terminates (whether on success or failure), outputs a JSON token usage report (`=== Swarm Token Usage Report ===`) listing every coordinator, worker, and merge-agent invocation's token usage, per-agent aggregates (`by_agent`), and the grand `total` — and optionally saves the standalone JSON report to `--token-report <PATH>`.

## `ai review`

Invokes the `agy` agent inside the same isolated container infrastructure used by `ai swarm` to perform a code review for **style, logic, and security** issues, with the project's `cwd` mounted **read-only** so the reviewer cannot modify your working tree and connected to the containerized communication server so all reviewer messages are logged progressively to `<commdir>/comms.json`.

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
4. Streams live per-iteration progress (including per-invocation token usage) to `stderr` (and optionally `--log-file <PATH>`) while iterating up to `--max-iterations` (default: 3) until the reviewer emits a structured `<ai_review_status>` block with `<done>true</done>`, `<verdict>` (`approve`, `comment`, or `request_changes`), `<summary>`, and style/logic/security `<findings>`.
5. Stops the communication server, prints the formatted review report (including total token usage) to `stdout`, and optionally saves it to `--output <PATH>`.
