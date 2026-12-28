use crate::path_display::{display_error_label_cow, sanitized_display_label_cow};
#[cfg(test)]
use crossbeam_channel::TrySendError;
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::Context;
use portable_pty::{ExitStatus, PtySize, native_pty_system};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::Display,
    fmt::Write as _,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

pub(crate) use shell::TerminalShellProfile;
pub(crate) use shell::default_shell_label;
pub(crate) use shell::detected_shell_profiles;
pub(crate) use shell::terminal_shell_label;
use shell::{configured_process, configured_shell};

mod shell;

const TERMINAL_EVENT_OUTPUT_CHUNK_BYTES: usize = 4096;
const TERMINAL_PROCESS_INPUT_MAX_BYTES: usize = 1024 * 1024;
const TERMINAL_FAILURE_LABEL_MAX_CHARS: usize = 48;

pub(crate) enum TerminalCommand {
    Input(String),
    Resize(PtySize),
    Close,
}

enum TerminalWriterCommand {
    Input(String),
    Close,
}

pub(crate) enum TerminalLaunch {
    Shell {
        shell_path: Option<String>,
        shell_args: Vec<String>,
    },
    Process {
        program: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

pub(crate) enum TerminalEvent {
    Output(Vec<u8>),
    Finished {
        message: Option<String>,
        process_exit_code: Option<i32>,
        reason: TerminalFinishReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalFinishReason {
    ProcessExit,
    TerminalError,
}

#[cfg(test)]
pub(crate) fn send_terminal_event(tx: &Sender<TerminalEvent>, event: TerminalEvent) -> bool {
    send_terminal_event_with_repaint(tx, event, None)
}

#[cfg(test)]
pub(crate) fn send_terminal_event_with_repaint(
    tx: &Sender<TerminalEvent>,
    event: TerminalEvent,
    repaint_context: Option<&Context>,
) -> bool {
    if let TerminalEvent::Output(output) = event {
        return send_terminal_output_chunks_with_repaint(tx, output, repaint_context);
    }
    send_terminal_event_single_with_repaint(tx, event, repaint_context)
}

#[cfg(test)]
fn send_terminal_event_single_with_repaint(
    tx: &Sender<TerminalEvent>,
    event: TerminalEvent,
    repaint_context: Option<&Context>,
) -> bool {
    match tx.try_send(event) {
        Ok(()) => {
            request_terminal_repaint(repaint_context);
            true
        }
        Err(TrySendError::Full(_)) => {
            request_terminal_repaint(repaint_context);
            false
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

#[cfg(test)]
fn send_terminal_output_chunks_with_repaint(
    tx: &Sender<TerminalEvent>,
    output: Vec<u8>,
    repaint_context: Option<&Context>,
) -> bool {
    if output.len() <= TERMINAL_EVENT_OUTPUT_CHUNK_BYTES {
        return send_terminal_event_single_with_repaint(
            tx,
            TerminalEvent::Output(output),
            repaint_context,
        );
    }

    request_terminal_repaint(repaint_context);
    for chunk in output.chunks(TERMINAL_EVENT_OUTPUT_CHUNK_BYTES) {
        if !send_terminal_event_single(tx, TerminalEvent::Output(chunk.to_vec())) {
            return false;
        }
    }
    request_terminal_repaint(repaint_context);
    true
}

#[cfg(test)]
fn send_terminal_event_single(tx: &Sender<TerminalEvent>, event: TerminalEvent) -> bool {
    match tx.try_send(event) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => false,
        Err(TrySendError::Disconnected(_)) => false,
    }
}

pub(crate) fn send_terminal_event_blocking_with_repaint(
    tx: &Sender<TerminalEvent>,
    event: TerminalEvent,
    repaint_context: Option<&Context>,
) -> bool {
    if let TerminalEvent::Output(output) = event {
        return send_terminal_output_chunks_blocking_with_repaint(tx, output, repaint_context);
    }
    send_terminal_event_single_blocking_with_repaint(tx, event, repaint_context)
}

fn send_terminal_event_single_blocking_with_repaint(
    tx: &Sender<TerminalEvent>,
    event: TerminalEvent,
    repaint_context: Option<&Context>,
) -> bool {
    request_terminal_repaint(repaint_context);
    match tx.send(event) {
        Ok(()) => {
            request_terminal_repaint(repaint_context);
            true
        }
        Err(_) => false,
    }
}

fn send_terminal_output_chunks_blocking_with_repaint(
    tx: &Sender<TerminalEvent>,
    output: Vec<u8>,
    repaint_context: Option<&Context>,
) -> bool {
    if output.len() <= TERMINAL_EVENT_OUTPUT_CHUNK_BYTES {
        return send_terminal_event_single_blocking_with_repaint(
            tx,
            TerminalEvent::Output(output),
            repaint_context,
        );
    }

    request_terminal_repaint(repaint_context);
    for chunk in output.chunks(TERMINAL_EVENT_OUTPUT_CHUNK_BYTES) {
        if !send_terminal_event_single_blocking(tx, TerminalEvent::Output(chunk.to_vec())) {
            return false;
        }
    }
    request_terminal_repaint(repaint_context);
    true
}

fn send_terminal_event_single_blocking(tx: &Sender<TerminalEvent>, event: TerminalEvent) -> bool {
    tx.send(event).is_ok()
}

fn request_terminal_repaint(repaint_context: Option<&Context>) {
    if let Some(ctx) = repaint_context {
        ctx.request_repaint();
    }
}

#[cfg(windows)]
mod process_job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    pub(crate) struct TerminalProcessJob {
        handle: HANDLE,
    }

    impl TerminalProcessJob {
        pub(crate) fn attach(child_pid: Option<u32>) -> Option<Self> {
            let child_pid = child_pid?;

            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let configured = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION
                        as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if configured == 0 {
                unsafe { CloseHandle(handle) };
                return None;
            }

            let child_handle =
                unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, child_pid) };
            if child_handle.is_null() {
                unsafe { CloseHandle(handle) };
                return None;
            }

            let assigned = unsafe { AssignProcessToJobObject(handle, child_handle) };

            unsafe { CloseHandle(child_handle) };
            if assigned == 0 {
                unsafe { CloseHandle(handle) };
                return None;
            }
            Some(Self { handle })
        }

        pub(crate) fn terminate(&self) {
            unsafe { TerminateJobObject(self.handle, 1) };
        }
    }

    impl Drop for TerminalProcessJob {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }

    #[cfg(test)]
    pub(crate) fn process_is_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{
            PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
        };

        const SYNCHRONIZE: u32 = 0x0010_0000;

        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return false;
        }

        let state = unsafe { WaitForSingleObject(handle, 0) };

        unsafe { CloseHandle(handle) };
        state != WAIT_OBJECT_0
    }
}

/// Stops everything a terminal started, not only its direct child.
///
/// portable-pty runs the child through `setsid`, so the child's pid is also its session id
/// and process group id. Ids are only signaled while they cannot have been reused:
/// - The child's own group is signaled only before the child is reaped. Even a zombie
///   keeps its pid and group id reserved. `claimed` decides who comes first: a stop, which
///   the reaper then waits for, or the reaper, after which a stop does nothing.
/// - The foreground group (a job of an interactive shell) is signaled only right after
///   checking that it still has a live process in the child's session.
#[cfg(unix)]
mod process_group {
    use crossbeam_channel::{Receiver, Sender, bounded, select};
    use portable_pty::MasterPty;
    use std::{
        os::fd::{AsRawFd, BorrowedFd, OwnedFd},
        sync::{
            Condvar, Mutex, PoisonError,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    const STOP_GRACE: Duration = Duration::from_secs(2);
    const STOP_POLL_INTERVAL: Duration = Duration::from_millis(20);
    const QUIT_WAIT: Duration = Duration::from_secs(3);

    static ACTIVE_RUNS: Mutex<usize> = Mutex::new(0);
    static ACTIVE_RUNS_CHANGED: Condvar = Condvar::new();

    /// Counts a terminal run from before its spawn until its child is reaped.
    pub(crate) struct ActiveRun;

    impl ActiveRun {
        pub(crate) fn begin() -> Self {
            *ACTIVE_RUNS.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            Self
        }
    }

    impl Drop for ActiveRun {
        fn drop(&mut self) {
            *ACTIVE_RUNS.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
            ACTIVE_RUNS_CHANGED.notify_all();
        }
    }

    /// The threads that stop processes die with the app, so quitting waits for them.
    /// Every session must have been closed first.
    pub(crate) fn wait_for_stopped_processes_on_quit() {
        let runs = ACTIVE_RUNS.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = ACTIVE_RUNS_CHANGED.wait_timeout_while(runs, QUIT_WAIT, |runs| *runs > 0);
    }

    pub(crate) struct TerminalProcessGroup {
        session: libc::pid_t,
        master: Mutex<Option<OwnedFd>>,
        claimed: AtomicBool,
        tx_stopped: Sender<()>,
        rx_stopped: Receiver<()>,
    }

    impl TerminalProcessGroup {
        pub(crate) fn new(child_pid: Option<u32>, master: &dyn MasterPty) -> Self {
            let session = child_pid
                .and_then(|pid| libc::pid_t::try_from(pid).ok())
                .unwrap_or(0);
            // The master itself is owned by the resize thread, which may close it first.
            let master = master.as_raw_fd().and_then(|fd| {
                unsafe { BorrowedFd::borrow_raw(fd) }
                    .try_clone_to_owned()
                    .ok()
            });
            let (tx_stopped, rx_stopped) = bounded(1);
            Self {
                session,
                master: Mutex::new(master),
                claimed: AtomicBool::new(false),
                tx_stopped,
                rx_stopped,
            }
        }

        /// Blocks for up to the grace period. Returns false when the process is already
        /// being stopped or has finished.
        pub(crate) fn kill(&self) -> bool {
            if self.claimed.swap(true, Ordering::SeqCst) {
                return false;
            }

            // Read before signaling: the terminal forgets the group once the shell exits.
            let foreground = self.take_foreground_group();
            for signal in [libc::SIGHUP, libc::SIGTERM] {
                self.signal_groups(foreground, signal);
            }

            let deadline = Instant::now() + STOP_GRACE;
            while self.group_is_alive(self.session)
                || foreground.is_some_and(|group| self.group_is_alive(group))
            {
                if Instant::now() >= deadline {
                    self.signal_groups(foreground, libc::SIGKILL);
                    break;
                }
                thread::sleep(STOP_POLL_INTERVAL);
            }
            let _ = self.tx_stopped.try_send(());
            true
        }

        /// Blocks until the child may be reaped. Until the terminal output ends the UI still
        /// offers to stop it, so the ids stay reserved that long. Returns false when a stop
        /// ended the wait: the output may then still be held open by a detached process.
        pub(crate) fn wait_until_reapable(&self, rx_reader_done: &Receiver<()>) -> bool {
            self.wait_for_exit();
            let reader_done = select! {
                recv(rx_reader_done) -> _ => true,
                recv(self.rx_stopped) -> _ => false,
            };
            if reader_done && self.claimed.swap(true, Ordering::SeqCst) {
                let _ = self.rx_stopped.recv();
            }
            reader_done
        }

        fn wait_for_exit(&self) {
            loop {
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        self.session as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if result == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    return;
                }
            }
        }

        // Closes the descriptor, so that programs writing to an abandoned terminal fail
        // instead of blocking during the grace period.
        fn take_foreground_group(&self) -> Option<libc::pid_t> {
            let master = self
                .master
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()?;
            let group = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
            (group > 1 && group != self.session).then_some(group)
        }

        fn signal_groups(&self, foreground: Option<libc::pid_t>, signal: libc::c_int) {
            if let Some(group) = foreground
                && self.group_is_alive(group)
            {
                unsafe { libc::kill(-group, signal) };
            }
            // 0 and -1 would address this app's own group and every process.
            if self.session > 1 {
                unsafe { libc::kill(-self.session, signal) };
            }
        }

        /// Whether the group has a process in this session that is not a zombie.
        #[cfg(target_os = "linux")]
        fn group_is_alive(&self, group: libc::pid_t) -> bool {
            if group <= 1 || unsafe { libc::kill(-group, 0) } != 0 {
                return false;
            }
            let is_member = |pid: &str| {
                process_stat(pid).is_some_and(|(state, process_group, session)| {
                    !matches!(state, 'Z' | 'X') && process_group == group && session == self.session
                })
            };
            is_member(&group.to_string())
                || std::fs::read_dir("/proc").is_ok_and(|entries| {
                    entries
                        .flatten()
                        .any(|entry| entry.file_name().to_str().is_some_and(is_member))
                })
        }

        /// Whether the group has a process in this session that is not a zombie. Zombies
        /// cannot be signaled here, so only the session needs a check of its own.
        #[cfg(not(target_os = "linux"))]
        fn group_is_alive(&self, group: libc::pid_t) -> bool {
            group > 1
                && unsafe { libc::kill(-group, 0) } == 0
                && (group == self.session || unsafe { libc::getsid(group) } == self.session)
        }
    }

    /// State, process group and session of a process.
    #[cfg(target_os = "linux")]
    fn process_stat(pid: &str) -> Option<(char, libc::pid_t, libc::pid_t)> {
        if !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // The command name may contain spaces and parentheses, but nothing after it does.
        let name_end = stat.iter().rposition(|byte| *byte == b')')?;
        let mut fields = std::str::from_utf8(&stat[name_end + 1..])
            .ok()?
            .split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        let group = fields.nth(1)?.parse().ok()?;
        let session = fields.next()?.parse().ok()?;
        Some((state, group, session))
    }

    #[cfg(test)]
    pub(crate) fn process_is_alive(pid: libc::pid_t) -> bool {
        #[cfg(target_os = "linux")]
        return process_stat(&pid.to_string()).is_some_and(|(state, ..)| state != 'Z');
        #[cfg(not(target_os = "linux"))]
        return unsafe { libc::kill(pid, 0) } == 0;
    }
}

#[cfg(unix)]
pub(crate) use process_group::wait_for_stopped_processes_on_quit;

pub(crate) fn run_pty(
    cwd: PathBuf,
    initial_size: PtySize,
    launch: TerminalLaunch,
    show_exit_alert: bool,
    rx_command: Receiver<TerminalCommand>,
    rx_close: Receiver<()>,
    close_requested: Arc<AtomicBool>,
    tx_output: Sender<TerminalEvent>,
    repaint_context: Option<Context>,
) -> anyhow::Result<()> {
    let is_process_launch = matches!(launch, TerminalLaunch::Process { .. });
    // portable-pty falls back to the home directory when the cwd is missing, so a
    // task would silently run its command in the wrong place.
    if is_process_launch && !cwd.is_dir() {
        anyhow::bail!("working directory not found: {}", cwd.display());
    }

    #[cfg(unix)]
    let active_run = process_group::ActiveRun::begin();
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(initial_size)?;

    let mut cmd = match launch {
        TerminalLaunch::Shell {
            shell_path,
            shell_args,
        } => configured_shell(shell_path.as_deref(), &shell_args),
        TerminalLaunch::Process { program, args, env } => configured_process(&program, &args, &env),
    };
    cmd.cwd(cwd);
    let mut child = pair.slave.spawn_command(cmd)?;
    #[cfg(windows)]
    let terminal_job = process_job::TerminalProcessJob::attach(child.process_id());
    #[cfg(unix)]
    let process_group = Arc::new(process_group::TerminalProcessGroup::new(
        child.process_id(),
        pair.master.as_ref(),
    ));
    #[cfg(unix)]
    let (child_killer, close_killer) = (Arc::clone(&process_group), Arc::clone(&process_group));
    #[cfg(not(unix))]
    let (mut child_killer, mut close_killer) = (child.clone_killer(), child.clone_killer());
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;
    let master = pair.master;

    let terminal_finished = Arc::new(AtomicBool::new(false));
    let reader_tx = tx_output.clone();
    let reader_close_requested = Arc::clone(&close_requested);
    let reader_terminal_finished = Arc::clone(&terminal_finished);
    let reader_repaint_context = repaint_context.clone();
    #[cfg(unix)]
    let (tx_reader_done, rx_reader_done) = unbounded();
    let reader_handle = thread::spawn(move || {
        // Disconnects when the thread ends.
        #[cfg(unix)]
        let _reader_done = tx_reader_done;
        let mut buf = [0_u8; TERMINAL_EVENT_OUTPUT_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if !send_terminal_output_if_unfinished(
                        &reader_tx,
                        buf[..n].to_vec(),
                        &reader_terminal_finished,
                        reader_repaint_context.as_ref(),
                    ) {
                        break;
                    }
                }
                Err(error) => {
                    send_terminal_read_error_output(
                        &reader_tx,
                        error,
                        &reader_close_requested,
                        &reader_terminal_finished,
                        reader_repaint_context.as_ref(),
                    );
                    break;
                }
            }
        }
    });

