use std::{
    collections::HashMap,
    ffi::OsString,
    fmt,
    sync::{mpsc::Receiver, Mutex},
};

use crate::{
    launch::LaunchPlan,
    process_manager::{ProcessEvent, ProcessManager, ProcessManagerError, RunningProcess},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApplicationInstanceId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstanceLifecycle {
    Starting,
    Running,
    Exited {
        success: bool,
        exit_code: Option<i32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationInstance {
    pub id: ApplicationInstanceId,
    pub application_id: String,
    pub process: Option<RunningProcess>,
    pub lifecycle: InstanceLifecycle,
    pub window_ids: Vec<u64>,
}

#[derive(Debug)]
pub enum InstanceManagerError {
    Process(ProcessManagerError),
    UnknownInstance(ApplicationInstanceId),
    InstanceNotRunning(ApplicationInstanceId),
    WindowAlreadyAssociated {
        window_id: u64,
        instance_id: ApplicationInstanceId,
    },
}

impl fmt::Display for InstanceManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Process(error) => write!(f, "{error}"),
            Self::UnknownInstance(id) => {
                write!(f, "Unknown application instance {}", id.0)
            }
            Self::InstanceNotRunning(id) => {
                write!(f, "Application instance {} is not running", id.0)
            }
            Self::WindowAlreadyAssociated {
                window_id,
                instance_id,
            } => write!(
                f,
                "Window {window_id} is already associated with instance {}",
                instance_id.0
            ),
        }
    }
}

impl std::error::Error for InstanceManagerError {}

impl From<ProcessManagerError> for InstanceManagerError {
    fn from(error: ProcessManagerError) -> Self {
        Self::Process(error)
    }
}

struct Registry {
    next_id: u64,
    instances: HashMap<ApplicationInstanceId, ApplicationInstance>,
    window_owners: HashMap<u64, ApplicationInstanceId>,
}

pub struct InstanceManager {
    processes: ProcessManager,
    events: Mutex<Receiver<ProcessEvent>>,
    lifecycle_lock: Mutex<()>,
    registry: Mutex<Registry>,
}

impl InstanceManager {
    pub fn new() -> Result<Self, InstanceManagerError> {
        Self::with_process_manager(ProcessManager::new()?)
    }

    pub fn with_process_manager(processes: ProcessManager) -> Result<Self, InstanceManagerError> {
        let events = processes.subscribe();

        Ok(Self {
            processes,
            events: Mutex::new(events),
            lifecycle_lock: Mutex::new(()),
            registry: Mutex::new(Registry {
                next_id: 1,
                instances: HashMap::new(),
                window_owners: HashMap::new(),
            }),
        })
    }

    /// Configure additional environment variables for subsequently launched
    /// application processes.
    pub fn set_child_environment(&self, environment: Vec<(OsString, OsString)>) {
        self.processes.set_child_environment(environment);
    }

    /// Launch a process-backed application and create a distinct instance.
    ///
    /// Terminal and D-Bus launch plans remain the responsibility of their
    /// dedicated platform paths.
    pub fn launch(
        &self,
        application_id: impl Into<String>,
        plan: LaunchPlan,
    ) -> Result<ApplicationInstance, InstanceManagerError> {
        self.reconcile();

        let application_id = application_id.into();

        // Reserve the instance ID and publish Starting before spawning.
        // Do not hold lifecycle_lock while the OS creates the process.
        let id = {
            let _lifecycle_guard = self
                .lifecycle_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

            let id = loop {
                let candidate = ApplicationInstanceId(registry.next_id);
                registry.next_id = registry.next_id.wrapping_add(1).max(1);

                if !registry.instances.contains_key(&candidate) {
                    break candidate;
                }
            };

            registry.instances.insert(
                id,
                ApplicationInstance {
                    id,
                    application_id,
                    process: None,
                    lifecycle: InstanceLifecycle::Starting,
                    window_ids: Vec::new(),
                },
            );

            id
        };

        // The worker keeps this child pending: it cannot publish Started or
        // reap the process until the instance has registered its identity.
        let process = match self.processes.launch_deferred(plan) {
            Ok(process) => process,
            Err(error) => {
                self.registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .instances
                    .remove(&id);

                return Err(error.into());
            }
        };

        // Associate the process before activation can publish lifecycle events.
        // Reconciliation uses the same lock, preserving event ordering.
        let activation = {
            let _lifecycle_guard = self
                .lifecycle_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            {
                let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

                if let Some(instance) = registry.instances.get_mut(&id) {
                    instance.process = Some(process.clone());
                }
            }

            self.processes.activate(process.launch_id)
        };

        if let Err(error) = activation {
            self.registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .instances
                .remove(&id);

            return Err(error.into());
        }

        self.reconcile();

        self.get(id)
            .ok_or(InstanceManagerError::UnknownInstance(id))
    }

