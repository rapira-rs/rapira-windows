# Changelog

## [0.12.0](https://github.com/rapira-rs/rapira-windows/compare/v0.11.0...v0.12.0) (2026-12-21)


### Features

* **bundle:** align packed paths and glob results with PHP on Windows ([ddc050c](https://github.com/rapira-rs/rapira-windows/commit/ddc050c8b7d67c1cbdc1a87faaf07dba2b84d095))
* **cli:** run PHP scripts with the embedded ZTS interpreter ([ad970a4](https://github.com/rapira-rs/rapira-windows/commit/ad970a480db4bf2def72b120a447f28c79f4b738))
* **http:** stream classic and worker responses on PHP flush() ([acbcba1](https://github.com/rapira-rs/rapira-windows/commit/acbcba1878b56dc127f256a1c8bf0c741166dfb6))
* **kv:** add the storage driver interface and memory and Redis drivers ([dbb98e0](https://github.com/rapira-rs/rapira-windows/commit/dbb98e091945bb2a339cf23b129fd48bec378e7d))
* **kv:** expose shared storage and PHP futures to server workers ([a7e592a](https://github.com/rapira-rs/rapira-windows/commit/a7e592a8caf2ba6ab9fb37303394d226c2b88bea))
* **kv:** support per-handle timeouts for storage operations ([fa6f9a1](https://github.com/rapira-rs/rapira-windows/commit/fa6f9a145a307c151e9a2a83e2539344da09e2e0))
* sync Rapira server and PHP CLI changes for Windows ([fc88e84](https://github.com/rapira-rs/rapira-windows/commit/fc88e8479fa47fb49fca9c1278a2885d21022601))
* sync Windows with Rapira v0.12.0 ([22cad76](https://github.com/rapira-rs/rapira-windows/commit/22cad76f078747a9851b74395160f282e49fdd34))
* sync Windows with Rapira v0.12.0 ([22cad76](https://github.com/rapira-rs/rapira-windows/commit/22cad76f078747a9851b74395160f282e49fdd34))
* **temporal:** add the optional server runtime and bridge exceptions ([6b49ac6](https://github.com/rapira-rs/rapira-windows/commit/6b49ac66f56ff159738628f1bd05989b73f50568))


### Bug Fixes

* **grpc:** enforce deadlines through encoding and stream completion ([e75a221](https://github.com/rapira-rs/rapira-windows/commit/e75a2218291d0da749337c6ea42acfe902e3f58f))
* **http:** keep errors out of partial downloads and preserve explicit flushes ([07af20f](https://github.com/rapira-rs/rapira-windows/commit/07af20f09426a28291425e998983a770d43716d4))
* **kv:** cancel Redis startup, verify readiness and rediscover the Sentinel primary ([1372a88](https://github.com/rapira-rs/rapira-windows/commit/1372a888b317ec5ff4500b841c645a9ba4ddad6a))
* **kv:** include command preparation in the operation timeout ([ca43b74](https://github.com/rapira-rs/rapira-windows/commit/ca43b744ec8100d59be925db5bee3faa32b58896))
* **kv:** keep reachable Redis Cluster shards when PING is denied ([b93e2de](https://github.com/rapira-rs/rapira-windows/commit/b93e2de4ca586f040b8703d7484dd35f719882ad))
* **kv:** preserve renewed memory entries and honor the shard count ([c6c432d](https://github.com/rapira-rs/rapira-windows/commit/c6c432d40ea552c7b29884a42d1bd765b790cddd))
* **kv:** recover Redis Cluster and Sentinel connections after timeouts ([77072b6](https://github.com/rapira-rs/rapira-windows/commit/77072b6c71502baac798fca06fd02ba0c06fa66f))
* **kv:** validate Redis Cluster seeds after applying overrides ([e2c6395](https://github.com/rapira-rs/rapira-windows/commit/e2c6395eeeace92c70d999ca91e8120d8ae3f177))
* **net:** rate-limit socket exhaustion errors on Windows ([1cfe7f9](https://github.com/rapira-rs/rapira-windows/commit/1cfe7f9521d2c755b3bf017737127049846bf7ea))
* **otel:** reserve shutdown capacity and wait for active exports ([8e294fe](https://github.com/rapira-rs/rapira-windows/commit/8e294fe225cfead542dfea088a2fc5b0c7d670e5))
* **sapi:** isolate PHP log serialization and preserve valid context fields ([f25b19a](https://github.com/rapira-rs/rapira-windows/commit/f25b19ae33d6de11e9141bb2912e35877a7c6012))
* **sapi:** match Rapira blocking waits inside PHP Fibers ([ba1ecf6](https://github.com/rapira-rs/rapira-windows/commit/ba1ecf60dbc68bc9a9dac06385ee02e67258d96e))
* **sapi:** preserve PHP execution limits and Future wait deadlines ([cee5c60](https://github.com/rapira-rs/rapira-windows/commit/cee5c605d20a7cf100e8d040bc4fde8ec91a8959))
* **server:** claim the PID file before PHP startup and clean up on exit ([94da79c](https://github.com/rapira-rs/rapira-windows/commit/94da79c1e028d737f8f50dd2c3e273535a1f72ee))


### Performance Improvements

* **http:** share request buffers and serve negotiated static responses directly ([11d0dc2](https://github.com/rapira-rs/rapira-windows/commit/11d0dc2dd2c225236cda3ddd229ec5919d4471a1))
* **kv:** format integer keys without a temporary string ([1a1a9b5](https://github.com/rapira-rs/rapira-windows/commit/1a1a9b5479006b8ab129430e0ed3478e6d6bfb81))

## [0.11.0](https://github.com/rapira-rs/rapira-windows/compare/v0.10.0...v0.11.0) (2026-12-07)

### ⚠️ Breaking Changes

- 🧹 **mbregex and Oniguruma Removed**: Built `mbstring` with `--disable-mbregex` and removed `libonig` from Windows PHP build manifests and release bundles. Replace `mb_ereg*()` and `mb_split()` calls with PCRE functions using the `/u` modifier on UTF-8 input, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

### 🎯 Core

- ✨ **Concurrent Dispatcher Units with PHP Fibers**: Allowed each HTTP and gRPC dispatcher worker thread to hold up to 128 unsettled units concurrently through `tryReceive()` and `receive()` so PHP Fibers can multiplex I/O-bound work. Added per-unit body budget leases, idle peer burst spreading, Windows timer pause and resume with watchdog extension across open units, and leaked Fiber C-stack cleanup during unclean shutdown, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- 🐛 **VFS `open_basedir` and SAPI Stability**: Resolved dangling symlinks before `open_basedir` checks and enforced `open_basedir` before missing-file errors in `/app` VFS openers. Stopped yielding busy pulls to idle peers after intake closes, prevented post-deadline unit dequeues, kept the pool watchdog armed after empty nonblocking `tryReceive()` calls, stopped timed-out response writes early, and fixed a temporary zval leak when flattening `Throwable::previous`, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- ⚡ **SAPI and Bundle Hot Paths**: Skipped object store scans in `Rapira\get_objects()` when no filter class is loaded, reduced CGI header allocations, hashed packed bundle manifests once, and enforced payload size limits while packing directories, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

### 📊 Observability

- ✨ **Native OpenTelemetry OTLP Tracing**: Added built-in OpenTelemetry trace export configured via `[otel]` or standard `OTEL_*` environment variables over OTLP `http/protobuf`, `http/json`, and `grpc` with Windows certificate store TLS verification, a shared non-blocking `BatchSpanProcessor`, and a bounded shutdown flush, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- ✨ **HTTP and gRPC Server Spans**: Added host server spans for HTTP, gRPC, gRPC-Web, and ConnectRPC dispatches with W3C `traceparent` extraction and replacement into PHP requests, combining multiple `tracestate` header fields and preserving client `tracestate` and `baggage`, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- ✨ **PHP OpenTelemetry API and Drop Metric**: Added `Rapira\OpenTelemetry\export_span()` and value types (`Scope`, `Trace\Span`, `Event`, `Link`, `Status`, `SpanKind`, `StatusCode`) to export spans through the host `BatchSpanProcessor`, plus `rapira_otel_spans_dropped_total` on `/metrics` when OpenTelemetry is enabled, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- ⚡ **Tracing Hot Path**: Formatted W3C `traceparent` headers on the stack, normalized PHP span attribute arrays in one pass, and used static header lookups, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

### 📦 `http` plugin

- ⚡ **Dispatcher, `sendFile`, and OTel Overhead Reduction**: Released request buffers and metadata immediately after PHP reads them, reduced dispatcher small-body and `writeHead()` allocations, validated trailers in place, moved `sendFile()` pooled buffer acquisition and file reads off the async runtime thread, cached connection peer and `Host` span attributes, and preserved the first write abort reason on response transfer, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

### 📦 `grpc` plugin

- 🐛 **Connect JSON Float Precision and Decode Limits**: Enabled exact `serde_json` float round-tripping so 17-digit doubles and `FLT_MAX` transcode cleanly, and bounded Connect JSON decoding to 32 MiB per field and recursion depth 100 in one streaming pass, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- 🐛 **ErrorDetail Reflection Guard and Concurrent Stream Safety**: Blocked `ReflectionClass::newInstanceWithoutConstructor()` on `ErrorDetail` and guarded `ServerStreamingCall::respond()` against generators already running on another Fiber, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).
- ⚡ **Route and Request Memory Optimizations**: Released gRPC request message buffers immediately after memoization and cached route keys and server IP addresses across calls, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

### 📦 `static_files` middleware

- ⚡ **Miss-Path Throughput**: Checked file metadata before canonicalizing paths, skipped write locks on cache misses, rejected trailing-slash requests early, and cached the canonical static root by Windows file identity and TTL, [#40](https://github.com/rapira-rs/rapira-windows/pull/40).

## [0.10.0](https://github.com/rapira-rs/rapira-windows/compare/v0.9.2...v0.10.0) (2026-12-03)

### ⚠️ Breaking Changes

- 🧹 **Server and Pool Configuration**: Renamed `[supervisor]` to `[server]`, `process_control_timeout_secs` to `stop_timeout_secs`, and `[<plugin>.pool].processes` to `workers`. Update `rapira.toml` because unknown keys fail startup, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🧹 **Bundled Extensions**: Removed the `redis` extension from Windows release bundles because it is unsafe under ZTS PHP, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🧹 **gRPC Response Metadata Ownership**: `$call->getResponseMetadata()` now returns the call object itself (`UnaryCall` or `ServerStreamingCall`). Do not keep a reference to the returned object after finalizing the call, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🧹 **HTTP Content-Length Validation**: `Exchange::writeHead()` now throws `\ValueError` when `content-length` repeats or is not a non-negative integer, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 🎯 Core

- ✨ **Pool Environment Variables**: Added `[http.pool.env]` and `[grpc.pool.env]` tables with thread-local `putenv()` isolation and case-insensitive Windows `PATH` handling. Pool variables populate `$_SERVER`, `$_ENV`, `getenv()`, and `${NAME}` in `php.ini`, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Boot Failure Backoff**: Added `[<plugin>.pool].max_boot_failures` (default `5`, `0` disables the limit). Failed worker boots back off from 500 ms to 5 s and stop the server with exit code `70` if reached before the pool serves a request, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Request Watchdog and Execution Clock**: Added `[<plugin>.pool].request_terminate_timeout_secs` to interrupt hung PHP workers and exit with code `124` when every worker in a pool stays blocked past the five-second grace period. Accepted `[<plugin>.pool].execution_clock` (`"wall"` or `"cpu"`) for configuration parity while using Windows wall-clock timers, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Object Inspection API**: Added `\Rapira\count_objects()` and `\Rapira\get_objects(array $classes = [])` to inspect live PHP objects without creating strong references, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🐛 **Session, Shutdown, and PHP 8.6 Support**: Added support for ZTS PHP 8.6 with zero-copy POST bodies via `pre_request_init`, saved active PHP sessions before sending responses, reported uncaught exceptions from `register_shutdown_function()` in worker mode, entered the entrypoint directory per worker thread, and reported the loaded PHP version in `X-Powered-By`, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ⚡ **Worker Scheduling and Boot**: Woke the most recently parked worker first for queued work and cached constant `$_SERVER` entries once per worker, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📦 `rapira pack` and VFS

- ✨ **PE64 Application Packing**: Added `rapira pack <APP_DIR> -o <PATH>` to embed a PHP application, `rapira.toml`, and optional `--php-ini` into a 64-bit PE `rapira.exe` executable with zstd compression and SHA-256 verification, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **In-Memory `/app` VFS**: Packed executables on PHP 8.5 and 8.6 mount the application read-only at `/app` in memory, supporting PHP stream wrappers, `stat`, `glob`, `SplFileInfo`/`SplFileObject`, `opcache.preload`, `open_basedir`, `StaticFiles`, `Exchange::sendFile()`, and gRPC schema and token files, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Extract Directory Mode**: Added `--extract-dir <DIR>` and `RAPIRA_EXTRACT_DIR` to extract a packed bundle atomically to disk for PHP 8.4 or disk-backed deployments, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ⚡ **VFS Performance**: Dropped the compressed bundle before serving, eliminated per-lookup allocations in `Vfs::lookup` and `Vfs::glob`, and mixed the bundle digest into `zend_system_id` for `opcache.file_cache`, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📦 `http` plugin

- ✨ **HTTP Middleware and Compression**: Added a shared HTTP middleware interface and built-in `compress` middleware (`middleware = ["compress"]` and `[http.compress]`) supporting `zstd` and `gzip` content negotiation, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ⚡ **Sharded I/O and Streaming Bodies**: Replaced the single-listener accept loop with dedicated single-threaded `LocalSet` IOCP shards, streamed multipart parsing and raw `php://input` bodies directly from transport chunks, and wrote large `writeBody()` chunks in place, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🐛 **Request Limits and Connection Hardening**: Accounted for received HTTP bodies before storing them, cleaned stale upload spool directories on startup, isolated `/app` VFS and host `sendFile()` roots, skipped queued classic units when clients disconnect, enforced Host and body limits, and hardened connection draining, [#31](https://github.com/rapira-rs/rapira-windows/pull/31), [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📦 `grpc` plugin

- ✨ **Server-Streaming RPCs**: Added server-streaming support via `ServerStreamingCall::respond(\Generator)` across gRPC, binary gRPC-Web, and Connect streaming, with `MethodKind`, `HeadersAlreadyCommittedError`, cancellation via `WorkDiscardedException`, and nested `respond()` protection, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Remote Descriptor Sets**: Loaded `[grpc].descriptor_set` from `http://` and `https://` URLs at startup with Windows certificate store verification, Basic auth redaction, proxy variables, and a 64 MiB limit, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Reserved REST Protocol Case**: Declared `Rapira\Grpc\Call\Protocol::Rest` as a reserved extension point on the protocol enum, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🐛 **Security, Limits, and Deadlines**: Compared SHA-256 bearer token digests in constant time in `grpc.auth`, applied the 4 MiB message limit and idle read timeouts across protocols, bounded JSON decoder allocations, and enforced call deadlines before accepting responses and across complete streams, [#31](https://github.com/rapira-rs/rapira-windows/pull/31), [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📦 `static_files` middleware

- 🐛 **Symlink Confinement, Reserved Names, and Rename Detection**: Confined static file symlinks to the configured root without traversing dot-prefixed or forbidden targets on disk and `/app` VFS, rejected Windows reserved DOS device names, ignored `Range` on `HEAD` requests, and tracked Windows volume serial numbers and file indexes to detect atomic renames with identical mtime and length, [#31](https://github.com/rapira-rs/rapira-windows/pull/31), [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ⚡ **Shared Cache**: Replaced the `Mutex` cache lock with `RwLock`, dispatched the VFS backend once at construction, and matched forbidden suffixes without allocating, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📊 Observability

- 🐛 **Request Counters**: Counted host-refused units in `rapira_requests_total` and `rapira_requests_failed_total`, and read metrics directly from the pool state, [#36](https://github.com/rapira-rs/rapira-windows/pull/36).

### 📦 Windows Packages and Installer

- ✨ **PowerShell Installer**: Added `install.ps1` to select the native x64 or ARM64 Windows release, verify its SHA-256 checksum, and install the bundled PHP runtime (defaulting to PHP 8.6) for the current user, [#29](https://github.com/rapira-rs/rapira-windows/pull/29), [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- ✨ **Native PHP 8.6 Builds**: Added native x64 and ARM64 ZTS PHP 8.6 release bundles built from official source alongside PHP 8.4 and PHP 8.5 (`igbinary` remains bundled on PHP 8.4 and 8.5), [#36](https://github.com/rapira-rs/rapira-windows/pull/36).
- 🐛 **Dependencies**: Updated Zstandard dependencies to address security advisories, [#31](https://github.com/rapira-rs/rapira-windows/pull/31).

## [0.9.2](https://github.com/rapira-rs/rapira-windows/compare/v0.9.0...v0.9.2) (2026-11-01)

### ⚠️ Breaking Changes

- 🧹 **HTTP Configuration**: Removed `[http].unsafe_field_names`. Classic and worker modes always drop header names that can conflict in CGI variables, [core #253](https://github.com/rapira-rs/rapira/pull/253).
- 🧹 **gRPC Protocol**: Removed `Rapira\Grpc\Call\Protocol::Rest`. The supported cases are `Grpc`, `GrpcWeb`, and `Connect`, [core #253](https://github.com/rapira-rs/rapira/pull/253).
- 🧹 **PHP Body Memory**: Raw and URL-encoded request bodies count toward PHP `memory_limit` in classic and worker modes, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).

### 🎯 Core

- 🐛 **Request Failures**: Worker client disconnects preserve application state. Fatal errors retain their failure state through response completion, [#23](https://github.com/rapira-rs/rapira-windows/pull/23), [#26](https://github.com/rapira-rs/rapira-windows/pull/26).
- 🐛 **Dispatcher Counts**: Cancelled units no longer count as active. Cancelled queued units do not consume `max_requests`, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- ⚡ **Request Processing**: Request bodies waiting for PHP use a bounded memory budget. Idle interpreter threads release unused allocator memory, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- 🐛 **PHP Logs**: Throwable log messages release computed PHP property values, [core #251](https://github.com/rapira-rs/rapira/pull/251).

### 📦 `http` plugin

- ✨ **Server Identity**: Added `serverName()` and `serverPort()` to `HttpDispatcherInfo`. Both are available when the app starts, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- 🐛 **Connection Drain**: Shutdown preserves active responses and closes idle keepalive connections, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- 🐛 **Uploads**: Upload admission enforces the pool body budget. Multipart parsing preserves quoted backslashes and uses a linear scan, [#26](https://github.com/rapira-rs/rapira-windows/pull/26), [core #251](https://github.com/rapira-rs/rapira/pull/251), [core #253](https://github.com/rapira-rs/rapira/pull/253).
- 🐛 **Responses**: Fixed streamed response completion, `sendFile()` length checks, and HEAD response lengths, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).

### 📦 `grpc` plugin

- 🐛 **Connection Drain**: Connect and gRPC-Web calls on existing HTTP/1.1 connections receive a response before closure, within the drain timeout. HTTP/2 connections keep graceful GOAWAY, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- 🐛 **PHP Values**: `Status` and `Metadata` objects created without their constructors raise `ReflectionException`, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).
- ⚡ **Response Compression**: gRPC and gRPC-Web responses use gzip only when the request used gzip. Connect responses can use gzip when the client accepts it, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).

### 📦 `static_files` middleware

- 🐛 **File Responses**: Fixed `If-Range` handling and serve the complete file for multi-range requests. Files with timestamps outside the HTTP date range remain available, [#23](https://github.com/rapira-rs/rapira-windows/pull/23), [core #251](https://github.com/rapira-rs/rapira/pull/251).
- ⚡ **File Cache**: Fresh cache entries avoid an expiry scan, [core #253](https://github.com/rapira-rs/rapira/pull/253).

### 📦 PHP Packages

- ✨ **Sodium**: Added the Sodium extension to native x64 and ARM64 release builds, [#23](https://github.com/rapira-rs/rapira-windows/pull/23).

## [0.9.0](https://github.com/rapira-rs/rapira-windows/compare/v0.8.0...v0.9.0) (2026-10-05)

### Core

- **Plugin pools**: HTTP and gRPC have separate fixed interpreter thread pools under `[http.pool]` and `[grpc.pool]`. Each pool shares one work queue, and `processes` sets its thread count ([core #104](https://github.com/rapira-rs/rapira/issues/104), [core #149](https://github.com/rapira-rs/rapira/issues/149)).
- **Server command**: Run `rapira serve <CONFIG>` in the foreground. Ctrl+C or Ctrl+Break starts a bounded shutdown of plugins and PHP interpreters ([Windows a27e362](https://github.com/rapira-rs/rapira-windows/commit/a27e362d78080c21f1c5d2fe2b7821578e6ebedc)).
- **Boot environment**: Worker and dispatcher boot populate `$_SERVER` with environment values, script paths, `argv`, and `argc`. PHP 8.4 and 8.5 provide boot arguments even with `register_argc_argv` disabled ([core #129](https://github.com/rapira-rs/rapira/issues/129)).
- **Boot recovery**: Failed boot retries without client traffic. A ready interpreter keeps its pool available while another interpreter retries.
- **Plugin API**: `rapira_sapi` owns the shared PHP runtime. Plugins own their PHP classes and configuration, with fewer registration and transport wrappers ([core #144](https://github.com/rapira-rs/rapira/pull/144), [core #145](https://github.com/rapira-rs/rapira/pull/145), [core #194](https://github.com/rapira-rs/rapira/pull/194)).
- **Temporary streams**: Retained `SplTempFileObject` streams remain usable across worker requests ([core #111](https://github.com/rapira-rs/rapira/pull/111)).

### HTTP plugin

- **Request handling**: Reduced request copies and simplified multipart parsing ([core #127](https://github.com/rapira-rs/rapira/pull/127), [core #194](https://github.com/rapira-rs/rapira/pull/194)).
- **Classic working directory**: A classic interpreter retains its virtual working directory across requests. A `chdir()` remains in effect until that interpreter restarts ([core #127](https://github.com/rapira-rs/rapira/pull/127)).
- **Exchange completion**: A complete response does not report false cancellation. Dispatchers can accept new work after client cancellation ([core #113](https://github.com/rapira-rs/rapira/pull/113)).

### gRPC plugin

- **Unary RPCs**: PHP handlers support gRPC, binary gRPC-Web, and Connect with protobuf or JSON messages. The plugin includes health checks and optional server reflection ([core #132](https://github.com/rapira-rs/rapira/issues/132)).
- **Authentication**: Ordered interceptors include a bearer-token check before calls reach PHP. Application calls and reflection require a configured token; health checks remain available without one ([core #36](https://github.com/rapira-rs/rapira/issues/36)).
- **HTTP/2 keepalive**: `[grpc]` supports `keepalive_interval_secs` and `keepalive_timeout_secs` ([core #148](https://github.com/rapira-rs/rapira/pull/148)).

### Observability

- **Prometheus metrics**: `/metrics` reports interpreter states, requests, shared queues, script restarts, and build versions. Counters survive interpreter recycling, and each pool queue is counted once ([core #83](https://github.com/rapira-rs/rapira/issues/83)).
- **Health probes**: `/livez` reports server liveness. `/readyz` requires a ready interpreter in every PHP pool ([core #49](https://github.com/rapira-rs/rapira/issues/49)).
- **Log timestamps**: JSON logs include microseconds in `timestamp` ([core #194](https://github.com/rapira-rs/rapira/pull/194)).

### PHP packages

- **Native runtimes**: x64 and ARM64 packages include matching ZTS PHP 8.4 or 8.5 runtimes built from official source ([Windows a27e362](https://github.com/rapira-rs/rapira-windows/commit/a27e362d78080c21f1c5d2fe2b7821578e6ebedc)).
- **Extensions**: Release builds include `pdo_pgsql`, `pgsql`, `bcmath`, `intl`, `igbinary`, and `redis` ([core #103](https://github.com/rapira-rs/rapira/issues/103), [Windows cb4101e](https://github.com/rapira-rs/rapira-windows/commit/cb4101e69b169defd2fc878045755d2a09d25347)).
- **OPcache**: PHP 8.4 and 8.5 packages include OPcache with JIT disabled. Interpreter threads share the server process's cache ([Windows a27e362](https://github.com/rapira-rs/rapira-windows/commit/a27e362d78080c21f1c5d2fe2b7821578e6ebedc)).

## [0.8.0](https://github.com/rapira-rs/rapira-windows/compare/v0.1.0...v0.8.0) (2026-09-04)


### Features

* sync the Windows server with Rapira core ([fdc10a5](https://github.com/rapira-rs/rapira-windows/commit/fdc10a5636cdcbd375d6ccd31925f9b6922bc462))
* sync the Windows server with Rapira core ([d0180f4](https://github.com/rapira-rs/rapira-windows/commit/d0180f4e4be260c45306514ac65348d1309f827f))


### Bug Fixes

* clarify listen address requirements ([383e270](https://github.com/rapira-rs/rapira-windows/commit/383e270a280989f1a592f9ef2f9076fcba9e0978))
* complete PR review fixes ([6a17377](https://github.com/rapira-rs/rapira-windows/commit/6a1737748b60f48f8885e0b6d1cd9500e6dcdc8d))
* initialize CI paths on the runner ([f1897bc](https://github.com/rapira-rs/rapira-windows/commit/f1897bc673e6ddd09638ca85b7ded5c012e8512f))
* resolve review findings ([3d56798](https://github.com/rapira-rs/rapira-windows/commit/3d567987a59799678ae908b4527c2d3feac4930d))


### Miscellaneous Chores

* bump package version to 0.8.0 ([b8e2acc](https://github.com/rapira-rs/rapira-windows/commit/b8e2acc66daf7c85be16f9a3600545ec828b2e3a))
