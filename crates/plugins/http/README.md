# rapira_http

The http plugin of the `rapira` binary. It terminates HTTP/1.1 on the configured TCP listener and answers every request from PHP. It has no upstream and proxies nothing.

## How it works

`Server` implements `rapira_sapi::plugin::Plugin`:

- `name()` returns `http`: the TOML table and the dispatcher name that PHP sees.
- `dispatcher()` returns the address of `rapira_http_plugin`, the C record of the dispatcher surface: the dispatcher classes and the busy error of `receive()`.
- `worker_init()` returns the function that binds the server name, server port, and `sendFile()` root on each PHP thread before its first entrypoint.
- The crate exports `rapira_http_register_classes`. MINIT calls it after the base classes to register the `Rapira\Http` classes.
- `Server::from_settings` removes spool directories of dead server processes and binds the TCP listener before PHP starts.
- `serve()` sends each new TCP connection to the next HTTP IO thread. The server starts up to 16 IO threads. Each thread registers its sockets on its own Tokio IOCP runtime. The server reports an unexpected thread exit before it waits for the other threads.

The middleware and PHP share the request headers and peer addresses. `PendingIntake` reads the body and sends multipart batches to the blocking pool. The HTTP plugin submits a `CgiExchange` in classic and worker modes or an `ExchangeState` in dispatcher mode. Any available worker can serve the next request on a connection.

`ExchangeState` in `src/php/mod.rs` is the dispatcher-mode unit. It implements `rapira_sapi::work::Held`:

- `cancelled()` returns true when the client is gone. `receive()` skips such a unit.
- The SAPI keeps the state in the `Rapira\Http\Exchange` object from `receive()`, answers `isFinalized()` and `isCancelled()` from it, and reclaims it when the object is freed.
- `lost()` sends a 500 head, or a truncated End after a sent head, when the object is freed before the unit is settled.
- `shed()` answers 503 during a boot retry if the pool has no ready worker.

The HTTP pool shares 1,024 intake slots and a 64 MiB budget for pending request bodies. If the pool cannot reserve the body bytes, the client gets 503 immediately. If no slot becomes free within 30 seconds, the client also gets 503. PHP does not see these requests.

## Crate layout

- `Cargo.toml`: depends on `rapira_bundle`, `rapira_sapi`, `rapira_net`, `rapira_config`, `rapira_otel`, `rapira_http_middleware`, `rapira_static_files`, `rapira_compress`, and `windows-sys`. `rapira_php_build` is a build dependency.
- `build.rs`: compiles the C files with `rapira_php_build::compile` against the PHP headers. `rapira_http.h` includes `rapira_sapi.h` by its path in `crates/sapi`.
- `rapira_http.stub.php`: the PHP stub of the `Rapira\Http` and `Rapira\Internal\Http` classes.
- `rapira_http_arginfo.h`: generated from the stub by `dev.ps1 -Task stubs`. Do not edit it.
- `rapira_http.h`: declarations of `rapira_http_register_classes`, `rapira_ce_http_multipart`, and the server identity callbacks.
- `rapira_http_classes.c`: the `rapira_http_plugin` record, `rapira_http_register_classes`, the object handlers, and the method shells of `serverName()` and `serverPort()` of the dispatcher info. MINIT calls `rapira_http_register_classes` after the base classes.
- `rapira_http.c`: the constructors of the value classes `Request`, `FormField`, `UploadedFile`, and `Multipart`.
- `rapira_exchange.c`: the method shells of `Exchange`.
- `src/lib.rs`: `Config`, `Server`, and its `Plugin` impl.
- `src/config.rs`: `Section` (the `[http]` table), `Settings`, `resolve` with the boot checks, and `Server::from_settings`.
- `src/serve.rs` starts the HTTP IO threads and drains connections on shutdown.
- `src/io/` tracks requests until the last response bytes leave the write buffer. `TimedIo` applies the keepalive and write timeouts.
- `src/intake/`: head admission checks (`Host`, field names, declared length), Phase-1 middleware execution, request body reading, SAPI `Request` construction, and multipart offload (`mod.rs`, `tests.rs`).
- `src/responder/`: the response normalizer (`mod.rs`), lock-free `ResponseSlot`, large-buffer pool, and `HttpResponder` (`slot.rs`), unified `ResponseBody`/`StreamBody`, `sendFile` reads, and `BodyEncoder` framing (`body.rs`), plus unit tests (`tests.rs`).
- `src/multipart.rs`: the streaming multipart parser and the spool dirs of dispatcher mode.
- `src/php/`: the Rust behind the PHP methods: the class entries and `rapira_http_plugin` (`mod.rs`), `getRequest()` (`request.rs`), the head, body, and trailer writes (`respond.rs`, `headers.rs`), `sendFile()` (`sendfile.rs`), and pure unit tests (`tests.rs`).
- `src/otel.rs`: host HTTP server span lifecycle and W3C `traceparent` replacement.

