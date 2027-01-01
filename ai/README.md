# ai

CLI toolkit for AI workflows, including running configured CLI commands inside an isolated container (`ai isolate`), running a single autonomous coding agent in a directory (`ai agent`), running an autonomous coding agent swarm (`ai swarm`), replaying historical swarm specs (`ai reswarm`), and running isolated read-only code reviews (`ai review`).

## Build

```bash
cargo build --release
```

The compiled binaries are at `target/release/ai` and `target/release/ai-mcp-ssh`.

## `ai build` and `ai rebuild`

Before running `ai isolate`, `ai agent`, `ai swarm`, or `ai review` with the default Docker backend, build the local `isolate` Docker image:

```bash
ai build
ai build --ubuntu 24.04
ai build --dry-run
ai rebuild
ai rebuild --ubuntu 26.04
```

- `ai build` creates the `isolate` Docker image from `ubuntu:<VERSION>` (default: `26.04`) with `bash` (`SHELL=/bin/bash`), GNU `make`, `openssh-client` (`ssh`, `scp`, `sftp`, `ssh-keygen`, `ssh-agent`, etc.), `python3`, `ripgrep` (`rg`), up-to-date `node`/`npm`, `bun`/`bunx`, Rust (`rustc`, `cargo`, `rustfmt`, `clippy`) toolchains including ARM64 cross-compilation support (`aarch64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`, and `aarch64-linux-gnu-gcc`/`g++` for Raspberry Pi binaries), the Pi coding agent (`@earendil-works/pi-coding-agent`, invoked as `pi`), captive Chromium + Playwright (`playwright`, `@playwright/test`, `chromium`/`google-chrome` wrapper, `/usr/local/bin/webcheck`, ImageMagick, `xvfb`, fonts, `jq`) for visual web-app verification, OpenJDK 17 + Android SDK (API 35 platform, `build-tools`, `adb`, headless Android `emulator`, pre-baked `isolate_pixel` AVD, and `/usr/local/bin/android-emu`) for observing and testing Android apps, the `/usr/local/sbin/isolate-net-init` firewall helper, and the inter-agent communication server (`/usr/local/sbin/isolate-comms-server`) + CLI (`/usr/local/bin/comms`) pre-installed. If the `isolate` image already exists, `ai build` skips rebuilding and advises running `ai rebuild`.
- `ai rebuild` forcibly rebuilds the `isolate` image from scratch (`docker build --no-cache --pull ... -t isolate -`), pulling the latest Ubuntu base image and rebuilding every layer cleanly.
- Both `ai build` and `ai rebuild` cache downloaded artifacts on the host in `~/.cache/ai` (Android SDK & command-line tools, Playwright Chromium browser, Rust + ARM64 toolchain, Node.js tarball, Bun, APT `.deb` archives, and npm cache) via an ephemeral localhost build-cache HTTP server (`127.0.0.1`, token-authenticated, using `docker build --network=host`), so subsequent rebuilds reuse cached downloads instead of re-downloading gigabytes from the internet. Remove `~/.cache/ai` (or a subdirectory such as `~/.cache/ai/android`) at any time to force fresh downloads.
- If `ai isolate`, `ai agent`, `ai swarm`, or `ai review` is run with the Docker backend before the `isolate` image exists (or if an older `isolate` image lacks local-network isolation or the communication server), it exits with an error advising you to run `ai build` or `ai rebuild`. If a configured non-`isolate` image lacks `/usr/local/sbin/isolate-net-init` (for example, from an older `~/.config/ai/isolate.yaml`), it exits with an error suggesting you delete the old config file and try again (without deleting it automatically).

## `ai isolate`

### Configuration

Configuration lives at `~/.config/ai/isolate.yaml` (override with `-c` / `--config`).
On first start, if `~/.config/ai/isolate.yaml` does not already exist, `ai isolate` writes the default configuration shown below.
When running `ai isolate <dir>` or `ai swarm <dir> <branch>`, if `<dir>/coding_tools.yaml` exists, it is also read and merged on top of `isolate.yaml` using the exact same directives.

