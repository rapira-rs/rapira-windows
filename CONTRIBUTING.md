# Contributing to Rapira for Windows

This repository contains the Windows server, the PHP SAPI, and the server plugins. HTTP and gRPC each have a fixed pool of PHP interpreter threads and a work queue. The KV client plugin shares its storage across both pools. It has no interpreter pool of its own.

General product documentation lives in [rapira-rs/rapira-rs.github.io](https://github.com/rapira-rs/rapira-rs.github.io). Keep Windows-specific documentation in this repository.

## Prerequisites

- Windows 10, Windows 11, or Windows Server on x64, or Windows 11 on ARM64
- Native PowerShell 7
- Visual Studio C++ Build Tools with the native x64 or ARM64 MSVC toolset and a Windows SDK
- Native LLVM with `clang.exe`, `libclang.dll`, and `clang-cl.exe` on ARM64
- Native CMake for ARM64 dependency builds
- Rust stable; `rust-toolchain.toml` selects the stable channel
- Network access to the official PHP 8.4, 8.5, or 8.6 release source
- The [latest supported Microsoft Visual C++ Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist) for the native architecture

Use only tools and PHP files that match the host architecture. CI builds x64 on `windows-latest` and ARM64 on `windows-11-vs2026-arm`. Do not cross-build or run binaries for the other architecture locally.

## Build

Run all commands in this section in the same native PowerShell 7 session. Resolve an exact PHP release and build its native ZTS runtime and development tree from verified source. `ci/build-php.ps1` accepts only an install directory below the runner or process temporary directory and exports the paths required by Rapira.

```powershell
$php = .\ci\resolve-php.ps1 -Branch 8.6 | ConvertFrom-Json
$architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
$tempRoot = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }
$install = Join-Path $tempRoot "rapira-php-$($php.php_version)-$architecture"
.\ci\build-php.ps1 -PhpVersion $php.php_version -SourceUrl $php.source_url -SourceSha256 $php.source_sha256 -InstallDirectory $install
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Runtime $env:PHP_RUNTIME -Task build
```

The PHP helper verifies source hashes, native tools and output binaries, ZTS headers, PHP identity, and required modules. It reuses a valid install at the same path. The profile is in `ci/php-configure-flags.txt`. x64 builds and PHP 8.6 ARM64 builds use pinned PHP SDK dependencies. PHP 8.4 and 8.5 ARM64 builds compile their dependencies from pinned source with native tools, including a native Perl build. Pass `-Llvm` to `dev.ps1` when LLVM is outside `C:\Program Files\LLVM\bin`.

PHP 8.4 and 8.5 ARM64 dependencies have a separate cache below the temporary directory. Both versions use the same dependency profile. CI saves this cache before PHP compilation, so a PHP build failure retains the completed dependencies. The source manifest and dependency build scripts determine the cache key.

## Optional Temporal bridge

Use `-Temporal` with `build`, `clippy`, `test`, or `test_e2e` to enable the Cargo feature `temporal`. The server registers the `Temporal\Internal\Bridge` runtime and exceptions during PHP startup. The bridge uses the server IO runtime and receives the server stop signal. The default build and `rapira php` omit these classes.

```powershell
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Runtime $env:PHP_RUNTIME -Task test_e2e -Temporal -TestFilter temporal
```

## Tests

Run the workspace unit tests and the binary-driven end-to-end tests:

```powershell
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Runtime $env:PHP_RUNTIME -Task test
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Runtime $env:PHP_RUNTIME -Task test_e2e
```

- `test` runs `cargo test --locked --workspace`.
- `test_e2e` builds `rapira.exe` and runs the end-to-end suite with one Rust test thread.
- `coverage` runs `cargo llvm-cov` and writes `lcov.info`. Install `cargo-llvm-cov` and the `llvm-tools-preview` Rust component first.
- `stubs` regenerates every `*_arginfo.h` file from its `.stub.php` source. Pass `-Runtime` and `-PhpSrc` with a matching php-src checkout. Do not edit a generated header directly.
- `grpc_fixtures` rebuilds the protobuf descriptor sets. It requires native Go and uses the pinned Buf version.
- `-Release` selects optimized builds. `-TestFilter` selects tests by name. `-NoRun` builds the tests without executing them.

Use a separate `CARGO_TARGET_DIR` for each PHP minor. The PHP build helper sets `RAPIRA_REQUIRE_EXTS`, which makes a test fail if a required extension is missing.

Run every test task with PHP 8.4, PHP 8.5, and PHP 8.6 on your native architecture before release-sensitive changes. CI runs all three PHP versions on native x64 and ARM64 hosts.

### Redis tests

The KV tests run without an external Redis server by default. To test against Redis or Valkey, set `RAPIRA_TEST_REDIS_URL` to the URL of a disposable standalone instance before you run `test_e2e`. The test writes and clears keys under two test prefixes in database 1.

**The optional test for storage without a prefix deletes every key in database 2.** It runs [`FLUSHDB ASYNC`](https://redis.io/docs/latest/commands/flushdb/). Set `RAPIRA_TEST_REDIS_ALLOW_FLUSHDB=1` together with `RAPIRA_TEST_REDIS_URL` only if database 2 is disposable.

## Lint and format

Run these commands in a PowerShell environment configured by `dev.ps1` or with the equivalent PHP and LLVM variables:

```powershell
cargo fmt --all --check
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Runtime $env:PHP_RUNTIME -Task clippy
```

C sources in `crates/sapi` and `crates/plugins` follow `.clang-format`.

Generate the clangd compilation database after you select a native PHP development tree:

```powershell
.\dev.ps1 -Devel $env:PHP_DEVEL_DIR -Task clangd
```

clangd reads the generated commands from the ignored `target/clangd` directory. The task uses native MSVC and PHP headers and does not require a PHP runtime.

## Repository layout

| Path | Contents |
| --- | --- |
| `src/` | CLI (`serve`, `pack`, `php`), configuration boot, logging, pidfile, console control, and interpreter pool startup |
| `crates/bundle` | Application archive encoding, PE64 executable trailer embedding, content-addressed extraction, and in-memory `/app` VFS |
| `crates/sapi` | PHP SAPI, CLI script execution, interpreter pools, per-thread states and counters, shared pool work queues, watchdog, C glue, bindings, request loops, plugin hooks, `Rapira\Future`, and base PHP stubs |
| `crates/php_build` | Native PHP discovery, C compilation, and linking |
| `crates/config` | Shared `[server]`, `[log]`, pool settings, listener addresses, and pipeline validation |
| `crates/net` | Prepared TCP listeners and `WSAEventSelect` accept loop |
| `crates/http_middleware` | Push-based `Middleware` and `BodyEncoder` traits, `MiddlewareChain`, `RequestCtx`, and `ResponseHead` |
| `crates/observability` | TCP metrics and readiness probes on a PHP-free thread |
| `crates/otel` | OpenTelemetry tracing runtime, configuration, and PHP span normalization |
| `crates/interceptors/auth` | gRPC bearer-token authentication with constant-time SHA-256 verification |
| `crates/plugins/http` | HTTP/1.1 server, sharded `LocalSet` I/O, and `Rapira\Http` PHP API |
| `crates/plugins/grpc` | Unary and server-streaming gRPC, gRPC-Web, Connect, and `Rapira\Grpc` PHP API |
| `crates/plugins/kv` | `[kv.<name>]` configuration, storage registry, and `Rapira\Kv` PHP API |
| `crates/kv_driver` | Shared `KvDriver` and `KvDriverFactory` interfaces, storage limits, and operation results |
| `crates/kv/memory` | In-memory storage with expiration and a memory limit |
| `crates/kv/redis` | Redis and Valkey driver for standalone, cluster, and Sentinel configurations |
| `crates/plugins/temporal` | Optional Temporal runtime and exceptions for PHP server workers |
| `crates/middleware/static_files` | Built-in `static` HTTP middleware |
| `crates/middleware/compress` | Built-in `compress` HTTP middleware for gzip and zstd responses |
| `crates/tests` | Binary-driven tests, clients, and fixtures |

## Plugin lifecycle

Each entry in `PLUGIN_HOOKS` in `src/main.rs` supplies `PluginHooks` for one plugin. PHP calls `register_classes` during module startup. The KV `rshutdown` hook releases the PHP client at request shutdown. The `forget` hook clears thread-local state after teardown, including after a PHP bailout.

Register KV driver factories in `KV_DRIVERS` in `src/settings.rs`. The server starts each configured storage before it starts the interpreter pools. The SAPI runs background operations on the shared Tokio runtime through a [`TaskTracker`](https://docs.rs/tokio-util/latest/tokio_util/task/struct.TaskTracker.html). After the PHP workers stop, the server closes the tracker and waits for pending operations until the stop deadline. It then shuts down KV, OpenTelemetry, and the runtime with the time that remains.

## Pull requests

Sign off each commit with `git commit -s`. Fill in the pull request template. Use the [issue forms](https://github.com/rapira-rs/rapira-windows/issues/new/choose) for defects and feature requests. Use [discussions](https://github.com/rapira-rs/rapira-windows/discussions) for questions.

Pull request titles follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/). Use `feat:` for a minor release, `fix:` for a patch release, and `!` or a `BREAKING CHANGE:` footer for a breaking change. Put the issue reference at the end, for example `fix: disarm the timer before interpreter recycle (#84)`.

## Releases

Release Please uses the core Rust workspace configuration. It updates the root package, workspace crates, lockfile, changelog, and release manifest together. The manifest records the last Windows release.

To select a release version, add a `Release-As: <version>` footer to a commit body. The footer applies to the next release. See the [Release Please version instructions](https://github.com/googleapis/release-please#how-do-i-change-the-version-number).

Edit release notes in the release pull request. Use the core changelog style: short linked bullets under the applicable Core, plugin, Observability, and PHP Packages sections. List breaking changes first. Include only changes that apply to Windows.

Release Please updates the release pull request after each merge to `main`. Merging that pull request creates the tag and starts six native Windows builds: PHP 8.4, 8.5, and 8.6 on x64 and ARM64. Each build creates the matching PHP runtime from official release source before it builds Rapira. The release stays in draft state until all six archives and the two architecture checksum files are ready. Re-run failed jobs when a release pipeline fails.

If Release Please creates a tag but the binary workflow does not start, run `build-binaries.yml` with that tag as `ref` and `upload_to`. Set `version` to the tag without `v`. Publish the draft after all assets upload.

After the workflow publishes a stable release, [WinGetCreate](https://github.com/microsoft/winget-create/blob/v1.28.1.0/doc/update.md) submits a pull request to update `Rapira.Rapira` in [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs). It uses the x64 and ARM64 archives with PHP 8.6. The submission step reads the [GitHub token for WinGetCreate](https://github.com/microsoft/winget-create/blob/v1.28.1.0/doc/token.md) from the `WINGET_TOKEN` Actions secret.
