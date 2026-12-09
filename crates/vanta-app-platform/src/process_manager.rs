use std::{
    collections::HashMap,
    ffi::OsString,
    io,
    path::PathBuf,
    process::Child,
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    launch::LaunchPlan,
    process::{spawn_process_with_environment, ProcessLaunchError},
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningProcess {
    pub launch_id: u64,
    pub pid: u32,
    pub executable: PathBuf,
    pub startup_wm_class: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessEvent {
    Started(RunningProcess),
    Exited {
        process: RunningProcess,
        success: bool,
        exit_code: Option<i32>,
    },
}

#[derive(Debug)]
pub enum ProcessManagerError {
    Launch(ProcessLaunchError),
    WorkerUnavailable,
    WorkerStart(io::Error),
    Stop(io::Error),
    UnknownProcess(u64),
}

impl std::fmt::Display for ProcessManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Launch(error) => write!(f, "{error}"),
            Self::WorkerUnavailable => write!(f, "Process manager worker is unavailable"),
            Self::WorkerStart(error) => write!(f, "Could not start process manager: {error}"),
            Self::Stop(error) => write!(f, "Could not stop managed process: {error}"),
            Self::UnknownProcess(id) => write!(f, "No managed process with launch ID {id}"),
        }
    }
}

impl std::error::Error for ProcessManagerError {}

impl From<ProcessLaunchError> for ProcessManagerError {
    fn from(error: ProcessLaunchError) -> Self {
        Self::Launch(error)
    }
}

struct SharedState {
    running: Mutex<Vec<RunningProcess>>,
    subscribers: Mutex<Vec<Sender<ProcessEvent>>>,
    child_environment: Mutex<Vec<(OsString, OsString)>>,
}

enum WorkerCommand {
    LaunchDeferred {
        plan: LaunchPlan,
        reply: Sender<Result<RunningProcess, ProcessManagerError>>,
    },
    Activate {
        launch_id: u64,
        reply: Sender<Result<(), ProcessManagerError>>,
    },
    Stop {
        launch_id: u64,
        reply: Sender<Result<(), ProcessManagerError>>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    commands: Sender<WorkerCommand>,
    shared: Arc<SharedState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        let _ = self.commands.send(WorkerCommand::Shutdown);

        if let Some(worker) = self
            .worker
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = worker.join();
        }
    }
}

