//! Signals wt receives while its foreground children run, and the cancellation
//! they cause.
//!
//! Foreground commands share the caller's Unix job group, independently of
//! stdin. The terminal delivers Ctrl-C and Ctrl-Z to the whole job, so wt and
//! its child both receive the key. Like make or cargo, and unlike a shell's
//! wait-and-cooperative-exit, wt treats its own receipt of SIGINT while a
//! child runs as cancellation: the child handles the key its own way and is
//! never signalled for it, but once it exits the command starts nothing more
//! and exits interrupted, whatever status the child chose. SIGTERM addressed
//! to wt cancels its command and is forwarded to live direct children by PID;
//! SharedChild serializes those deliveries with reaping. No caller group is
//! killed. A group-wide TERM may also reach a child through this PID
//! forwarding; repeated TERM deliveries never trigger escalation here.
//!
//! Only a signal wt receives cancels. A child that a signal ended while wt
//! received none has failed, like a child that exited nonzero, because that
//! signal was addressed to the child.
//!
//! While no foreground child runs anywhere in wt, both signals keep their
//! native default and end wt at once, except inside [`DeferredSignals`]. In a command that runs one step at a
//! time, that covers captured children, such as the Git commands whose output
//! wt reads, and the gaps between pipeline steps. A command that runs steps in
//! parallel, as `wt step prune` does, can have a foreground hook on one thread
//! while another thread captures Git output. A Ctrl-C then reaches the
//! captured Git, which dies of it, while wt records the key and keeps running.
//! So code that falls back on a captured child's failure, rather than
//! propagating it, calls [`check_cancelled`] first.
//! The error of a foreground child carries the signal wt received while it ran
//! ([`interrupt_signal`](crate::git::ErrorExt::interrupt_signal)), and a loop
//! that continues past failures checks it before its next step.
//!
//! A child the command hands the terminal to
//! ([`TerminalInterrupt::ChildInput`]: a pager, an `--execute` program, a
//! custom subcommand, an alias's last serial step) owns the key as input, and
//! its exit status stands.
//!
//! A few steps leave the repository contradicting itself until the next one
//! finishes, as when a target branch has moved and its worktree still holds the
//! old files. [`DeferredSignals`] covers such a stretch: a signal wt receives
//! there cancels the command once the stretch ends, instead of ending wt inside
//! it. Its captured children run outside the terminal's session
//! ([`Cmd::outside_job_group`](crate::shell_exec::Cmd::outside_job_group)), so
//! the key doesn't reach them either. Keep such a stretch short, and run no
//! hook, model call or other program that can hang in it unless Ctrl-C reaches
//! that child. A second signal still ends wt at once.
//!
//! The process owner receives signals and performs foreground admission and
//! retirement on the same thread, so a handler cannot lag behind a spawn on a
//! different thread.
//! Retirement restores idle defaults only after pending receipt completes;
//! a child that already handled the key cannot turn that key into an idle signal.
//! Spawn return commits admission. Startup cancellation retires an uncommitted
//! child with TERM; its cleanup is best effort, while admitted children finish
//! native-key cleanup. TERM is cooperative, with no escalation.
//! Ignored inherited dispositions stay ignored.
//!
//! Execution leases end with direct waits; output observers remain through EOF
//! and keep reading the command's flags, so a key received at any point stops
//! the remaining drain. [`CommandOperation`] owns those flags, so cancellation
//! outlives the scope that received the signal and every later or parallel
//! scope of the command sees it. Dropping the guard makes the next operation
//! independent.

use crate::shell_exec::TerminalInterrupt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;

use shared_child::{SharedChild, unix::SharedChildExt};
use signal_hook::iterator::{Handle, Signals};
use signal_hook::{
    SigId,
    consts::{SIGCONT, SIGINT, SIGTERM},
};

struct Activity {
    count: usize,
    idle: Arc<AtomicBool>,
    watched: Vec<i32>,
    operation: Weak<Cancellation>,
}

static ACTIVITY: OnceLock<Result<Mutex<Activity>, String>> = OnceLock::new();

/// The signals wt received that cancel a command. Signal handlers set the
/// flags, so they hold whatever the children did with the same signals.
#[derive(Default)]
struct Cancellation {
    terminated: Arc<AtomicBool>,
    /// SIGINT received while a [`TerminalInterrupt::Cancels`] scope ran, or
    /// before a [`TerminalInterrupt::ChildInput`] scope started its child.
    interrupted: Arc<AtomicBool>,
}

