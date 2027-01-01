use crate::bundles::BundleService;
use crate::logging::ConsoleLogger;
use crate::patching::PatchService;
use crate::paths::AppPaths;
use crate::server::{ServerClient, ServerStatus};
use crate::settings::Settings;
#[cfg(not(windows))]
use anyhow::bail;
use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::IsTerminal;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::watch;

const SERVER_RETRY_INITIAL_SECS: u64 = 3;
const SERVER_RETRY_MAX_SECS: u64 = 30;
const FAST_CRASH_THRESHOLD: Duration = Duration::from_secs(10);
const STABLE_RUN_RESET: Duration = Duration::from_secs(30);
const CRASH_BACKOFF_INITIAL_SECS: u64 = 5;
const CRASH_BACKOFF_MAX_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphicsChoice {
    WithGraphics,
    Headless,
    Cancelled,
}

pub struct HeadlessRunner {
    logger: ConsoleLogger,
    settings: Settings,
    paths: AppPaths,
    server: ServerClient,
    patcher: PatchService,
    bundles: BundleService,
    runner_override: Option<String>,
}

impl HeadlessRunner {
    pub fn new(
        logger: ConsoleLogger,
        settings: Settings,
        paths: AppPaths,
        server: ServerClient,
        patcher: PatchService,
        bundles: BundleService,
        runner_override: Option<String>,
    ) -> Self {
        Self {
            logger,
            settings,
            paths,
            server,
            patcher,
            bundles,
            runner_override,
        }
    }