Use `ai config` to inspect the config file location, format guidance, default tool stanzas, mount instructions, and port-forwarding stanzas:

```bash
ai config file
ai config format
ai config show shell
ai config show agy
ai config show pi
ai config mount /host/dir /container/dir
ai config port 8080
```

Example / default configuration:

```yaml
backend: docker

docker:
  image: isolate
  block_local_network: true
  shm_size: 512m
  enable_kvm: true
  forward_host_ports:
    - 9931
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
  pi:
    bin: pi
    container_bin: /usr/local/bin/pi
    mount_host_bin: false
    workdir_access: read_write
    writable_home: true
    permissions:
      allow_all_tools: true
      allow_all_commands: true
      default_project_trust: always
      shell_path: /bin/bash
      inherit_host_extensions: false
    mounts:
      - source: ~/.pi/agent
        target: ~/.pi/agent
        copy: true
        optional: true
      - source: ~/.config/gcloud/application_default_credentials.json
        target: ~/.config/gcloud/application_default_credentials.json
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
      - ANTHROPIC_API_KEY
      - OPENAI_API_KEY
      - GEMINI_API_KEY
      - OPENROUTER_API_KEY
      - PI_CODING_AGENT_DIR
  bash:
    bin: /bin/bash
    container_bin: /bin/bash
    mount_host_bin: false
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
ai isolate . pi [ARGS...]
ai isolate /path/to/project bash [ARGS...]
ai isolate --list
ai isolate --dry-run . agy --help
ai isolate --dry-run . pi --help
ai isolate --backend bwrap --dry-run . agy
```

