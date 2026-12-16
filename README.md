# Rapira for Windows

[![CI](https://github.com/rapira-rs/rapira-windows/actions/workflows/ci.yml/badge.svg)](https://github.com/rapira-rs/rapira-windows/actions/workflows/ci.yml) [![codecov](https://codecov.io/gh/rapira-rs/rapira-windows/graph/badge.svg)](https://app.codecov.io/gh/rapira-rs/rapira-windows) [![Release](https://img.shields.io/github/v/release/rapira-rs/rapira-windows)](https://github.com/rapira-rs/rapira-windows/releases) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE) [![Docs](https://img.shields.io/badge/docs-rapira.rs-4682b4)](https://rapira.rs)
![CodeRabbit Pull Request Reviews](https://img.shields.io/coderabbit/prs/github/rapira-rs/rapira-windows?utm_source=oss&utm_medium=github&utm_campaign=rapira-rs%2Frapira-windows&labelColor=171717&color=FF570A&link=https%3A%2F%2Fcoderabbit.ai&label=CodeRabbit+Reviews)

Rapira is a PHP application server written in Rust for Windows. One server process runs HTTP and gRPC pools of thread-safe (ZTS) PHP workers on Windows 10, Windows 11, and Windows Server (x64) and Windows 11 (ARM64). Run existing PHP apps per request in classic mode, or keep them in memory across requests in worker and dispatcher modes.

[Documentation](https://rapira.rs/docs/intro/) | [Installation](https://rapira.rs/docs/intro/installation) | [Quickstart](https://rapira.rs/docs/intro/quickstart) | [Configuration](https://rapira.rs/docs/configuration) | [Frameworks](https://rapira.rs/docs/frameworks/)

## Install

### WinGet

WinGet installs Rapira with ZTS PHP 8.6 and the matching Visual C++ Redistributable for x64 or ARM64. You do not need a separate PHP installation.

```powershell
winget install --id Rapira.Rapira --exact --source winget
```

Open a new terminal. Run `rapira --version` to check the installation. Keep your application and configuration files outside the installation directory.

Stop Rapira before you upgrade.

```powershell
winget upgrade --id Rapira.Rapira --exact --source winget
```

Open a new terminal after the upgrade. WinGet can leave entries for old versions on `PATH` after an upgrade or uninstall.

### PowerShell and ZIP archives

Use these methods if you need PHP 8.4 or 8.5 or if WinGet is unavailable. First, install the [Microsoft Visual C++ Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist) for your architecture.

Run the PowerShell installer for the latest stable release with PHP 8.6.

```powershell
irm https://rapira.rs/install.ps1 | iex
```

The installer detects x64 or ARM64 and verifies the SHA-256 checksum. It installs Rapira in `%LOCALAPPDATA%\Programs\Rapira` and adds that directory to your user `PATH`. To select another PHP version or directory, download [install.ps1](install.ps1) and use `-PhpVersion` or `-InstallDirectory`.

```powershell
& ([scriptblock]::Create((Get-Content -LiteralPath .\install.ps1 -Raw))) -PhpVersion 8.5 -InstallDirectory C:\tools\rapira
```

You can also download release archives (`rapira-v<VERSION>-php<8.4|8.5|8.6>-windows-<x86_64|arm64>.zip`) from [GitHub Releases](https://github.com/rapira-rs/rapira-windows/releases). Each archive ships `rapira.exe`, its project-built ZTS PHP runtime, extension DLLs, `php.ini`, examples, and licenses. When you extract an archive manually, run `rapira.exe` from the extracted directory or set `extension_dir` in `php.ini` to an absolute path.

## Quickstart

Create `rapira.toml` in a directory with `public/index.php`:

```toml
[http]
listen = "127.0.0.1:8000"

[http.pool]
entrypoint = "public/index.php"
mode = "classic"
```

Start the server:

```powershell
rapira serve rapira.toml
```

See the [quickstart guide](https://rapira.rs/docs/intro/quickstart) for complete examples and [examples](examples/) for sample configurations.

## Windows notes

- **Listeners**: `http.listen`, `grpc.listen`, and `observability.listen` accept TCP addresses (`host:port` or `:port`). `unix:` addresses are not supported.
- **Process control**: `CTRL_C_EVENT` or `CTRL_BREAK_EVENT` starts a graceful drain, and a second event exits immediately with code 130. POSIX reload and status signals (`SIGHUP`, `SIGUSR1`, `SIGUSR2`) and Windows Service Control Manager integration are not included; use [WinSW](https://github.com/winsw/winsw) to run Rapira as a Windows service.
- **Standalone bundles**: `rapira pack` embeds the application into a PE64 `rapira.exe` (mounted read-only at `/app` on PHP 8.5+, or extracted with `--extract-dir`). Keep `php8ts.dll`, its runtime DLLs, and `ext\` alongside the packed executable or on `PATH`.

## Documentation

- **Execution modes**: [Overview](https://rapira.rs/docs/execution-modes), [Classic](https://rapira.rs/docs/classic), [Worker](https://rapira.rs/docs/worker), and [Dispatcher](https://rapira.rs/docs/dispatcher).
- **Protocols and middleware**: [HTTP](https://rapira.rs/docs/http), [gRPC](https://rapira.rs/docs/grpc) (gRPC, gRPC-Web, and Connect), [Compression](https://rapira.rs/docs/http), and [Static files](https://rapira.rs/docs/static-files).
- **Operations**: [CLI](https://rapira.rs/docs/cli), [Configuration](https://rapira.rs/docs/configuration), [Process model](https://rapira.rs/docs/process-model), [Logging](https://rapira.rs/docs/logging), [Metrics and health checks](https://rapira.rs/docs/observability), and [Deployment](https://rapira.rs/docs/deployment).
- **Framework integration**: [Overview](https://rapira.rs/docs/frameworks/), [Symfony](https://rapira.rs/docs/frameworks/symfony), [Laravel](https://rapira.rs/docs/frameworks/laravel), and [Yii3](https://rapira.rs/docs/frameworks/yii3).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for native Windows build, test, and contribution instructions. The documentation source is in [rapira-rs.github.io](https://github.com/rapira-rs/rapira-rs.github.io).

## License

[MIT](LICENSE)