impl ProcessManager {
    pub fn new() -> Result<Self, ProcessManagerError> {
        let (commands, receiver) = mpsc::channel();

        let shared = Arc::new(SharedState {
            running: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            child_environment: Mutex::new(Vec::new()),
        });

        let worker_state = Arc::clone(&shared);

        let worker = thread::Builder::new()
            .name("vanta-process-manager".into())
            .spawn(move || worker_loop(receiver, worker_state))
            .map_err(ProcessManagerError::WorkerStart)?;

        Ok(Self {
            inner: Arc::new(ManagerInner {
                commands,
                shared,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    /// Set additional environment variables inherited by subsequently spawned
    /// child processes. This does not modify the manager or parent environment.
    pub fn set_child_environment(&self, environment: Vec<(OsString, OsString)>) {
        *self
            .inner
            .shared
            .child_environment
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = environment;
    }

    /// Request an application launch and receive its active process identity.
    ///
    /// The process is registered with the worker before this method returns.
    pub fn launch(&self, plan: LaunchPlan) -> Result<RunningProcess, ProcessManagerError> {
        let process = self.launch_deferred(plan)?;
        self.activate(process.launch_id)?;
        Ok(process)
    }

    /// Spawn a process without publishing it to snapshots or lifecycle subscribers.
    ///
    /// The caller must register the returned identity before calling `activate`.
    pub(crate) fn launch_deferred(
        &self,
        plan: LaunchPlan,
    ) -> Result<RunningProcess, ProcessManagerError> {
        let (reply, response) = mpsc::channel();

        self.inner
            .commands
            .send(WorkerCommand::LaunchDeferred { plan, reply })
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?;

        response
            .recv()
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?
    }

    /// Publish a deferred process and begin normal lifecycle monitoring.
    pub(crate) fn activate(&self, launch_id: u64) -> Result<(), ProcessManagerError> {
        let (reply, response) = mpsc::channel();

        self.inner
            .commands
            .send(WorkerCommand::Activate { launch_id, reply })
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?;

        response
            .recv()
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?
    }

    /// Stop a process managed by this manager, identified by its launch ID.
    pub fn stop(&self, launch_id: u64) -> Result<(), ProcessManagerError> {
        let (reply, response) = mpsc::channel();

        self.inner
            .commands
            .send(WorkerCommand::Stop { launch_id, reply })
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?;

        response
            .recv()
            .map_err(|_| ProcessManagerError::WorkerUnavailable)?
    }

    /// Return a consistent snapshot of currently tracked processes.
    pub fn snapshot(&self) -> Vec<RunningProcess> {
        let running = self
            .inner
            .shared
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        running.clone()
    }

    /// Subscribe to process lifecycle events.
    pub fn subscribe(&self) -> Receiver<ProcessEvent> {
        let (sender, receiver) = mpsc::channel();

        self.inner
            .shared
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sender);

        receiver
    }
}

fn worker_loop(receiver: Receiver<WorkerCommand>, shared: Arc<SharedState>) {
    let mut pending_children: HashMap<u64, (RunningProcess, Child)> = HashMap::new();
    let mut children: HashMap<u64, (RunningProcess, Child)> = HashMap::new();
    let mut next_id = 1u64;

    loop {
        match receiver.recv_timeout(POLL_INTERVAL) {
            Ok(WorkerCommand::LaunchDeferred { plan, reply }) => {
                let metadata = match &plan {
                    LaunchPlan::Process {
                        executable,
                        startup_wm_class,
                        ..
                    } => Some((executable.clone(), startup_wm_class.clone())),
                    _ => None,
                };

                let environment = shared
                    .child_environment
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();

                let result = match (
                    metadata,
                    spawn_process_with_environment(&plan, &environment),
                ) {
                    (Some((executable, startup_wm_class)), Ok(child)) => {
                        let process = RunningProcess {
                            launch_id: next_id,
                            pid: child.id(),
                            executable,
                            startup_wm_class,
                        };

                        next_id = next_id.wrapping_add(1).max(1);
                        pending_children.insert(process.launch_id, (process.clone(), child));
                        Ok(process)
                    }
                    (_, Err(error)) => Err(ProcessManagerError::Launch(error)),
                    (None, Ok(_)) => unreachable!("spawn_process only accepts process plans"),
                };

                let _ = reply.send(result);
            }
            Ok(WorkerCommand::Activate { launch_id, reply }) => {
                let result = match pending_children.remove(&launch_id) {
                    Some((process, child)) => {
                        children.insert(launch_id, (process.clone(), child));

                        shared
                            .running
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(process.clone());

                        publish(&shared, ProcessEvent::Started(process));
                        Ok(())
                    }
                    None => Err(ProcessManagerError::UnknownProcess(launch_id)),
                };

                let _ = reply.send(result);
            }
            Ok(WorkerCommand::Stop { launch_id, reply }) => {
                let result = match children.remove(&launch_id) {
                    Some((process, mut child)) => match stop_child(&mut child, process.pid) {
                        Ok(status) => {
                            shared
                                .running
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .retain(|item| item.launch_id != launch_id);
                            publish(
                                &shared,
                                ProcessEvent::Exited {
                                    process,
                                    success: status.success(),
                                    exit_code: status.code(),
                                },
                            );
                            Ok(())
                        }
                        Err(error) => {
                            children.insert(launch_id, (process, child));
                            Err(error)
                        }
                    },
                    None => Err(ProcessManagerError::UnknownProcess(launch_id)),
                };

                let _ = reply.send(result);
            }
            Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                shutdown_children(&mut children, &shared);
                shutdown_pending_children(&mut pending_children);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }

        reap_children(&mut children, &shared);
    }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) -> io::Result<()> {
    let result = unsafe { libc::kill(-(pid as i32), signal) };

    if result == 0 {
        return Ok(());
    }

    let error = io::Error::last_os_error();

    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }

    Err(error)
}

#[cfg(unix)]
fn process_group_exists(pid: u32) -> io::Result<bool> {
    let result = unsafe { libc::kill(-(pid as i32), 0) };

    if result == 0 {
        return Ok(true);
    }

    let error = io::Error::last_os_error();

    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }

    if error.raw_os_error() == Some(libc::EPERM) {
        return Ok(true);
    }

    Err(error)
}

#[cfg(unix)]
fn wait_for_process_group_exit(pid: u32) -> io::Result<()> {
    use std::time::Instant;

    let deadline = Instant::now() + Duration::from_millis(500);

    loop {
        if !process_group_exists(pid)? {
            return Ok(());
        }

        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process group did not exit after SIGKILL",
            ));
        }

        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn stop_child(
    child: &mut Child,
    pid: u32,
) -> Result<std::process::ExitStatus, ProcessManagerError> {
    use std::time::Instant;

    signal_process_group(pid, libc::SIGTERM).map_err(ProcessManagerError::Stop)?;

    let deadline = Instant::now() + Duration::from_millis(500);

    loop {
        if let Some(status) = child.try_wait().map_err(ProcessManagerError::Stop)? {
            signal_process_group(pid, libc::SIGKILL).map_err(ProcessManagerError::Stop)?;
            wait_for_process_group_exit(pid).map_err(ProcessManagerError::Stop)?;
            return Ok(status);
        }

        if Instant::now() >= deadline {
            break;
        }

        thread::sleep(Duration::from_millis(20));
    }

    signal_process_group(pid, libc::SIGKILL).map_err(ProcessManagerError::Stop)?;

    let status = child.wait().map_err(ProcessManagerError::Stop)?;
    wait_for_process_group_exit(pid).map_err(ProcessManagerError::Stop)?;

    Ok(status)
}

#[cfg(not(unix))]
fn stop_child(
    child: &mut Child,
    _pid: u32,
) -> Result<std::process::ExitStatus, ProcessManagerError> {
    child.kill().map_err(ProcessManagerError::Stop)?;
    child.wait().map_err(ProcessManagerError::Stop)
}

fn shutdown_children(children: &mut HashMap<u64, (RunningProcess, Child)>, shared: &SharedState) {
    for (_, (process, mut child)) in children.drain() {
        let status = match stop_child(&mut child, process.pid) {
            Ok(status) => Some(status),
            Err(_) => force_stop_child(&mut child, process.pid),
        };

        if let Some(status) = status {
            shared
                .running
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|item| item.launch_id != process.launch_id);

            publish(
                shared,
                ProcessEvent::Exited {
                    process,
                    success: status.success(),
                    exit_code: status.code(),
                },
            );
        }
    }
}

