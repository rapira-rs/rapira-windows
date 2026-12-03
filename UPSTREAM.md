# Core source

Core 0.10.0: [`7c678923a7bdfae920089fe17e41c34abfb9d4ba`](https://github.com/rapira-rs/rapira/tree/7c678923a7bdfae920089fe17e41c34abfb9d4ba).

PHP contract: [`0a058519591f3c45bf9a7a47598d4492d477d23f`](https://github.com/rapira-rs/contract/tree/0a058519591f3c45bf9a7a47598d4492d477d23f).

The source follows the core plugin architecture and binary-driven test design.

## Shared design

- `crates/sapi` owns PHP startup, interpreter pools and counters (`sapi::pool`, `sapi::queue`), watchdog, base PHP types, execution modes, and `\Rapira\count_objects()` and `\Rapira\get_objects()`.
- `crates/php_build` supplies the PHP headers, C compiler settings, and runtime link settings.
- `crates/config` owns `[server]`, `[log]`, pool settings, listener addresses, path resolution, and pipeline stage validation. `crates/net` owns prepared listeners. Each plugin owns its configuration and PHP API.
- `crates/http_middleware` defines the push-based `Middleware` and `BodyEncoder` traits (`Phases::REQUEST`, `Phases::RESPONSE_HEAD`). `crates/middleware/static_files` implements `static` and `crates/middleware/compress` implements `compress` (`zstd` and `gzip`).
- `crates/bundle` packs application directories into indexed zstd archives, embeds them into executables, and provides content-addressed extraction (`--extract-dir`, `RAPIRA_EXTRACT_DIR`) and the read-only `/app` VFS.
- HTTP supports classic, worker, and dispatcher modes. gRPC supports dispatcher mode and unary and server-streaming (`ServerStreamingCall`) calls over gRPC, gRPC-Web, and Connect.
- HTTP dispatcher info exposes the configured server name and port at boot. Shared dispatcher handlers serve both plugins. `Exchange::writeHead()` validates `content-length`.
- Classic and worker modes drop HTTP header names that can conflict in CGI variables. Multipart parsing uses a linear scan, preserves quoted backslashes, and streams file parts to spool directories. Raw CGI `php://input` bodies use zero-copy body cursors backed by transport chunks. Worker client aborts end the request and preserve application state.
- `static_files` confines symlink targets within the configured root on disk and in `/app`, keeps files with timestamps outside the HTTP date range available, avoids expiry scans for fresh entries in its `RwLock` cache, and omits `Range` on `HEAD` probes per RFC 9110.
- Intake entries own byte and slot permits until dequeue, excluding spooled multipart upload files from the 64 MiB pending body budget. A cancelled queued unit counts as shed and does not use the request quota.
- gRPC supports ordered interceptors, bearer-token authentication (`grpc.auth`) with constant-time SHA-256 digest comparison, and remote `http://` and `https://` `descriptor_set` URLs loaded at boot.
- Worker and dispatcher boot retries back off from 500 ms to 5 seconds without client traffic, with `max_boot_failures` (exit 70) and `request_terminate_timeout_secs` (exit 124 if every worker in a pool blocks past 5 seconds). Application work pulls determine readiness. PHP 8.4, 8.5, and 8.6 expose boot `argv` and `argc` with `register_argc_argv` disabled.
- `[<plugin>.pool].env` sets pool environment variables for `getenv()`, `$_ENV`, and `$_SERVER` with thread-local `putenv()` isolation.
- `rapira serve CONFIG` starts the configured plugin pools (`<plugin>.pool`). `rapira pack APP_DIR -o PATH` produces standalone packed executables.
- Tests use the server binary (`crates/tests`) for PHP, network, file, bundle, and lifecycle behavior. Pure unit tests stay in their crates.

## Windows implementation

- One process initializes ZTS PHP once. Each plugin has a fixed interpreter thread pool and one work queue. The intake has 1024 slots and a 64 MiB body budget per pool. The `workers` key sets its thread count.
- The interpreter keeps its mode, entrypoint, dispatcher, virtual working directory, timer, per-thread `putenv()` overrides, and request state in thread-local storage. Interpreter recycling retains the pool size.
- Each new interpreter installs the POST reader in its thread-local `SG(known_post_content_types)` content-type table. Process-wide `sapi_module` callbacks are set once after MINIT.
- The default OPcache cache ID (`rapira-<pid>`) is unique to the server process. All its interpreters share the cache. `crates/sapi/src/reload.rs` implements `OpcacheCoordinator` without the POSIX `missing_opcache_fix` startup check.
- `crates/sapi/rapira_watchdog.c` stores worker `zend_executor_globals` pointers in a slot table guarded by a Win32 `SRWLOCK` and sets `timed_out` and `vm_interrupt` without POSIX signals. PHP `max_execution_time` timers use Win32 timer queues on a wall clock. `execution_clock` accepts `"cpu"` for configuration parity.
- The boot thread runs `rapira_process_shutdown` after all interpreters stop. `[server].stop_timeout_secs` covers plugin drain, observability stop, and worker thread teardown before `rapira_process_shutdown` runs on the main thread.
- `CTRL_C_EVENT` or `CTRL_BREAK_EVENT` starts shutdown (`SetConsoleCtrlHandler`). A second control event forces exit 130. `TerminateProcess` handles forced exit (including exits 70, 101, 124, 130, and stop-deadline expiry) while PHP threads can still be active.
- A locked pidfile (`FILE_SHARE_READ`, `create_new(true)`) identifies the process. Clean shutdown removes it. `rapira_sapi::exit` cleanups attempt removal before `TerminateProcess`. External termination can leave it on disk.
- `rapira_net` binds TCP sockets without `SO_REUSEADDR` and uses `WSAEventSelect` and `WSAWaitForMultipleEvents` with a Win32 stop event (`CreateEventW`) to accept raw nonblocking sockets.
- `rapira_http` runs dedicated single-threaded `LocalSet` I/O shards (1 to 16 threads matched to CPU count). Each shard clears the inherited `WSAEventSelect` association and registers sockets on its own Tokio IOCP runtime (`RawIo::from_tcp`).
- `rapira_http` streams `sendFile()` reads in 256 KiB slices via `std::os::windows::fs::FileExt::seek_read`. Multipart spool cleanup checks process liveness with Windows APIs.
- `rapira_static_files` checks file identity in `CachingBackend` using `GetFileInformationByHandle` (`dwVolumeSerialNumber`, `nFileIndexHigh`, `nFileIndexLow`), rejects decoded paths with `\` or `:` and segments with `~` followed by a digit, and strips trailing dots and spaces when matching `forbid`.
- `rapira_grpc` sets connect-rust `Limits` with `max_message_size` 4 MiB and `max_request_body_size` 4 MiB + 5 bytes for the framed wire envelope, and wraps incoming request bodies in `IdleBody` to enforce `keepalive_timeout_secs` between non-empty data frames.
- `crates/bundle` parses and embeds overlays into 64-bit PE64 (`IMAGE_FILE_MACHINE_AMD64` and `IMAGE_FILE_MACHINE_ARM64`) executables. It clears any existing security directory and PE checksum on embed, and finds trailers before `IMAGE_DIRECTORY_ENTRY_SECURITY` when signed after packing. PHP 8.5 and 8.6 mount `/app` in memory via `rapira_vfs.c`. PHP 8.4 and `--extract-dir` or `RAPIRA_EXTRACT_DIR` extract to disk (`symlink_dir` and `symlink_file` require Developer Mode or `SeCreateSymbolicLinkPrivilege`).
- Rust links to `php8ts.lib` (and loads `php8ts.dll` and `ext\php_*.dll` at runtime). C shims isolate Zend bailouts, macros, and the Windows vectorcall ABI. Generated headers come from the PHP stubs.
- Native x64 and ARM64 jobs build and test PHP 8.4, 8.5, and 8.6. Release packages contain the matching PHP runtime built from official source (`igbinary` on PHP 8.4 and 8.5; `redis` is excluded).
- Observability runs on a dedicated thread with one Tokio IO worker. It reads pool and worker slot snapshots from `sapi::pool` and serves `/metrics`, `/livez`, and `/readyz`.
- Queue counters belong to the pool. Request and restart counters belong to interpreter slots in `sapi::pool` and survive recycling.

## Platform exclusions

- Unix process supervision, fork cleanup, reload (`SIGHUP`, `SIGUSR2`), status signals (`SIGUSR1`), dynamic scaling, POSIX `SIGRTMAX` watchdog wake signals, per-thread CPU PHP execution timers, shared-memory mappings, and transparent huge-page controls.
- The POSIX `missing_opcache_fix` startup check (`crates/sapi/src/reload.rs`).
- Direct NTS Zend globals, NTS single-worker clamping, and PHP 8.7 header builds. The Windows build uses thread-local ZTS accessors with PHP 8.4, 8.5, and 8.6 (`rapira_sapi.h` rejects NTS headers).
- ELF and Mach-O bundle embedding, ad-hoc Mach-O code signing, and single-binary static linking (`libphp.a`).
- Unix socket listeners (`unix:` is rejected), Unix file permissions, Linux packages, and container builds.
- Linux `io_uring` file reads (`--cfg tokio_unstable`). Windows file reads use native APIs.
- The cargo-fuzz workflow and fuzz-only public APIs. The native suite covers the supported parser behavior.

The Windows HTTP path runs built-in `static` and `compress` stages through the shared push-based `MiddlewareChain` (`rapira_http_middleware`). Windows file reads, path checks, spool cleanup, and socket ownership rules use native APIs.

## Dependencies

`crossbeam-channel` (`0.5`) supplies the interpreter queues. `tokio` (`1`) and `tokio-util` (`0.7`) run the sharded `LocalSet` HTTP I/O runtimes, the control and gRPC runtime, and atomic and notify queue synchronization. `tokio-util` (`InspectWriter`) detects initial HTTP/2 SETTINGS writes so shutdown applies graceful GOAWAY only on HTTP/2 connections. `windows-sys` (`0.61`) supplies console control, process liveness, forced exit, file identity, and Winsock APIs. `socket2` (`0.6`) binds TCP sockets without `SO_REUSEADDR`. `libmimalloc-sys` (`0.1`) and `mimalloc` (`0.1`) provide `mimalloc` v3 and release unused allocator pages after an idle interval. `object` (`0.41`) parses PE64 headers, sections, and security directories in `crates/bundle`. `zstd` (`0.14`) and `flate2` (`1`) compress bundles and HTTP response bodies. `sha2` (`0.11`) and `subtle` (`2`) verify bundle digests and compare SHA-256 gRPC bearer-token digests in constant time. `ureq` (`3.5` with `rustls` and `platform-verifier`) downloads remote `grpc.descriptor_set` files using the Windows certificate store. `buffa` and `buffa-descriptor` (`0.9.2` from crates.io) provide protobuf reflection, binary decoding, and JSON transcoding with element memory limits. Upstream [`connectrpc/connect-rust` revision `bd2ab67`](https://github.com/connectrpc/connect-rust/tree/bd2ab674786971ca10cc2c23e4808c8d56b6a458) supplies the gRPC, gRPC-Web, and Connect server, health, reflection, and server-streaming support.