impl Cancellation {
    fn signal(&self) -> Option<i32> {
        if self.terminated.load(Ordering::SeqCst) {
            Some(SIGTERM)
        } else {
            self.interrupted.load(Ordering::SeqCst).then_some(SIGINT)
        }
    }
}

/// Own cancellation for one CLI command, including later parallel admissions.
/// This guard holds no execution lease: idle terminal signals keep native defaults.
pub struct CommandOperation {
    state: &'static Mutex<Activity>,
    cancellation: Arc<Cancellation>,
    _registration: Registration,
}

impl CommandOperation {
    pub fn start() -> std::io::Result<Self> {
        let state = Lease::state()?;
        let mut activity = state.lock().unwrap_or_else(|error| error.into_inner());
        if activity.operation.upgrade().is_some() {
            return Err(std::io::Error::other(
                "a command operation is already active",
            ));
        }
        let cancellation = Arc::new(Cancellation::default());
        let mut registration = Registration(Vec::new());
        if activity.watched.contains(&SIGTERM) {
            registration.0.push(signal_hook::flag::register(
                SIGTERM,
                cancellation.terminated.clone(),
            )?);
        }
        activity.operation = Arc::downgrade(&cancellation);
        Ok(Self {
            state,
            cancellation,
            _registration: registration,
        })
    }

    pub fn interrupt_signal(&self) -> Option<i32> {
        self.cancellation.signal()
    }
}

impl Drop for CommandOperation {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .operation = Weak::new();
    }
}

/// Refuses the current command's next step once wt has received a signal.
pub fn check_cancelled() -> Result<(), crate::git::WorktrunkError> {
    match operation_interrupt_signal() {
        Some(signal) => Err(crate::git::WorktrunkError::Interrupted { signal }),
        None => Ok(()),
    }
}

/// Cancellation of the command whose work is currently being admitted.
pub fn operation_interrupt_signal() -> Option<i32> {
    let state = ACTIVITY.get()?.as_ref().ok()?;
    let operation = state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .operation
        .upgrade()?;
    operation.signal()
}

struct Lease(&'static Mutex<Activity>);

impl Lease {
    fn state() -> std::io::Result<&'static Mutex<Activity>> {
        ACTIVITY
            .get_or_init(|| {
                let idle = Arc::new(AtomicBool::new(true));
                let watched = [SIGINT, SIGTERM]
                    .into_iter()
                    .filter_map(|signal| match ignored(signal) {
                        Ok(false) => Some(Ok(signal)),
                        Ok(true) => None,
                        Err(error) => Some(Err(error)),
                    })
                    .collect::<std::io::Result<Vec<_>>>()
                    .map_err(|error| error.to_string())?;
                for &signal in &watched {
                    signal_hook::flag::register_conditional_default(signal, idle.clone())
                        .map_err(|error| error.to_string())?;
                }
                Ok(Mutex::new(Activity {
                    count: 0,
                    idle,
                    watched,
                    operation: Weak::new(),
                }))
            })
            .as_ref()
            .map_err(|error| std::io::Error::other(error.clone()))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let state = self.0;
        let _ = crate::shell_exec::on_process_owner(move || {
            // Receipt must finish before restoring idle defaults, even when
            // the direct child handled the key and has already exited.
            let mut activity = state.lock().unwrap_or_else(|error| error.into_inner());
            activity.count -= 1;
            if activity.count == 0 {
                activity.idle.store(true, Ordering::SeqCst);
            }
        });
    }
}

