#[cfg(any(test, feature = "test-support"))]
use mockall::automock;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::{
    NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSString,
};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use stdext::function_name;
use tracing::debug;

use crate::ecs::BProcess;
use crate::errors::Result;
use crate::platform::{OSStatus, Pid, ProcessSerialNumber, WorkspaceObserver};
use crate::util::MacResult;

unsafe extern "C" {
    /// `OSStatus CopyProcessName(const ProcessSerialNumber *psn, CFStringRef *name);`
    /// Follows Core Foundation's Create/Copy rule and returns an owned string,
    /// so callers wrap it with `CFRetained::from_raw`.
    fn CopyProcessName(psn: *const ProcessSerialNumber, name: *mut *const CFString) -> OSStatus;

    /// `OSStatus GetProcessPID(const ProcessSerialNumber *psn, pid_t *pid);`
    fn GetProcessPID(psn: *const ProcessSerialNumber, pid: *mut Pid) -> OSStatus;

    /// `OSStatus GetProcessForPID(pid_t pid, ProcessSerialNumber *psn);`
    fn GetProcessForPID(pid: Pid, psn: *mut ProcessSerialNumber) -> OSStatus;
}

pub(super) fn psn_for_pid(pid: Pid) -> Result<ProcessSerialNumber> {
    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `&raw mut psn` points to a valid initialized `ProcessSerialNumber` on the stack.
    unsafe { GetProcessForPID(pid, &raw mut psn) }.to_result(function_name!())?;
    Ok(psn)
}

#[cfg_attr(any(test, feature = "test-support"), automock)]
pub trait ProcessApi: Send + Sync {
    fn is_observable(&mut self) -> bool;
    fn name(&self) -> &str;
    fn pid(&self) -> Pid;
    fn psn(&self) -> ProcessSerialNumber;
    fn bundle_id(&self) -> Option<String>;
    fn ready(&mut self) -> bool;
    /// Forces the process to be treated as manageable even if macOS reports it as
    /// unobservable (e.g. `LSUIElement` background apps that create standard windows).
    fn force_manage(&mut self, force: bool);
}

pub struct ProcessOS {
    pub inner: Pin<Box<Process>>,
}

impl ProcessApi for ProcessOS {
    fn is_observable(&mut self) -> bool {
        self.inner.is_observable()
    }

    fn name(&self) -> &str {
        self.inner.name.as_str()
    }

    fn pid(&self) -> Pid {
        self.inner.pid
    }

    fn psn(&self) -> ProcessSerialNumber {
        self.inner.psn
    }

    fn bundle_id(&self) -> Option<String> {
        self.inner.bundle_id()
    }

    fn ready(&mut self) -> bool {
        self.inner.ready()
    }

    fn force_manage(&mut self, force: bool) {
        self.inner.force_manage(force);
    }
}

impl From<Pin<Box<Process>>> for BProcess {
    fn from(inner: Pin<Box<Process>>) -> Self {
        BProcess(Box::new(ProcessOS { inner }))
    }
}

/// Shared, heap-allocated KVO observation context owned via `Arc` by [`Process`].
///
/// No `&mut ProcessKvoContext` is ever created after construction, so repeated
/// `Process::ready(&mut self)` polling calls never invalidate the raw context
/// pointer retained by `AppKit` KVO.
pub(crate) struct ProcessKvoContext {
    pub(crate) psn: ProcessSerialNumber,
    pub(crate) name: String,
    pub(crate) observer: Retained<WorkspaceObserver>,
    application: Retained<NSRunningApplication>,
    policy: AtomicIsize,
    observing_launched: AtomicBool,
    observing_activated: AtomicBool,
}

impl ProcessKvoContext {
    fn new(
        psn: ProcessSerialNumber,
        name: String,
        observer: Retained<WorkspaceObserver>,
        application: Retained<NSRunningApplication>,
    ) -> Arc<Self> {
        Arc::new(Self {
            psn,
            name,
            observer,
            application,
            policy: AtomicIsize::new(NSApplicationActivationPolicy::Prohibited.0),
            observing_launched: AtomicBool::new(false),
            observing_activated: AtomicBool::new(false),
        })
    }

    pub(crate) fn activation_policy(&self) -> NSApplicationActivationPolicy {
        NSApplicationActivationPolicy(self.policy.load(Ordering::Acquire))
    }

    pub(crate) fn set_activation_policy(&self, policy: NSApplicationActivationPolicy) {
        self.policy.store(policy.0, Ordering::Release);
    }

