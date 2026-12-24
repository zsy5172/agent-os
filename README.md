# Agent OS

**Give every AI agent a Linux computer of its own, for the long haul.**

English · [简体中文](README.zh-CN.md)

Agent OS is a Rust service you install on an existing Linux server. It runs many independent agents side by side and gives each one its own sandboxed Linux machine: a terminal, a filesystem, a message inbox and its own working habits. You describe the job in plain language, and the agent gets it done with Bash on its own computer.

> **Status: early and experimental.** The design is written up in full, and a working core exists: the [admin backend](docs/implementation/admin-backend.md), the [runtime](docs/implementation/runtime.md) (gVisor `runsc` driver, in-sandbox daemon and bridge, native model loop), [storage](docs/implementation/storage.md) on SQLite or PostgreSQL, [admin agents with instance-to-instance messaging](docs/implementation/main-agent.md), the [Codex backend](docs/implementation/agent-backends.md), [release packaging](docs/implementation/release.md), [instance backup and restore](docs/implementation/backup.md), and the [web admin console](docs/implementation/admin-frontend.md). No release has been published yet, so expect rough edges and breaking changes. Feedback and contributions are very welcome.

## Why Agent OS?

Most agents start from zero every time. Agent OS gives them a computer that keeps what they build.

Say you ask: *"Every morning, summarise yesterday's orders and list any duplicate records separately."*

- **On day one**, the agent inspects the file format, writes a small program, checks it against a few samples, and saves the program and its tests in `/workspace`.
- **On day two**, it just runs the program it already has.
- **When the data source renames a column**, it adds a test and fixes the parser.

While a job runs in the background you can still message the agent and ask how it's going. When nothing new happens, the agent simply waits, and no model calls are made while it idles.

## Features

- **One computer per agent.** Each agent runs in its own gVisor sandbox, with root inside it, its own `/workspace`, background jobs and reminders.
- **Plain Bash as the protocol.** The model's answer *is* the script. Messages arrive like letters in the terminal, separate from whatever is running, and the agent answers with `agent reply`.
- **Many agents on one server.** Through the admin API, an administrator adds instances, picks a model for each, edits its system prompt, sets resource limits and binds message inputs. Stopping one never stops another.
- **Agents that work together.** Networked agents reach each other like machines on a LAN (one serves a data-cleaning API, another calls it with `curl`), and they can message each other directly with `agent send`.
- **Safe resets.** `agent reset` rebuilds an agent's system from a clean base image. Running programs stop, but files in `/workspace`, messages, conversation history and memory are kept.
- **Long-term memory.** Preferences and corrections go into memory files in the workspace (`AGENTS.md`, `MEMORY.md`), so they survive context compaction and resets. Admins can read and edit them.
- **Agents that manage agents.** Grant one instance admin rights and it can create, configure and look after the others with `agent admin`.
- **Built to survive restarts.** Restarting the host service doesn't stop running programs; output buffered in the meantime is read back on reconnect.
- **Bring your own model.** Model connections are OpenAI- or Anthropic-style endpoints set in TOML. API keys come from environment variables or files, never from the config itself.

## How it works

```text
             Linux host (x86_64 / ARM64)
 ┌────────────────────────────────────────────────┐
 │  agent-os  (one Rust service)                  │
 │   ├─ admin API   (HTTPS :7700, password login) │
 │   ├─ model loop  ──► your model endpoints      │
 │   ├─ storage     (SQLite or PostgreSQL)        │
 │   └─ runsc driver                              │
 │        │                                       │
 │   ┌────┴───────────┐   ┌────────────────┐      │
 │   │ gVisor sandbox │   │ gVisor sandbox │ ...  │
 │   │  agent daemon  │   │  agent daemon  │      │
 │   │  bash, apt, …  │   │  bash, apt, …  │      │
 │   │  /workspace    │   │  /workspace    │      │
 │   └────────────────┘   └────────────────┘      │
 └────────────────────────────────────────────────┘
```

The host service calls gVisor's `runsc` directly on the Systrap platform, so **no KVM is needed**. Each Debian 13 sandbox boots systemd as PID 1. Use `systemctl` for services and `journalctl` for their logs. Scripts that run too long or are interrupted by a message move to the background, where `agent job` shows them. The guest service `agent.service` runs `agent daemon` and connects to the host over the bridge. It is never restarted on its own: if the daemon exits, the instance powers off and the host starts a new generation. Software that depends on kernel modules or special devices may not work. See the [gVisor validation notes](docs/implementation/gvisor-systrap.md) for what has been tested.

## Quick start