## Middleware

`[http].middleware` lists the middleware names in chain order, the first listed outermost. `Config.middleware` holds `Vec<Arc<dyn Middleware>>` from `rapira_http_middleware`.

`on_request` runs in the configured order. It returns `RequestStep::Next` or `RequestStep::Async`. If middleware returns a response, only the previous stages can change it. `on_response_head` runs in reverse order. One stage can supply a `BodyEncoder` to transform the response bytes.

The admission checks run before the chain. A request that fails them does not reach the middleware.

`rapira_static_files::StaticFiles` is the `static` middleware. It serves files from `[http.static].root`. A miss goes to the next middleware, and to PHP when `static` is the last middleware. A permission error or a bad file name is also a miss. Any other read failure answers 500. That request does not reach PHP.

All connections share a 16 MiB cache for files of up to 256 KiB. Each entry stays fresh for one second. The next request checks the volume serial number, file index, size, modification time and change time.

The cache uses a SHA-256 digest of the bytes as a strong `ETag`. A bundle file uses the bundle digest and file index. The server omits the tag for disk streams and files without a valid HTTP modification date. A `HEAD` request ignores `Range`. A `GET` request with an unknown range unit receives the full file.

`rapira_compress::Compress` is the `compress` middleware. It negotiates `zstd` or `gzip` from `Accept-Encoding` and encodes eligible responses inline. Place `"compress"` before `"static"` in `http.middleware` (for example `middleware = ["compress", "static"]`) to compress static file responses as well as PHP responses. `[http.compress]` is optional when `"compress"` is listed and uses default settings when omitted.

Static `If-Match` and `If-Range` checks use the tag of the selected full response. A compressed response has only a weak tag. A static `206` sends uncompressed bytes. It includes `Vary: Accept-Encoding` if the full response can vary. Compression skips file slices and responses with `Content-Range`, `Content-Digest` or `Repr-Digest`.

## Request handling

- The request body is buffered before dispatch and capped by `max_body_size_mb`: a declared `Content-Length` over the cap answers 413 before the body is read, an over-long streamed body answers 413 when the cap is crossed.
- In dispatcher mode the plugin parses a `multipart/form-data` body while it arrives. The plugin rejects duplicate parameters with status 400 before dispatch. It keeps uploaded files until the exchange finalizes or PHP releases it, even after the listener stops.
- The plugin reads a connection in pieces of at most 64 KiB. A request head that does not fit into this read buffer answers 431.
- `Expect: 100-continue` is honored by hyper: the interim 100 goes out when the body is first read and is skipped entirely when the request is refused first.
- A missing or empty `Host` on HTTP/1.1, and more than one `Host` line in any version, answer 400 (RFC 9112 §3.2); the `Host` value is the authority. https://www.rfc-editor.org/rfc/rfc9112#section-3.2
- In dispatcher mode, a multipart request with more than one `Content-Type` line answers 400: the plugin and a PHP consumer could split the body on different boundaries (RFC 9110 §8.3). https://www.rfc-editor.org/rfc/rfc9110#section-8.3
- An absolute-form request-target is accepted as it is: the authority comes from `Host`, PHP sees the origin-form path and query in `uri` and the full form in `target`.
- A request body that makes no read progress for `keepalive_timeout_secs` answers 408 and closes the connection.
- In the classic and worker modes a field name with a byte outside `A-Z`, `a-z`, `0-9` and `-` is dropped before dispatch: the CGI mapping rewrites `_` and `.` to `_`, so such a name would land on the `$_SERVER` entry of a `-` name.
- Header field names reach PHP lowercased, one entry per field line, values in wire order per name.