Notes:
- Arguments after `<COMMAND>` are passed verbatim to `<COMMAND>` (including `--help` and `--version`).
- By default (`docker.block_local_network: true`), containers run `/usr/local/sbin/isolate-net-init` inside the container's network namespace to block outbound connections to the host machine and all local/private/link-local/CGNAT/multicast networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `169.254.0.0/16`, `fc00::/7`, `fe80::/10`, Docker bridge subnets/gateways, and any public IPs assigned directly to the host) while allowing public internet access and using public DNS (`1.1.1.1`, `8.8.8.8`), then drop all privileges and capabilities via `setpriv` before `exec`ing `<COMMAND>`. If firewall setup fails, container startup fails closed.
- **Host port forwarding for `llama-cpp` (`docker.forward_host_ports: [9931]`)**: By default, Docker containers launched by `ai isolate`, `ai agent`, `ai swarm`, `ai reswarm`, and `ai review` forward container loopback port `9931` (`127.0.0.1:9931` / `localhost:9931` / `[::1]:9931`) to host loopback port `9931` via a private Unix-domain-socket TCP tunnel mounted at `/run/isolate-ports`. This allows a `llama-cpp` instance running on the host (even when bound strictly to `127.0.0.1:9931`) to be accessed directly from inside containers while keeping `docker.block_local_network: true` fully enforced. Customize the forwarded port list (or set `forward_host_ports: []` to disable) under `docker:` or per-command `docker:` in `~/.config/ai/isolate.yaml`. Under `--backend bwrap` (with default `share_net: true`), containers already share the host network namespace so `localhost:9931` reaches the host directly without tunneling.
- When running `agy` (via `ai isolate`, `ai agent`, `ai swarm`, or `ai review`), the container receives an ephemeral writable `$HOME` (`tmpfs`), and host config/credentials (`~/.gemini/config`, `~/.gemini/antigravity-cli`, `~/.config/antigravity`, `~/.config/gcloud/application_default_credentials.json`, plus `GEMINI_API_KEY` / `GOOGLE_API_KEY` / `AGY_ADC_AUTH` / `GOOGLE_APPLICATION_CREDENTIALS`) are staged read-only and copied into `$HOME` at container startup so `agy` cannot modify the host home directory directly. If the host stores `agy`'s OAuth token in the Linux Secret Service keyring (GNOME Keyring / KWallet) rather than on disk, `ai` automatically extracts it on the host into a temporary `0600` file under `$XDG_RUNTIME_DIR` (cleaned up on exit) and copies it into the container's `~/.gemini/antigravity-cli/` at startup.
- When running `pi` (the Pi coding agent, `@earendil-works/pi-coding-agent`, via `ai isolate`, `ai agent --command pi`, `ai swarm ... pi`, `ai review --command pi`, or `command: pi` in `swarm.yaml`), the container receives an ephemeral writable `$HOME` (`tmpfs`), executes the pre-installed `/usr/local/bin/pi` from the `isolate` Docker image (or resolves host `pi` from `PATH` under `--backend bwrap`), copies `~/.pi/agent` (and `$PI_CODING_AGENT_DIR` / `GOOGLE_APPLICATION_CREDENTIALS` if set) read-only at startup without modifying host `$HOME`, and forwards standard provider API key environment variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, etc.). Any host-configured HTTP MCP servers in `~/.pi/agent/mcp.json` (including `${VAR}` / `$env:VAR` header interpolation and loopback/LAN endpoints) are automatically staged (`0600`) and tunneled over `/run/isolate-mcp` while keeping `docker.block_local_network: true` enforced.
- **Pi container permissions & `settings.json`**: Whenever `pi` runs inside a container, `ai` automatically merges and stages a container-side `~/.pi/agent/settings.json` (or `$PI_CODING_AGENT_DIR/settings.json`, preserving unrelated host settings without modifying the host file) configured from `pi.permissions` / `commands.pi.permissions` in `~/.config/ai/isolate.yaml`. By default (`allow_all_tools: true`, `allow_all_commands: true`, `default_project_trust: always`, `shell_path: /bin/bash`, `inherit_host_extensions: false`), `settings.json` enables all built-in Linux tools (`read`, `bash`, `edit`, `write`, `grep`, `find`, `ls`), allows all commands inside the container, and disables host-installed Pi `packages` / user `~/.pi/agent/extensions/*` (so host permission extensions with interactive `"ask"` rules cannot block headless `ai swarm` / `ai agent` / `ai review` runs with `"ask rule requires UI"`, while keeping Pi's built-in `builtin:llama.cpp` and `builtin:mcp` extensions active). Set `inherit_host_extensions: true` to opt back into loading host Pi packages/extensions inside containers, or configure `tools`, `deny_tools`, `allow_all_commands: false`, `allow_commands`, or `deny_commands` (glob patterns with `*` / `?`) to enforce container-side policies via a read-only extension at `/run/isolate-pi/ai-isolate-permissions.js`.
- **Visual web-app verification inside the container**: The `isolate` image pre-installs Playwright (`playwright` and `@playwright/test` globally with `NODE_PATH=/usr/local/lib/node_modules`), a captive Chromium browser (`PLAYWRIGHT_BROWSERS_PATH=/usr/local/share/ms-playwright`, wrapped for `--cap-drop=ALL --security-opt=no-new-privileges:true` and aliased at `chromium` / `google-chrome` / `chrome` with `CHROME_BIN` and `PUPPETEER_EXECUTABLE_PATH`), `docker.shm_size: 512m`, fonts (`fonts-liberation`, `fonts-dejavu-core`, `fonts-noto-color-emoji`), ImageMagick (`compare`, `identify`), `xvfb-run`, `jq`, and the `/usr/local/bin/webcheck` helper (`webcheck capture`, `webcheck diff`, `webcheck doctor`). Loopback (`127.0.0.1`/`localhost`) inside the container is allowed while host/LAN access remains blocked, so agents can start local dev servers or serve static directories, capture desktop/mobile screenshots, inspect console/network/broken-image/overflow errors, and view screenshots directly.
- **Android app emulation & observation inside the container**: The `isolate` image pre-installs OpenJDK 17, the Android SDK (`ANDROID_HOME=/usr/local/android-sdk`), `adb`, `emulator`, API 35 platform & build-tools, a Google APIs system image matching the container architecture (`x86_64` or `arm64-v8a`), a pre-baked Pixel AVD template (`isolate_pixel` under `/usr/local/share/android-avd`), and `/usr/local/bin/android-emu` (`start`, `stop`, `install`, `screenshot`, `ui-dump`, `tap`, `swipe`, `text`, `key`, `logcat`, `doctor`). By default (`docker.enable_kvm: true`), if the host user has read/write access to `/dev/kvm`, `ai` automatically passes `--device /dev/kvm:/dev/kvm` and the host `kvm` group into the container for hardware-accelerated emulation; on hosts without `/dev/kvm`, `android-emu` falls back to software emulation (`-no-accel`) automatically.
- **ARM64 Rust cross-compilation inside the container (Raspberry Pi)**: The `isolate` image pre-installs the `aarch64-unknown-linux-gnu` and `aarch64-unknown-linux-musl` Rust targets, the `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` / `libc6-dev-arm64-cross` cross-compilation toolchain (on non-`arm64` hosts; native on `arm64`), and Cargo linker configuration (`/usr/local/cargo/config.toml` plus `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_{GNU,MUSL}_LINKER`, `CC_aarch64_unknown_linux_gnu`, `CXX_aarch64_unknown_linux_gnu`, `AR_aarch64_unknown_linux_gnu`, and `PKG_CONFIG_ALLOW_CROSS=1`). Run `cargo build --release --target aarch64-unknown-linux-gnu` (glibc) or `cargo build --release --target aarch64-unknown-linux-musl` (static binary, portable across Raspberry Pi OS glibc versions).
- On Ubuntu 24.04+, `bwrap` may fail if `kernel.apparmor_restrict_unprivileged_userns=1` is active; `docker` is the default backend for this reason.

## `ai agent`

Runs a single AI coding agent autonomously inside an isolated container directly against a target directory, without needing a project YAML file or communication server.

Both `agy` (default) and `pi` are supported as agent commands (passing `--command bash` or another command exits with an error).

### Usage

```bash
ai agent [OPTIONS] <DIR> <PROMPT...>
ai agent . "Add unit tests for the parser"
ai agent /path/to/repo fix the login bug
ai agent --command agy --max-iterations 5 . "Refactor error handling"
ai agent --command pi . "Add unit tests for the parser"
ai agent --readonly . "Audit error handling and summarize findings"
ai agent --dry-run . "Add unit tests"
ai agent --no-prompt --log-file /tmp/agent.log . "Add unit tests"
ai agent --backend bwrap . "Add unit tests"
```

### How it works

1. Reuses `~/.config/ai/isolate.yaml` and `ai isolate`'s container isolation (`isolate` Docker image, tmpfs `$HOME`, staged config/credential copies, `<DIR>` mount, `--readonly`, `--backend`, `--config`).
2. Runs the agent non-interactively (`agy --dangerously-skip-permissions --output-format stream-json --print <prompt>` or `pi --mode json --no-session --print <prompt>`) up to `--max-iterations` (default: 10), feeding host-side `git status` / `git diff --stat` and prior summaries into each iteration.
3. Streams a live per-iteration activity log prefixed with `[ai agent]` to `stderr` (and plain text to `--log-file <PATH>`), including assistant text, tool activity, container `stderr`, and per-invocation token usage (`input`, `output`, `thinking`, `cache_read`, and `total` tokens), coloured on interactive terminals (respecting `NO_COLOR` / `CLICOLOR_FORCE`).
4. Displays the working-tree diff summary and prepared commit message, saves the message to `<git-dir>/AI_AGENT_COMMIT_MSG`, and (in an interactive terminal without `--no-prompt`) asks for approval before staging and committing under `<DIR>`.

## `ai project new`

Creates a default `swarm.yaml` file inside `<DIR>` defining `name`, `cwd`, `commdir`, `branch` (default: `main`), `prompt`, `limits`, `coordinator`, and an `agents` composition stanza for use with `ai swarm` and `ai review`:

```bash
ai project new <DIR>
ai project new .
ai project new /path/to/my-project
ai project new --cwd /path/to/repo --commdir /tmp/comms --name coder-1 --branch feature/widgets --prompt "Add tests" /path/to/my-project
ai project new --force .
```

Example generated `swarm.yaml`:

```yaml
# AI project configuration
# Run with: ai swarm <dir> <branch>   or   ai review <dir>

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

- Relative `cwd` and `commdir` paths are resolved relative to the directory containing `swarm.yaml`, and `~` is expanded to `$HOME`.
- `branch`: optional legacy field accepted in `swarm.yaml` for backwards compatibility; `ai swarm` now always takes `<BRANCH>` as its second positional argument on the command line.
- Optional `limits:` stanza (communicated to the coordinator and enforced programmatically by the host orchestrator independent of the coordinator):
  - `max_concurrent_agents`: maximum number of worker agents allowed to run simultaneously across all roles (defaults to the sum of per-role `count` limits).
  - `max_total_agents`: optional maximum total number of worker agent starts allowed across the entire swarm run.
- Optional `coordinator:` stanza:
  - `name`: coordinator agent name (default: `coordinator`; must not collide with any worker role name).
  - `command`: coordinator command (default: `agy`; supported: `agy`, `pi`).
  - `max_iterations`: maximum number of coordinator turns (default: `20`; overridable via `ai swarm --coordinator-max-iterations <N>`).
  - `prompt`: optional extra coordination instructions appended to the coordinator prompt.
- If `name` is omitted in a hand-written `swarm.yaml` file, it defaults to a sanitized form of the containing directory name.
- Each entry in `agents:` defines a worker role that the coordinator can start and stop within its configured limits:
  - `name`: worker role name (must be unique and not collide with `coordinator.name`).
  - `count` (alias `max_concurrent`): maximum concurrent instances of this role allowed to run at once (default: `1`).
  - `max_total`: optional maximum total starts of this role across the entire swarm run.
  - `command`: agent command to run (default: `agy`; supported: `agy`, `pi`).
  - `prompt`: role-specific prompt (combined with the top-level `prompt` when both are set).
  - `readonly`: mount `cwd` read-only for this role (default: `false`; enforced strictly by the host).
  - `max_iterations`: optional per-role cap on iterations per worker instance (default: `--max-iterations`).
- Omitting `agents:` (or setting `agents: []`) defines a single worker role using the top-level `name` and `prompt` (`count: 1`).
- Optional `mcp_servers:` stanza forwards API-key-authenticated Streamable HTTP MCP servers mechanically to every agent (including the coordinator, worker roles, merge-resolution agents, and `ai review`):
  - `name`: unique MCP server identifier written into `mcp_config.json`.
  - `url`: `http://` or `https://` Streamable HTTP MCP endpoint (e.g. `http://127.0.0.1:8765/mcp` or `https://mcp.example.com/mcp`).
  - `api_key_env`: name of the host environment variable that holds the API key when `ai swarm` (or `ai review`) is invoked; `ai` exits with an error if the variable is unset or empty.
  - `auth_header`: optional HTTP header name carrying the API key (default: `Authorization`).
  - `auth_prefix`: optional prefix prepended to the API key in `auth_header` (default: `"Bearer "` when `auth_header` is `Authorization`, or `""` for custom headers like `X-API-Key`).
  - `headers`: optional map of extra static HTTP headers.
  - `description`: optional non-secret description surfaced to agents alongside the server name.
  - **Mechanical credential forwarding & network isolation**: On invocation, `ai` reads each `api_key_env` on the host, merges the server entries into private `0600` staged MCP config files (cleaned up on exit), and copies them into `~/.gemini/config/mcp_config.json` (for `agy`) and `~/.pi/agent/mcp.json` (or `$PI_CODING_AGENT_DIR/mcp.json`, for `pi`) inside every container at startup (never passing the key via the AI prompt, container CLI arguments, or `--dry-run` output). For Docker containers targeting host-local (`127.0.0.1`/`localhost`/`::1`) or private/host-blocked addresses, `ai` automatically bridges traffic through a host-side Unix-socket TCP tunnel mounted at `/run/isolate-mcp` so `docker.block_local_network: true` stays fully enforced.
- `ai project new` refuses to overwrite an existing file unless `--force` is passed.

## `ai swarm`

Runs a coordinator-managed swarm of AI coding agents autonomously inside isolated containers built from `~/.config/ai/isolate.yaml` for the project's `cwd`, coordinating code changes via per-agent git worktrees/branches (sharing the repository's `.git` object store) and routing inter-agent messages through a dedicated containerized communication server that progressively logs all communications into `<commdir>/comms.json`.