    /// Stop the process belonging to an application instance.
    pub fn stop(&self, id: ApplicationInstanceId) -> Result<(), InstanceManagerError> {
        self.reconcile();

        let launch_id = {
            let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

            let instance = registry
                .instances
                .get(&id)
                .ok_or(InstanceManagerError::UnknownInstance(id))?;

            if instance.lifecycle != InstanceLifecycle::Running {
                return Err(InstanceManagerError::InstanceNotRunning(id));
            }

            instance
                .process
                .as_ref()
                .map(|process| process.launch_id)
                .ok_or(InstanceManagerError::InstanceNotRunning(id))?
        };

        match self.processes.stop(launch_id) {
            Ok(()) => {
                self.reconcile();
                Ok(())
            }
            Err(error @ ProcessManagerError::UnknownProcess(_)) => {
                self.reconcile();

                let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                let already_exited = registry.instances.get(&id).is_some_and(|instance| {
                    matches!(instance.lifecycle, InstanceLifecycle::Exited { .. })
                });

                if already_exited {
                    Ok(())
                } else {
                    Err(error.into())
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Associate a compositor window with a running application instance.
    ///
    /// A window can be owned by only one instance at a time.
    pub fn attach_window(
        &self,
        id: ApplicationInstanceId,
        window_id: u64,
    ) -> Result<(), InstanceManagerError> {
        self.reconcile();

        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

        let instance = registry
            .instances
            .get(&id)
            .ok_or(InstanceManagerError::UnknownInstance(id))?;

        if instance.lifecycle != InstanceLifecycle::Running {
            return Err(InstanceManagerError::InstanceNotRunning(id));
        }

        if let Some(owner) = registry.window_owners.get(&window_id) {
            if *owner != id {
                return Err(InstanceManagerError::WindowAlreadyAssociated {
                    window_id,
                    instance_id: *owner,
                });
            }

            return Ok(());
        }

        registry.window_owners.insert(window_id, id);

        if let Some(instance) = registry.instances.get_mut(&id) {
            instance.window_ids.push(window_id);
            instance.window_ids.sort_unstable();
        }

        Ok(())
    }

    /// Remove a window association. Returns false if it was not attached.
    pub fn detach_window(
        &self,
        id: ApplicationInstanceId,
        window_id: u64,
    ) -> Result<bool, InstanceManagerError> {
        self.reconcile();

        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

        if !registry.instances.contains_key(&id) {
            return Err(InstanceManagerError::UnknownInstance(id));
        }

        let Some(owner) = registry.window_owners.get(&window_id).copied() else {
            return Ok(false);
        };

        if owner != id {
            return Ok(false);
        }

        registry.window_owners.remove(&window_id);

        if let Some(instance) = registry.instances.get_mut(&id) {
            instance.window_ids.retain(|item| *item != window_id);
        }

        Ok(true)
    }

    pub fn instance_for_window(&self, window_id: u64) -> Option<ApplicationInstanceId> {
        self.reconcile();

        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .window_owners
            .get(&window_id)
            .copied()
    }

    pub fn get(&self, id: ApplicationInstanceId) -> Option<ApplicationInstance> {
        self.reconcile();

        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .instances
            .get(&id)
            .cloned()
    }

    pub fn snapshot(&self) -> Vec<ApplicationInstance> {
        self.reconcile();

        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let mut instances: Vec<_> = registry.instances.values().cloned().collect();

        instances.sort_by_key(|instance| instance.id);

        instances
    }

    /// Find the unique running application instance for a process ID.
    ///
    /// This is a registry-only lookup and deliberately does not reconcile
    /// process events. Callers must still use attach_window, which reconciles
    /// lifecycle events before modifying window ownership.
    pub fn running_instance_for_pid(&self, pid: u32) -> Option<ApplicationInstanceId> {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

        let mut matches = registry.instances.values().filter(|instance| {
            instance.lifecycle == InstanceLifecycle::Running
                && instance
                    .process
                    .as_ref()
                    .is_some_and(|process| process.pid == pid)
        });

        let id = matches.next()?.id;

        if matches.next().is_some() {
            None
        } else {
            Some(id)
        }
    }

    /// Apply queued process lifecycle events to the instance registry.
    ///
    /// This is called automatically by public read and mutation operations.
    fn reconcile(&self) {
        // Serialize event consumption with process-to-instance registration.
        let _lifecycle = self
            .lifecycle_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut pending = Vec::new();

        {
            let events = self.events.lock().unwrap_or_else(|e| e.into_inner());

            while let Ok(event) = events.try_recv() {
                pending.push(event);
            }
        }

        if pending.is_empty() {
            return;
        }

        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());

        for event in pending {
            match event {
                ProcessEvent::Started(process) => {
                    for instance in registry.instances.values_mut() {
                        if instance
                            .process
                            .as_ref()
                            .is_some_and(|item| item.launch_id == process.launch_id)
                        {
                            instance.lifecycle = InstanceLifecycle::Running;
                            break;
                        }
                    }
                }
                ProcessEvent::Exited {
                    process,
                    success,
                    exit_code,
                } => {
                    let mut detached_windows = Vec::new();

                    for instance in registry.instances.values_mut() {
                        if instance
                            .process
                            .as_ref()
                            .is_some_and(|item| item.launch_id == process.launch_id)
                        {
                            instance.lifecycle = InstanceLifecycle::Exited { success, exit_code };
                            detached_windows.append(&mut instance.window_ids);
                            break;
                        }
                    }

                    for window_id in detached_windows {
                        registry.window_owners.remove(&window_id);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    fn process_plan(duration: &str) -> LaunchPlan {
        LaunchPlan::Process {
            executable: PathBuf::from("/usr/bin/sleep"),
            arguments: vec!["/usr/bin/sleep".into(), duration.into()],
            working_directory: None,
            startup_wm_class: Some("ExampleApp".into()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolves_unique_running_instance_by_pid() {
        let manager = InstanceManager::new().unwrap();
        let instance = manager
            .launch("org.example.Lookup.desktop", process_plan("10"))
            .unwrap();
        let pid = instance.process.as_ref().unwrap().pid;

        assert_eq!(manager.running_instance_for_pid(pid), Some(instance.id));
        assert_eq!(manager.running_instance_for_pid(u32::MAX), None);

        manager.stop(instance.id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_ambiguous_running_instance_pid() {
        let manager = InstanceManager::new().unwrap();
        let first = manager
            .launch("org.example.First.desktop", process_plan("10"))
            .unwrap();
        let second = manager
            .launch("org.example.Second.desktop", process_plan("10"))
            .unwrap();
        let shared_pid = first.process.as_ref().unwrap().pid;

        {
            let mut registry = manager.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry
                .instances
                .get_mut(&second.id)
                .unwrap()
                .process
                .as_mut()
                .unwrap()
                .pid = shared_pid;
        }

        assert_eq!(manager.running_instance_for_pid(shared_pid), None);

        manager.stop(first.id).unwrap();
        manager.stop(second.id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn supports_multiple_instances_of_the_same_application() {
        let manager = InstanceManager::new().unwrap();

        let first = manager
            .launch("org.example.App.desktop", process_plan("10"))
            .unwrap();
        let second = manager
            .launch("org.example.App.desktop", process_plan("10"))
            .unwrap();

        assert_ne!(first.id, second.id);
        assert_ne!(
            first.process.as_ref().unwrap().launch_id,
            second.process.as_ref().unwrap().launch_id
        );

        let instances = manager.snapshot();

        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0].application_id, "org.example.App.desktop");
        assert_eq!(instances[1].application_id, "org.example.App.desktop");

        manager.stop(first.id).unwrap();
        manager.stop(second.id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn associates_and_detaches_windows() {
        let manager = InstanceManager::new().unwrap();
        let instance = manager
            .launch("org.example.App.desktop", process_plan("10"))
            .unwrap();

        manager.attach_window(instance.id, 100).unwrap();
        manager.attach_window(instance.id, 101).unwrap();

        let updated = manager.get(instance.id).unwrap();
        assert_eq!(updated.window_ids, vec![100, 101]);
        assert_eq!(manager.instance_for_window(100), Some(instance.id));

        assert!(manager.detach_window(instance.id, 100).unwrap());
        assert!(!manager.detach_window(instance.id, 100).unwrap());
        assert_eq!(manager.instance_for_window(100), None);

        manager.stop(instance.id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prevents_a_window_from_belonging_to_two_instances() {
        let manager = InstanceManager::new().unwrap();
        let first = manager
            .launch("org.example.First.desktop", process_plan("10"))
            .unwrap();
        let second = manager
            .launch("org.example.Second.desktop", process_plan("10"))
            .unwrap();

        manager.attach_window(first.id, 200).unwrap();

        assert!(matches!(
            manager.attach_window(second.id, 200),
            Err(InstanceManagerError::WindowAlreadyAssociated {
                window_id: 200,
                instance_id
            }) if instance_id == first.id
        ));

        manager.stop(first.id).unwrap();
        manager.stop(second.id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn launch_preserves_configured_wayland_display_environment() {
        let manager = InstanceManager::new().unwrap();

        manager.set_child_environment(vec![(
            std::ffi::OsString::from("WAYLAND_DISPLAY"),
            std::ffi::OsString::from("wayland-vanta-test"),
        )]);

        let plan = LaunchPlan::Process {
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"test "$WAYLAND_DISPLAY" = "wayland-vanta-test""#.into(),
            ],
            working_directory: None,
            startup_wm_class: Some("WaylandEnvironmentTest".into()),
        };

        let instance = manager
            .launch("org.example.WaylandEnvironmentTest.desktop", plan)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let current = manager.get(instance.id).unwrap();

            if let InstanceLifecycle::Exited { success, exit_code } = current.lifecycle {
                assert!(
                    success,
                    "launched process did not receive the configured WAYLAND_DISPLAY"
                );
                assert_eq!(exit_code, Some(0));
                break;
            }

            assert!(
                Instant::now() < deadline,
                "Wayland environment test process did not exit in time"
            );

            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn immediate_exit_is_reconciled_after_deferred_activation() {
        let manager = InstanceManager::new().unwrap();
        let plan = LaunchPlan::Process {
            executable: PathBuf::from("/bin/sh"),
            arguments: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
            working_directory: None,
            startup_wm_class: Some("ImmediateExit".into()),
        };

        let instance = manager
            .launch("org.example.ImmediateExit.desktop", plan)
            .unwrap();

        let launch_id = instance.process.as_ref().unwrap().launch_id;
        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let current = manager.get(instance.id).unwrap();

            assert_eq!(
                current.process.as_ref().map(|process| process.launch_id),
                Some(launch_id),
                "the process identity must remain associated with its instance"
            );

            if let InstanceLifecycle::Exited { success, exit_code } = current.lifecycle {
                assert!(success, "the immediate process should exit successfully");
                assert_eq!(exit_code, Some(0));
                break;
            }

            assert!(
                Instant::now() < deadline,
                "immediate process exit was not reconciled"
            );

            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn reconciles_natural_process_exit() {
        let manager = InstanceManager::new().unwrap();
        let instance = manager
            .launch("org.example.Short.desktop", process_plan("0.15"))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let current = manager.get(instance.id).unwrap();

            if let InstanceLifecycle::Exited { success, .. } = current.lifecycle {
                assert!(success);
                break;
            }

            assert!(Instant::now() < deadline, "instance did not exit in time");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn natural_exit_clears_window_associations() {
        let manager = InstanceManager::new().unwrap();
        let instance = manager
            .launch("org.example.Short.desktop", process_plan("0.15"))
            .unwrap();

        manager.attach_window(instance.id, 400).unwrap();
        manager.attach_window(instance.id, 401).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let current = manager.get(instance.id).unwrap();

            if matches!(current.lifecycle, InstanceLifecycle::Exited { .. }) {
                assert!(current.window_ids.is_empty());
                break;
            }

            assert!(Instant::now() < deadline, "instance did not exit in time");
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(manager.instance_for_window(400), None);
        assert_eq!(manager.instance_for_window(401), None);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_window_attachment_to_exited_instance() {
        let manager = InstanceManager::new().unwrap();
        let instance = manager
            .launch("org.example.Short.desktop", process_plan("0.1"))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            if matches!(
                manager.get(instance.id).unwrap().lifecycle,
                InstanceLifecycle::Exited { .. }
            ) {
                break;
            }

            assert!(Instant::now() < deadline, "instance did not exit in time");
            thread::sleep(Duration::from_millis(20));
        }

        assert!(matches!(
            manager.attach_window(instance.id, 300),
            Err(InstanceManagerError::InstanceNotRunning(id)) if id == instance.id
        ));
    }

    #[cfg(unix)]
    #[test]
    fn stop_racing_natural_exit_does_not_leak_unknown_process() {
        let manager = InstanceManager::new().unwrap();

        for index in 0..12 {
            let instance = manager
                .launch(
                    format!("org.example.StopRace{index}.desktop"),
                    process_plan("0.08"),
                )
                .unwrap();

            thread::sleep(Duration::from_millis(70));

            let result = manager.stop(instance.id);

            assert!(
                result.is_ok()
                    || matches!(
                        result,
                        Err(InstanceManagerError::InstanceNotRunning(id))
                            if id == instance.id
                    ),
                "unexpected stop result: {result:?}"
            );

            let deadline = Instant::now() + Duration::from_secs(3);

            loop {
                let current = manager.get(instance.id).unwrap();

                if matches!(current.lifecycle, InstanceLifecycle::Exited { .. }) {
                    break;
                }

                assert!(
                    Instant::now() < deadline,
                    "instance did not reach Exited after stop race"
                );

                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_launches_and_snapshots_preserve_exit_events() {
        let manager = Arc::new(InstanceManager::new().unwrap());
        let observing = Arc::new(AtomicBool::new(true));

        let observer_manager = Arc::clone(&manager);
        let observer_flag = Arc::clone(&observing);

        let observer = thread::spawn(move || {
            while observer_flag.load(Ordering::Acquire) {
                observer_manager.snapshot();
                thread::yield_now();
            }
        });

        let mut launches = Vec::new();

        for index in 0..8 {
            let manager = Arc::clone(&manager);

            launches.push(thread::spawn(move || {
                manager
                    .launch(
                        format!("org.example.Concurrent{index}.desktop"),
                        process_plan("0.05"),
                    )
                    .unwrap()
            }));
        }

        let instances: Vec<_> = launches
            .into_iter()
            .map(|launch| launch.join().unwrap())
            .collect();

        observing.store(false, Ordering::Release);
        observer.join().unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let snapshot = manager.snapshot();

            if instances.iter().all(|instance| {
                snapshot.iter().any(|current| {
                    current.id == instance.id
                        && matches!(current.lifecycle, InstanceLifecycle::Exited { .. })
                })
            }) {
                break;
            }

            assert!(
                Instant::now() < deadline,
                "one or more concurrent instances failed to reach Exited"
            );

            thread::sleep(Duration::from_millis(10));
        }
    }
}