    pub async fn run(&self, prepare_only: bool) -> RunOutcome {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // Spawn OS signal listener (Ctrl+C / Ctrl+Break on Windows; SIGINT / SIGTERM / SIGHUP on Unix)
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        });

        if !self.patcher.patch_client(&self.paths) {
            return RunOutcome::Failed;
        }

        let mut consecutive_fast_crashes: u32 = 0;

        loop {
            if *shutdown_rx.borrow() {
                self.logger.info("Shutdown requested, exiting...");
                return RunOutcome::Completed;
            }

            // Wait until SPT.Server is reachable (retries with backoff on connection error; fails fast on HTTP error)
            match self.wait_for_server(&mut shutdown_rx).await {
                ServerWait::Ready => {}
                ServerWait::Shutdown => {
                    self.logger.info("Shutdown requested, exiting...");
                    return RunOutcome::Completed;
                }
                ServerWait::FatalError => return RunOutcome::Failed,
            }

            // Sync bundles (cancellable on shutdown signal)
            let bundles_ok = tokio::select! {
                ok = self.bundles.acquire_bundles() => ok,
                _ = shutdown_rx.changed() => {
                    self.logger.info("Shutdown requested during bundle sync, exiting...");
                    return RunOutcome::Completed;
                }
            };

            if !bundles_ok {
                return RunOutcome::Failed;
            }

            if prepare_only {
                self.logger
                    .info("The client is patched and bundles are in place, exiting..");
                return RunOutcome::Completed;
            }

            let with_graphics = match self.wait_for_graphics_input(&mut shutdown_rx).await {
                GraphicsChoice::WithGraphics => true,
                GraphicsChoice::Headless => false,
                GraphicsChoice::Cancelled => {
                    self.logger.info("Shutdown requested, exiting...");
                    return RunOutcome::Completed;
                }
            };

            let started_at = Instant::now();
            let mut running = match self.start_game(with_graphics).await {
                Ok(child) => child,
                Err(err) => {
                    self.logger
                        .error(format!("Could not start the headless client!\n{err}"));
                    return RunOutcome::Failed;
                }
            };

            // Wait for the game to exit OR a shutdown signal
            let exit_status = tokio::select! {
                res = running.child.wait() => {
                    match res {
                        Ok(status) => Some(status),
                        Err(err) => {
                            self.logger.error(format!("Error waiting for headless client: {err}"));
                            None
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    self.logger.info("Shutdown requested, stopping headless client...");
                    running.kill().await;
                    return RunOutcome::Completed;
                }
            };

            let elapsed = started_at.elapsed();
            if elapsed >= STABLE_RUN_RESET {
                consecutive_fast_crashes = 0;
            }

            if elapsed < FAST_CRASH_THRESHOLD {
                consecutive_fast_crashes = consecutive_fast_crashes.saturating_add(1);
                let backoff_secs = CRASH_BACKOFF_INITIAL_SECS
                    .saturating_mul(1u64.checked_shl(consecutive_fast_crashes - 1).unwrap_or(u64::MAX))
                    .min(CRASH_BACKOFF_MAX_SECS);
                let status_str = exit_status
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                self.logger.warn(format!(
                    "Headless client exited quickly after {:.1}s ({status_str}). Waiting {backoff_secs}s before restarting... (crash #{consecutive_fast_crashes})",
                    elapsed.as_secs_f64()
                ));

                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    _ = shutdown_rx.changed() => {
                        self.logger.info("Shutdown requested, exiting...");
                        return RunOutcome::Completed;
                    }
                }
            } else {
                self.logger.info("Game exited, restarting...");
            }
        }
    }

    async fn wait_for_server(&self, shutdown_rx: &mut watch::Receiver<bool>) -> ServerWait {
        let mut delay_secs = SERVER_RETRY_INITIAL_SECS;

        loop {
            let status = tokio::select! {
                s = self.server.check_accessibility() => s,
                _ = shutdown_rx.changed() => return ServerWait::Shutdown,
            };

            match status {
                ServerStatus::Accessible => return ServerWait::Ready,
                ServerStatus::HttpError { url, status } => {
                    self.logger.error(format!(
                        "Could not access {url} (HTTP {status}).\n\
                         Ensure Fika Server mod is installed. Please review the installation process in the documentation."
                    ));
                    return ServerWait::FatalError;
                }
                ServerStatus::Unreachable { reason } => {
                    self.logger.warn(format!(
                        "Could not reach SPT.Server at {} ({reason}) — retrying in {delay_secs}s... (Press Ctrl+C to cancel)",
                        self.server.backend_url()
                    ));

                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
                        _ = shutdown_rx.changed() => return ServerWait::Shutdown,
                    }

                    delay_secs = (delay_secs.saturating_mul(2)).min(SERVER_RETRY_MAX_SECS);
                }
            }
        }
    }

    async fn wait_for_graphics_input(
        &self,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> GraphicsChoice {
        self.logger
            .info("Press 'g' to start with graphics or wait 3 seconds...");

        if !std::io::stdin().is_terminal() {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => return GraphicsChoice::Headless,
                _ = shutdown_rx.changed() => return GraphicsChoice::Cancelled,
            }
        }

        let shutdown_clone = shutdown_rx.clone();
        let prompt_task = tokio::task::spawn_blocking(move || {
            let _raw_guard = RawModeGuard::enable();
            let deadline = Instant::now() + Duration::from_secs(3);

            while Instant::now() < deadline {
                if *shutdown_clone.borrow() {
                    return GraphicsChoice::Cancelled;
                }

                let remaining = deadline.saturating_duration_since(Instant::now());
                let poll_time = remaining.min(Duration::from_millis(50));

                if let Ok(true) = event::poll(poll_time)
                    && let Ok(Event::Key(key)) = event::read()
                    && key.kind == KeyEventKind::Press
                {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        return GraphicsChoice::Cancelled;
                    }
                    return match key.code {
                        KeyCode::Char('g') | KeyCode::Char('G') => GraphicsChoice::WithGraphics,
                        _ => GraphicsChoice::Headless,
                    };
                }
            }

            GraphicsChoice::Headless
        });

        tokio::select! {
            res = prompt_task => res.unwrap_or(GraphicsChoice::Headless),
            _ = shutdown_rx.changed() => GraphicsChoice::Cancelled,
        }
    }

    async fn start_game(&self, with_graphics: bool) -> Result<RunningGame> {
        let mut log_message = format!(
            "Starting headless client {} graphics and {}.",
            if with_graphics { "with" } else { "without" },
            if self.settings.extra_logging {
                "extra logging"
            } else {
                "no extra logging"
            }
        );

        if let Some(title) = &self.settings.title {
            log_message.push_str(&format!(" Using custom title: '{title}'"));
        }

        self.logger.info(log_message);

        // Archive previous BepInEx LogOutput.log -> LogOutput_prev.log safely
        if self.paths.client_log.exists()
            && let Err(err) =
                archive_log_file(&self.paths.client_log, &self.paths.client_log_prev).await
        {
            self.logger
                .error(format!("Could not archive the previous log file:\n{err}"));
        }

        let game_args = build_game_arguments(&self.settings, with_graphics);
        let mut cmd = self.build_launch_command(&game_args)?;
        cmd.current_dir(&self.paths.game_root);
        cmd.kill_on_drop(true);

        let child = cmd
            .spawn()
            .context("Failed to spawn headless client process")?;

        #[cfg(windows)]
        let job = child.id().and_then(WindowsJobGuard::attach);

        Ok(RunningGame {
            child,
            #[cfg(windows)]
            job,
        })
    }

    fn build_launch_command(&self, game_args: &[String]) -> Result<Command> {
        #[cfg(windows)]
        {
            if let Some(runner) = self.effective_runner_override() {
                let mut cmd = Command::new(&runner.program);
                cmd.args(&runner.args);
                cmd.arg(&self.paths.client_executable);
                cmd.args(game_args);
                return Ok(cmd);
            }

            let mut cmd = Command::new(&self.paths.client_executable);
            cmd.args(game_args);
            Ok(cmd)
        }

        #[cfg(not(windows))]
        {
            let runner = self.resolve_linux_runner()?;
            self.logger.info(format!(
                "Using Linux runner: '{}'{}.",
                runner.program,
                if runner.args.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", runner.args.join(" "))
                }
            ));

            let mut cmd = Command::new(&runner.program);
            cmd.args(&runner.args);
            cmd.arg(&self.paths.client_executable);
            cmd.args(game_args);
            Ok(cmd)
        }
    }

    fn effective_runner_override(&self) -> Option<ResolvedRunner> {
        if let Some(cli) = &self.runner_override {
            let mut parts = cli.split_whitespace();
            if let Some(program) = parts.next() {
                return Some(ResolvedRunner {
                    program: program.to_string(),
                    args: parts.map(ToString::to_string).collect(),
                });
            }
        }

        if let Some(cfg_runner) = &self.settings.runner {
            return Some(ResolvedRunner {
                program: cfg_runner.clone(),
                args: self.settings.runner_args.clone(),
            });
        }

        None
    }

    #[cfg(not(windows))]
    fn resolve_linux_runner(&self) -> Result<ResolvedRunner> {
        if let Some(override_runner) = self.effective_runner_override() {
            return Ok(override_runner);
        }

        for candidate in ["wine64", "wine"] {
            if find_in_path(candidate) {
                return Ok(ResolvedRunner {
                    program: candidate.to_string(),
                    args: Vec::new(),
                });
            }
        }

        bail!(
            "Could not find 'wine64' or 'wine' in PATH to launch EscapeFromTarkov.exe on Linux.\n\
             Install Wine, specify a custom runner via '--runner <cmd>' or '\"Runner\"' in HeadlessConfig.json, \
             or run with '--prepare' to only patch and sync bundles."
        )
    }
}