fn shutdown_pending_children(pending: &mut HashMap<u64, (RunningProcess, Child)>) {
    for (_, (process, mut child)) in pending.drain() {
        if stop_child(&mut child, process.pid).is_err() {
            let _ = force_stop_child(&mut child, process.pid);
        }
    }
}

#[cfg(unix)]
fn force_stop_child(child: &mut Child, pid: u32) -> Option<std::process::ExitStatus> {
    signal_process_group(pid, libc::SIGKILL).ok()?;
    let status = child.wait().ok()?;
    wait_for_process_group_exit(pid).ok()?;
    Some(status)
}

#[cfg(not(unix))]
fn force_stop_child(child: &mut Child, _pid: u32) -> Option<std::process::ExitStatus> {
    child.kill().ok()?;
    child.wait().ok()
}

fn reap_children(children: &mut HashMap<u64, (RunningProcess, Child)>, shared: &SharedState) {
    let mut completed = Vec::new();

    for (launch_id, (process, child)) in children.iter_mut() {
        if let Ok(Some(status)) = child.try_wait() {
            completed.push((*launch_id, process.clone(), status));
        }
    }

    for (launch_id, process, status) in completed {
        children.remove(&launch_id);

        shared
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|item| item.launch_id != launch_id);

        publish(
            shared,
            ProcessEvent::Exited {
                process,
                success: status.success(),
                exit_code: status.code(),
            },
        );
    }
}

