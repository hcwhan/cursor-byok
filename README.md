<div align="center">

# cursor-byok

A local backend for Cursor: bring your own model APIs, keep Agent tools, Skills, and MCP.

[中文说明](./README-CN.md) · [Download](https://github.com/zkldwxz/cursor-byok/releases/latest) · [Telegram](https://t.me/cursor_byok)

[![Release](https://img.shields.io/github/v/release/zkldwxz/cursor-byok?style=flat-square)](https://github.com/zkldwxz/cursor-byok/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/zkldwxz/cursor-byok/total?style=flat-square)](https://github.com/zkldwxz/cursor-byok/releases)
[![License](https://img.shields.io/github/license/zkldwxz/cursor-byok?style=flat-square)](./LICENSE)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey?style=flat-square)](https://github.com/zkldwxz/cursor-byok/releases/latest)

</div>

![Connect cursor-byok to a wide range of model APIs](./images/en-brand-1.png)

![cursor-byok dashboard](./images/en-home-1.png)

## What this project is

**cursor-byok** runs on your machine as Cursor's local backend. Cursor talks to this service instead of (or alongside) the official cloud; the service forwards model calls to the OpenAI- or Anthropic-compatible APIs you configure.

API keys and settings stay on disk. Model traffic still goes to the provider you chose. This project is independent and is not affiliated with Cursor.

This repository, [zkldwxz/cursor-byok](https://github.com/zkldwxz/cursor-byok), is where the app is maintained and released. See [Origin](#origin) for the archived upstream it continues.

## Features

- **Your model channels:** endpoint, credentials, model ID, headers, and extra parameters per model.
- **Protocols:** OpenAI Responses, OpenAI Chat Completions, Anthropic Messages.
- **Magpie provider:** connect once to your local gateway and follow its chat models and routing groups.
- **Agent loop:** tool calling, Skills, MCP, subagents, and multi-turn history.
- **Local store:** SQLite checkpoints, startup pruning of dead lineages, and a one-file device migration export.
- **Operations UI:** model editor, connection tests, token/cache metrics, plugins, and system settings.
- **Desktop app:** macOS, Windows, and Linux, with in-app updates from this repository's GitHub Releases.

## Quick start

Requires Cursor 3.31 or later; releases are tested on Cursor 3.31.15 and 3.32.4. Earlier versions are not supported. Upgrade Cursor first if it does not work.

1. Download the latest build for your OS from [GitHub Releases](https://github.com/zkldwxz/cursor-byok/releases/latest).
2. Open cursor-byok → **Cursor**, and initialize the local CA when prompted.
3. Open **Model Settings**, add a model (server URL, API key, model ID), save, and run **Test**.
4. Once the system trusts the CA, start **Grok BYOK** first. It will start local takeover unless you previously turned it off.
5. Open **Grok Build** or **Cursor** as usual. Quit it completely first if it was already open. Start a new chat and pick the model you configured.

Existing chats opened before the first successful connection will not pick up the local backend.

Grok Build SSH Agents run on the remote host. Taking over their inference requires a per-host loopback reverse forward, the public CA, and Node environment proxy settings. The desktop takeover switch manages the local proxy; it does not rewrite remote host configuration.

**Control SSH Agents from a paired phone:** expose the remote Agent Host over a local IPC endpoint and register it in `~/.cursor-byok-v3/ssh-agent-hosts.json`.

On macOS/Linux, forward the remote Unix socket to a private local directory with OpenSSH (keep it private; do not bind a public TCP port):

```bash
install -d -m 700 "$HOME/.cursor-byok-v3/ssh"
ssh -NT -o ExitOnForwardFailure=yes \
  -L "$HOME/.cursor-byok-v3/ssh/dev.sock:/home/dev/.grok/agent-host-daemon/daemon.sock" dev
```

Register the host and the exact allowed remote workspace paths in `~/.cursor-byok-v3/ssh-agent-hosts.json`:

```json
[{"host":"dev","socket":"/Users/me/.cursor-byok-v3/ssh/dev.sock","workspaces":["/srv/app"]}]
```

On Windows, OpenSSH cannot bind a local named pipe or Unix socket listener; use a loopback-only TCP forward (do not expose it publicly):

```powershell
ssh -NT -o ExitOnForwardFailure=yes -L 127.0.0.1:26511:/home/dev/.grok/agent-host-daemon/daemon.sock dev
```

```json
[{"host":"dev","socket":"tcp://127.0.0.1:26511","workspaces":["/srv/app"]}]
```

If another forwarder creates a Windows named pipe, `socket` can also be `\\\\.\\pipe\\<name>` (escape backslashes in JSON). `socket` accepts an absolute path, `\\\\.\\pipe\\<name>`, or a loopback `tcp://127.0.0.1:<port>` / `tcp://[::1]:<port>` address. Keep the forward and the remote Agent Host running. A paired phone can then create and resume chats and select mode, model, and reasoning effort. Unforwarded SSH conversations remain read-only. The control socket does not replace the inference reverse forward needed by BYOK models. See the [SSH forwarding example](README-CN.md#快速开始).

**Settings → Cache warmup** is off by default. When enabled, completed takeover conversations with at least 25K input tokens and a cache-read receipt on a built-in provider channel can replay the last inference request once after 15 minutes of inactivity. This is recorded as a separate, potentially billable model call; its output is not added to chat history and its tool calls are not executed.

## Model settings

Each saved model is one upstream channel.

![cursor-byok model settings](./images/en-model-1.png)

| Family | Type | Protocol |
| --- | --- | --- |
| Claude | **Anthropic** | Messages API |
| GPT / OpenAI | **OpenAI** | **Responses API** (preferred; Chat Completions often drops prompt cache) |
| Everything else | **OpenAI** | **Chat Completions API** |

Useful fields: type, protocol, server URL (base or full), API key, upstream model ID, display name shown in Cursor, context / max-output tokens, reasoning effort, JSON headers, and extra JSON body fields. Only send fields the provider documents.

For an upstream model and account with Ultrafast access, select **OpenAI → Responses**, enable extra JSON body fields, and set `"service_tier": "ultrafast"`. This sets the model's default tier. Cursor's **Speed** menu can select Standard or Fast explicitly. Clients that do not select a tier explicitly use the saved model setting. BYOK sends `default`, `priority`, or `ultrafast`, and the Responses `service_tier` reports the tier the provider used.

For Magpie, start the gateway locally, open **Cursor → Magpie → Connect**, then choose which models to enable. The app discovers the loopback port, refreshes the catalog on startup and every ten minutes, and keeps your manual providers unchanged.

## Web search providers

The built-in web search sends each query to [Exa's public MCP service](https://github.com/exa-labs/exa-mcp-server) without an account. Do not include private workspace data in queries. Anonymous access is rate-limited; when the limit is used up, the tool reports it and there is no other built-in source. Exa's client is open source; its hosted search is not.

If you search a lot, add your own search MCP in Cursor's MCP settings, for example Exa with your [own account](https://github.com/exa-labs/exa-mcp-server#authentication):

```json
{"mcpServers":{"exa":{"url":"https://mcp.exa.ai/mcp?tools=web_search_exa"}}}
```

Any other search MCP works as well. It is available next to the built-in tool and does not replace it.

## Local and Remote SSH workspace search

**SemanticSearch is a built-in tool** in every mode. When a conversation turn starts, it prepares the index on the machine that holds the code (local or over SSH) while the model starts responding. On first use it delivers and verifies the program and model. Later turns reindex only changed files. The editor's native Grep (ripgrep) and Glob are available while the index is preparing or if preparation fails. Use Grep for built-in search in Windows workspaces.

Cursor executes Grep, Glob and Read in the workspace. [BYOK Workspace Symbols](apps/workspace-symbols/README.md) ships a single VSIX that bundles the `byok-semantic` binary for every supported platform, so no `cargo install` is needed. When Cursor takeover is enabled the desktop app shows a banner on the Cursor page to install or update the extension in one click (or save the VSIX to Downloads); installing reloads the window's extension on next window reload. Each trusted root then registers `semantic-…` for finding code by name or behavior and `symbols-…` for definitions, implementations and references. `byok-semantic` embeds and indexes locally on the host that holds the files; `symbols-…` answers from the language extensions already loaded in that Cursor window and needs no extra install. For SSH remote hosts: install the VSIX locally first, then click **Install in SSH: …** on it in Cursor's Extensions view — the same VSIX is copied to the remote and picks the right bundled binary there.

Keep BYOK and Magpie on the desktop machine. In an SSH window run **BYOK: Check Remote Inference Route**. If the effective `cursorAgentHost.remoteInferenceRoute` is `auto` or `never`, set it to `always` in Remote Settings and reload that window. In Cursor 3.31.15 private-inference remotes ignore this setting. The command reports configuration, not a live connectivity test.

### SSH conversation recovery, memory and disk usage

- BYOK restores Blob data from its local store first and requests missing roots from Cursor. Up to four roots are restored concurrently. The provider receives them in checkpoint order.
- Open the repository itself as the remote workspace. Review the files in Cursor's indexing settings and use `.cursorindexingignore` for datasets, logs and build output that should stay out of the index. Use `.cursorignore` when Cursor's native Agent tools should skip those files as well. Shell and MCP tools follow the host's file permissions. [Cursor ignore files](https://cursor.com/docs/reference/ignore-file)
- `remote.SSH.serverShutdownTimeout` defaults to 300 seconds after the last client disconnects. For a single-user host, tune it to your reconnect frequency. `remote.SSH.localServerDownload` set to `always` downloads on the desktop and transfers the archive to the remote. `off` downloads on the remote. `auto` uses the desktop when the remote download fails.
- With Cursor 3.31.15 / Remote SSH 1.1.17, the Linux/macOS startup script keeps the five most recent entries per architecture and skips running versions. The product configuration in this release sets the default location to `~/.cursor-server`. Check previous `remote.SSH.serverInstallPath` locations too. On the remote host, use `du -sh ~/.cursor-server/bin/*/* 2>/dev/null` for build disk usage and `ps -u "$(id -un)" -o pid,ppid,rss,comm` for your processes' resident memory.

## Browser DevTools extension & Ago Lite

- **Grok Build DevTools Bridge (bundled companion extension):** open-sourced under [apps/browser-extension/](apps/browser-extension/README.md) and packaged with every GitHub Release as `grok-build-devtools-browser-<version>.zip`. Unzip and load it in Chrome/Edge (`chrome://extensions` with Developer mode); it connects to your local Grok BYOK automatically without pairing and isolates pages inside Chrome's blue **Grok Build** tab group.
- **[Ago Lite (`ago-browser`)](https://github.com/zkldwxz/ago-browser) (recommended standalone browser MCP):** if you want a more general-purpose, dedicated browser extension and standalone MCP server that works across any MCP client, use our standalone open-source project **Ago Lite** — it lets multiple agents share your daily Chrome/Edge/Chromium via named tab groups with visible on-page click feedback.

## Tab completion

Cursor Tab is a separate service; it does not go through your chat model channel. In **System Settings → TAB**:

- **Grok Build direct:** the official Tab service for the Cursor account currently signed in.
- **Public service (default):** the shared Tab endpoint, no extra setup.
- **Custom:** a self-hosted Tab server. The last published tree is on the archived upstream: [`cursor-tab-server`](https://github.com/leookun/cursor-byok/tree/archive/v0.0.49/cursor-tab-server).

Restart Cursor and open a new chat after changing Tab mode.

## Official Cursor account

cursor-byok can sit next to a real Cursor login:

- Sign in with your own Cursor account. If an older fake account is still logged in, sign it out first.
- Official models and local models can be mixed when the account has official quota.
- **Auto uses official models only.** With no official quota, pick a local model yourself.
- Indexing, plugins, and other Cursor IDE features keep working.

## Data flow

```text
Cursor desktop
    │  Agent requests, tool results, KV blobs
    ▼
cursor-byok (this app, on your machine)
    │  OpenAI / Anthropic compatible HTTP
    ▼
The model API you configured
```

Keys never leave the local SQLite store except as request headers to that API.

## Project layout

```text
.
├── apps/desktop/          Desktop UI (React) and Tauri shell
├── server/                Local Cursor backend, store, plugins, control API
├── apps/workspace-symbols/ Cursor workspace symbol search extension
├── crates/semble-core/    Indexing and hybrid retrieval for byok-semantic and benchmarks
├── protocols/cursor/      Captured Cursor protobuf (single source)
├── support/               Protocol extractor, capture tools, benchmarks
├── .agents/skills/        Area rules for contributors
└── .github/workflows/     CI and desktop GitHub Releases
```

The standalone server binds management to `127.0.0.1:3001` (`CURSOR_CONTROL_ADDR` must be loopback), and inference to `127.0.0.1:3000` (`CURSOR_LISTEN_ADDR`). The inference listener only serves `/byok/v1/*`; the external API is disabled by default and requires a key when enabled. Docker exposes only inference. On desktop, see Settings → External API for the bound address.

## Using rules

- **Project rules:** Put rules in the workspace's `.cursor/rules/` or use `AGENTS.md` where Cursor supports it. For SSH, keep project rules in the remote checkout. Cursor decides which rules apply and supplies them to BYOK as request context.
- **Personal rules:** Manage them in Cursor's Rules settings, or create `~/.cursor-byok-v3/rules/personal/` on the BYOK machine and add plain Markdown files such as `language.md`. BYOK applies these files globally in filename order. Cursor's rule sync manages the parent directory, so keep handwritten rules in `personal/`. Mirrored rules with a Git origin apply only to matching workspace repositories.
- **Verify:** Start a new BYOK conversation with a harmless rule such as “Start the answer with RULES_OK”. Rule changes append updated context rather than rewriting earlier conversation history.

## Development

Need Rust, Node.js / npm, and Tauri 2 system libraries.

```bash
npm --prefix apps/desktop install
make dev-web          # server + Vite
make dev-desktop      # Tauri
make check            # local repository checks; CI also audits dependencies
```

See [AGENTS.md](./AGENTS.md) and [`.agents/skills/`](.agents/skills/) before changing an area.

## Origin

cursor-byok was created by [leookun](https://github.com/leookun) in [leookun/cursor-byok](https://github.com/leookun/cursor-byok). That repository was **archived in October 2026**.

**This repository is the continuation:** bug fixes, provider support, store/pruning work, updater signing, and GitHub Releases are published from [zkldwxz/cursor-byok](https://github.com/zkldwxz/cursor-byok). Installers and `latest.json` / `update.json` point here.

The original MIT-licensed code remains the foundation. Credit belongs with the original author and everyone who contributed upstream; this repo adds maintenance on top of that tree.

## Community

- [Telegram](https://t.me/cursor_byok)
- QQ: `1095916242`, `1094411438`, `1095918002`, `1094419321`

When reporting a problem, include OS, cursor-byok version, model type, protocol, a redacted endpoint, the error, and reproduction steps. Do not paste API keys.

## License

[MIT License](./LICENSE). Copyright (c) 2026 leookun, zkldwxz.

Original contributors:

<a href="https://github.com/leookun/cursor-byok/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=leookun/cursor-byok" alt="contributors to leookun/cursor-byok" />
</a>