    let close_signal_requested = Arc::clone(&close_requested);
    thread::spawn(move || {
        if rx_close.recv().is_ok() {
            close_signal_requested.store(true, Ordering::SeqCst);
            let _ = close_killer.kill();
        }
    });

    let (tx_writer_command, rx_writer_command) = unbounded();
    let (tx_resize, rx_resize) = unbounded();
    let demux_close_requested = Arc::clone(&close_requested);
    let demux_terminal_finished = Arc::clone(&terminal_finished);
    thread::spawn(move || {
        run_terminal_command_demux(
            rx_command,
            tx_writer_command,
            tx_resize,
            &demux_close_requested,
            &demux_terminal_finished,
        );
    });

    let writer_close_requested = Arc::clone(&close_requested);
    let writer_terminal_finished = Arc::clone(&terminal_finished);
    thread::spawn(move || {
        while let Ok(command) = rx_writer_command.recv() {
            if terminal_command_writer_should_stop(
                &writer_close_requested,
                &writer_terminal_finished,
            ) {
                break;
            }
            match command {
                TerminalWriterCommand::Input(input) => {
                    let input_result = write_terminal_input_if_running(
                        &mut writer,
                        &input,
                        &writer_close_requested,
                        &writer_terminal_finished,
                    );
                    match input_result {
                        Ok(true) => {}
                        Ok(false) | Err(_) => break,
                    }
                }
                TerminalWriterCommand::Close => {
                    writer_close_requested.store(true, Ordering::SeqCst);
                    let _ = child_killer.kill();
                    break;
                }
            }
        }
        // The close flag belongs to the session, which may already be running its next
        // shell, and the pid of a finished child may have been reused.
        if !terminal_command_writer_should_stop(&writer_close_requested, &writer_terminal_finished)
        {
            writer_close_requested.store(true, Ordering::SeqCst);
            let _ = child_killer.kill();
        }
    });