enum ServerWait {
    Ready,
    Shutdown,
    FatalError,
}

struct ResolvedRunner {
    program: String,
    args: Vec<String>,
}

struct RunningGame {
    child: Child,
    #[cfg(windows)]
    job: Option<WindowsJobGuard>,
}

impl RunningGame {
    async fn kill(&mut self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

pub fn build_game_arguments(settings: &Settings, with_graphics: bool) -> Vec<String> {
    let mut args = vec![
        format!("-token={}", settings.profile_id),
        format!(
            "-config={{'BackendUrl':'{}','Version':'live'}}",
            settings.backend_url_raw
        ),
    ];

    if !with_graphics {
        args.push("-nographics".to_string());
        args.push("-batchmode".to_string());
    }

    if settings.extra_logging {
        args.push("-logfile".to_string());
        args.push("Headless.log".to_string());
    }

    if let Some(title) = &settings.title {
        // Strip double-quotes to prevent breaking Unity's command-line parser
        let safe_title = title.replace('"', "");
        if !safe_title.is_empty() {
            args.push(format!("-title={safe_title}"));
        }
    }

    args.push("--enable-console".to_string());
    args.push("true".to_string());

    args
}

async fn archive_log_file(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if tokio::fs::rename(src, dst).await.is_err() {
        let _ = tokio::fs::remove_file(dst).await;
        tokio::fs::rename(src, dst).await?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn find_in_path(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(binary);
        candidate.is_file()
    })
}

struct RawModeGuard(bool);

impl RawModeGuard {
    fn enable() -> Self {
        Self(enable_raw_mode().is_ok())
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = disable_raw_mode();
        }
    }
}

/// Sets the terminal / console window title safely on both Windows and Linux.
pub fn set_console_title(title: &str) {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Console::SetConsoleTitleW;

        let wide: Vec<u16> = OsStr::new(title)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SetConsoleTitleW(wide.as_ptr());
        }
    }

    #[cfg(not(windows))]
    {
        use std::io::Write;
        if std::io::stdout().is_terminal() {
            // Strip control characters to avoid terminal escape injection
            let clean: String = title.chars().filter(|c| !c.is_control()).collect();
            let _ = write!(std::io::stdout(), "\x1b]0;{clean}\x07");
            let _ = std::io::stdout().flush();
        }
    }
}

