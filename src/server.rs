use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use rapira_config::PoolSettings;
use rapira_sapi::plugin::Plugin;
use rapira_sapi::pool::Pool;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{error, info};

use crate::pidfile::PidFile;
use crate::settings::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Draining,
    ShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Wait,
    BeginDrain,
    Finish { failed: bool },
    ForceExit(i32),
}

struct Supervisor {
    phase: Phase,
    stop_requests: u32,
    failed: bool,
    plugins_done: bool,
    obs_done: bool,
    workers_done: bool,
}

impl Supervisor {
    fn new(has_observability: bool) -> Self {
        Self {
            phase: Phase::Running,
            stop_requests: 0,
            failed: false,
            plugins_done: false,
            obs_done: !has_observability,
            workers_done: false,
        }
    }

    fn next_action(&mut self) -> Action {
        match self.phase {
            Phase::Running => {
                if self.failed {
                    self.stop_requests = 0;
                    self.phase = Phase::Draining;
                    return Action::BeginDrain;
                }
                if self.stop_requests > 0 {
                    self.stop_requests -= 1;
                    self.phase = Phase::Draining;
                    return Action::BeginDrain;
                }
                Action::Wait
            }
            Phase::Draining => {
                if self.stop_requests > 0 {
                    return Action::ForceExit(130);
                }
                if self.plugins_done && self.obs_done && self.workers_done {
                    self.phase = Phase::ShuttingDown;
                    Action::Finish {
                        failed: self.failed,
                    }
                } else {
                    Action::Wait
                }
            }
            Phase::ShuttingDown => Action::Wait,
        }
    }
}

type Wake = Arc<(Mutex<Supervisor>, Condvar)>;

mod console {
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::core::BOOL;

    use super::{Phase, Wake};

    static TARGET: OnceLock<Mutex<Option<Wake>>> = OnceLock::new();