    let resize_close_requested = Arc::clone(&close_requested);
    let resize_terminal_finished = Arc::clone(&terminal_finished);
    thread::spawn(move || {
        while let Ok(size) = rx_resize.recv() {
            if terminal_command_writer_should_stop(
                &resize_close_requested,
                &resize_terminal_finished,
            ) {
                break;
            }
            let _ = master.resize(size);
        }
    });

    #[cfg(unix)]
    let reader_done = process_group.wait_until_reapable(&rx_reader_done);
    #[cfg(not(unix))]
    let reader_done = true;
    let status = child.wait();
    #[cfg(unix)]
    drop(active_run);
    #[cfg(windows)]
    if let Some(terminal_job) = &terminal_job {
        terminal_job.terminate();
    }
    if reader_done {
        let _ = reader_handle.join();
    }
    let status = status?;
    let close_requested = close_requested.load(Ordering::SeqCst);
    let _ = send_terminal_finished_once(
        &tx_output,
        TerminalEvent::Finished {
            message: terminal_exit_alert_message(&status, show_exit_alert, close_requested),
            process_exit_code: terminal_process_exit_code(
                &status,
                is_process_launch,
                close_requested,
            ),
            reason: TerminalFinishReason::ProcessExit,
        },
        &terminal_finished,
        repaint_context.as_ref(),
    );
    Ok(())
}

fn send_terminal_output_if_unfinished(
    tx: &Sender<TerminalEvent>,
    output: Vec<u8>,
    terminal_finished: &AtomicBool,
    repaint_context: Option<&Context>,
) -> bool {
    if terminal_finished.load(Ordering::SeqCst) {
        return false;
    }
    send_terminal_event_blocking_with_repaint(tx, TerminalEvent::Output(output), repaint_context)
}

fn send_terminal_read_error_output(
    tx: &Sender<TerminalEvent>,
    error: impl Display,
    close_requested: &AtomicBool,
    terminal_finished: &AtomicBool,
    repaint_context: Option<&Context>,
) -> bool {
    if close_requested.load(Ordering::SeqCst) {
        return false;
    }
    send_terminal_output_if_unfinished(
        tx,
        terminal_failure_message("terminal read error", error).into_bytes(),
        terminal_finished,
        repaint_context,
    )
}

fn send_terminal_finished_once(
    tx: &Sender<TerminalEvent>,
    event: TerminalEvent,
    terminal_finished: &AtomicBool,
    repaint_context: Option<&Context>,
) -> bool {
    if terminal_finished.swap(true, Ordering::SeqCst) {
        return false;
    }
    send_terminal_event_blocking_with_repaint(tx, event, repaint_context)
}

fn terminal_command_writer_should_stop(
    close_requested: &AtomicBool,
    terminal_finished: &AtomicBool,
) -> bool {
    close_requested.load(Ordering::SeqCst) || terminal_finished.load(Ordering::SeqCst)
}