`cwd` **must** be inside a git repository with at least one commit; `ai swarm` exits with an error if it is not. Both `agy` and `pi` are supported as agent commands (including mixed swarms where different roles use `agy` and `pi`; using `bash` or other commands exits with an error).

### Usage

```bash
ai swarm <DIR> <BRANCH> [COMMAND] [PROMPT...]
ai swarm . feature/widgets
ai swarm /path/to/project feature/widgets agy
ai swarm . feature/widgets pi
ai swarm . feature/widgets agy "Override shared project prompt on the command line"
ai swarm --name coder-2 /path/to/solo-project feature/solo
ai swarm --max-iterations 5 . feature/widgets
ai swarm --coordinator-max-iterations 15 . feature/widgets
ai swarm --dry-run . feature/widgets
ai swarm --no-prompt . feature/widgets
ai swarm --log-file /tmp/swarm.log . feature/widgets
ai swarm --token-report /tmp/swarm-tokens.json . feature/widgets
ai swarm --backend bwrap . feature/widgets
```

### How it works

1. Loads `cwd`, `commdir`, `prompt` (overridable with trailing `[PROMPT...]`), `limits:`, `coordinator:`, and the `agents:` worker role catalog from `<DIR>/swarm.yaml` (falling back to a single worker role if `agents:` is empty).
2. Validates `<BRANCH>` and checks that `cwd` is inside a git repository with at least one commit (exiting with an error otherwise).
3. **Commits `.swarm/swarm.yaml` first**: Copies `<DIR>/swarm.yaml` verbatim into `.swarm/swarm.yaml` and commits it onto `<BRANCH>` inside a temporary worktree before launching any agents (creating `<BRANCH>` from `HEAD` if it does not yet exist, or committing on top of `<BRANCH>` if it already exists). All worker branches and read-only snapshots for the run start from this commit, and `.swarm/swarm.yaml` history can later be replayed with `ai reswarm`.
4. Starts a dedicated, network-isolated (`--network none` / `--unshare-net`) communication server container (`/usr/local/sbin/isolate-comms-server`) that mounts `commdir` read-write at `/comms`, progressively persists every announcement and message atomically into `<commdir>/comms.json` (so interrupted runs preserve all communications shared before termination), and listens on a private Unix domain socket (`/run/isolate-comms/comms.sock`).
5. Launches the **coordinator agent** (`coordinator` by default) inside a read-only isolated container mounted on a clean snapshot of `<BRANCH>` (containing `.swarm/swarm.yaml`) and connected to the comms server. On each turn, the coordinator is informed of the project goal, available worker roles, live worker statuses/branches, and all project file limits (`max_concurrent_agents`, `max_total_agents`, per-role `count`/`max_concurrent`, per-role `max_total`, `readonly`, and `max_iterations`).
6. The coordinator manages worker lifetimes by emitting structured `start` and `stop` actions (plus a `<wait>` mode: `any`, `all`, `step`, or `none`) in `<ai_coordinator_status>`.
7. **Programmatic limit enforcement**: Before starting any worker, the host orchestrator validates the request independently of the coordinator against all project limits (allowed roles, global & per-role concurrency caps, global & per-role total-start caps, per-role `max_iterations` cap, `readonly` immutability, and unique/non-reserved agent names). Any action that would exceed a limit is rejected and reported back to the coordinator on its next turn.
8. For each approved `start`, the host dynamically creates an isolated temporary git worktree + branch (`swarm/<run-id>/<agent-name>`) branched from the `.swarm/swarm.yaml` commit on `<BRANCH>` for writable roles (or mounts the read-only snapshot for `readonly: true` roles) and spawns the worker container concurrently. For each `stop`, the host immediately cancels and terminates the worker's running container (`docker stop` / signal kill), frees its active concurrency slot, and marks it stopped.
9. Streams a live activity log for the coordinator, workers, merge agents, and comms server to `stderr` (and plain text without ANSI codes to `--log-file <PATH>`), including each agent's assistant output, tool activity, container `stderr`, and per-invocation token usage from `agy --output-format stream-json` or `pi --mode json`. On interactive terminals (or with `CLICOLOR_FORCE=1`; disabled with `NO_COLOR=1`), comms output uses a dedicated reserved colour (bright cyan) and each individual agent is assigned its own distinct non-comms colour.
10. Stops the communication server cleanly once the coordinator finishes (`<done>true</done>` with no running workers), auto-commits any leftover uncommitted edits in completed writable worktrees onto their branches, and removes temporary worktrees (pruning empty branches with no commits).
11. Merges all **completed** worker branches with commits into `<BRANCH>` inside a temporary merge worktree (excluding stopped or failed worker branches), ready for you to issue a PR:
    - Attempts a fast host-side `git merge` for each branch first.
    - If a merge conflict occurs, launches an isolated merge-resolution agent in the merge worktree to resolve conflicts, verify, and complete the merge commit.
    - Once every branch is cleanly merged, updates `<BRANCH>` atomically and deletes the merged temporary `swarm/<run-id>/<agent>` branches. If the coordinator or merge fails, committed `swarm/<run-id>/<agent>` branches are preserved for inspection.