    fn target() -> &'static Mutex<Option<Wake>> {
        TARGET.get_or_init(|| Mutex::new(None))
    }

    unsafe extern "system" fn handler(event: u32) -> BOOL {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => {
                let wake = target().lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(wake) = wake {
                    let force = {
                        let mut state = wake.0.lock().unwrap_or_else(|e| e.into_inner());
                        if state.phase == Phase::ShuttingDown {
                            true
                        } else {
                            state.stop_requests = state.stop_requests.saturating_add(1);
                            wake.1.notify_one();
                            false
                        }
                    };
                    if force {
                        rapira_sapi::exit::exit(130);
                    }
                }
                1
            }
            _ => 0,
        }
    }

    pub(super) struct Watcher;

    impl Watcher {
        pub(super) fn install(wake: Wake) -> std::io::Result<Self> {
            *target().lock().unwrap_or_else(|e| e.into_inner()) = Some(wake);
            // Windows runs the handler on a separate thread and keeps it active through PHP teardown.
            // https://learn.microsoft.com/en-us/windows/console/setconsolectrlhandler
            if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
                let err = std::io::Error::last_os_error();
                *target().lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(err);
            }
            Ok(Self)
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            // SAFETY: Removes the handler registered in `Watcher::install`.
            unsafe {
                SetConsoleCtrlHandler(Some(handler), 0);
            }
            *target().lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

pub fn serve(settings: Settings, php_ini: rapira_sapi::PhpIni) -> Result<()> {
    info!(target: "rapira", "rapira_windows v{} starting", env!("CARGO_PKG_VERSION"));

    let pidfile = settings
        .server
        .pidfile
        .as_deref()
        .map(PidFile::claim)
        .transpose()
        .context("claiming pidfile")?;
    let obs = settings
        .observability
        .map(rapira_observability::Server::from_settings)
        .transpose()
        .context("preparing observability")?;
    let has_grpc = settings.grpc.is_some();
    let mut plugins: Vec<(Box<dyn Plugin>, PoolSettings)> = Vec::new();
    if let Some(http) = settings.http {
        let pool = http.pool.clone();
        plugins.push((Box::new(rapira_http::Server::from_settings(http)?), pool));
    }
    if let Some(grpc) = settings.grpc {
        let pool = grpc.pool.clone();
        plugins.push((Box::new(rapira_grpc::Server::from_settings(grpc)?), pool));
    }

    let wake: Wake = Arc::new((Mutex::new(Supervisor::new(obs.is_some())), Condvar::new()));
    let _console = console::Watcher::install(Arc::clone(&wake))
        .context("installing console control handler")?;

    // OPcache can call exit() before PHP startup returns.
    // https://github.com/php/php-src/blob/8aaada3f9605d81a38b8240f93c7389dfbc77ef9/ext/opcache/zend_accelerator_debug.c#L91
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> i32;
    }
    extern "C" fn cleanup() {
        rapira_sapi::exit::cleanup();
    }
    // SAFETY: The callback uses only process-wide state.
    ensure!(
        unsafe { atexit(cleanup) } == 0,
        "registering startup cleanup"
    );

    let mut engine = rapira_sapi::Engine::start(
        crate::PLUGIN_REGISTERS,
        plugins.iter().map(|(_, pool)| pool),
        php_ini,
    )?;
    if let Some(pidfile) = &pidfile {
        pidfile.publish().context("writing pidfile")?;
    }

    let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
    rt_builder.enable_all();
    if has_grpc {
        rt_builder.thread_name("rapira-io");
    } else {
        // HTTP runs its own sharded single-threaded IO runtimes, so the control runtime needs one thread for accept and timer support.
        rt_builder.worker_threads(1).thread_name("rapira-ctrl");
    }
    let rt = rt_builder.build().context("starting the IO runtime")?;
    let otel = or_exit(
        settings
            .otel
            .as_ref()
            .map(|cfg| rapira_otel::Otel::start(cfg, rt.handle()))
            .transpose()
            .context("starting OpenTelemetry"),
    );
    if let Some(otel) = &otel {
        engine.set_otel_sink(otel.sink());
    }
    let (stop, _) = watch::channel(false);
    #[cfg(feature = "temporal")]
    rapira_temporal::init(rt.handle().clone(), stop.subscribe());
    let grace = settings.server.drain_grace();
    let mut services = Vec::new();
    for (plugin, cfg) in plugins {
        // SAFETY: Both plugins supply static dispatcher records valid for process lifetime.
        let intake = or_exit(unsafe { engine.start_pool(cfg, &*plugin, rt.handle()) });
        services.push((plugin, intake));
    }
    {
        let wake = Arc::clone(&wake);
        engine.set_workers_done_notify(Arc::new(move || {
            let mut state = wake.0.lock().unwrap();
            state.workers_done = true;
            wake.1.notify_one();
        }));
    }
    let pools: Arc<[Arc<Pool>]> = engine.pools().into();
    let mut tasks = JoinSet::new();
    for (plugin, intake) in services {
        let name = plugin.name();
        let otel = otel.clone();
        let stop = stop.subscribe();
        tasks.spawn_on(
            async move { (name, plugin.serve(intake, otel, stop, grace).await) },
            rt.handle(),
        );
    }
    let stopped = stop.subscribe();
    let plugins_wake = Arc::clone(&wake);
    rt.spawn(async move {
        while let Some(result) = tasks.join_next().await {
            let (name, result) = result.unwrap_or_else(|e| ("task", Err(e.into())));
            service_end(&format!("plugin {name}"), result, &stopped, &plugins_wake);
        }
        let mut state = plugins_wake.0.lock().unwrap();
        state.plugins_done = true;
        plugins_wake.1.notify_one();
    });
    let otel_sink = otel.as_ref().map(|o| o.sink());
    let obs = obs.map(|server| {
        let build = rapira_observability::Build {
            version: env!("CARGO_PKG_VERSION"),
            php_version: rapira_sapi::linked_php_version(),
        };
        let stopped = stop.subscribe();
        let obs_wake = Arc::clone(&wake);
        let pools = Arc::clone(&pools);
        or_exit(
            thread::Builder::new()
                .name("rapira-obs".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        server.serve(pools, build, otel_sink, stopped.clone(), grace)
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("observability thread panicked")));
                    service_end("observability", result, &stopped, &obs_wake);
                    let mut state = obs_wake.0.lock().unwrap();
                    state.obs_done = true;
                    obs_wake.1.notify_one();
                })
                .context("starting observability"),
        )
    });

    let mut deadline: Option<Instant> = None;
    let failed = loop {
        let action = {
            let mut state = wake.0.lock().unwrap();
            loop {
                let action = state.next_action();
                if action != Action::Wait {
                    break action;
                }
                match deadline {
                    None => state = wake.1.wait(state).unwrap(),
                    Some(until) => {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            let code = i32::from(state.failed);
                            drop(state);
                            error!(target: "rapira", "stop deadline reached; exiting without PHP module shutdown");
                            rapira_sapi::exit::exit(code);
                        }
                        let (guard, _) = wake.1.wait_timeout(state, left).unwrap();
                        state = guard;
                    }
                }
            }
        };
        match action {
            Action::Wait => unreachable!(),
            Action::BeginDrain => {
                deadline = Some(Instant::now() + settings.server.stop_timeout);
                stop.send_replace(true);
                info!(target: "rapira", "stopping server");
                engine.begin_drain();
            }
            Action::Finish { failed } => break failed,
            Action::ForceExit(code) => rapira_sapi::exit::exit(code),
        }
    };
    if let Some(thread) = obs {
        thread.join().expect("observability caught its panic");
    }
    drop(engine);
    let deadline = deadline.expect("the supervisor sets a deadline before drain");
    if let Some(otel) = otel {
        otel.shutdown(deadline.saturating_duration_since(Instant::now()));
    }
    rt.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
    ensure!(!failed, "a server listener stopped");
    Ok(())
}

