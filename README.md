<p align="center"><img src=".github/cutex-logo.png" width="120" alt="Cutex logo"></p>

# cute-codex

cute-codex is the Native coding agent runtime for [cutex](https://github.com/senxiu-official/cutex)
and [Cutex Desktop](https://github.com/senxiu-official/cutex-desktop). It is maintained as a fork of
[OpenAI Codex](https://github.com/openai/codex). The fork lets cutex deliver external input to running
threads and includes app-server integration changes documented in [CUTE-CODEX-CHANGES.md](CUTE-CODEX-CHANGES.md).

## Install

Follow the [Cutex install guide](https://github.com/senxiu-official/cutex-desktop/blob/release/docs/install/AGENT-INSTALL.md). It covers both signed packages and source builds.
Choose the Native version specified for your cutex release.

[GitHub Releases](https://github.com/senxiu-official/cute-codex/releases) carry signed Native
archives for Linux x64 and Windows x64 in the first batch. On macOS, Cutex Desktop connects to a compatible remote host running cutex. The local macOS backend and Native runtime will be available after the fix. Each archive includes `codex`,
`codex-app-server`, `codex-code-mode-host`, `codex-exec-server` and the app-server protocol schema.
Verify each archive with its minisign signature using the key in the install guide.

安装 cute-codex 时请按 [Cutex 安装指南](https://github.com/senxiu-official/cutex-desktop/blob/release/docs/install/AGENT-INSTALL.md) 选择后端所需的 Native 版本。
首批提供 Linux x64 和 Windows x64 发布包。Apple 芯片 Mac 发布包随后提供。

### Linux sandbox requirements

Check the [Cutex installation guide](https://github.com/senxiu-official/cutex-desktop/blob/release/docs/install/AGENT-INSTALL.md) for system bubblewrap and Linux host requirements. A host policy that blocks the required sandbox features can prevent startup.

## Linux sandbox requirements

The Linux Native 0.172.0-r74 package requires system bubblewrap (`bwrap`), `pidfd_open`
(Linux 5.3 or newer), and a host policy that permits sandbox startup. AppArmor rules that block
user namespaces can prevent transparent TCP proxy mode from starting.

## Source and upstream

The `release` branch currently contains the r70 source and the release workflows. For r74 or a later
build, use the matching tag under [Releases](https://github.com/senxiu-official/cute-codex/releases).
The `main` branch follows upstream.
See [contributor instructions](AGENTS.md) for the local build and test entry points.
For the official OpenAI CLI or its installers, see the [upstream README](https://github.com/openai/codex).
The fork uses [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