    fn observe(&self, flavor: &str) {
        // SAFETY: `self` lives inside an `Arc<ProcessKvoContext>` owned by `Process` that
        // is never mutably borrowed and whose address stays fixed until `Process::drop`
        // unregisters both KVO observers. `self.observer` implements KVO for these paths.
        unsafe {
            let key_path = NSString::from_str(flavor);
            let options = NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial;
            self.application.addObserver_forKeyPath_options_context(
                &self.observer,
                key_path.as_ref(),
                options,
                std::ptr::from_ref(self).cast_mut().cast(),
            );
        }
        debug!("observing {flavor} for {}", &self.name);
    }

    fn unobserve(&self, flavor: &str) {
        // SAFETY: Callers only invoke `unobserve` after swapping the matching `observing_*`
        // flag from `true` to `false`, so `&self.observer` is currently registered on
        // `self.application` for `flavor` with this same `self` context pointer.
        unsafe {
            let key_path = NSString::from_str(flavor);
            self.application.removeObserver_forKeyPath_context(
                &self.observer,
                key_path.as_ref(),
                std::ptr::from_ref(self).cast_mut().cast(),
            );
        }
        debug!("removed {flavor} observers for {}", &self.name);
    }

    fn observe_finished_launching(&self) {
        if !self.observing_launched.swap(true, Ordering::Acquire) {
            self.observe("finishedLaunching");
        }
    }

    pub(crate) fn unobserve_finished_launching(&self) {
        if self.observing_launched.swap(false, Ordering::Release) {
            self.unobserve("finishedLaunching");
        }
    }

    fn observe_activation_policy(&self) {
        if !self.observing_activated.swap(true, Ordering::Acquire) {
            self.observe("activationPolicy");
        }
    }

    pub(crate) fn unobserve_activation_policy(&self) {
        if self.observing_activated.swap(false, Ordering::Release) {
            self.unobserve("activationPolicy");
        }
    }
}

pub struct Process {
    pub psn: ProcessSerialNumber,
    pub pid: Pid,
    pub name: String,
    pub observer: Retained<WorkspaceObserver>,
    kvo: Option<Arc<ProcessKvoContext>>,
    force_manage: bool,
}

impl Drop for Process {
    fn drop(&mut self) {
        self.unobserve_finished_launching();
        self.unobserve_activation_policy();
    }
}

fn lookup_running_application(pid: Pid) -> Option<Retained<NSRunningApplication>> {
    (pid > 0)
        .then(|| NSRunningApplication::runningApplicationWithProcessIdentifier(pid))
        .flatten()
}

impl Process {
    pub fn new(psn: &ProcessSerialNumber, observer: Retained<WorkspaceObserver>) -> Pin<Box<Self>> {
        let mut pid: Pid = 0;
        // SAFETY: `psn` is a valid `ProcessSerialNumber` reference and `&mut pid` is a valid
        // writable `Pid` out-pointer.
        unsafe { GetProcessPID(psn, NonNull::from(&mut pid).as_ptr()) };

        let mut nameref: *const CFString = std::ptr::null();
        // SAFETY: `psn` is a valid `ProcessSerialNumber` reference and `&raw mut nameref` is a
        // valid writable out-pointer.
        unsafe { CopyProcessName(psn, &raw mut nameref) };
        let name = NonNull::new(nameref.cast_mut())
            .map(|ptr| {
                // SAFETY: `CopyProcessName` follows the Core Foundation Copy rule, so a non-null
                // `nameref` is a `+1` retained `CFString` adopted by `CFRetained::from_raw`.
                unsafe { CFRetained::from_raw(ptr) }
            })
            .map(|name| name.to_string())
            .unwrap_or_default();

        let kvo = lookup_running_application(pid)
            .map(|app| ProcessKvoContext::new(*psn, name.clone(), observer.clone(), app));

        Box::pin(Process {
            psn: *psn,
            name,
            pid,
            observer,
            kvo,
            force_manage: false,
        })
    }

    pub fn bundle_id(&self) -> Option<String> {
        self.kvo
            .as_ref()
            .and_then(|kvo| kvo.application.bundleIdentifier())
            .map(|id| id.to_string())
    }

    pub fn is_observable(&mut self) -> bool {
        if let Some(kvo) = &self.kvo {
            let policy = kvo.application.activationPolicy();
            kvo.set_activation_policy(policy);
            policy == NSApplicationActivationPolicy::Regular
        } else {
            false
        }
    }

    pub fn force_manage(&mut self, force: bool) {
        self.force_manage = force;
    }

    pub fn finished_launching(&self) -> bool {
        self.kvo
            .as_ref()
            .is_some_and(|kvo| kvo.application.isFinishedLaunching())
    }

    pub fn observe_finished_launching(&self) {
        if let Some(kvo) = &self.kvo {
            kvo.observe_finished_launching();
        }
    }

    pub fn unobserve_finished_launching(&self) {
        if let Some(kvo) = &self.kvo {
            kvo.unobserve_finished_launching();
        }
    }

