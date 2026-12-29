# Agent OS

**Talk to one agent. It puts all your machines, and the devices plugged into them, to work.**

English · [简体中文](README.zh-CN.md)

Agent OS is a Rust service you install on your own Linux machines: a cloud server, a box at home, a dev board in the office. You tell the manager agent what you want. It picks the machines, enables the devices, creates agents, hands out the work and reports back. Every agent has its own computer (a virtual machine or a container), so when one breaks, the others keep working.

## An example

You have a server, and a dev board with 1 GB of memory and a microphone plugged in. You write one message to the manager (we used Chinese):

> Two things. First, whenever there's a loud noise in the office, note the time and how loud it was. Don't keep recordings. Leave it running; I'll ask you when I want to know. Second, count the twin primes below 100 billion. Just tell me the number, then you can put that machine away.

The message names no machine, device or agent. The manager works those out:

```text
                        You
                         │  one conversation
                    ┌────┴────┐
                    │ Manager │  picks machines, enables devices,
                    └────┬────┘  hands out work, checks results
           ┌─────────────┴─────────────┐
 ┌─────────┴──────────┐      ┌─────────┴──────────┐
 │ Dev board (ARM64)  │      │ Server (x86_64)    │
 │                    │      │                    │
 │ Noise monitor agent│      │ Twin prime agent   │
 │ /dev/aos/office-mic│      │ virtual machine    │
 └────────────────────┘      └────────────────────┘
```

- It found the microphone on the board, enabled it, and created an agent there to listen. It created a second agent on the server to do the counting. Both jobs were handed out within 40 seconds.
- During the count we killed that agent's virtual machine. It recovered by itself in about 6 seconds and started the count again. The noise monitor and the manager weren't affected.
- After eight and a half minutes the manager replied: there are 224,376,048 pairs, two separate sieves agree, the counting agent has been put away, and the noise monitor is still running and stores only times and levels.
- From then on you just ask: *"When was the loudest one?"* or *"Make it a bit more sensitive, 5 dB lower."* The manager takes it up with the right agent.
- We killed the manager's own virtual machine too. It was back in about 6 seconds, carried on answering, and still knew what it had been asked to do.