## Response handling

- In classic and worker modes, the host buffers the response until the first `flush()`. This call sends the headers and all available output. Each subsequent `flush()` sends pending output. The host groups small writes into chunks of up to 64 KiB between calls.
- Without a flush, the host sends the complete body and computes its length. For a stream, the host enforces a valid declared length. It discards excess bytes and logs one warning.
- In dispatcher mode, the application controls streaming through `Rapira\Http\Exchange`.
- The plugin owns the framing: PHP-supplied `Content-Length`/`Transfer-Encoding` and hop-by-hop fields are stripped (RFC 9110 §7.6.1, including fields named by a `Connection` value), a PHP-declared length becomes the `Content-Length`, and hyper authors chunked framing when there is none. https://www.rfc-editor.org/rfc/rfc9110#section-7.6.1
- A truncated reply (worker death, or a body shorter than the declared length) drops the connection without a clean terminator, so the client can tell the response was cut short.
- `sendFile` events stream the validated file slice in 256 KiB seeks off the blocking pool (`std::os::windows::fs::FileExt::seek_read`).
- Interim (1xx) heads and trailers are dropped.
- `write_timeout_secs` bounds a single stalled write toward the client; a connection that makes no write progress for that long is closed and the PHP unit discarded.
- PHP's Windows execution timer includes time spent waiting to write a response. A timeout takes effect when control returns to PHP. See [`set_time_limit`](https://www.php.net/manual/en/function.set-time-limit.php).

## Shutdown

On stop, the listener closes. A connection accepted before the stop can finish a request during the drain, including its first request. The response carries `Connection: close`. Idle connections can stay open until the drain deadline. At the deadline the plugin closes remaining connections and reports any incomplete requests.

## Config

The `[http]` table. Unknown keys fail the boot.

- `listen`: `host:port` or `:port` for all interfaces. Default `127.0.0.1:8000`.
- `server_name`: what PHP sees as `SERVER_NAME`. Default `localhost`.
- `server_port`: what PHP sees as `SERVER_PORT`. Default: the listen port.
- `max_body_size_mb`: the request body limit. Default 8. A larger body answers 413.
- `write_timeout_secs`: the limit for one stalled write to the client, not for the whole response. Default 30.
- `keepalive_timeout_secs`: closes an idle keepalive connection, and limits each head read and body-frame read. Default 60.
- `middleware`: the middleware names in chain order, the first listed outermost. Default: none.
- `[http.uploads]`: the multipart limits of dispatcher mode: `dir` (default: the system temp dir), `max_file_size_mb` (2), `max_field_size_kb` (256), `max_files` (20), `max_parts` (1024), `max_part_headers` (32). This table under another mode fails the boot.
- `[http.sendfile]`: `root`, the directory that must contain each `sendFile()` path. Default: the entrypoint directory.
- `[http.static]`: the settings of the `static` middleware: `root` (required, an existing directory) and `forbid` (the file-name suffixes it never serves, default `[".php"]`).
- `[http.compress]`: optional override settings of the `compress` middleware: `min_size` (default 1024 bytes), `gzip_level` (1..=9, default 4), and `zstd_level` (1..=19, default 3).
- `[http.pool]`: `entrypoint` (required), `mode`, `workers`, `max_requests`, `max_boot_failures`, `request_terminate_timeout_secs`, `execution_clock` and `env`. See the [example configuration](../../../examples/rapira.toml).

The connection drain lasts for `[server].stop_timeout_secs` minus five seconds, or half the stop timeout if it is below ten seconds. The remaining time is for PHP shutdown.

Each of these errors in the middleware list fails the boot with exit code 1:

- `http.middleware lists "<name>" twice`
- `http.middleware entry "<name>" is unknown; known middleware: "static", "compress"`
- `http.middleware lists "static" but [http.static] is missing`
- `[http.static] is configured but http.middleware does not list "static"`
- `[http.compress] is configured but http.middleware does not list "compress"`
- `http.compress.gzip_level must be between 1 and 9 (got <n>)`
- `http.compress.zstd_level must be between 1 and 19 (got <n>)`

## Build

```powershell
cargo build -p rapira_http
cargo clippy -p rapira_http --all-targets -- -D warnings
```

## License

MIT, see [LICENSE](../../../LICENSE).