fn publish(shared: &SharedState, event: ProcessEvent) {
    let mut subscribers = shared.subscribers.lock().unwrap_or_else(|e| e.into_inner());

    subscribers.retain(|subscriber| subscriber.send(event.clone()).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(unix)]
    fn short_process_plan() -> LaunchPlan {
        LaunchPlan::Process {
            executable: PathBuf::from("/usr/bin/sleep"),
            arguments: vec!["/usr/bin/sleep".into(), "0.2".into()],
            working_directory: None,
            startup_wm_class: None,
        }
    }

    #[cfg(unix)]
    fn long_process_plan() -> LaunchPlan {
        LaunchPlan::Process {
            executable: PathBuf::from("/usr/bin/sleep"),
            arguments: vec!["/usr/bin/sleep".into(), "10".into()],
            working_directory: None,
            startup_wm_class: None,
        }
    }

    #[cfg(unix)]
    fn process_with_term_ignoring_helper_plan() -> LaunchPlan {
        LaunchPlan::Process {
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![
                "/bin/sh".into(),
                "-c".into(),
                "trap 'exit 0' TERM; (trap '' TERM; exec /usr/bin/sleep 10) & wait".into(),
            ],
            working_directory: None,
            startup_wm_class: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_terminates_helpers_after_direct_child_exits() {
        let manager = ProcessManager::new().unwrap();
        let events = manager.subscribe();
        let process = manager
            .launch(process_with_term_ignoring_helper_plan())
            .unwrap();

        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(process.clone())
        );

        manager.stop(process.launch_id).unwrap();

        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Exited { process: exited, .. }
                if exited.launch_id == process.launch_id
        ));

        assert_eq!(
            unsafe { libc::kill(-(process.pid as i32), 0) },
            -1,
            "the application process group should no longer exist"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[cfg(unix)]
    #[test]
    fn stops_running_process_and_publishes_exit() {
        let manager = ProcessManager::new().unwrap();
        let events = manager.subscribe();

        let process = manager.launch(long_process_plan()).unwrap();

        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(process.clone())
        );
        assert_eq!(manager.snapshot().len(), 1);

        manager.stop(process.launch_id).unwrap();

        assert!(manager.snapshot().is_empty());

        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Exited {
                process: exited,
                success: false,
                ..
            } if exited.launch_id == process.launch_id
        ));
    }

    #[cfg(unix)]
    #[test]
    fn final_manager_drop_stops_pending_children() {
        let manager = ProcessManager::new().unwrap();
        let events = manager.subscribe();
        let process = manager.launch_deferred(long_process_plan()).unwrap();

        assert!(manager.snapshot().is_empty());
        assert!(events.recv_timeout(Duration::from_millis(100)).is_err());

        drop(manager);

        // Shutdown must terminate a child even if it was never activated.
        assert_eq!(
            unsafe { libc::kill(-(process.pid as i32), 0) },
            -1,
            "pending process group should no longer exist after manager shutdown"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[cfg(unix)]
    #[test]
    fn final_manager_drop_stops_children_and_preserves_clone_lifetime() {
        let manager = ProcessManager::new().unwrap();
        let clone = manager.clone();
        let events = manager.subscribe();
        let process = manager.launch(long_process_plan()).unwrap();

        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(process.clone())
        );

        assert!(manager
            .snapshot()
            .iter()
            .any(|item| item.launch_id == process.launch_id));
        drop(manager);

        // Dropping one clone must not shut down the shared worker.
        assert_eq!(clone.snapshot().len(), 1);

        drop(clone);

        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Exited { process: exited, .. }
                if exited.launch_id == process.launch_id
        ));

        // The worker has reaped the direct child before the final drop returns.
        assert_eq!(
            unsafe { libc::kill(process.pid as i32, 0) },
            -1,
            "managed child should no longer exist"
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[cfg(unix)]
    #[test]
    fn stopping_unknown_process_returns_error() {
        let manager = ProcessManager::new().unwrap();

        assert!(matches!(
            manager.stop(u64::MAX),
            Err(ProcessManagerError::UnknownProcess(id)) if id == u64::MAX
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tracks_process_start_and_exit() {
        let manager = ProcessManager::new().unwrap();
        let events = manager.subscribe();

        let process = manager.launch(short_process_plan()).unwrap();

        assert!(process.pid > 0);
        assert_eq!(manager.snapshot().len(), 1);

        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(process.clone())
        );

        let event = events.recv_timeout(Duration::from_secs(3)).unwrap();

        assert!(matches!(
            event,
            ProcessEvent::Exited {
                process: exited,
                success: true,
                ..
            } if exited.launch_id == process.launch_id
        ));

        assert!(manager.snapshot().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn deferred_launch_is_invisible_until_activation() {
        let manager = ProcessManager::new().unwrap();
        let events = manager.subscribe();

        let process = manager.launch_deferred(long_process_plan()).unwrap();

        assert!(manager.snapshot().is_empty());
        assert!(events.recv_timeout(Duration::from_millis(100)).is_err());

        manager.activate(process.launch_id).unwrap();

        assert_eq!(manager.snapshot(), vec![process.clone()]);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(process.clone())
        );

        manager.stop(process.launch_id).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Exited { process: exited, .. }
                if exited.launch_id == process.launch_id
        ));
    }

    #[test]
    fn rejects_terminal_launch_plan() {
        let manager = ProcessManager::new().unwrap();

        let plan = LaunchPlan::Terminal {
            executable: PathBuf::from("/usr/bin/htop"),
            arguments: vec!["htop".into()],
            working_directory: None,
            startup_wm_class: None,
        };

        assert!(matches!(
            manager.launch(plan),
            Err(ProcessManagerError::Launch(_))
        ));
    }

    #[test]
    fn supports_multiple_event_subscribers() {
        let manager = ProcessManager::new().unwrap();

        let first = manager.subscribe();
        let second = manager.subscribe();

        let _process = manager.launch(short_process_plan()).unwrap();

        assert!(matches!(
            first.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(_)
        ));

        assert!(matches!(
            second.recv_timeout(Duration::from_secs(2)).unwrap(),
            ProcessEvent::Started(_)
        ));
    }
}