12. When `ai swarm` terminates (whether on success or failure), outputs a JSON token usage report (`=== Swarm Token Usage Report ===`) listing every coordinator, worker, and merge-agent invocation's token usage, per-agent aggregates (`by_agent`), and the grand `total` — and optionally saves the standalone JSON report to `--token-report <PATH>`.

## `ai reswarm`

Replays the chronological git history of `.swarm/swarm.yaml` commits (across normal PR merges, squash merges, or rebase merges) to recreate the software from scratch — either onto a new branch in the current repository or into a brand-new standalone repository (`--dest <DIR>`).

### Usage

```bash
ai reswarm [OPTIONS] <BRANCH>
ai reswarm recreated-v2
ai reswarm --dry-run recreated-v2
ai reswarm --from main --base <REF> recreated-v2
ai reswarm --source /path/to/repo --dest /path/to/fresh-repo main
ai reswarm --command pi --token-report /tmp/reswarm-tokens.json recreated-pi
```

### How it works

1. Reads the chronological history of `.swarm/swarm.yaml` reachable from `--from` (default: `HEAD`) in `--source` (default: `.`), skipping any deletion commits, and validates every historical `swarm.yaml` upfront.
2. Determines the starting base commit: `--base <REF>` if provided, otherwise the first parent of the earliest `.swarm/swarm.yaml` commit (or an empty initial commit if `.swarm/swarm.yaml` was added in a root commit).
3. Prepares the target repository:
   - **In-repo mode** (default): creates the new branch `<BRANCH>` at the starting base commit without modifying your current working tree or `HEAD` (refusing if `<BRANCH>` already exists). Each step's read-only coordinator/reviewers and writable workers operate against clean worktrees of `<BRANCH>`, so files on `main` never leak into earlier replay steps.
   - **Standalone mode** (`--dest <DIR>`): initializes a brand-new empty git repository at `<DIR>` on `<BRANCH>`, seeded only with the snapshot tree of the starting base commit (with zero prior git history).