/// Waits for an OS termination signal (Ctrl+C / Ctrl+Break on Windows; SIGINT / SIGTERM / SIGHUP on Unix).
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();

        tokio::select! {
            _ = async {
                if let Some(s) = sigint.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(s) = sighup.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(windows)]
    {
        let mut ctrl_break = tokio::signal::windows::ctrl_break().ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(s) = ctrl_break.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
}

#[cfg(windows)]
struct WindowsJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for WindowsJobGuard {}
#[cfg(windows)]
unsafe impl Sync for WindowsJobGuard {}

#[cfg(windows)]
impl WindowsJobGuard {
    fn attach(pid: u32) -> Option<Self> {
        use std::mem::{size_of, zeroed};
        use std::ptr::null;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() || job == INVALID_HANDLE_VALUE {
                return None;
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }

            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() || proc_handle == INVALID_HANDLE_VALUE {
                CloseHandle(job);
                return None;
            }

            let assigned = AssignProcessToJobObject(job, proc_handle);
            CloseHandle(proc_handle);

            if assigned == 0 {
                CloseHandle(job);
                return None;
            }

            Some(Self { handle: job })
        }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe {
            TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn sample_settings() -> Settings {
        Settings {
            profile_id: "6600112233445566778899aa".to_string(),
            backend_url: Url::parse("https://127.0.0.1:6969").unwrap(),
            backend_url_raw: "https://127.0.0.1:6969".to_string(),
            start_minimized: false,
            extra_logging: true,
            title: Some("Dedicated \"Alpha\"".to_string()),
            runner: None,
            runner_args: Vec::new(),
        }
    }

    #[test]
    fn builds_headless_arguments_correctly() {
        let args = build_game_arguments(&sample_settings(), false);
        assert_eq!(
            args,
            vec![
                "-token=6600112233445566778899aa",
                "-config={'BackendUrl':'https://127.0.0.1:6969','Version':'live'}",
                "-nographics",
                "-batchmode",
                "-logfile",
                "Headless.log",
                "-title=Dedicated Alpha",
                "--enable-console",
                "true",
            ]
        );
    }

    #[test]
    fn builds_graphics_arguments_without_batchmode() {
        let mut s = sample_settings();
        s.extra_logging = false;
        s.title = None;
        let args = build_game_arguments(&s, true);
        assert_eq!(
            args,
            vec![
                "-token=6600112233445566778899aa",
                "-config={'BackendUrl':'https://127.0.0.1:6969','Version':'live'}",
                "--enable-console",
                "true",
            ]
        );
    }
}