> No release has been published yet. These steps build from source for development and experimentation. To build an installable package yourself, see [Build a package](#build-a-package).

### Requirements

- Linux on x86_64 or ARM64
- Rust via `rustup` (the pinned toolchain in `rust-toolchain.toml` is picked up automatically)
- For real sandboxes: root, [gVisor](https://gvisor.dev) `runsc`, and CNI plugins for networking

### Build and test

```sh
git clone https://github.com/zsy5172/agent-os.git
cd agent-os
cargo build --release
cargo test
```

### Try it without a sandbox

The `sim` driver runs instances in-process, with no isolation and no model loop. It's meant for development and front-end work.

```sh
sudo mkdir -p /etc/agent-os
sudo cp configs/agent-os.example.toml /etc/agent-os/agent-os.toml   # driver = "sim" by default
./target/release/agent-os admin hash-password       # put the hash in [admin] password_hash
sudo ./target/release/agent-os                      # same as `agent-os serve`
```

The admin API and web console listen on port 7700 with a self-signed certificate; `agent-os admin tls-fingerprint` prints its fingerprint. A source build includes the web console only when built with `scripts/build-web.sh` and `--features embed-web`; release packages always include it. Pass `--config <path>` to use a config file somewhere else.

### Run real sandboxes

Set `[runtime] driver = "runsc"` and build what the sandboxes need:

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/build-tools.sh target/tools   # musl-tools, bash-static
sudo install -D -m 0755 -t /opt/agent-os/bin target/tools/bin/agent target/tools/bin/bash
sudo scripts/build-rootfs.sh    # Debian 13 base system → /var/lib/agent-os/images (needs mmdebstrap, debian-archive-keyring, zstd)
```

Then add at least one `[[model_connections]]` entry. The [runtime notes](docs/implementation/runtime.md) have the details.

### Build a package

```sh
scripts/package.sh v0.1.0          # dist/agent-os-v0.1.0-<arch>.tar.gz (musl-tools, bash-static)
scripts/check-package.sh dist/agent-os-v0.1.0-$(uname -m).tar.gz
tar -xzf dist/agent-os-v0.1.0-$(uname -m).tar.gz && cd agent-os-v0.1.0-$(uname -m)
sudo ./install.sh                  # binary, /opt/agent-os tools, config if missing, systemd unit
sudo systemctl enable --now agent-os
```

To update, run the new package's `install.sh` and `systemctl restart agent-os`. Running instances keep going and are reconnected; they pick up the new tools when restarted. See [release](docs/implementation/release.md).

To back up an instance, stop it in the admin console, then run `agent-os backup --instance <ID> --out inst.tar.zst`; `agent-os restore --instance <ID> --from inst.tar.zst` puts it back. Symlinks are archived as link text and never followed, and mount points inside are skipped. Back up the database separately (the SQLite file or `pg_dump`). See [backup](docs/implementation/backup.md).

**Upgrading from the previous prototype?** Stop instances and back up their workspaces, system directories and database first. Rebuild the tools and Debian image, then rebuild each instance’s system. Only the workspace and host records survive a system rebuild. Workspace boot scripts no longer run, so move anything they started into systemd units or have the agent restore it after `system.booted`, and review existing custom prompts.

## Configuration

Everything lives in one TOML file, `/etc/agent-os/agent-os.toml` by default. Start from [`configs/agent-os.example.toml`](configs/agent-os.example.toml), which documents each field.

| Section | What it controls |
| --- | --- |
| `[runtime]` | data directory, driver (`sim` or `runsc`), base systems, timeouts, sandbox networking |
| `[[model_connections]]` | model endpoints (`openai` or `anthropic` style), models, context and output limits, API key by env var or file |
| `[database]` | storage backend, see below |
| `[admin]` | listen addresses, TLS mode, username, Argon2id password hash, session lifetimes |

**Database.** With no `[database]` section, Agent OS uses SQLite at `<data_dir>/agent-os.db`, with nothing else to set up. To use a remote PostgreSQL instead, set `url = "postgres://user@host:5432/db"` and supply the password through `password_env` or `password_file`, never in the URL. CI runs the full test suite against both backends. See [storage](docs/implementation/storage.md).

## Documentation

Agent OS is developed docs-first: designs are written as proposals, and what has actually been built is recorded separately, with commits, tests and limitations. The docs are in Chinese for now.

- [Overview](docs/README.md): what admins and agents see, collaboration, restart vs. reset
- [Proposals](docs/proposals/README.md): the full design, from the Bash protocol to sandboxes, memory, the admin console and third-party agent backends
- Implementation records: [admin backend](docs/implementation/admin-backend.md) · [runtime](docs/implementation/runtime.md) · [storage](docs/implementation/storage.md) · [admin agent and messaging](docs/implementation/main-agent.md) · [Codex backend](docs/implementation/agent-backends.md) · [release and install](docs/implementation/release.md) · [backup and restore](docs/implementation/backup.md) · [deterministic replay](docs/implementation/replay.md) · [admin frontend](docs/implementation/admin-frontend.md) · [gVisor validation](docs/implementation/gvisor-systrap.md)

## Releases and verification

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) hosts native Linux packages, Debian 13 root filesystems and SHA256SUMS. For Codex, keep the CLI and code-mode helper on the host. Pass `--codex-exec-server /path/to/codex-exec-server` to the installer on each execution host. Use the same Codex version throughout.

On a 1 GiB ARM64 Orange Pi running Main and two local Arch Linux ARM sandboxes, Codex 0.178.0 ran a reconciliation script and gpt-6.1-terra checked its output. The shared tool snapshot shrank from 371 to 81.5 MiB and survived a full stop and service restart. See the [test setup and limitations](docs/implementation/arm64-validation.md).

## Roadmap

- Exercise the official API-key flow and real rate limits for Codex. Evaluate Claude Code and other backends.
- Test the Anthropic adapter against a live endpoint and expand routine dual-architecture sandbox coverage.

## Contributing

Contributions of every size are welcome: bug reports, questions, docs fixes and code.

- **Have a long-running job you'd like an agent to own?** Open an issue and tell us about it. Real use cases shape the design.
- **Changing behaviour?** Start from the relevant proposal. Code follows the docs, so if an interface changes, update its examples and test cases in the same PR.
- **Before opening a PR**, run what CI runs:

  ```sh
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
  ```

- **Docs** follow the conventions in the [contributing guide](docs/CONTRIBUTING.md). Use synthetic data only: no real terminal sessions, private paths, user identifiers or secrets.

## License

Agent OS is licensed under the [GNU Affero General Public License v3.0](LICENSE).