4. Replays each historical `.swarm/swarm.yaml` sequentially onto `<BRANCH>` (overriding `cwd` to the target repository and `commdir` to clean per-step comms directories under `--commdir` or a temporary directory): commits `.swarm/swarm.yaml`, runs the coordinator-managed swarm, and merges all completed worker changes into `<BRANCH>`.
5. Emits a combined JSON token usage report across all replayed swarm steps (and optionally saves it to `--token-report <PATH>`).

## `ai review`

Invokes the `agy` (default) or `pi` agent inside the same isolated container infrastructure used by `ai swarm` to perform a code review for **style, logic, and security** issues, with the project's `cwd` mounted **read-only** so the reviewer cannot modify your working tree and connected to the containerized communication server so all reviewer messages are logged progressively to `<commdir>/comms.json`.

### Usage

```bash
ai review <DIR> [FOCUS...]
ai review .
ai review --command pi .
ai review --name reviewer-1 /path/to/project
ai review --base main .
ai review --base HEAD~1 . "focus on concurrency and error handling"
ai review --dry-run .
ai review --output review.md --log-file review.log .
ai review --backend bwrap .
```

### How it works

1. Loads `cwd`, `commdir`, `name` (overridable with `--name`), and optional `prompt` (used as default review focus unless overridden by `[FOCUS...]`) from `<DIR>/swarm.yaml`.
2. Starts the containerized communication server (`commdir` mounted at `/comms` inside the server container only) and mounts `/run/isolate-comms` into the reviewer container while mounting `cwd` read-only (`-v <cwd>:<cwd>:ro` for Docker, `--ro-bind` for `bwrap`).
3. Automatically detects what to review on the host:
   - With `--base <REF>`: reviews committed and uncommitted changes since `<REF>` (using `git merge-base <REF> HEAD` when available).
   - Without `--base`: reviews uncommitted working tree changes if dirty, the latest commit (`HEAD`) if the working tree is clean, or the directory directly if not in a git repository.