/// Query an inherited disposition without replacing its handler.
#[allow(unsafe_code)]
fn ignored(signal: i32) -> std::io::Result<bool> {
    let mut action = std::mem::MaybeUninit::<nix::libc::sigaction>::uninit();
    // SAFETY: null new-action is a read-only query; action is valid output storage.
    if unsafe { nix::libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful sigaction initialized the returned disposition.
    Ok(unsafe { action.assume_init() }.sa_sigaction == nix::libc::SIG_IGN)
}

/// Holds back SIGINT and SIGTERM over a stretch that must not stop partway; see
/// the module docs for what may run in one.
///
/// The first signal is recorded, and [`check_cancelled`] reports it after the
/// guard drops. A second one ends wt at once, so a stretch that hangs can still
/// be stopped.
pub struct DeferredSignals {
    _lease: Lease,
    _registration: Registration,
}

impl DeferredSignals {
    pub fn start() -> std::io::Result<Self> {
        let state = Lease::state()?;
        let mut activity = state.lock().unwrap_or_else(|error| error.into_inner());
        let cancellation = activity.operation.upgrade().unwrap_or_default();
        let mut registration = Registration(Vec::new());
        let received = Arc::new(AtomicBool::new(false));
        for &signal in &activity.watched {
            let cancelled = match signal {
                SIGTERM => &cancellation.terminated,
                _ => &cancellation.interrupted,
            };
            // Handlers run in registration order, so the first signal finds
            // `received` unset here and sets it below.
            registration
                .0
                .push(signal_hook::flag::register_conditional_default(
                    signal,
                    received.clone(),
                )?);
            registration
                .0
                .push(signal_hook::flag::register(signal, received.clone())?);
            registration
                .0
                .push(signal_hook::flag::register(signal, cancelled.clone())?);
        }
        activity.count += 1;
        activity.idle.store(false, Ordering::SeqCst);
        drop(activity);
        Ok(Self {
            _lease: Lease(state),
            _registration: registration,
        })
    }
}

struct Registration(Vec<SigId>);

impl Drop for Registration {
    fn drop(&mut self) {
        for id in self.0.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

pub struct ForegroundSignals {
    signals: Signals,
    admission: Admission,
    lease: Lease,
    registration: Registration,
}

#[derive(Clone)]
struct Admission {
    /// The command's flags, or this scope's own outside a [`CommandOperation`].
    cancellation: Arc<Cancellation>,
    /// SIGINT received since install. A `Cancels` scope registers the
    /// cancellation's own flag; a `ChildInput` scope registers a separate one,
    /// which cancels the command only until its child has started.
    interrupted: Arc<AtomicBool>,
}

/// Physical child status and independent foreground cancellation.
pub struct ForegroundOutcome {
    pub status: std::process::ExitStatus,
    pub cancellation: Option<i32>,
}

impl ForegroundSignals {
    /// Install before spawning so startup signals remain queued.
    pub fn install(terminal_interrupt: TerminalInterrupt) -> std::io::Result<Self> {
        let state = Lease::state()?;
        // Fallible setup precedes admission, so an unwinding setup leaves
        // existing leases intact. Recover as the other Activity owners do.
        let mut activity = state.lock().unwrap_or_else(|error| error.into_inner());
        let operation = activity.operation.upgrade();
        // CommandOperation already registered its TERM flag.
        let term_registered = operation.is_some();
        let cancellation = operation.unwrap_or_default();
        let interrupted = match terminal_interrupt {
            TerminalInterrupt::Cancels => cancellation.interrupted.clone(),
            TerminalInterrupt::ChildInput => Arc::default(),
        };
        let mut registration = Registration(Vec::new());
        for &signal in &activity.watched {
            let flag = match signal {
                SIGTERM if term_registered => continue,
                SIGTERM => cancellation.terminated.clone(),
                _ => interrupted.clone(),
            };
            registration
                .0
                .push(signal_hook::flag::register(signal, flag)?);
        }
        // signal-hook creates its wake socket pair internally, with the same
        // macOS close-on-exec window as our own output sockets.
        let signals = crate::shell_exec::with_process_creation_guard(|| {
            Signals::new(activity.watched.iter().copied())
        })?;
        // Admit only after handlers are ready. Before this point an idle job
        // keeps its native default, and an overlapping job latches startup keys.
        activity.count += 1;
        activity.idle.store(false, Ordering::SeqCst);
        drop(activity);
        Ok(Self {
            signals,
            admission: Admission {
                cancellation,
                interrupted,
            },
            registration,
            lease: Lease(state),
        })
    }

    /// Admission commits when spawn returns. A cancelled in-flight child may
    /// have missed the native key; retire only that uncommitted child with TERM.
    /// Earlier admitted children finish native-key cleanup.
    pub fn spawn(&self, command: &mut std::process::Command) -> anyhow::Result<SharedChild> {
        let admission = self.admission.clone();
        crate::shell_exec::with_process_owner(command, move |command| admission.spawn(command))?
    }

    /// Wait for the owned direct child and stop its signal listener on every path.
    pub fn wait(self, child: &Arc<SharedChild>) -> std::io::Result<ForegroundOutcome> {
        let forwarder = self.forward_to_children(vec![child.clone()], || {});
        let waited = crate::shell_exec::wait_shared_child(child, None);
        if waited.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let stopped = forwarder.stop();
        Ok(ForegroundOutcome {
            status: waited?,
            cancellation: stopped?,
        })
    }

    /// Forward TERM to `children`, and call `wake` for each signal received.
    pub fn forward_to_children(
        self,
        children: Vec<Arc<SharedChild>>,
        wake: impl Fn() + Send + 'static,
    ) -> ActiveForwarder {
        let handle = self.signals.handle();
        let Self {
            mut signals,
            admission,
            registration,
            lease,
        } = self;
        let listener = thread::spawn(move || {
            for signal in signals.forever() {
                if tracing::enabled!(target: crate::trace::WT_TRACE_TARGET, tracing::Level::DEBUG) {
                    crate::trace::instant(&format!("Foreground signal received:{signal}"));
                }
                if signal == SIGTERM {
                    for child in &children {
                        let _ = child.send_signal(signal);
                        let _ = child.send_signal(SIGCONT);
                    }
                }
                // Wake output drains. Terminal INT stays with the children:
                // the drain observes the latched flag once they have exited.
                wake();
            }
        });
        ActiveForwarder {
            handle,
            listener: Some(listener),
            cancellation: admission.cancellation,
            _registration: registration,
            _lease: Some(lease),
        }
    }
}

impl Admission {
    /// The signal that stops this scope's child from starting. A SIGINT that
    /// arrives before the child does was not input for it, so it cancels the
    /// command in either kind of scope.
    fn interrupt_signal(&self) -> Option<i32> {
        if self.interrupted.load(Ordering::SeqCst) {
            self.cancellation.interrupted.store(true, Ordering::SeqCst);
        }
        self.cancellation.signal()
    }

    fn spawn(&self, command: &mut std::process::Command) -> anyhow::Result<SharedChild> {
        if let Some(signal) = self.interrupt_signal() {
            return Err(crate::git::WorktrunkError::Interrupted { signal }.into());
        }
        let spawned = crate::shell_exec::spawn_shared_child_here(command);
        match (spawned, self.interrupt_signal()) {
            (Ok(child), cancelled) => {
                if cancelled.is_some() {
                    let _ = child.send_signal(SIGTERM);
                    let _ = child.send_signal(SIGCONT);
                } else if tracing::enabled!(target: crate::trace::WT_TRACE_TARGET, tracing::Level::DEBUG)
                {
                    crate::trace::instant(&format!("Foreground admitted:{}", child.id()));
                }
                Ok(child)
            }
            (Err(_), Some(signal)) => {
                Err(crate::git::WorktrunkError::Interrupted { signal }.into())
            }
            (Err(error), None) => Err(error.into()),
        }
    }
}

pub struct ActiveForwarder {
    handle: Handle,
    listener: Option<thread::JoinHandle<()>>,
    cancellation: Arc<Cancellation>,
    _lease: Option<Lease>,
    _registration: Registration,
}

impl ActiveForwarder {
    /// Release direct execution while continuing to observe output cancellation.
    pub fn finish_children(&mut self) {
        self._lease.take();
    }

    pub fn interrupt_signal(&self) -> Option<i32> {
        self.cancellation.signal()
    }

    pub fn stop(mut self) -> std::io::Result<Option<i32>> {
        self.handle.close();
        if let Some(listener) = self.listener.take() {
            listener
                .join()
                .map_err(|_| std::io::Error::other("foreground signal listener panicked"))?;
        }
        self._lease.take();
        Ok(self.interrupt_signal())
    }
}

impl Drop for ActiveForwarder {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

/// Whether native re-raising is compatible with the inherited disposition.
pub fn should_reraise(signal: i32) -> std::io::Result<bool> {
    let activity = Lease::state()?
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    Ok(activity.watched.contains(&signal))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::ErrorExt;
    use crate::shell_exec::Cmd;

    #[test]
    #[allow(unsafe_code)]
    fn terminal_handoff_keeps_status_after_delayed_signal_receipt() {
        use nix::sys::signal::{SigSet, Signal, killpg};
        use nix::unistd::Pid;
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};

        const CHILD_ENV: &str = "WORKTRUNK_TEST_DELAYED_HANDOFF_CHILD";
        let mut signals = SigSet::empty();
        signals.add(Signal::SIGINT);
        signals.add(Signal::SIGTERM);
        if std::env::var_os(CHILD_ENV).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "signal_forwarder::tests::terminal_handoff_keeps_status_after_delayed_signal_receipt",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .process_group(0)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // SAFETY: pthread_sigmask is async-signal-safe and accesses a set
            // constructed before fork. The libtest harness stays blocked.
            unsafe {
                command.pre_exec(move || signals.thread_block().map_err(Into::into));
            }
            let output = crate::shell_exec::spawn(&mut command)
                .unwrap()
                .wait_with_output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "{:?}\n{stdout}\n{stderr}",
                output.status
            );
            assert!(stdout.contains(" 1 passed;"));
            return;
        }

        signals.thread_unblock().unwrap();
        crate::shell_exec::init_startup().unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        struct Release(Arc<AtomicBool>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let release_on_panic = Release(release.clone());
        let received = entered.clone();
        let released = release.clone();
        // Register before the idle default action so receipt can pause before
        // its decision, as when the signal-owning thread is descheduled.
        // SAFETY: the callback performs only lock-free atomic operations.
        let delayed = unsafe {
            signal_hook::low_level::register(SIGINT, move || {
                received.store(true, Ordering::SeqCst);
                while !released.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
            })
        }
        .unwrap();
        let operation = CommandOperation::start().unwrap();
        let foreground = ForegroundSignals::install(TerminalInterrupt::ChildInput).unwrap();
        let temp = crate::testing::tempdir().unwrap();
        let marker = temp.path().join("ready");
        let mut command = std::process::Command::new("sh");
        command
            .args([
                "-c",
                // Background sleep: macOS bash 3.2 can drop one SIGINT across the
                // fork of a foreground `sleep` (#4748). `wait` runs the trap.
                "trap 'echo child-handled >&2; exit 0' INT; echo ready > \"$1\"; while :; do sleep 0.01 & wait $!; done",
                "sh",
            ])
            .arg(&marker);
        let child = Arc::new(foreground.spawn(&mut command).unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "child did not become ready");
            thread::sleep(Duration::from_millis(1));
        }
        let idle = Lease::state().unwrap().lock().unwrap().idle.clone();
        let waiting_child = child.clone();
        let (waiting, started) = std::sync::mpsc::channel();
        let waiter = thread::spawn(move || {
            waiting.send(()).unwrap();
            foreground.wait(&waiting_child).unwrap()
        });
        started.recv_timeout(Duration::from_secs(20)).unwrap();
        killpg(Pid::this(), Signal::SIGINT).unwrap();
        while !entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "signal handler did not run");
            thread::yield_now();
        }
        // The child has finished successfully while wt's own receipt is still
        // paused. Retirement must not restore idle defaults during that receipt.
        assert!(child.wait().unwrap().success());
        thread::sleep(crate::testing::SLEEP_FOR_ABSENCE_CHECK);
        let retired_during_receipt = idle.load(Ordering::SeqCst);
        drop(release_on_panic);
        let outcome = waiter.join().unwrap();
        signal_hook::low_level::unregister(delayed);
        assert!(
            !retired_during_receipt,
            "idle defaults restored during receipt"
        );
        assert!(outcome.status.success());
        assert_eq!(outcome.cancellation, None);
        assert_eq!(operation.interrupt_signal(), None);
    }

    /// Delay receipt before the flag callbacks, as when the kernel dequeues
    /// SIGINT onto a thread that is then descheduled. Admission must wait for
    /// that receipt instead of starting a child that missed the terminal key.
    #[test]
    #[allow(unsafe_code)]
    fn signal_receipt_and_child_admission_have_one_owner() {
        use nix::sys::signal::{SigSet, Signal, kill};
        use nix::unistd::Pid;
        use std::os::unix::process::CommandExt;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        const CHILD_ENV: &str = "WORKTRUNK_TEST_SIGNAL_OWNER_CHILD";
        let mut signals = SigSet::empty();
        signals.add(Signal::SIGINT);
        signals.add(Signal::SIGTERM);
        if std::env::var_os(CHILD_ENV).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "signal_forwarder::tests::signal_receipt_and_child_admission_have_one_owner",
                ])
                .env(CHILD_ENV, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // The child libtest harness also creates a thread before entering
            // this test. Keep that harness thread out of signal delivery.
            // SAFETY: pthread_sigmask is async-signal-safe and uses only the
            // already-built signal set after fork.
            unsafe {
                command.pre_exec(move || signals.thread_block().map_err(Into::into));
            }
            let output = crate::shell_exec::spawn(&mut command)
                .unwrap()
                .wait_with_output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(stdout.contains(" 1 passed;"), "{stdout}");
            return;
        }

        // This test thread stands in for main before it starts any workers.
        signals.thread_unblock().unwrap();
        crate::shell_exec::init_startup().unwrap();
        let operation = CommandOperation::start().unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        struct Release(Arc<AtomicBool>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let release_on_panic = Release(release.clone());
        let received = entered.clone();
        let released = release.clone();
        // SAFETY: the callback performs only lock-free atomic operations.
        let delayed = unsafe {
            signal_hook::low_level::register(SIGINT, move || {
                received.store(true, Ordering::SeqCst);
                while !released.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
            })
        }
        .unwrap();
        let foreground = ForegroundSignals::install(TerminalInterrupt::Cancels).unwrap();
        // Only the process owner receives SIGINT, and the handler above spins
        // wherever it interrupts the owner. Park the owner in a lock-free loop
        // first: interrupted during its own thread startup or inside the
        // allocator, it would hold a lock the admission thread needs in order
        // to start, and admission would stall behind the release it gates.
        let parked = Arc::new(AtomicBool::new(false));
        let resume = Arc::new(AtomicBool::new(false));
        let resume_on_panic = Release(resume.clone());
        let owner_parked = {
            let parked = parked.clone();
            let resume = resume.clone();
            thread::spawn(move || {
                crate::shell_exec::on_process_owner(move || {
                    parked.store(true, Ordering::SeqCst);
                    while !resume.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                })
                .unwrap()
            })
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !parked.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "process owner did not park");
            thread::yield_now();
        }
        kill(Pid::this(), Signal::SIGINT).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "signal receiver did not run");
            thread::yield_now();
        }
        // The handler now holds the owner; the parked request ends after it.
        drop(resume_on_panic);

        let temp = crate::testing::tempdir().unwrap();
        let marker = temp.path().join("late-child");
        let child_marker = marker.clone();
        let (starting, started) = mpsc::channel();
        let admission = thread::spawn(move || {
            starting.send(()).unwrap();
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "touch \"$1\"", "sh"]).arg(child_marker);
            let result = foreground.spawn(&mut command);
            // Always reap a child if the admission regression returns one.
            match result {
                Ok(child) => {
                    child.wait().unwrap();
                    None
                }
                Err(error) => error.interrupt_signal(),
            }
        });
        started.recv_timeout(Duration::from_secs(20)).unwrap();
        // Keep receipt delayed while the other thread attempts admission.
        thread::sleep(crate::testing::SLEEP_FOR_ABSENCE_CHECK);
        assert!(
            !marker.exists(),
            "child started before signal receipt finished"
        );
        drop(release_on_panic);
        assert_eq!(admission.join().unwrap(), Some(SIGINT));
        owner_parked.join().unwrap();
        assert_eq!(operation.interrupt_signal(), Some(SIGINT));
        assert!(!marker.exists());
        signal_hook::low_level::unregister(delayed);

        // Plain captures share the owner too: their children must inherit the
        // original mask, and a reusable Command keeps its builder state.
        let mut command = std::process::Command::new("python3");
        command.args(["-c", "import signal; mask = signal.pthread_sigmask(signal.SIG_BLOCK, []); assert signal.SIGINT not in mask and signal.SIGTERM not in mask"]);
        for _ in 0..2 {
            assert!(
                crate::shell_exec::spawn(&mut command)
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success()
            );
        }

        drop(operation);
        // A signal during spawn must retire an uncommitted child, or take
        // precedence over its exec error. Send TERM from pre_exec so receipt
        // falls between the owner's two admission checks in both cases.
        use std::os::unix::process::ExitStatusExt;
        let parent = Pid::this();
        for executable in [std::path::Path::new("sleep"), &temp.path().join("missing")] {
            let operation = CommandOperation::start().unwrap();
            let foreground = ForegroundSignals::install(TerminalInterrupt::Cancels).unwrap();
            assert_eq!(foreground.admission.interrupt_signal(), None);
            let mut command = std::process::Command::new(executable);
            command.arg("30");
            // SAFETY: kill is async-signal-safe; parent was captured before fork.
            unsafe {
                command.pre_exec(move || kill(parent, Signal::SIGTERM).map_err(Into::into));
            }
            match foreground.spawn(&mut command) {
                Ok(child) => {
                    assert_eq!(executable, std::path::Path::new("sleep"));
                    // No listener forwards TERM here: admission itself must
                    // retire this child, which missed the signal sent to wt.
                    assert_eq!(child.wait().unwrap().signal(), Some(SIGTERM));
                }
                Err(error) => {
                    assert_eq!(executable, temp.path().join("missing"));
                    assert_eq!(error.interrupt_signal(), Some(SIGTERM));
                }
            }
            assert_eq!(operation.interrupt_signal(), Some(SIGTERM));
            assert_eq!(
                foreground
                    .spawn(&mut command)
                    .unwrap_err()
                    .interrupt_signal(),
                Some(SIGTERM)
            );
        }
    }

    #[test]
    fn operation_cancellation_survives_scope_retirement_and_resets() {
        const CHILD_ENV: &str = "WORKTRUNK_OPERATION_LIFETIME_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Operation ownership is process-wide. Keep this real lifecycle
            // isolated even when cargo test runs other library tests in parallel.
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact",
                "signal_forwarder::tests::operation_cancellation_survives_scope_retirement_and_resets",
            ]).env(CHILD_ENV, "1").stdout(std::process::Stdio::piped());
            let output = crate::shell_exec::spawn(&mut command)
                .unwrap()
                .wait_with_output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{stdout}");
            // `--exact` matching nothing also exits 0; require that the child
            // actually ran this test.
            assert!(stdout.contains(" 1 passed;"), "{stdout}");
            return;
        }

        let temp = crate::testing::tempdir().unwrap();
        let marker = temp.path().join("late-command-ran");
        let operation = CommandOperation::start().unwrap();
        // A child that a signal ended has failed; wt received nothing.
        let error = Cmd::new("sh")
            .args(["-c", "kill -TERM $$"])
            .forward_signals()
            .stream()
            .unwrap_err();
        assert_eq!(error.interrupt_signal(), None);
        assert_eq!(operation.interrupt_signal(), None);

        let foreground = ForegroundSignals::install(TerminalInterrupt::Cancels).unwrap();
        signal_hook::low_level::raise(SIGINT).unwrap();
        drop(foreground);
        assert_eq!(operation.interrupt_signal(), Some(SIGINT));

        // A copy stops retrying an interrupted directory read.
        let mut reads = 0;
        let error = crate::copy::retry_interrupted(|| -> std::io::Result<()> {
            reads += 1;
            Err(std::io::ErrorKind::Interrupted.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(reads, 1);

        // The scope that received the signal has retired. A new scope must
        // still refuse work from the same cancelled operation.
        let error = Cmd::new("sh")
            .args(["-c", "touch \"$1\"", "sh", marker.to_str().unwrap()])
            .forward_signals()
            .stream()
            .unwrap_err();
        assert_eq!(error.interrupt_signal(), Some(SIGINT));
        assert!(!marker.exists());
        // Nor does a removal that was waiting its turn delete its branch.
        let test = crate::testing::TestRepo::with_initial_commit();
        test.run_git(&["branch", "candidate"]);
        let repo = crate::git::Repository::at(test.root_path()).unwrap();
        let refs = repo.capture_refs().unwrap();
        let error = crate::git::delete_branch_if_safe(&repo, &refs, "candidate", "main", false)
            .err()
            .unwrap();
        assert_eq!(error.interrupt_signal(), Some(SIGINT));
        test.run_git(&["rev-parse", "--verify", "refs/heads/candidate"]);
        drop(operation);

        let next = CommandOperation::start().unwrap();
        Cmd::new("sh")
            .args(["-c", "touch \"$1\"", "sh", marker.to_str().unwrap()])
            .forward_signals()
            .stream()
            .unwrap();
        assert!(marker.exists());
        assert_eq!(next.interrupt_signal(), None);
    }
}