    pub fn observe_activation_policy(&self) {
        if let Some(kvo) = &self.kvo {
            kvo.observe_activation_policy();
        }
    }

    pub fn unobserve_activation_policy(&self) {
        if let Some(kvo) = &self.kvo {
            kvo.unobserve_activation_policy();
        }
    }

    pub fn ready(&mut self) -> bool {
        self.ready_with(lookup_running_application)
    }

    fn ready_with(
        &mut self,
        lookup: impl FnOnce(Pid) -> Option<Retained<NSRunningApplication>>,
    ) -> bool {
        // macOS can announce a launch before `NSRunningApplication` knows the
        // process, and without one the process would never look launched.
        if self.kvo.is_none() {
            self.kvo = lookup(self.pid).map(|app| {
                ProcessKvoContext::new(self.psn, self.name.clone(), self.observer.clone(), app)
            });
            if self.kvo.is_none() {
                return false;
            }
        }
        if !self.finished_launching() {
            debug!(
                "{} ({}) is not finished launching, subscribing to finishedLaunching changes",
                self.name, self.pid
            );
            self.observe_finished_launching();
            return false;
        }
        self.unobserve_finished_launching();

        if !self.force_manage && !self.is_observable() {
            debug!(
                "{} ({}) is not observable, subscribing to activationPolicy changes",
                self.name, self.pid
            );
            self.observe_activation_policy();
            return false;
        }
        self.unobserve_activation_policy();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventSender;

    fn test_process(pid: Pid) -> Pin<Box<Process>> {
        let (events, _receiver) = EventSender::new();
        Box::pin(Process {
            psn: ProcessSerialNumber {
                high: 0,
                low: pid.max(0).cast_unsigned(),
            },
            pid,
            name: "TestApp".to_string(),
            observer: WorkspaceObserver::new(events),
            kvo: None,
            force_manage: false,
        })
    }

    #[test]
    fn observe_methods_ignore_missing_application() {
        let mut process = test_process(42);
        process.observe_finished_launching();
        process.observe_activation_policy();
        assert!(process.kvo.is_none());

        // Attaching an application later and dropping must not attempt to
        // remove KVO observers that were never registered.
        process.kvo = Some(ProcessKvoContext::new(
            process.psn,
            process.name.clone(),
            process.observer.clone(),
            NSRunningApplication::currentApplication(),
        ));
        assert!(
            !process
                .kvo
                .as_ref()
                .unwrap()
                .observing_launched
                .load(Ordering::Relaxed)
        );
        assert!(
            !process
                .kvo
                .as_ref()
                .unwrap()
                .observing_activated
                .load(Ordering::Relaxed)
        );
        drop(process);
    }

    #[test]
    fn ready_with_retries_lookup_and_caches_resolved_application() {
        let mut process = test_process(42);

        let mut queried_pid = None;
        assert!(!process.ready_with(|pid| {
            queried_pid = Some(pid);
            None
        }));
        assert_eq!(queried_pid, Some(42));
        assert!(process.kvo.is_none());

        let _ = process.ready_with(|pid| {
            assert_eq!(pid, 42);
            Some(NSRunningApplication::currentApplication())
        });
        assert!(process.kvo.is_some());

        // Once resolved, subsequent readiness checks must reuse the cached application.
        let _ = process.ready_with(|_| panic!("lookup must not rerun once application is cached"));
    }

    #[test]
    fn lookup_running_application_ignores_non_positive_pid() {
        assert!(lookup_running_application(0).is_none());
        assert!(lookup_running_application(-1).is_none());

        let mut zero_pid = test_process(0);
        assert!(!zero_pid.ready());
        assert!(zero_pid.kvo.is_none());

        let mut negative_pid = test_process(-1);
        assert!(!negative_pid.ready());
        assert!(negative_pid.kvo.is_none());
    }

    #[test]
    fn kvo_context_stays_shared_and_stable_across_ready_mut_borrows() {
        let mut process = test_process(42);
        let _ = process.ready_with(|_| Some(NSRunningApplication::currentApplication()));
        let kvo_ptr = Arc::as_ptr(process.kvo.as_ref().expect("kvo context"));
        let kvo_handle = Arc::clone(process.kvo.as_ref().expect("kvo context"));

        // Polling `ready(&mut self)` must not move or exclusively reborrow the KVO context.
        let _ = process.ready_with(|_| unreachable!("already cached"));
        assert_eq!(Arc::as_ptr(process.kvo.as_ref().unwrap()), kvo_ptr);

        kvo_handle.set_activation_policy(NSApplicationActivationPolicy::Regular);
        // SAFETY: `kvo_ptr` points to the live `Arc<ProcessKvoContext>` never mutably borrowed.
        let observed = unsafe { (*kvo_ptr).activation_policy() };
        assert_eq!(observed, NSApplicationActivationPolicy::Regular);
    }
}
