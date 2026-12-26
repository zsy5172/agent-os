# Agent OS

**Give every AI agent a Linux computer of its own, and plug in any device from any of your machines.**

English · [简体中文](README.zh-CN.md)

Agent OS is a Rust service you install on a Linux server. Every agent gets its own computer (a virtual machine or a container) with root access, where it installs software, writes programs and keeps its files. You write to it in plain language, and it does the work on its own computer.

## An example

A dev board with 1 GB of memory has a microphone and a speaker plugged in, and a lamp wired to it. The agent's computer is a virtual machine on a different server.

```text
  Dev board (ARM64)                    Server (x86_64)
 ┌────────────────────┐              ┌──────────────────────┐
 │ USB mic + speaker  │              │ The agent's VM       │
 │ A lamp on a GPIO   │ ───────────► │  /dev/aos/audio      │
 │                    │  encrypted   │  /dev/aos/lamp       │
 └────────────────────┘  connection  └──────────────────────┘
```

You tick both devices for the agent in the web console and write: *"Keep listening to the microphone. When I say something, decide for yourself what to do, then answer through the speaker."* The agent installs speech recognition and synthesis, and writes the program that waits for a voice. From then on you talk to the board (we used Chinese):

- You say *"It's dark, I can't read my book."* The lamp comes on, and it answers: *"I've turned the lamp on for you. You should be able to read now."*
- You say *"From now on, when I say good night, turn the lamp off."* It writes that into its memory. Later you just say *"Good night"*, and the lamp goes out.
- When nobody speaks, it waits, and no model calls are made.
- After the VM restarts, the devices reconnect and it goes back to listening by itself.

Agent OS has no voice assistant feature and no code for lamps. The agent built all of this on its own computer. When recognition was poor or the voice sounded robotic, we wrote to it and it fixed the problem; the whole thing took 7 messages. All of it ran on real devices; the lamp was the board's own LED, and synthesized speech stood in for a person. See the [test record and its limits](docs/implementation/hardware.md#端到端用另一台机器的麦克风音箱和灯) (in Chinese).

## Why Agent OS?

- **The computer lasts.** Most agents start from zero every time. Here, installed software, finished programs and your corrections all stay. What the agent wrote on day one it simply runs on day two, and it fixes the parser when the data format changes.
- **The computer is yours.** It runs on your own machines, with the model endpoint you choose. When one machine isn't enough, add more Linux machines and manage them all from one console.
- **The computer reaches the real world.** A device can be plugged into any of your machines; it doesn't have to be the one the agent runs on. To the agent it is an ordinary device under `/dev/aos/`, used with standard Linux tools. No plugin per device.

## Features

**The computer**

- **One per agent.** A virtual machine where KVM is available (Cloud Hypervisor), otherwise a container (runc with user namespaces). Inside: root, its own `/workspace`, background jobs and reminders.
- **Plain Bash.** The model's answer *is* the script. Messages arrive like letters in the terminal without interrupting running programs, and the agent answers with `agent reply`.
- **Long-term memory.** Preferences and corrections go into `AGENTS.md` and `MEMORY.md` in the workspace, so they survive context compaction and system resets. You can read and edit them.
- **Survives restarts and resets.** Restarting the host service doesn't stop running programs. `agent reset` rebuilds the system from a clean image and keeps the workspace, messages and memory.

**Devices and machines**

- **Whole USB devices**: sound cards, serial adapters, modems, USB sticks, network adapters, keyboards, barcode scanners and more. There is no list of allowed types; apart from what the host itself is using, you decide who gets what.
- **Not just USB**: onboard serial ports, I²C sensors and GPIO pins.
- **More machines.** Other Linux machines join as [execution nodes](docs/implementation/nodes.md). They can run agents, or only provide devices.

**Working together**

- **Agents work together.** They reach each other like machines on a LAN, and can message each other with `agent send`.
- **Agents manage agents.** Grant one instance admin rights and it can create, configure and look after the others with `agent admin`, including handing out devices.
- **Chat apps and voice calls.** Bind a Feishu or WeCom bot, or call an agent from the console.
- **Bring your own model.** OpenAI- or Anthropic-style endpoints, with keys from environment variables or files.