4. Streams live per-iteration progress (including per-invocation token usage) to `stderr` (and optionally `--log-file <PATH>`) while iterating up to `--max-iterations` (default: 3) until the reviewer emits a structured `<ai_review_status>` block with `<done>true</done>`, `<verdict>` (`approve`, `comment`, or `request_changes`), `<summary>`, and style/logic/security `<findings>`.
5. Stops the communication server, prints the formatted review report (including total token usage) to `stdout`, and optionally saves it to `--output <PATH>`.

## `ai-mcp-ssh` (Example SSH MCP Server)

Built alongside `ai`, `ai-mcp-ssh` is an example API-key-authenticated Streamable HTTP MCP server that runs on the host and executes commands on a remote machine over SSH (exposing the `ssh_exec` tool) using a configured SSH private key file, username, and IP address/host.

### Usage

```bash
export AI_MCP_SSH_API_KEY="$(openssl rand -hex 32)"
ai-mcp-ssh \
  --key ~/.ssh/id_ed25519 \
  --user ubuntu \
  --host 192.0.2.10 \
  --listen 127.0.0.1:8765 \
  --api-key-env AI_MCP_SSH_API_KEY
```

Then configure it in `swarm.yaml`:

```yaml
mcp_servers:
  - name: remote-ssh
    url: http://127.0.0.1:8765/mcp
    api_key_env: AI_MCP_SSH_API_KEY
    description: Execute commands on the remote test host via SSH
```

And invoke `ai swarm . feature/remote-check` with `AI_MCP_SSH_API_KEY` exported in your shell. Both the coordinator and all worker agents receive the authenticated MCP configuration mechanically and can invoke `ssh_exec` without having access to the host SSH private key or general LAN access.
