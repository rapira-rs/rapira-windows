# Repository instructions

## All text

- Write English with ASD-STE100 Simplified Technical English.
- Use short sentences, active voice, and literal terms.
- Keep one paragraph or bullet on one line. Do not hard-wrap prose.
- Do not use em dashes or en dashes.
- Describe the current design. Do not add migration or deprecation text before 1.0.

## Design

- Support ZTS PHP 8.4 and 8.5 only. `rapira_sapi.h` rejects NTS headers. Support Windows 10, Windows 11, and Windows Server on x64, and Windows 11 on ARM64.
- Build and test x64 and ARM64 on matching native runners. Use native tools for local work.
- Build release PHP from official source with `ci/build-php.ps1`. Bundle the matching project-built runtime.
- Run one process with a fixed interpreter thread pool and work queue for each plugin. `<plugin>.pool.processes` sets its thread count.
- Keep queue counters per pool and request and restart counters per interpreter slot. Request and restart counters survive recycling. Observability runs on a separate thread without PHP.
- Run MINIT once. Run module teardown on the boot thread after every interpreter has stopped.
- Run in the foreground. Keep pidfile support. Use console control events for shutdown.
- Do not add reload, status, or dynamic pool scaling.
- Use `TerminateProcess` for a forced exit while interpreter threads can be alive.
- Use `mimalloc` v3 as the allocator.
- Put host logic in Rust through exported Zend APIs when practical. Use C for argument parsing shells, bailout isolation, and macro shims.
- Do not preserve backwards compatibility before 1.0.

## PHP contract

- The PHP contract ([rapira-rs/contract](https://github.com/rapira-rs/contract), local checkout `../contract`; update it before you read it) comes first. Read it before you plan, design, or change anything that PHP can see: stubs, classes, functions, exceptions, messages, and behavior.
- Follow the contract. Ask first before you improve or deviate from it.

## Tests

- Prove behavior from outside, through what a client or an operator sees: a response, a log record, an exit status, or a scoreboard line.
- Do not add API for tests only, public or private: no function, method, constructor, accessor, `Default` impl, feature flag, or production branch used only by tests. A `#[cfg(test)]` gate, `pub(crate)` visibility, or a generic parameter or trait with one production type and one test type does not make a test seam acceptable. Keep test helpers inside `#[cfg(test)] mod tests`.
- Do not add hooks for behavior that no external path reaches. Test its pure logic in a unit test, or leave it without a test. Drop tests of sequences that production never runs.
- Assert on effects visible to a client, not on internal state such as a counter, a queue, or a join handle.
- Write unit tests inside each crate under `#[cfg(test)] mod tests`. Unit tests can call private items, use no fixtures (no disk files, sockets, child processes, signals, environment variables, or PHP), and use no stand-ins that copy another rapira component. In-memory test inputs (futures, in-memory writers, wakers, paused tokio clocks) are not fixtures.
- Put tests that need fixtures in `crates/tests/tests/e2e/` behind the `e2e` feature so workspace test runs skip them. Spawn the real `rapira` binary with `Spawn` in `harness.rs` and use PHP fixtures instead of stand-in plugins or fake PHP. Delete tests that no e2e test can replace.
- Put shared client code in `crates/tests/src/`: `wire` (HTTP/1.1 client returning `Frame`s), `grpc` (gRPC, gRPC-Web, and Connect clients), and `server_log` (JSON log readers). Put fixtures in `crates/tests/fixtures/` and `crates/tests/tests/e2e/fixtures/`. Do not add `testing.rs`, `testdata/`, or harness `[dev-dependencies]` in a plugin crate, and do not add `tests/` to the root package.
- Do not assert that a port refuses connections after a stop because another process can bind the free port.
- Write new tests in worker or dispatcher mode, not classic mode.
- Verify PHP behavior against `php-src` or a short script instead of guessing.
- Use `dev.ps1` for `build`, `clippy`, `test`, `test_e2e`, `coverage`, `stubs`, `grpc_fixtures`, and `clangd` with matching native PHP runtime and development directories. The `clangd` task writes under ignored `target/clangd`.

## Git

- Never commit or push to `main`. Never force-push, reset, or rewrite published history.
- Do not merge, close, or reopen pull requests or change repository settings unless requested.
- Do not add `Co-authored-by` trailers or AI attribution.
- Keep pull request descriptions short. Include only significant changes. Do not add test-run narration.

## Comments

- Explain what the code does or why a constraint exists. Do not restate the code.
- Add the authoritative documentation link for a non-obvious external term. Verify the URL and anchor.
- Use `//` comments in hand-written `.c` and `.h` files.
- Run `dev.ps1 -Task stubs` to generate each `*_arginfo.h` header under `crates/` from its adjacent `*.stub.php`. Do not edit generated headers.
- Keep the intentional `Rustttt` and `trust me, I'm a developer` comments.

## Dependencies and dead code

- Prefer `windows-sys` platform APIs to unnecessary wrappers.
- Record the reason for a new dependency in the pull request description.
- Delete dead code and defenses for cases that cannot occur. Existing tests do not justify unused behavior.
- Review defects against realistic use. Do not add complex code for cases caused only by misuse or implausible conditions.

## Reviews

- Validate each automated finding against the code. A confident statement is not evidence.
- Review the underlying case and the final behavior.
- Prefer the smallest safe fix. Avoid speculative hardening and unrelated cleanup.
- Include relevant automated findings in the review and resolve their threads. Do not reply to automated comments.
- Check whether the changed code can be simpler without changing behavior.

## Known false positives

- `rust-analyzer` reports `E0277: Arguments<'_>: Sync` on `Box::pin` over `tokio::select!`, while `cargo check` passes. Cargo is authoritative.
- `ci/build-php.ps1` removes `--enable-opcache` for PHP 8.5. PHP 8.4 requires that flag.
- Extension visibility differs per CI job; keep the `extension_loaded` skip guards and do not edit the test `php.ini`.
- `.clang-tidy` runs in survey mode, so Zend macro signatures trigger `bugprone-*`. No CI job runs it.
