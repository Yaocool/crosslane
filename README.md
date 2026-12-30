# crosslane

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust 1.97.1](https://img.shields.io/badge/Rust-1.97.1-orange?logo=rust)](rust-toolchain.toml)
[![Docker Ready](https://img.shields.io/badge/Docker-Ready-blue?logo=docker)](docs/startup-and-debugging.md#docker)
[![Auto Release Pipeline](https://github.com/Yaocool/crosslane/actions/workflows/docker-image.yml/badge.svg)](https://github.com/Yaocool/crosslane/actions/workflows/docker-image.yml)
[![Image: GHCR](https://img.shields.io/badge/Image-GHCR-blue?logo=github)](docker-compose.yml)

[English](README.md) | [简体中文](README.zh-CN.md)

Crosslane is a self-hosted API proxy for Kiro and GitHub Copilot accounts. It
offers Claude Messages, OpenAI Chat Completions, OpenAI Responses, and model
listing endpoints. Use `crosslaned` to run the service and `crosslane` to manage
accounts, services, and logs. Upstream credentials and client API keys are
separate.

## ⚠️ Important notice

**Service terms:** Accessing Kiro or GitHub Copilot through a proxy may not be
permitted under the terms that apply to a particular account. Review the
[Kiro terms notice](https://kiro.dev/downloads/),
[AWS Service Terms](https://aws.amazon.com/service-terms/),
[GitHub Copilot terms](https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features#github-copilot),
and your organization's policies before using Crosslane. Noncompliant use may
lead to account restrictions or service interruption.

**Disclaimer:** Crosslane is provided “as is” under the [MIT License](LICENSE),
without a warranty of upstream availability or continued account access. Users
are responsible for their credentials and use of upstream services. To the
extent permitted by applicable law, the maintainers are not liable for account
restrictions, service interruption, or related losses arising from use of this
project.

## Architecture

[![Crosslane routes requests to Kiro or GitHub Copilot. Kiro dynamic scheduling prefers the Claude model selected by ordinary mappings. Eligible requests can use gpt-5.6-terra when capacity runs out or the model or Claude group is confirmed absent. New requests return to Claude on recovery. Claude Code Auto Mode reviews tool calls through a separate Kiro request. The client runs the tools and returns results.](docs/assets/crosslane-architecture.png)](docs/assets/crosslane-architecture.png)

## Quick start

Run these commands from a checkout of this repository. Docker requires Docker
Engine and Compose on a Linux host:

```bash
./deploy/docker-setup.sh --build
crosslane health
```

The setup script installs a host `crosslane` command and stores service data in
the `crosslane-data` Docker volume. To use an available registry image, run the
script without `--build` or select a tag with `--image`. See the
[operations guide](docs/startup-and-debugging.md#docker) for upgrades and backup.

For a native build on Linux or macOS, install Rust and a C toolchain:

```bash
cp .env.example .env
cargo build --release --locked
./target/release/crosslaned
```

In another terminal at the repository root:

```bash
export PATH="$PWD/target/release:$PATH"
crosslane health
```

The example environment keeps local data in `.crosslane-dev`. Use an absolute
`CROSSLANE_HOME` when running commands from different directories.

## Create a service

Add a Kiro account using one of the supported login methods. For an imported
headless API key, provide `KIRO_API_KEY` in the CLI environment:

```bash
crosslane account add-api-key --email ci@example.com --region us-east-1
```

For enterprise SSO or GitHub Copilot accounts, follow
[account setup](docs/startup-and-debugging.md#accounts). Then create a listener
and keep the client key printed by the command:

```bash
crosslane service create --name main --host 127.0.0.1
crosslane account list
crosslane models list
crosslane ready
```

`health` checks that the daemon responds; `ready` checks whether a configured
service can accept work. A generation request is needed to verify upstream
access. Never use an upstream credential as the client key.

## Administration

The CLI manages local resources over the daemon's Unix socket. HTTP status checks
and optional Admin REST use an independent listener, normally `127.0.0.1:7651`,
enabled through `[status_http]`. [Admin REST](docs/admin-rest.md) uses dedicated
admin tokens; [Kiro Enterprise administration](docs/kiro-enterprise-admin.md)
uses AWS credentials stored by the daemon. Client keys, admin tokens, and AWS
credentials are separate.

## Connect a client

| Endpoint | Purpose |
| --- | --- |
| `POST /v1/messages` | Claude Messages |
| `POST /v1/messages/count_tokens` | Token counting |
| `POST /v1/chat/completions` | OpenAI Chat Completions |
| `POST /v1/responses` | OpenAI Responses |
| `GET /v1/models` | Available models |

For Claude Code, point `ANTHROPIC_BASE_URL` at your service URL, for example
`http://127.0.0.1:5580`, and set `ANTHROPIC_AUTH_TOKEN` to the client key.
Choose a model shown by `crosslane models list`. Other clients may need a
User-Agent policy exemption; see [client access](docs/startup-and-debugging.md#services-and-client-access).
Use TLS and restrict network access when exposing a service beyond the local host.

## Kiro scheduling and upgrades

After upgrading both `crosslane` and `crosslaned`, run `crosslane pool scheduling enable`.
The default `source_models = ["claude*"]` includes new Claude models automatically.
Kiro schedules the Claude model selected by the ordinary mapping. For example,
Opus mapped to Sonnet shares slots with requests for Sonnet. Eligible requests
spill over to `gpt-5.6-terra` when capacity runs out or trusted catalogs confirm
that the selected model or the entire Claude group is gone.
New requests return to Claude as slots recover. The initial scope covers untagged accounts.
Use `crosslane pool scheduling status` to check the active policy.
You can keep an existing `claude* → gpt-5.6-terra` mapping. The default policy skips
that direct mapping while active. Other mappings retain their priority. Disabling
scheduling restores the original mapping order.
Inspect the predicted path with `crosslane model-map test claude-opus-5 --service SERVICE --api-key KEY_ID --explain`.

New configurations include [capacity failover settings](crates/crosslane-core/src/config/capacity_failover.toml).
Enabling scheduling fills missing settings in older files. Explicit policies take precedence.
For a broader upgrade, preview `crosslane config migrate --dry-run` and run
`crosslane config migrate` to back up the file and add missing fields.
Migration preserves existing values and scheduling mode. See the
[scheduling guide](docs/kiro-scheduling.md) for capacity planning and permissions.

## Daily commands

```bash
crosslane status
crosslane service list
crosslane models list
crosslane pool list --abnormal
crosslane guide pool
crosslane stats --since 1h
crosslane logs show --tail 100
crosslane logs trace TRACE_ID
crosslane help --all
```

## Documentation

| Guide | Contents |
| --- | --- |
| [Operations](docs/startup-and-debugging.md) | Deployment, accounts, services, models, logs, and backup |
| [Kiro scheduling (Chinese)](docs/kiro-scheduling.md) | Tag-aware account rotation, Claude concurrency, model groups and approved failover |
| [Request processing](docs/request-processing.md) | Cache accounting, tool loading, latency, redaction, and compaction |
| [Client compatibility](docs/client-compatibility.md) | Tool protocols, web search, attribution, CRS, and upstream refusals |
| [Admin REST API](docs/admin-rest.md) | Admin tokens, local accounts and services, bulk operations, JSON response export |
| [Kiro Enterprise administration](docs/kiro-enterprise-admin.md) | AWS credentials, user details, direct/group subscriptions, and plan changes |
| [Contributing](CONTRIBUTING.md) | Development, validation, and documentation maintenance |

Crosslane is licensed under [MIT](LICENSE).