/// A listener failure wakes the main loop directly. During an operator stop, a cut drain still exits successfully.
fn service_end(name: &str, result: Result<()>, stop: &watch::Receiver<bool>, wake: &Wake) {
    if let Err(e) = result {
        error!(target: "rapira", "{name}: {e:#}");
    }
    if !*stop.borrow() {
        let mut state = wake.0.lock().unwrap();
        state.failed = true;
        wake.1.notify_one();
    }
}

fn or_exit<T>(result: Result<T>) -> T {
    result.unwrap_or_else(|e| {
        error!(target: "rapira", "{e:#}");
        rapira_sapi::exit::exit(1);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_transitions_for_run_drain_and_failure() {
        #[derive(Clone, Copy)]
        enum Event {
            ConsoleStop,
            ServiceFailed,
            PluginsDone,
            ObsDone,
            WorkersDone,
        }
        struct Case {
            name: &'static str,
            has_obs: bool,
            batches: &'static [&'static [Event]],
            want_actions: &'static [Action],
            want_deadline_code: i32,
        }
        let cases = [
            Case {
                name: "first console stop drains until plugins obs and workers all finish",
                has_obs: true,
                batches: &[
                    &[Event::ConsoleStop],
                    &[Event::PluginsDone],
                    &[Event::WorkersDone],
                    &[Event::ObsDone],
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "console stop without observability finishes once plugins and workers exit",
                has_obs: false,
                batches: &[
                    &[Event::ConsoleStop],
                    &[Event::PluginsDone],
                    &[Event::WorkersDone],
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Finish { failed: false },
                ],
                want_deadline_code: 0,
            },
            Case {
                name: "second console stop during drain forces exit 130",
                has_obs: false,
                batches: &[&[Event::ConsoleStop], &[Event::ConsoleStop]],
                want_actions: &[Action::BeginDrain, Action::ForceExit(130)],
                want_deadline_code: 0,
            },
            Case {
                name: "two queued console stops drain first and force exit 130 on the next poll",
                has_obs: false,
                batches: &[&[Event::ConsoleStop, Event::ConsoleStop], &[]],
                want_actions: &[Action::BeginDrain, Action::ForceExit(130)],
                want_deadline_code: 0,
            },
            Case {
                name: "pre-stop listener failure enters drain and exits 1",
                has_obs: true,
                batches: &[
                    &[Event::ServiceFailed],
                    &[Event::ObsDone],
                    &[Event::PluginsDone],
                    &[Event::WorkersDone],
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Wait,
                    Action::Finish { failed: true },
                ],
                want_deadline_code: 1,
            },
            Case {
                name: "concurrent listener failure and first console stop drains instead of forcing exit 130",
                has_obs: false,
                batches: &[
                    &[Event::ServiceFailed, Event::ConsoleStop],
                    &[Event::PluginsDone],
                    &[Event::WorkersDone],
                ],
                want_actions: &[
                    Action::BeginDrain,
                    Action::Wait,
                    Action::Finish { failed: true },
                ],
                want_deadline_code: 1,
            },
            Case {
                name: "console stop during failed drain forces exit 130",
                has_obs: false,
                batches: &[&[Event::ServiceFailed], &[Event::ConsoleStop]],
                want_actions: &[Action::BeginDrain, Action::ForceExit(130)],
                want_deadline_code: 1,
            },
        ];

        for case in cases {
            let mut sup = Supervisor::new(case.has_obs);
            let mut got = Vec::new();
            for batch in case.batches {
                for &event in *batch {
                    match event {
                        Event::ConsoleStop => {
                            sup.stop_requests = sup.stop_requests.saturating_add(1);
                        }
                        Event::ServiceFailed => sup.failed = true,
                        Event::PluginsDone => sup.plugins_done = true,
                        Event::ObsDone => sup.obs_done = true,
                        Event::WorkersDone => sup.workers_done = true,
                    }
                }
                got.push(sup.next_action());
            }
            assert_eq!(got, case.want_actions, "{}", case.name);
            assert_eq!(
                i32::from(sup.failed),
                case.want_deadline_code,
                "{}",
                case.name
            );
        }
    }
}