fn run_terminal_command_demux(
    rx_command: Receiver<TerminalCommand>,
    tx_writer: Sender<TerminalWriterCommand>,
    tx_resize: Sender<PtySize>,
    close_requested: &AtomicBool,
    terminal_finished: &AtomicBool,
) {
    while let Ok(command) = rx_command.recv() {
        if terminal_command_writer_should_stop(close_requested, terminal_finished) {
            break;
        }
        match command {
            TerminalCommand::Input(input) => {
                if tx_writer.send(TerminalWriterCommand::Input(input)).is_err() {
                    break;
                }
            }
            TerminalCommand::Resize(size) => {
                if tx_resize.send(size).is_err() {
                    break;
                }
            }
            TerminalCommand::Close => {
                let _ = tx_writer.send(TerminalWriterCommand::Close);
                break;
            }
        }
    }
}

fn write_terminal_input_if_running(
    writer: &mut impl Write,
    input: &str,
    close_requested: &AtomicBool,
    terminal_finished: &AtomicBool,
) -> std::io::Result<bool> {
    if terminal_command_writer_should_stop(close_requested, terminal_finished) {
        return Ok(false);
    }
    write_terminal_input(writer, input)?;
    Ok(true)
}

fn write_terminal_input(writer: &mut impl Write, input: &str) -> std::io::Result<()> {
    let input = bounded_terminal_process_input(input, TERMINAL_PROCESS_INPUT_MAX_BYTES);
    if input.is_empty() {
        return Ok(());
    }
    writer.write_all(input.as_bytes())?;
    writer.flush()
}

fn bounded_terminal_process_input(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }

    let mut truncate_at = max_bytes;
    while truncate_at > 0 && !input.is_char_boundary(truncate_at) {
        truncate_at -= 1;
    }
    &input[..truncate_at]
}

fn terminal_process_exit_code(
    status: &ExitStatus,
    is_process_launch: bool,
    close_requested: bool,
) -> Option<i32> {
    if !is_process_launch || close_requested {
        return None;
    }

    Some(status.exit_code() as i32)
}

pub(crate) fn terminal_exit_alert_message(
    status: &ExitStatus,
    show_exit_alert: bool,
    close_requested: bool,
) -> Option<String> {
    (show_exit_alert && !close_requested && !status.success())
        .then(|| terminal_failure_message("process exited", status))
}

fn terminal_failure_label_cow(label: &str) -> Cow<'_, str> {
    sanitized_display_label_cow(label, TERMINAL_FAILURE_LABEL_MAX_CHARS, "terminal error")
}

pub(crate) fn terminal_failure_message(label: &str, detail: impl Display) -> String {
    let label = terminal_failure_label_cow(label);
    let detail = detail.to_string();
    let detail = display_error_label_cow(&detail);
    let mut message = String::with_capacity(label.len() + detail.len() + 6);
    let _ = write!(&mut message, "\r\n{label}: {detail}\r\n");
    message
}

#[cfg(test)]
fn terminal_event_output_chunk_bytes_for_test() -> usize {
    TERMINAL_EVENT_OUTPUT_CHUNK_BYTES
}

#[cfg(test)]
mod tests {
    use super::{
        TerminalCommand, TerminalEvent, TerminalFinishReason, TerminalWriterCommand,
        run_terminal_command_demux, send_terminal_event, send_terminal_event_blocking_with_repaint,
        send_terminal_event_with_repaint, send_terminal_read_error_output,
        terminal_event_output_chunk_bytes_for_test, terminal_exit_alert_message,
        terminal_failure_label_cow, terminal_failure_message, terminal_process_exit_code,
        write_terminal_input, write_terminal_input_if_running,
    };
    use crate::path_display::DISPLAY_ERROR_LABEL_MAX_CHARS;
    use crossbeam_channel::{RecvTimeoutError, TryRecvError, bounded, unbounded};
    use egui::Context;
    use portable_pty::{ExitStatus, PtySize};
    use std::{
        borrow::Cow,
        io::{self, Write},
        sync::atomic::{AtomicBool, Ordering},
        thread,
    };

    #[test]
    fn terminal_exit_alert_message_only_shows_non_zero_when_enabled() {
        assert_eq!(
            terminal_exit_alert_message(&ExitStatus::with_exit_code(0), true, false),
            None
        );
        assert_eq!(
            terminal_exit_alert_message(&ExitStatus::with_exit_code(1), false, false),
            None
        );
        assert_eq!(
            terminal_exit_alert_message(&ExitStatus::with_exit_code(1), true, false),
            Some("\r\nprocess exited: Exited with code 1\r\n".to_owned())
        );
    }

    #[test]
    fn terminal_exit_alert_message_suppresses_intentional_close() {
        assert_eq!(
            terminal_exit_alert_message(&ExitStatus::with_exit_code(1), true, true),
            None
        );
    }

    #[test]
    fn terminal_input_write_reports_flush_failures() {
        let mut writer = FlushFailWriter::default();

        let error =
            write_terminal_input(&mut writer, "queued input").expect_err("flush should fail");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(writer.bytes, b"queued input");
        assert_eq!(writer.flushes, 1);
    }

    #[test]
    fn terminal_input_write_preserves_raw_bytes() {
        let mut writer = FlushFailWriter::default();
        let input = "\0\x1b[31mraw\r\n\u{7}";

        let error = write_terminal_input(&mut writer, input).expect_err("flush should fail");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(writer.bytes, input.as_bytes());
        assert_eq!(writer.flushes, 1);
    }

    #[test]
    fn terminal_input_write_caps_oversized_input_at_utf8_boundary() {
        let mut writer = FlushFailWriter::default();
        let input = format!(
            "{}\u{e9}",
            "a".repeat(super::TERMINAL_PROCESS_INPUT_MAX_BYTES)
        );

        let error = write_terminal_input(&mut writer, &input).expect_err("flush should fail");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(writer.bytes.len(), super::TERMINAL_PROCESS_INPUT_MAX_BYTES);
        assert!(std::str::from_utf8(&writer.bytes).is_ok());
        assert!(writer.bytes.ends_with(b"a"));
        assert_eq!(writer.flushes, 1);
    }

    #[test]
    fn terminal_input_write_skips_finished_processes() {
        let mut writer = FlushFailWriter::default();
        let close_requested = AtomicBool::new(false);
        let terminal_finished = AtomicBool::new(true);

        let wrote = write_terminal_input_if_running(
            &mut writer,
            "late input",
            &close_requested,
            &terminal_finished,
        )
        .expect("finished process should skip input without writer errors");

        assert!(!wrote);
        assert!(writer.bytes.is_empty());
        assert_eq!(writer.flushes, 0);
    }