## Status

**Early and experimental; interfaces may still change.** The published v0.1.0 only has gVisor sandboxes. Virtual machines, containers and device passthrough came after it, so you need to build from source to use them.

- **Tested for real**: virtual machines and containers on an x86_64 host; a USB sound card, a modem (with its network interface), a USB serial adapter, I²C and GPIO passed from an ARM64 board to an agent on another machine.
- **Tested with simulated devices only**: USB sticks, keyboards, Wi-Fi adapters.
- **Not tested yet**: cameras, onboard serial ports, virtual machines on ARM64.

The [implementation records](#documentation) list what was tested and what the limits are. Feedback and contributions are very welcome.

## How it works

```text
             Linux host (x86_64 / ARM64)
 ┌────────────────────────────────────────────────┐
 │  agent-os  (one Rust service)                  │
 │   ├─ admin API   (HTTPS :7700, password login) │
 │   ├─ model loop  ──► your model endpoints      │
 │   ├─ storage     (SQLite or PostgreSQL)        │
 │   ├─ hardware    (USB/IP between nodes)        │
 │   └─ launchers   (VM · container · gVisor)     │
 │        │                                       │
 │   ┌────┴───────────┐   ┌────────────────┐      │
 │   │ KVM virtual    │   │ runc container │ ...  │
 │   │ machine        │   │  (no KVM)      │      │
 │   │  agent daemon  │   │  agent daemon  │      │
 │   │  bash, apt, …  │   │  bash, apt, …  │      │
 │   │  /workspace    │   │  /workspace    │      │
 │   └────────────────┘   └────────────────┘      │
 └────────────────────────────────────────────────┘
        ▲ other machines join as execution nodes
```

Each node reports which ways of running it supports, and a new instance uses the first one available: a **KVM virtual machine** (Cloud Hypervisor, its own kernel, the strongest isolation, from about 150 MiB each) or, without KVM, a **runc container** (shares the host kernel, user namespaces map root inside to an unprivileged range outside, from about 30 MiB each). gVisor is kept only for existing instances during the migration and will be removed in a later version; the console points out which instances still use it. Switching takes a system rebuild, which keeps the workspace and conversation. See [instance isolation](docs/implementation/isolation.md).

Each Debian 13 system boots systemd as PID 1. Use `systemctl` for services and `journalctl` for their logs. Scripts that run too long or are interrupted by a message move to the background, where `agent job` shows them; when one finishes, it wakes the agent. That is also how an agent waits for a sound, a button or a sensor without any model calls in the meantime. The guest service `agent.service` runs `agent daemon` and connects to the host over the bridge (vsock in a virtual machine). It is never restarted on its own: if the daemon exits, the instance powers off and the host starts a new generation.

Hardware stays where it is plugged in. The node that holds it exports it over USB/IP through the encrypted node connection, and the node running the instance attaches it: into the virtual machine's own kernel, or, for a container, only the granted device files and network interfaces. Onboard serial ports, I²C addresses and GPIO pins are emulated by the node as USB adapters. See [hardware](docs/implementation/hardware.md).

## Quick start

> These steps build from source, which includes virtual machines, containers and device passthrough. The [v0.1.0 packages](https://github.com/zsy5172/agent-os/releases) only have gVisor sandboxes. To build an installable package yourself, see [Build a package](#build-a-package).

### Requirements

- Linux on x86_64 or ARM64
- Rust via `rustup` (the pinned toolchain in `rust-toolchain.toml` is picked up automatically)
- For real instances: root, CNI plugins for networking, and either
  - **virtual machines**: a readable and writable `/dev/kvm` (GICv3 on ARM64), cgroup v2, `mkfs.ext4`, and the Cloud Hypervisor, virtiofsd and kernel files built by `scripts/build-vm.sh`; or
  - **containers**: `runc`, user namespaces, cgroup v2 (or a hybrid mount with a v2 layer) and a kernel that supports idmapped mounts
- For hardware: the `usbip-host` and `vhci-hcd` kernel modules on the nodes involved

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

### Run real instances

Set `[runtime] driver = "runsc"` (the name predates virtual machines; it means real instances, run as a VM, container or gVisor sandbox per node) and build what the instances need:

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
scripts/build-tools.sh target/tools   # musl-tools, bash-static
sudo install -D -m 0755 -t /opt/agent-os/bin target/tools/bin/agent target/tools/bin/bash
sudo scripts/build-rootfs.sh    # Debian 13 base system → /var/lib/agent-os/images (needs mmdebstrap, debian-archive-keyring, zstd)
sudo scripts/build-vm.sh /usr/lib/agent-os/vm   # only for virtual machines; run on Debian 13
```

Then add at least one `[[model_connections]]` entry. `[runtime] isolation = ["kvm", "container"]` limits which ways this machine offers. The [runtime](docs/implementation/runtime.md) and [isolation](docs/implementation/isolation.md) notes have the details.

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
| `[runtime]` | data directory, driver (`sim` or `runsc`), allowed ways of running (`isolation`), base systems, timeouts, instance networking |
| `[runtime.vm]` | Cloud Hypervisor, virtiofsd, kernel, initrd and module paths, system disk size |
| `[nodes]` | whether this machine runs instances itself, address pool for nodes |
| `[hardware]` | which kinds of local hardware are offered (`allow`), whether instances on other nodes may use them (`allow_remote`), whether USB/IP sources may be added (`allow_usbip`) |
| `[[model_connections]]` | model endpoints (`openai` or `anthropic` style), models, context and output limits, API key by env var or file |
| `[database]` | storage backend, see below |
| `[admin]` | listen addresses, TLS mode, username, Argon2id password hash, session lifetimes |

**Database.** With no `[database]` section, Agent OS uses SQLite at `<data_dir>/agent-os.db`, with nothing else to set up. To use a remote PostgreSQL instead, set `url = "postgres://user@host:5432/db"` and supply the password through `password_env` or `password_file`, never in the URL. CI runs the full test suite against both backends. See [storage](docs/implementation/storage.md).

## Documentation

Agent OS is developed docs-first: designs are written as proposals, and what has actually been built is recorded separately, with commits, tests and limitations. The docs are in Chinese for now.

- [Overview](docs/README.md): what admins and agents see, collaboration, restart vs. reset
- [Proposals](docs/proposals/README.md): the full design, from the Bash protocol to sandboxes, memory, the admin console and third-party agent backends
- Implementation records: [admin backend](docs/implementation/admin-backend.md) · [runtime](docs/implementation/runtime.md) · [instance isolation](docs/implementation/isolation.md) · [execution nodes](docs/implementation/nodes.md) · [hardware](docs/implementation/hardware.md) · [chat-app entry](docs/implementation/im-entry.md) · [storage](docs/implementation/storage.md) · [admin agent and messaging](docs/implementation/main-agent.md) · [Codex backend](docs/implementation/agent-backends.md) · [release and install](docs/implementation/release.md) · [backup and restore](docs/implementation/backup.md) · [deterministic replay](docs/implementation/replay.md) · [admin frontend](docs/implementation/admin-frontend.md) · [gVisor validation](docs/implementation/gvisor-systrap.md)

## Releases and verification

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) hosts native Linux packages, Debian 13 root filesystems and SHA256SUMS; from the next version on, also virtual machine files (install them with `install.sh --vm`). For Codex, keep the CLI and code-mode helper on the host. Pass `--codex-exec-server /path/to/codex-exec-server` to the installer on each execution host. Use the same Codex version throughout.

On a 1 GiB ARM64 Orange Pi running Main and two local Arch Linux ARM sandboxes, Codex 0.178.0 ran a reconciliation script and gpt-6.1-terra checked its output. The shared tool snapshot shrank from 371 to 81.5 MiB and survived a full stop and service restart. See the [test setup and limitations](docs/implementation/arm64-validation.md).

## Roadmap

- Publish a release with virtual machines, containers and device passthrough.
- Finish testing device passthrough with real USB sticks, cameras and onboard serial ports.
- Boot virtual machines on ARM64 KVM hosts, then remove gVisor.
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