All of this ran on real machines, with gpt-6-luna as the model. A tone from a speaker stood in for the noise, and both machines were on the same local network. See the [test record and its limits](docs/implementation/main-agent.md#端到端只跟总管说话2026-12-26) (in Chinese).

### A second example: talk to the device

This time the board also has a speaker and a lamp, and the agent runs in a virtual machine on another server. You write: *"Keep listening to the microphone. When I say something, decide for yourself what to do, then answer through the speaker."* The agent installs speech recognition and synthesis, and writes the program that waits for a voice. Then you talk to the board:

- You say *"It's dark, I can't read my book."* The lamp comes on, and it answers: *"I've turned the lamp on for you. You should be able to read now."*
- You say *"From now on, when I say good night, turn the lamp off."* It writes that into its memory. Later you just say *"Good night"*, and the lamp goes out.
- When nobody speaks, it waits, and no model calls are made.

This doesn't use Agent OS's own voice calls, and there is no code for lamps. The agent built all of this on its own computer, over 7 messages. The lamp was the board's own LED, and synthesized speech stood in for a person; see the [test record](docs/implementation/hardware.md#端到端用另一台机器的麦克风音箱和灯) (in Chinese).

## Why Agent OS?

- **You only say what you want.** How many machines there are, where a device is plugged in and which agent gets the job is the manager's business. When you do want details, every agent's conversation, scripts and output are in the web console.
- **It doesn't matter which machine.** A device stays plugged in where it is, and the agent using it can run somewhere else. To the agent it is an ordinary device under `/dev/aos/`, used with standard Linux tools. No plugin per device.
- **One failure stays one failure.** Each agent has its own virtual machine or container. A crashed program or a broken system affects only that agent. A computer that dies unexpectedly recovers by itself, and a broken system can be reset.
- **The computers last, and they're yours.** Installed software, finished programs and your corrections all stay. Everything runs on your own machines, with the model endpoint you choose.

## Features

**The manager**

- **Looks after machines and agents.** With `agent admin` it sees each machine's resources and latency, creates, configures, starts, stops and archives other agents, and reads their conversations and jobs.
- **Looks after devices.** When you plug in something new, it can find it, enable it and hand it to an agent, then let you know. Devices the host itself is using can't be enabled.
- **Hands out work and reports back.** Agents message each other with `agent send`, and a stopped agent gets its messages when it starts. Every admin action is in the audit log, and configurations can be restored to earlier versions.
- **Optional.** Without a manager, you create agents in the web console and write to them directly.

**Each agent's computer**

- **One per agent.** A virtual machine where KVM is available (Cloud Hypervisor), otherwise a container (runc with user namespaces). Inside: root, its own `/workspace`, background jobs and reminders.
- **Bash for actions.** Chat Completions and Responses use a single `bash` tool by default. A final answer goes back to the user or the agent that sent the task. Use `agent reply` to address a specific message.
- **Long-term memory.** Preferences and corrections go into `AGENTS.md` and `MEMORY.md` in the workspace, so they survive context compaction and system resets. You can read and edit them.
- **Survives restarts and resets.** Restarting the host service doesn't stop running programs. `agent reset` rebuilds the system from a clean image and keeps the workspace, messages and memory.

**Devices and machines**

- **Whole USB devices**: sound cards, serial adapters, modems, USB sticks, network adapters, keyboards, barcode scanners and more. There is no list of allowed types.
- **Not just USB**: onboard serial ports, I²C sensors and GPIO pins.
- **More machines.** Other Linux machines join as [execution nodes](docs/implementation/nodes.md) and connect back to the main one. They can run agents, or only provide devices. Agents on different machines can reach each other.

**Ways in, and models**

- **Chat apps and voice calls.** Bind a Feishu or WeCom bot, call an agent from the console, or say a wake word to a microphone on any of your machines and talk to it ([details](docs/implementation/live.md#从设备上通话), in Chinese).
- **Open the web pages agents make.** An agent asks for an address with one command, and any browser signed in to the console can open it, whichever machine the agent runs on ([details](docs/implementation/pages.md), in Chinese).
- **Bring your own model.** OpenAI- or Anthropic-style endpoints, with keys from environment variables or files.
- **Easy on tokens.** No model calls while nothing is happening. Conversations only ever grow at the end, and compaction reuses the same prefix, so the provider's prompt cache keeps hitting ([measured](docs/implementation/runtime.md#提示词缓存与压缩2026-12-26): 80% to 97% of input tokens).

## Status

**Early and experimental; interfaces may still change.** Everything above is in [v0.4.0](https://github.com/zsy5172/agent-os/releases/tag/v0.4.0).

- **Tested for real**: one message to the manager, which picks machines, enables a device, hands out the work and reports back; virtual machines and containers on an x86_64 host; agents running on a real Codex account; opening web pages made by agents on two machines in a browser; a USB sound card, a modem (with its network interface), a USB serial adapter, a USB stick, I²C and GPIO passed from an ARM64 board to an agent on another machine.
- **Tested with simulated devices only**: keyboards, Wi-Fi adapters. Onboard serial ports have only been tested with the chip's internal loopback, not with an attached device.
- **Built, but not yet tried against the real services**: Feishu and WeCom bots, GPT-Live voice calls (including the wake word), the official Claude API, push notifications on phones.
- **Not tested yet**: passing devices across the internet, cameras, virtual machines on ARM64, long runs.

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
 │   └─ launchers   (VM · container)              │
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

Each node reports which ways of running it supports, and a new instance uses the first one available: a **KVM virtual machine** (Cloud Hypervisor, its own kernel, the strongest isolation, from about 150 MiB each) or, without KVM, a **runc container** (shares the host kernel, user namespaces map root inside to an unprivileged range outside, from about 30 MiB each). Switching takes a system rebuild, which keeps the workspace and conversation. See [instance isolation](docs/implementation/isolation.md).

Each Debian 13 system boots systemd as PID 1. Use `systemctl` for services and `journalctl` for their logs. Scripts that run too long or are interrupted by a message move to the background, where `agent job` shows them; when one finishes, it wakes the agent. That is also how an agent waits for a sound, a button or a sensor without any model calls in the meantime. The guest service `agent.service` runs `agent daemon` and connects to the host over the bridge (vsock in a virtual machine). It is never restarted on its own: if the daemon exits, the instance powers off and the host starts a new generation.

Hardware stays where it is plugged in. The node that holds it exports it over USB/IP through the encrypted node connection, and the node running the instance attaches it: into the virtual machine's own kernel, or, for a container, only the granted device files and network interfaces. Onboard serial ports, I²C addresses and GPIO pins are emulated by the node as USB adapters. See [hardware](docs/implementation/hardware.md).

## Quick start

### Requirements

- Linux on x86_64 or ARM64, with systemd and root
- CNI plugins for networking (`containernetworking-plugins` on Debian) and iptables, and either
  - **virtual machines**: a readable and writable `/dev/kvm` (GICv3 on ARM64), cgroup v2 and `mkfs.ext4`; or
  - **containers**: `runc`, user namespaces, cgroup v2 (or a hybrid mount with a v2 layer) and a kernel that supports idmapped mounts
- For hardware: the `usbip-host` and `vhci-hcd` kernel modules on the nodes involved

### Install

```sh
v=v0.4.0; arch=$(uname -m)
for f in agent-os-$v-$arch.tar.gz rootfs-debian-13-$arch.tar.zst vm-$arch.tar.zst SHA256SUMS; do
  curl -fLO https://github.com/zsy5172/agent-os/releases/download/$v/$f
done
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf agent-os-$v-$arch.tar.gz
sudo agent-os-$v-$arch/install.sh --rootfs rootfs-debian-13-$arch.tar.zst --rootfs-name debian-13 --vm vm-$arch.tar.zst
agent-os admin hash-password        # put the hash in [admin] password_hash
sudoedit /etc/agent-os/agent-os.toml
sudo systemctl enable --now agent-os
```

Three things to change in the config: `[runtime] driver = "real"` (real instances, run as a VM or a container depending on the node), the password hash, and at least one `[[model_connections]]` entry (put the key in a 0600 file and point `api_key_file` at it). A machine without KVM doesn't need the virtual machine files; leave out `--vm`.

Open `https://<this machine>:7700`. The certificate is self-signed; `sudo agent-os admin tls-fingerprint` prints its fingerprint. Create an instance and turn on admin rights in its settings: that is your manager, and from then on you write to it. Other machines are invited from the nodes page.

### Build from source

You need Rust via `rustup`; the pinned toolchain in `rust-toolchain.toml` is picked up automatically.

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

### Run real instances from your own build

Set `[runtime] driver = "real"` and build what the instances need:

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
scripts/package.sh v0.4.0          # dist/agent-os-v0.4.0-<arch>.tar.gz (musl-tools, bash-static)
scripts/check-package.sh dist/agent-os-v0.4.0-$(uname -m).tar.gz
tar -xzf dist/agent-os-v0.4.0-$(uname -m).tar.gz && cd agent-os-v0.4.0-$(uname -m)
sudo ./install.sh                  # binary, /opt/agent-os tools, config if missing, systemd unit
sudo systemctl enable --now agent-os
```

To update, run the new package's `install.sh` and `systemctl restart agent-os`. Running instances keep going and are reconnected; they pick up the new tools when restarted. See [release](docs/implementation/release.md).

To back up an instance, stop it in the admin console, then run `agent-os backup --instance <ID> --out inst.tar.zst`; `agent-os restore --instance <ID> --from inst.tar.zst` puts it back. Symlinks are archived as link text and never followed, and mount points inside are skipped. Back up the database separately (the SQLite file or `pg_dump`). See [backup](docs/implementation/backup.md).

## Configuration

Everything lives in one TOML file, `/etc/agent-os/agent-os.toml` by default. Start from [`configs/agent-os.example.toml`](configs/agent-os.example.toml), which documents each field.

| Section | What it controls |
| --- | --- |
| `[runtime]` | data directory, driver (`sim` or `real`), allowed ways of running (`isolation`), base systems, timeouts, instance networking |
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
- Implementation records: [admin backend](docs/implementation/admin-backend.md) · [runtime](docs/implementation/runtime.md) · [instance isolation](docs/implementation/isolation.md) · [execution nodes](docs/implementation/nodes.md) · [hardware](docs/implementation/hardware.md) · [chat-app entry](docs/implementation/im-entry.md) · [storage](docs/implementation/storage.md) · [admin agent and messaging](docs/implementation/main-agent.md) · [Codex backend](docs/implementation/agent-backends.md) · [release and install](docs/implementation/release.md) · [backup and restore](docs/implementation/backup.md) · [deterministic replay](docs/implementation/replay.md) · [admin frontend](docs/implementation/admin-frontend.md)

## Releases and verification

[GitHub Releases](https://github.com/zsy5172/agent-os/releases) hosts native Linux packages, Debian 13 root filesystems, virtual machine files and SHA256SUMS. For Codex, keep the CLI and code-mode helper on the host. Pass `--codex-exec-server /path/to/codex-exec-server` to the installer on each execution host. Use the same Codex version throughout.

## Roadmap

- Test device passthrough between machines on different networks.
- Finish testing device passthrough with real cameras and devices attached to onboard serial ports.
- Boot virtual machines on ARM64 KVM hosts.
- Exercise the official API-key flow and real rate limits for Codex. Evaluate Claude Code and other backends.
- Test the Anthropic adapter against a live endpoint and expand routine dual-architecture sandbox coverage.

## Contributing

Contributions of every size are welcome: bug reports, questions, docs fixes and code.

- **Have a long-running job you'd like an agent to own?** Open an issue and tell us about it. Real use cases shape the design.
- **Changing behaviour?** Start from the relevant proposal. Code follows the docs, so if an interface changes, update its examples and test cases in the same PR.
- **Open PRs against `dev`.** `main` holds the latest release; new work lands on `dev` first. Before opening one, run what CI runs:

  ```sh
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
  ```

- **Docs** follow the conventions in the [contributing guide](docs/CONTRIBUTING.md). Use synthetic data only: no real terminal sessions, private paths, user identifiers or secrets.

## License

Agent OS is licensed under the [GNU Affero General Public License v3.0](LICENSE).