    #[test]
    fn terminal_process_exit_code_tracks_process_launches_only() {
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(0), true, false),
            Some(0)
        );
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(17), true, false),
            Some(17)
        );
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(17), true, true),
            None
        );
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(17), false, false),
            None
        );
    }

    #[test]
    fn terminal_process_exit_code_wraps_windows_unsigned_codes_to_signed() {
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(u32::MAX), true, false),
            Some(-1)
        );
        assert_eq!(
            terminal_process_exit_code(&ExitStatus::with_exit_code(0x8000_0000), true, false),
            Some(i32::MIN)
        );
    }

    fn terminal_test_pty_size(rows: u16, cols: u16) -> PtySize {
        PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    #[test]
    fn terminal_command_demux_delivers_resize_while_input_queue_is_blocked() {
        let (tx_command, rx_command) = unbounded();
        let (tx_writer, rx_writer) = unbounded();
        let (tx_resize, rx_resize) = unbounded();
        let close_requested = AtomicBool::new(false);
        let terminal_finished = AtomicBool::new(false);

        tx_command
            .send(TerminalCommand::Input(
                "x".repeat(super::TERMINAL_PROCESS_INPUT_MAX_BYTES),
            ))
            .expect("command queue should accept input");
        tx_command
            .send(TerminalCommand::Resize(terminal_test_pty_size(30, 100)))
            .expect("command queue should accept resize");
        tx_command
            .send(TerminalCommand::Resize(terminal_test_pty_size(40, 120)))
            .expect("command queue should accept resize");

        let demux = thread::spawn(move || {
            run_terminal_command_demux(
                rx_command,
                tx_writer,
                tx_resize,
                &close_requested,
                &terminal_finished,
            );
        });

        let first = rx_resize
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("first resize must bypass the unconsumed input queue");
        assert_eq!((first.rows, first.cols), (30, 100));
        let second = rx_resize
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("second resize must also bypass the input queue");
        assert_eq!((second.rows, second.cols), (40, 120));

        match rx_writer.try_recv() {
            Ok(TerminalWriterCommand::Input(input)) => {
                assert_eq!(input.len(), super::TERMINAL_PROCESS_INPUT_MAX_BYTES);
            }
            Ok(TerminalWriterCommand::Close) => panic!("close should not be queued"),
            Err(TryRecvError::Empty) => panic!("input should be queued for the writer"),
            Err(TryRecvError::Disconnected) => panic!("writer queue disconnected"),
        }
        assert!(matches!(rx_writer.try_recv(), Err(TryRecvError::Empty)));

        drop(tx_command);
        demux
            .join()
            .expect("demux thread should stop when commands disconnect");
        assert!(matches!(
            rx_resize.recv_timeout(std::time::Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn terminal_command_demux_forwards_close_and_disconnects_resize_channel() {
        let (tx_command, rx_command) = unbounded();
        let (tx_writer, rx_writer) = unbounded();
        let (tx_resize, rx_resize) = unbounded();
        let close_requested = AtomicBool::new(false);
        let terminal_finished = AtomicBool::new(false);

        tx_command
            .send(TerminalCommand::Close)
            .expect("command queue should accept close");
        let demux = thread::spawn(move || {
            run_terminal_command_demux(
                rx_command,
                tx_writer,
                tx_resize,
                &close_requested,
                &terminal_finished,
            );
        });

        demux
            .join()
            .expect("demux thread should stop after forwarding close");
        match rx_writer.try_recv() {
            Ok(TerminalWriterCommand::Close) => {}
            Ok(TerminalWriterCommand::Input(_)) => panic!("expected close command"),
            Err(TryRecvError::Empty) => panic!("close should be queued for the writer"),
            Err(TryRecvError::Disconnected) => panic!("writer queue disconnected"),
        }

        assert!(matches!(
            rx_resize.recv_timeout(std::time::Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn terminal_failure_label_cow_borrows_clean_ascii_and_unicode() {
        assert!(matches!(
            terminal_failure_label_cow("terminal read error"),
            Cow::Borrowed("terminal read error")
        ));

        let unicode = "terminal \u{03bb} error";
        match terminal_failure_label_cow(unicode) {
            Cow::Borrowed(label) => assert_eq!(label, unicode),
            Cow::Owned(label) => panic!("expected borrowed label, got {label:?}"),
        }
    }

    #[test]
    fn terminal_failure_label_cow_owns_dirty_truncated_and_fallback_labels() {
        let dirty = terminal_failure_label_cow("terminal\nread");
        assert_eq!(dirty.as_ref(), "terminal read");
        assert!(matches!(dirty, Cow::Owned(_)));

        let long = format!("{}tail", "a".repeat(80));
        let truncated = terminal_failure_label_cow(&long);
        assert!(truncated.contains("..."));
        assert!(truncated.chars().count() <= super::TERMINAL_FAILURE_LABEL_MAX_CHARS);
        assert!(matches!(truncated, Cow::Owned(_)));

        let fallback = terminal_failure_label_cow("   ");
        assert_eq!(fallback.as_ref(), "terminal error");
        assert!(matches!(fallback, Cow::Owned(_)));
    }

    #[test]
    fn terminal_failure_message_preserves_formatting_bounds_and_detail_sanitization() {
        assert_eq!(
            terminal_failure_message("process exited", ExitStatus::with_exit_code(17)),
            "\r\nprocess exited: Exited with code 17\r\n"
        );

        let message = terminal_failure_message(
            &format!("read error {}", "x".repeat(96)),
            "first line\r\nsecond line \u{202e}detail",
        );
        let body = message
            .strip_prefix("\r\n")
            .expect("terminal message should start with CRLF")
            .strip_suffix("\r\n")
            .expect("terminal message should end with CRLF");
        let (label, detail) = body
            .split_once(": ")
            .expect("terminal message should separate label and detail");

        assert_eq!(message.matches("\r\n").count(), 2);
        assert!(label.contains("..."));
        assert!(label.chars().count() <= super::TERMINAL_FAILURE_LABEL_MAX_CHARS);
        assert!(!detail.contains('\n'));
        assert!(!detail.contains('\r'));
        assert!(!detail.contains('\u{202e}'));
        assert!(detail.contains("first line second line detail"));
        assert!(detail.chars().count() <= DISPLAY_ERROR_LABEL_MAX_CHARS);
    }

    #[test]
    fn terminal_failure_message_sanitizes_and_bounds_error_details() {
        let message = terminal_failure_message(
            "terminal error",
            format!("first line\nsecond line \u{202e}{}", "x".repeat(512)),
        );
        let detail = terminal_message_detail(&message, "terminal error");

        assert_eq!(message.matches("\r\n").count(), 2);
        assert!(!detail.contains('\n'));
        assert!(!detail.contains('\r'));
        assert!(!detail.contains('\u{202e}'));
        assert!(detail.contains("first line second line"));
        assert!(detail.contains("..."));
        assert!(detail.chars().count() <= DISPLAY_ERROR_LABEL_MAX_CHARS);
    }

    #[test]
    fn terminal_exit_alert_message_sanitizes_and_bounds_signal_details() {
        let status = ExitStatus::with_signal(&format!(
            "signal line\nnext line \u{202e}{}",
            "x".repeat(512)
        ));
        let message = terminal_exit_alert_message(&status, true, false)
            .expect("nonzero signal exit should show alert");
        let detail = terminal_message_detail(&message, "process exited");

        assert!(!detail.contains('\n'));
        assert!(!detail.contains('\r'));
        assert!(!detail.contains('\u{202e}'));
        assert!(detail.contains("Terminated by signal line next line"));
        assert!(detail.contains("..."));
        assert!(detail.chars().count() <= DISPLAY_ERROR_LABEL_MAX_CHARS);
    }

    fn terminal_message_detail<'a>(message: &'a str, label: &str) -> &'a str {
        let prefix = format!("\r\n{label}: ");
        message
            .strip_prefix(&prefix)
            .expect("terminal message should start with label")
            .strip_suffix("\r\n")
            .expect("terminal message should end with CRLF")
    }

    #[derive(Default)]
    struct FlushFailWriter {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for FlushFailWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes = self.flushes.saturating_add(1);
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush failed"))
        }
    }

    #[test]
    fn send_terminal_event_returns_false_when_output_queue_is_full() {
        let (tx, _rx) = bounded(1);

        assert!(send_terminal_event(
            &tx,
            TerminalEvent::Output(b"first".to_vec())
        ));
        assert!(!send_terminal_event(
            &tx,
            TerminalEvent::Output(b"overflow".to_vec())
        ));
    }

    #[test]
    fn send_terminal_event_enqueues_when_capacity_is_available() {
        let (tx, rx) = bounded(1);

        assert!(send_terminal_event(
            &tx,
            TerminalEvent::Finished {
                message: Some("done".to_owned()),
                process_exit_code: Some(0),
                reason: TerminalFinishReason::ProcessExit,
            }
        ));

        match rx.try_recv() {
            Ok(TerminalEvent::Finished {
                message: Some(message),
                process_exit_code,
                reason,
            }) => {
                assert_eq!(message, "done");
                assert_eq!(process_exit_code, Some(0));
                assert_eq!(reason, TerminalFinishReason::ProcessExit);
            }
            Ok(TerminalEvent::Finished { message: None, .. }) => {
                panic!("expected finished message")
            }
            Ok(TerminalEvent::Output(_)) => panic!("expected finished event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal event"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
    }

    #[test]
    fn send_terminal_event_splits_oversized_output_chunks() {
        let chunk_size = terminal_event_output_chunk_bytes_for_test();
        let (tx, rx) = bounded(2);

        assert!(send_terminal_event(
            &tx,
            TerminalEvent::Output(vec![b'x'; chunk_size + 3])
        ));

        match rx.try_recv() {
            Ok(TerminalEvent::Output(output)) => assert_eq!(output.len(), chunk_size),
            Ok(TerminalEvent::Finished { .. }) => panic!("expected output event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal output"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        match rx.try_recv() {
            Ok(TerminalEvent::Output(output)) => assert_eq!(output.len(), 3),
            Ok(TerminalEvent::Finished { .. }) => panic!("expected output event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal output"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
    }

    #[test]
    fn send_terminal_event_blocking_waits_for_capacity_and_enqueues() {
        let (tx, rx) = bounded(1);
        assert!(send_terminal_event(
            &tx,
            TerminalEvent::Output(b"first".to_vec())
        ));

        let blocking_tx = tx.clone();
        let handle = thread::spawn(move || {
            send_terminal_event_blocking_with_repaint(
                &blocking_tx,
                TerminalEvent::Finished {
                    message: Some("done".to_owned()),
                    process_exit_code: Some(17),
                    reason: TerminalFinishReason::ProcessExit,
                },
                None,
            )
        });

        match rx.recv() {
            Ok(TerminalEvent::Output(output)) => assert_eq!(output, b"first"),
            Ok(TerminalEvent::Finished { .. }) => panic!("expected first output event"),
            Err(_) => panic!("terminal event queue disconnected"),
        }
        assert!(
            handle
                .join()
                .expect("blocking enqueue thread should finish")
        );
        match rx.try_recv() {
            Ok(TerminalEvent::Finished {
                message: Some(message),
                process_exit_code,
                reason,
            }) => {
                assert_eq!(message, "done");
                assert_eq!(process_exit_code, Some(17));
                assert_eq!(reason, TerminalFinishReason::ProcessExit);
            }
            Ok(TerminalEvent::Finished { message: None, .. }) => {
                panic!("expected finished message")
            }
            Ok(TerminalEvent::Output(_)) => panic!("expected finished event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal event"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
    }

    #[test]
    fn send_terminal_event_with_repaint_requests_repaint_when_enqueued() {
        let (tx, _rx) = bounded(1);
        let ctx = Context::default();

        assert!(send_terminal_event_with_repaint(
            &tx,
            TerminalEvent::Output(b"output".to_vec()),
            Some(&ctx)
        ));

        assert!(ctx.has_requested_repaint());
    }

    #[test]
    fn send_terminal_event_with_repaint_requests_repaint_when_queue_is_full() {
        let (tx, _rx) = bounded(1);
        assert!(send_terminal_event(
            &tx,
            TerminalEvent::Output(b"first".to_vec())
        ));
        let ctx = Context::default();

        assert!(!send_terminal_event_with_repaint(
            &tx,
            TerminalEvent::Output(b"overflow".to_vec()),
            Some(&ctx)
        ));

        assert!(ctx.has_requested_repaint());
    }

    #[test]
    fn send_terminal_event_returns_false_when_output_queue_is_disconnected() {
        let (tx, rx) = bounded(1);
        drop(rx);

        assert!(!send_terminal_event(
            &tx,
            TerminalEvent::Output(b"output".to_vec())
        ));
        assert!(!send_terminal_event_blocking_with_repaint(
            &tx,
            TerminalEvent::Finished {
                message: None,
                process_exit_code: None,
                reason: TerminalFinishReason::ProcessExit,
            },
            None,
        ));
    }

    #[test]
    fn terminal_read_error_is_reported_as_output_and_exit_code_still_finishes() {
        let (tx, rx) = bounded(4);
        let close_requested = AtomicBool::new(false);
        let terminal_finished = AtomicBool::new(false);

        assert!(send_terminal_read_error_output(
            &tx,
            io::Error::new(io::ErrorKind::BrokenPipe, "conpty closed"),
            &close_requested,
            &terminal_finished,
            None,
        ));

        assert!(!terminal_finished.load(Ordering::SeqCst));

        assert!(super::send_terminal_finished_once(
            &tx,
            TerminalEvent::Finished {
                message: None,
                process_exit_code: Some(7),
                reason: TerminalFinishReason::ProcessExit,
            },
            &terminal_finished,
            None,
        ));

        match rx.try_recv() {
            Ok(TerminalEvent::Output(output)) => {
                let text = String::from_utf8_lossy(&output);
                assert!(text.contains("terminal read error"));
                assert!(text.contains("conpty closed"));
            }
            Ok(TerminalEvent::Finished { .. }) => panic!("expected read-error output event"),
            Err(TryRecvError::Empty) => panic!("expected queued read-error output"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        match rx.try_recv() {
            Ok(TerminalEvent::Finished {
                process_exit_code,
                reason,
                ..
            }) => {
                assert_eq!(process_exit_code, Some(7));
                assert_eq!(reason, TerminalFinishReason::ProcessExit);
            }
            Ok(TerminalEvent::Output(_)) => panic!("expected finished event"),
            Err(TryRecvError::Empty) => panic!("expected queued finished event"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn terminal_read_error_output_is_suppressed_after_close_request() {
        let (tx, rx) = bounded(2);
        let close_requested = AtomicBool::new(true);
        let terminal_finished = AtomicBool::new(false);

        assert!(!send_terminal_read_error_output(
            &tx,
            io::Error::new(io::ErrorKind::BrokenPipe, "conpty closed"),
            &close_requested,
            &terminal_finished,
            None,
        ));
        assert!(!terminal_finished.load(Ordering::SeqCst));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn terminal_finished_guard_suppresses_duplicate_finished_events() {
        let (tx, rx) = bounded(2);
        let terminal_finished = AtomicBool::new(false);

        assert!(super::send_terminal_finished_once(
            &tx,
            TerminalEvent::Finished {
                message: Some("first".to_owned()),
                process_exit_code: Some(0),
                reason: TerminalFinishReason::ProcessExit,
            },
            &terminal_finished,
            None,
        ));
        assert!(!super::send_terminal_finished_once(
            &tx,
            TerminalEvent::Finished {
                message: Some("second".to_owned()),
                process_exit_code: Some(1),
                reason: TerminalFinishReason::TerminalError,
            },
            &terminal_finished,
            None,
        ));

        match rx.try_recv() {
            Ok(TerminalEvent::Finished {
                message,
                process_exit_code,
                reason,
            }) => {
                assert_eq!(message.as_deref(), Some("first"));
                assert_eq!(process_exit_code, Some(0));
                assert_eq!(reason, TerminalFinishReason::ProcessExit);
            }
            Ok(TerminalEvent::Output(_)) => panic!("expected finished event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal event"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn terminal_finished_guard_suppresses_output_after_finished() {
        let (tx, rx) = bounded(3);
        let terminal_finished = AtomicBool::new(false);

        assert!(super::send_terminal_output_if_unfinished(
            &tx,
            b"before".to_vec(),
            &terminal_finished,
            None,
        ));
        assert!(super::send_terminal_finished_once(
            &tx,
            TerminalEvent::Finished {
                message: None,
                process_exit_code: Some(0),
                reason: TerminalFinishReason::ProcessExit,
            },
            &terminal_finished,
            None,
        ));
        assert!(!super::send_terminal_output_if_unfinished(
            &tx,
            b"after".to_vec(),
            &terminal_finished,
            None,
        ));

        match rx.try_recv() {
            Ok(TerminalEvent::Output(output)) => assert_eq!(output, b"before"),
            Ok(TerminalEvent::Finished { .. }) => panic!("expected output event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal output"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        match rx.try_recv() {
            Ok(TerminalEvent::Finished {
                process_exit_code, ..
            }) => {
                assert_eq!(process_exit_code, Some(0));
            }
            Ok(TerminalEvent::Output(_)) => panic!("expected output event"),
            Err(TryRecvError::Empty) => panic!("expected queued terminal output"),
            Err(TryRecvError::Disconnected) => panic!("terminal event queue disconnected"),
        }
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn terminal_process_launch_fails_when_working_directory_is_missing() {
        let missing = std::env::temp_dir().join(format!(
            "kuroya-terminal-missing-cwd-{}",
            std::process::id()
        ));
        let (_tx_command, rx_command) = unbounded();
        let (_tx_close, rx_close) = bounded(1);
        let (tx_output, rx_output) = unbounded();

        let error = super::run_pty(
            missing,
            terminal_test_pty_size(24, 80),
            super::TerminalLaunch::Process {
                program: "cargo".to_owned(),
                args: vec!["--version".to_owned()],
                env: Default::default(),
            },
            false,
            rx_command,
            rx_close,
            std::sync::Arc::new(AtomicBool::new(false)),
            tx_output,
            None,
        )
        .expect_err("a task must not run outside its working directory");

        assert!(error.to_string().contains("working directory not found"));
        assert!(rx_output.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn terminal_natural_exit_does_not_mark_session_close_requested() {
        let (tx_command, rx_command) = unbounded();
        let (tx_close, rx_close) = bounded(1);
        let (tx_output, _rx_output) = unbounded();
        let close_requested = std::sync::Arc::new(AtomicBool::new(false));

        super::run_pty(
            std::env::temp_dir(),
            terminal_test_pty_size(24, 80),
            super::TerminalLaunch::Process {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "exit 0".to_owned()],
                env: Default::default(),
            },
            false,
            rx_command,
            rx_close,
            std::sync::Arc::clone(&close_requested),
            tx_output,
            None,
        )
        .expect("process should run");
        drop(tx_command);
        drop(tx_close);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::sync::Arc::strong_count(&close_requested) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "terminal threads should stop after the process exits"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }

        assert!(!close_requested.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    struct UnixRun {
        _tx_command: crossbeam_channel::Sender<TerminalCommand>,
        tx_close: crossbeam_channel::Sender<()>,
        handle: thread::JoinHandle<anyhow::Result<()>>,
        pid: libc::pid_t,
    }

    /// Runs a script that writes the pid to watch to `$PID_FILE`.
    #[cfg(unix)]
    fn start_unix_run(
        name: &str,
        script: &str,
        close_requested: &std::sync::Arc<AtomicBool>,
    ) -> UnixRun {
        let pid_file =
            std::env::temp_dir().join(format!("kuroya-terminal-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let (tx_command, rx_command) = unbounded();
        let (tx_close, rx_close) = bounded(1);
        let (tx_output, _) = unbounded();
        let launch = super::TerminalLaunch::Process {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: [("PID_FILE".to_owned(), pid_file.display().to_string())].into(),
        };
        let close_requested = std::sync::Arc::clone(close_requested);
        let handle = thread::spawn(move || {
            super::run_pty(
                std::env::temp_dir(),
                terminal_test_pty_size(24, 80),
                launch,
                false,
                rx_command,
                rx_close,
                close_requested,
                tx_output,
                None,
            )
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid = loop {
            // The newline shows that the pid was written completely.
            if let Ok(contents) = std::fs::read_to_string(&pid_file)
                && let Some(pid) = contents.strip_suffix('\n')
            {
                break pid.parse().expect("script should write a pid");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "script should write its pid"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        };
        let _ = std::fs::remove_file(&pid_file);
        UnixRun {
            _tx_command: tx_command,
            tx_close,
            handle,
            pid,
        }
    }

    #[cfg(unix)]
    fn wait_for_unix_process_end(pid: libc::pid_t) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while super::process_group::process_is_alive(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} should have been stopped"
            );
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminal_stop_ends_process_that_ignores_hangup_and_terminate() {
        let run = start_unix_run(
            "ignores-signals",
            "trap '' HUP TERM; echo $$ > \"$PID_FILE\"; while :; do sleep 1; done",
            &Default::default(),
        );

        run.tx_close.send(()).unwrap();
        super::wait_for_stopped_processes_on_quit();

        assert!(!super::process_group::process_is_alive(run.pid));
        run.handle.join().unwrap().expect("process should run");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_stop_ends_child_of_task_that_outlives_it() {
        let run = start_unix_run(
            "grandchild",
            "sh -c 'trap \"\" HUP TERM; echo $$ > \"$PID_FILE\"; exec sleep 30' & wait",
            &Default::default(),
        );

        run.tx_close.send(()).unwrap();

        wait_for_unix_process_end(run.pid);
        run.handle.join().unwrap().expect("process should run");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_stop_ends_foreground_job_in_its_own_process_group() {
        let run = start_unix_run(
            "foreground-job",
            "set -m; sh -c 'trap \"\" HUP TERM; echo $$ > \"$PID_FILE\"; exec sleep 30'; true",
            &Default::default(),
        );
        assert_eq!(unsafe { libc::getpgid(run.pid) }, run.pid);
        assert_ne!(unsafe { libc::getsid(run.pid) }, run.pid);

        run.tx_close.send(()).unwrap();

        wait_for_unix_process_end(run.pid);
        run.handle.join().unwrap().expect("process should run");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_natural_exit_keeps_background_process_running() {
        let run = start_unix_run(
            "background",
            "trap '' HUP; sleep 30 </dev/null >/dev/null 2>&1 & echo $! > \"$PID_FILE\"",
            &Default::default(),
        );

        run.handle.join().unwrap().expect("process should run");
        // A close that arrives after the exit must not reach it either.
        let _ = run.tx_close.send(());
        thread::sleep(std::time::Duration::from_millis(200));

        let alive = super::process_group::process_is_alive(run.pid);
        unsafe { libc::kill(run.pid, libc::SIGKILL) };
        assert!(alive);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_stop_leaves_process_restarted_in_same_session_alone() {
        let script = "trap '' HUP TERM; echo $$ > \"$PID_FILE\"; exec sleep 30";
        // A session shares its close flag between runs and clears it for each start.
        let close_requested = std::sync::Arc::new(AtomicBool::new(false));
        let first = start_unix_run("restart-first", script, &close_requested);
        close_requested.store(true, Ordering::SeqCst);
        first.tx_close.send(()).unwrap();
        close_requested.store(false, Ordering::SeqCst);
        let second = start_unix_run("restart-second", script, &close_requested);

        wait_for_unix_process_end(first.pid);
        first.handle.join().unwrap().expect("process should run");
        let second_alive = super::process_group::process_is_alive(second.pid);
        second.tx_close.send(()).unwrap();
        wait_for_unix_process_end(second.pid);
        second.handle.join().unwrap().expect("process should run");
        assert!(second_alive);
    }

    #[cfg(windows)]
    static WINDOWS_PROCESS_TREE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(windows)]
    fn windows_process_tree_test_lock() -> std::sync::MutexGuard<'static, ()> {
        WINDOWS_PROCESS_TREE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(windows)]
    fn poll_windows_process_until(
        timeout: std::time::Duration,
        mut probe: impl FnMut() -> bool,
    ) -> bool {
        let started = std::time::Instant::now();
        loop {
            if probe() {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[cfg(windows)]
    fn poll_for_waitfor_grandchild_pid(timeout: std::time::Duration) -> Option<u32> {
        let started = std::time::Instant::now();
        loop {
            if let Some(pid) = find_waitfor_grandchild_pid() {
                return Some(pid);
            }
            if started.elapsed() >= timeout {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[cfg(windows)]
    fn find_waitfor_grandchild_pid() -> Option<u32> {
        let output = std::process::Command::new("tasklist.exe")
            .args(["/FI", "IMAGENAME eq waitfor.exe", "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let mut fields = line.split("\",\"");
            let image = fields.next().unwrap_or_default().trim_start_matches('"');
            let pid = fields.next().and_then(|pid| pid.parse::<u32>().ok());
            if image.eq_ignore_ascii_case("waitfor.exe") {
                return pid;
            }
        }
        None
    }

    #[cfg(windows)]
    #[test]
    fn terminal_job_object_kills_pty_grandchild_when_session_is_killed() {
        use super::process_job::{TerminalProcessJob, process_is_alive};
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};

        let _test_lock = windows_process_tree_test_lock();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty should succeed");
        let mut command = CommandBuilder::new("cmd.exe");
        command.args(["/C", "start /b waitfor kuroyaterminaljob /t 30"]);
        command.cwd(std::env::temp_dir());
        let mut child = pair
            .slave
            .spawn_command(command)
            .expect("cmd should spawn in the pty");
        let shell_pid = child.process_id().expect("spawned cmd should expose a pid");
        drop(pair.slave);

        let job = TerminalProcessJob::attach(child.process_id())
            .expect("job object should attach to the spawned shell");

        let Some(grandchild_pid) =
            poll_for_waitfor_grandchild_pid(std::time::Duration::from_secs(15))
        else {
            let _ = child.clone_killer().kill();
            let _ = child.wait();
            eprintln!("skipping: pty shell did not spawn a waitfor grandchild in this environment");
            return;
        };
        assert_ne!(grandchild_pid, shell_pid);

        let mut killer = child.clone_killer();
        let _ = killer.kill();
        let _ = child.wait();

        job.terminate();

        assert!(
            poll_windows_process_until(std::time::Duration::from_secs(10), || {
                !process_is_alive(grandchild_pid)
            }),
            "waitfor grandchild should be killed with the session"
        );
        assert!(
            poll_windows_process_until(std::time::Duration::from_secs(10), || {
                !process_is_alive(shell_pid)
            }),
            "shell pid should be gone after the session is killed"
        );
    }

    #[cfg(windows)]
    #[test]
    fn terminal_job_object_kills_assigned_sleeper_when_job_handle_closes() {
        use super::process_job::{TerminalProcessJob, process_is_alive};
        use std::os::windows::process::CommandExt;

        let _test_lock = windows_process_tree_test_lock();

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("cmd.exe");
        command.args(["/C", "waitfor kuroyaterminaljob2 /t 30"]);
        command.creation_flags(CREATE_NO_WINDOW);
        let mut sleeper = command.spawn().expect("cmd sleeper should spawn");
        let sleeper_pid = sleeper.id();

        let job = TerminalProcessJob::attach(Some(sleeper_pid))
            .expect("job object should attach to the sleeper");
        assert!(
            process_is_alive(sleeper_pid),
            "sleeper should be alive while the job handle is open"
        );

        drop(job);

        assert!(
            poll_windows_process_until(std::time::Duration::from_secs(10), || {
                !process_is_alive(sleeper_pid)
            }),
            "sleeper should die when the job handle closes"
        );
        let _ = sleeper.wait();
    }

    #[cfg(windows)]
    #[test]
    fn terminal_job_object_terminates_grandchild_tree_on_job_terminate() {
        use super::process_job::{TerminalProcessJob, process_is_alive};
        use std::os::windows::process::CommandExt;

        let _test_lock = windows_process_tree_test_lock();

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("cmd.exe");
        command.args(["/C", "start /b waitfor kuroyaterminaljob3 /t 30"]);
        command.creation_flags(CREATE_NO_WINDOW);
        let mut shell = command.spawn().expect("cmd shell should spawn");
        let shell_pid = shell.id();

        let job = TerminalProcessJob::attach(Some(shell_pid))
            .expect("job object should attach to the shell");
        assert!(
            process_is_alive(shell_pid),
            "shell should be alive while the job handle is open"
        );

        let grandchild_pid = poll_for_waitfor_grandchild_pid(std::time::Duration::from_secs(15))
            .expect("waitfor grandchild should appear");
        assert_ne!(grandchild_pid, shell_pid);

        job.terminate();

        assert!(
            poll_windows_process_until(std::time::Duration::from_secs(10), || {
                !process_is_alive(grandchild_pid)
            }),
            "waitfor grandchild should be killed by the job terminate"
        );
        assert!(
            poll_windows_process_until(std::time::Duration::from_secs(10), || {
                !process_is_alive(shell_pid)
            }),
            "shell should be killed by the job terminate"
        );
        let _ = shell.wait();
    }
}
