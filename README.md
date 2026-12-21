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

In classic and worker modes, call `flush()` to send HTTP headers and output before the request ends. Flush any PHP output buffers first. In dispatcher mode, call `$exchange->flush()`.

Server workers can share key-value storage in memory or through Redis or Valkey. For an in-memory cache, add the `[kv.cache]` table from [examples/rapira.toml](examples/rapira.toml) to your configuration. Get the cache with `\Rapira\Kv\get_client()->getStorage('cache')`. Each read or write returns a `Rapira\Future`. Call `await()` on the write before you read the same key.

Memory storage completes each operation inline and ignores the timeout.

For Redis and Valkey, use `withTimeout()` to set a timeout in microseconds on a new storage handle. For example, `withTimeout(60_000)` limits each operation to 60 ms. The original handle keeps its timeout. Pass `null` to restore the configured timeout. The limit starts when you call the operation. It includes command preparation, connection attempts and the reply. If the operation times out, `await()` throws `Rapira\Kv\Exception\StorageException`. A write can still take effect.

The timeout in `await(20_000)` limits only that wait to 20 ms. If the wait expires, the operation continues. You can call `await()` again.

While a result is pending, `await()` blocks the worker thread even inside a PHP Fiber. Use `isComplete()` to check for a result without waiting.

## Run a PHP script

Use `rapira php` to run a script once with the embedded ZTS interpreter. This command uses the CLI SAPI and returns the exit code of the script.

```powershell
rapira php -d memory_limit=256M script.php --verbose
```

Use `-c PATH` to select an INI file or directory. Use `-n` to ignore the INI files. Each `-d KEY=VALUE` sets one directive. The script receives the arguments after its name in `$argv`. Press Ctrl+C or Ctrl+Break to stop the script with exit code 130.

## Optional Temporal bridge

Build with [`-Temporal`](CONTRIBUTING.md#optional-temporal-bridge) to use `Temporal\Internal\Bridge\Runtime`, `BridgeException`, `RpcException`, and `DeadlockError` in server workers. The bridge supplies the runtime and exceptions only. The default build and `rapira php` omit these classes.

## Windows notes

- **Listeners**: `http.listen`, `grpc.listen`, and `observability.listen` accept TCP addresses (`host:port` or `:port`). `unix:` addresses are not supported.
- **Server control**. Press Ctrl+C or Ctrl+Break to drain the server. A second event stops the process immediately with exit code 130. Use [WinSW](https://github.com/winsw/winsw) to run Rapira as a Windows service.
- **PID file**. Set `server.pidfile` to a file that only Rapira uses. The server locks the file and clears a stale PID before PHP starts. It writes its PID after PHP starts and removes the file at exit.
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
