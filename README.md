# Platform Node

**单卡调度工作台** · [部署与验收手册](thesis/LAN.md)。一台 Linux 服务器运行网页、账号、数据库与调度服务。可信内网演示用 LAN HTTP，远程开发用本机 HTTP 配合 SSH 隧道。两个模式均无需配置浏览器证书。原 HTTPS 模式保留。

**单卡毕设入口** · [单机多用户调度、实测与答辩说明](thesis/README.md)。运行 `python3 thesis/lab.py --demo` 可在本机演练。单卡实测采用轻量节点与独立网页，无需启动下文的多节点平台。


> A crash-consistent, mutually-authenticated scheduler for text-inference jobs across a fleet of Linux x86_64 GPU workers — written in Rust.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Status: reference](https://img.shields.io/badge/status-reference%20implementation-informational.svg)](#project-status)

Platform Node schedules text-inference jobs across Linux x86_64 GPU workers. The scheduler keeps a queue and places jobs on workers that have a compatible model plan and free capacity. A compute node manages its local inference processes and reports GPU memory, loaded models, and active tasks.

| Program | Responsibilities |
| --- | --- |
| `compute-scheduler` 0.2.15 | Model catalog, admission journal, queue, dispatch, worker inventory, and an optional HTTPS gateway |
| `compute-node` 0.2.13 | Verified downloads, GPU placement, inference, streaming, and repetition detection |

Workers authenticate to the scheduler with mutual TLS. The optional gateway uses its own TLS credentials. The result transport for the browser experience path uses iroh and a configured relay.

## Why read this code

This **reference implementation** follows a text request from admission through inference and result delivery. The scheduler and worker can run without a web application.

- **Restart recovery.** The scheduler journals web admission state without storing prompts or tickets. It distinguishes queued work from requests that may have reached a worker. Installation, generation, run and attempt IDs fence off stale reports.
- **Local access controls.** Private state uses owner-only directories and files. Unix sockets check peer credentials, and file locks coordinate model installation and service ownership.
- **Authenticated connections.** Workers use mutual TLS with pinned client certificates. The gateway has separate credentials for backend and optional publisher access. The iroh result path uses signed endpoint registrations.
- **Resource planning with calibration.** Per-GPU VRAM estimates, multi-GPU tensor-split, and CPU-thread / host-memory budgets are calibrated against observed peaks, with a quarantine state for uncertain exits.

## Architecture

```mermaid
flowchart LR
    C[Browser] -->|HTTPS| B[Application backend]
    B -->|mTLS| G[HTTPS Gateway]
    G -->|Unix socket| S[compute-scheduler]
    S -->|mTLS heartbeat / dispatch| N[compute-node]
    N -->|spawns llama.cpp| M[GGUF model]
    N -->|iroh| R[Configured relay]
    R -->|result frames| C
```

## Repository layout

```
apps/compute-scheduler/    Control plane: queue, dispatch, gateway, admission journal
apps/compute-node/         Data plane: model pool, lifecycle, resource planning, remote link
crates/platform-node-link/ Wire protocol: framing, mTLS, heartbeat/assignment/report messages
crates/hardware-probe/     Local hardware discovery (NVML, CPU, memory)
scripts/platform-node/     Packaging, model prep, smoke tests, systemd service units
```

## From registration to a streamed answer

1. **Register a manifest.** The scheduler defaults to manual registration. An operator binds a plan name to a model, variant, artifact checksums and runtime settings. Registration alone does not download the model. Automatic publication requires explicit platform mode and a separate publisher certificate.
2. **Prepare files.** On demand, an authorized worker verifies and reuses cached files, downloads missing assets and builds a local execution plan. Protected runtime downloads require a compatible ticket issuer. Configure the HTTPS origin, service ID and private credential file together on the scheduler.
3. **Run inference.** The worker reuses an available instance or plans a load based on GPU memory and capacity. The [resource planner](apps/compute-node/src/resource_plan.rs) supports multi-GPU placement. Multiple models can share a worker when resources permit.
4. **Read the result.** A compatible web client can follow incremental reasoning and answer frames, resume from a cursor and cancel a task. The node checks the two text streams separately for loops. Consumers should preserve `stop_reason` and `usage_status` and keep unknown token counts distinct from zero.

### Waiting and recovery

The [scheduler queue](apps/compute-scheduler/src/queue.rs) holds up to 64 waiting jobs and 256 total tracked tasks. CLI jobs have a 120-second queue timeout. Web jobs can keep waiting. For a larger backlog the application backend must retain pending requests durably.

- If the gateway returns a retryable `queue_full` with `accepted=false`, back off and retry the same request with its original task ID.
- After a restart, restore a queued request only when the scheduler explicitly reports `replay_required=true` and `execution_state=not_executed`.
- Never resubmit `outcome_unknown` automatically. The worker may have executed that request.

## Build and test

Use Linux x86_64 with Rust, a C compiler, Python 3.9+ and OpenSSL.

```sh
cargo test --workspace --locked
cargo build --release --locked -p compute-scheduler -p compute-node
./target/release/compute-scheduler --help
./target/release/compute-node doctor --json
```

These tests use temporary files, synthetic artifacts and loopback HTTPS. They do not need a GPU or a model download.

```sh
python3 -B -m unittest discover -s scripts/platform-node -v
python3 -B apps/compute-node/tests/pull_https.py ./target/release/compute-node
python3 -B apps/compute-scheduler/tests/publication_https.py ./target/release/compute-scheduler
python3 -B apps/compute-scheduler/tests/wait_lifecycle_https.py ./target/release/compute-scheduler
```

Inference requires a compatible llama.cpp runtime, a GGUF model, and a node model plan. Consult the [scheduler setup](scripts/platform-node/service-packages/scheduler/README.txt) and [node setup](scripts/platform-node/service-packages/node/README.txt) for configuration and service commands. The examples use a local test endpoint.

## Package and install

Build on the oldest distribution you intend to support, then create one archive per binary.

```sh
(cd target/release && sha256sum compute-scheduler > compute-scheduler.sha256)
(cd target/release && sha256sum compute-node > compute-node.sha256)
python3 scripts/platform-node/package-services.py \
  --scheduler-binary target/release/compute-scheduler \
  --node-binary target/release/compute-node \
  --output dist --date "$(date +%Y%m%d)"
```

On the destination host, check the archive with its SHA-256 file, unpack it, and run `bash install.sh` as the service user. The installer registers the program in `~/.local/bin` and adds that directory to Bash's PATH. Configure and start the services using the package README, then run:

```sh
compute-scheduler status
compute-scheduler node list
compute-scheduler model list
compute-scheduler task list --json
compute-node status
compute-node gpu list
compute-node model list
compute-node generation show
```

The installer adds wrappers that read the configured state directory. When using a raw binary, supply that path explicitly, for example `./target/release/compute-scheduler model /path/to/state list`. Use `--json` for scripted queries. The installed `compute-scheduler model show PLAN` prints a summary and `compute-scheduler model manifest PLAN --json` prints a redacted manifest. Keep private exports out of version control.

### Upgrading from 0.1

Drain active workers and back up configuration and state before upgrading both programs. Follow the package instructions for `install.sh --upgrade`. Review the sample configs and verify certificate names before reconnecting. An old node config that omits `prepare_sources` keeps local plans and does not grant remote installation privileges. The example enables `prepare_sources.accept_published_models` for a trusted scheduler. The node config directory must be private (0700) and the file must be owner-only (0600).

Output limits follow the plan by default. The installed `compute-node generation unlimited` removes the fixed output token cap for future requests. Context, runtime and transport limits still apply. `compute-node generation plan` restores the plan policy. Both policies keep repetition detection enabled.

## Project status

The repository contains the scheduler, worker, protocol and Linux service tooling. Bring your own models, inference runtime and credentials. Browser delivery also requires a compatible application backend, browser client and relay. Those services, account management and an OpenAI-compatible API are outside this repository. Two opt-in integration tests require a model deployment and configured networking.

## License

Licensed under the [MIT License](LICENSE). The repetition guard adapts algorithms from [dsh-loop-detector](https://github.com/viego-qiin/dsh-loop-detector) under its [MIT notice](docs/platform-node/third-party/dsh-loop-detector-LICENSE.txt).
