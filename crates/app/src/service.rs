//! The BackThatUp Windows service: runs scheduled and watched jobs with
//! administrator rights (as LocalSystem), with no one signed in.
//!
//! `btu service install|uninstall|start|stop|status` manage it through the
//! Service Control Manager; Windows itself runs `btu service run`.
//! `BTU_SERVICE_NAME` picks another service name (for tests), so a test can
//! never clobber a real install.
//!
//! Also here: [`agent_lock`], which makes sure only one scheduler (the
//! window, `btu agent` or the service) runs for a job file at a time.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use btu_jobs::{Store, runner};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE,
    ERROR_SERVICE_NOT_ACTIVE, GetLastError, NO_ERROR,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
    DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};

use crate::applog;
use crate::elevate::wide;

/// The standard right to delete an object (winnt.h `DELETE`).
const DELETE: u32 = 0x0001_0000;

pub const DEFAULT_NAME: &str = "BackThatUp";
const DISPLAY_NAME: &str = "BackThatUp backups";
const DESCRIPTION: &str = "Runs BackThatUp's scheduled and watched backup jobs with \
administrator rights, so they can read open and locked files from a shadow copy.";

/// Said whenever Windows refuses because we are not elevated.
pub const NEEDS_ADMIN: &str = "needs administrator rights";

/// The service's name: `BTU_SERVICE_NAME`, or "BackThatUp".
pub fn name() -> String {
    std::env::var("BTU_SERVICE_NAME")
        .ok()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_NAME.to_string())
}

fn display_name(name: &str) -> String {
    if name == DEFAULT_NAME {
        DISPLAY_NAME.to_string()
    } else {
        format!("{DISPLAY_NAME} ({name})")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotInstalled,
    Stopped,
    StartPending,
    StopPending,
    Running,
    Other(u32),
}

impl State {
    fn from_raw(s: u32) -> State {
        match s {
            SERVICE_STOPPED => State::Stopped,
            SERVICE_START_PENDING => State::StartPending,
            SERVICE_STOP_PENDING => State::StopPending,
            SERVICE_RUNNING => State::Running,
            n => State::Other(n),
        }
    }

    /// In plain words: "not installed", "stopped", "starting", "stopping",
    /// "running", or "in state N" (paused and the like).
    pub fn describe(&self) -> String {
        match self {
            State::NotInstalled => "not installed".into(),
            State::Stopped => "stopped".into(),
            State::StartPending => "starting".into(),
            State::StopPending => "stopping".into(),
            State::Running => "running".into(),
            State::Other(n) => format!("in state {n}"),
        }
    }
}

// ---------------------------------------------------------------- managing

/// An open Service Control Manager or service handle.
struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: we own this open handle.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn last_error() -> u32 {
    // SAFETY: no preconditions.
    unsafe { GetLastError() }
}

fn fail(what: &str, err: u32) -> String {
    if err == ERROR_ACCESS_DENIED {
        format!("{what}: this {NEEDS_ADMIN}. Run it from a command prompt opened with 'Run as administrator'")
    } else {
        format!("{what}: {}", std::io::Error::from_raw_os_error(err as i32))
    }
}

fn manager(access: u32, what: &str) -> Result<Sc, String> {
    // SAFETY: null machine and database mean "this PC, the active database".
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if h.is_null() {
        Err(fail(what, last_error()))
    } else {
        Ok(Sc(h))
    }
}

/// Open our service; Ok(None) if it isn't installed.
fn open(m: &Sc, access: u32, what: &str) -> Result<Option<Sc>, String> {
    let n = wide(name());
    // SAFETY: `m` is an open manager handle; `n` is NUL-terminated.
    let h = unsafe { OpenServiceW(m.0, n.as_ptr(), access) };
    if !h.is_null() {
        return Ok(Some(Sc(h)));
    }
    match last_error() {
        ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
        e => Err(fail(what, e)),
    }
}

fn query(s: &Sc) -> Result<State, String> {
    // SAFETY: an all-zero SERVICE_STATUS is valid.
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `s` is open with SERVICE_QUERY_STATUS; `st` is a valid out pointer.
    if unsafe { QueryServiceStatus(s.0, &mut st) } == 0 {
        return Err(fail("could not read the service's state", last_error()));
    }
    Ok(State::from_raw(st.dwCurrentState))
}

/// Poll until the service leaves `while_in` (or `timeout` passes).
fn wait_while(s: &Sc, while_in: State, timeout: Duration) -> Result<State, String> {
    let t0 = Instant::now();
    loop {
        let st = query(s)?;
        if st != while_in || t0.elapsed() >= timeout {
            return Ok(st);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The service's state. Works without administrator rights.
pub fn status() -> Result<State, String> {
    let what = "could not read the service's state";
    let m = manager(SC_MANAGER_CONNECT, what)?;
    match open(&m, SERVICE_QUERY_STATUS, what)? {
        None => Ok(State::NotInstalled),
        Some(s) => query(&s),
    }
}

/// Install the service (or, if it is installed, point it at this program
/// and `config` again). It starts with Windows and runs as LocalSystem.
/// Needs administrator rights.
pub fn install(config: &Path) -> Result<String, String> {
    let what = "could not install the service";
    let exe = std::env::current_exe().map_err(|e| format!("{what}: {e}"))?;
    let config = std::path::absolute(config).map_err(|e| format!("{what}: {e}"))?;
    let bin = format!("\"{}\" service run --config \"{}\"", exe.display(), config.display());
    let n = name();
    let (wname, wdisplay, wbin) = (wide(&n), wide(display_name(&n)), wide(&bin));
    let local_system = wide("LocalSystem");
    let null = std::ptr::null();

    let m = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE, what)?;
    let access = SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS;
    let (svc, updated) = match open(&m, access, what)? {
        Some(s) => {
            // SAFETY: `s` is open with SERVICE_CHANGE_CONFIG; strings are
            // NUL-terminated and outlive the call.
            let ok = unsafe {
                ChangeServiceConfigW(
                    s.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    wbin.as_ptr(),
                    null,
                    std::ptr::null_mut(),
                    null,
                    local_system.as_ptr(),
                    null,
                    wdisplay.as_ptr(),
                )
            };
            if ok == 0 {
                return Err(fail("could not update the service", last_error()));
            }
            (s, true)
        }
        None => {
            // SAFETY: `m` is open with SC_MANAGER_CREATE_SERVICE; strings are
            // NUL-terminated and outlive the call. A null account is LocalSystem.
            let h = unsafe {
                CreateServiceW(
                    m.0,
                    wname.as_ptr(),
                    wdisplay.as_ptr(),
                    access,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    wbin.as_ptr(),
                    null,
                    std::ptr::null_mut(),
                    null,
                    null,
                    null,
                )
            };
            if h.is_null() {
                return Err(match last_error() {
                    ERROR_SERVICE_MARKED_FOR_DELETE => format!(
                        "{what}: an old copy is still being removed. Close the Services window \
                         (services.msc) if it is open, then try again"
                    ),
                    e => fail(what, e),
                });
            }
            (Sc(h), false)
        }
    };
    let mut desc = wide(DESCRIPTION);
    let info = SERVICE_DESCRIPTIONW {
        lpDescription: desc.as_mut_ptr(),
    };
    // SAFETY: `svc` is open with SERVICE_CHANGE_CONFIG; `info` points at a
    // NUL-terminated string that outlives the call. A missing description
    // is harmless, so the result is ignored.
    unsafe { ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, (&info as *const SERVICE_DESCRIPTIONW).cast()) };
    let state = query(&svc).map(|s| s.describe()).unwrap_or_default();
    Ok(if updated {
        format!(
            "The {n} service was already installed; it now runs {} with job file {} (it is {state}). \
             Restart it ('btu service stop', then 'btu service start') if it was running.",
            exe.display(),
            config.display()
        )
    } else {
        format!(
            "Installed the {n} service. It starts with Windows and runs scheduled jobs from {} \
             as administrator. Start it now with 'btu service start'.",
            config.display()
        )
    })
}

/// Stop (if running) and remove the service. Needs administrator rights.
pub fn uninstall() -> Result<String, String> {
    let what = "could not remove the service";
    let n = name();
    let m = manager(SC_MANAGER_CONNECT, what)?;
    let Some(s) = open(&m, SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE, what)? else {
        return Ok(format!("The {n} service is not installed; nothing to remove."));
    };
    if query(&s)? != State::Stopped {
        stop_and_wait(&s)?;
    }
    // SAFETY: `s` is open with DELETE.
    if unsafe { DeleteService(s.0) } == 0 {
        return match last_error() {
            ERROR_SERVICE_MARKED_FOR_DELETE => Ok(format!("The {n} service is already being removed.")),
            e => Err(fail(what, e)),
        };
    }
    Ok(format!("Removed the {n} service."))
}

/// Start the service and wait until it is running. Needs administrator rights.
pub fn start() -> Result<String, String> {
    let what = "could not start the service";
    let n = name();
    let m = manager(SC_MANAGER_CONNECT, what)?;
    let Some(s) = open(&m, SERVICE_START | SERVICE_QUERY_STATUS, what)? else {
        return Err(format!("{what}: it is not installed. Install it first with 'btu service install'"));
    };
    // SAFETY: `s` is open with SERVICE_START; no arguments are passed.
    if unsafe { StartServiceW(s.0, 0, std::ptr::null()) } == 0 {
        return match last_error() {
            ERROR_SERVICE_ALREADY_RUNNING => Ok(format!("The {n} service is already running.")),
            e => Err(fail(what, e)),
        };
    }
    match wait_while(&s, State::StartPending, Duration::from_secs(30))? {
        State::Running => Ok(format!("Started the {n} service.")),
        State::Stopped => Err(format!(
            "{what}: it started but stopped again straight away. The app log (logs\\app.log next to the job file) says why"
        )),
        st => Err(format!("{what}: it is still {} after 30 seconds", st.describe())),
    }
}

/// Ask the service to stop and wait until it has. Needs administrator rights.
pub fn stop() -> Result<String, String> {
    let what = "could not stop the service";
    let n = name();
    let m = manager(SC_MANAGER_CONNECT, what)?;
    let Some(s) = open(&m, SERVICE_STOP | SERVICE_QUERY_STATUS, what)? else {
        return Err(format!("{what}: it is not installed"));
    };
    if query(&s)? == State::Stopped {
        return Ok(format!("The {n} service is already stopped."));
    }
    stop_and_wait(&s)?;
    Ok(format!("Stopped the {n} service."))
}

fn stop_and_wait(s: &Sc) -> Result<(), String> {
    let what = "could not stop the service";
    // SAFETY: an all-zero SERVICE_STATUS is valid.
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `s` is open with SERVICE_STOP; `st` is a valid out pointer.
    if unsafe { ControlService(s.0, SERVICE_CONTROL_STOP, &mut st) } == 0 {
        match last_error() {
            ERROR_SERVICE_NOT_ACTIVE => return Ok(()),
            e => return Err(fail(what, e)),
        }
    }
    // A backup in progress is allowed to finish its current step.
    match wait_while(s, State::StopPending, Duration::from_secs(120))? {
        State::Stopped => Ok(()),
        st => Err(format!("{what}: it is still {} after two minutes", st.describe())),
    }
}

// ---------------------------------------------------------------- running

static STORE: OnceLock<Store> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
/// Serialises status reports; true once STOPPED was reported.
static REPORTED_STOPPED: Mutex<bool> = Mutex::new(false);

/// `btu service run`: hand this process to the Service Control Manager.
/// Returns when the service has stopped.
pub fn run(store: &Store) -> Result<(), String> {
    let _ = STORE.set(store.clone());
    let mut n = wide(name());
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: n.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: `table` ends with a null entry and outlives the call (which
    // returns only once the service has stopped).
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0 {
        return Ok(());
    }
    match last_error() {
        ERROR_FAILED_SERVICE_CONTROLLER_CONNECT => Err(
            "'btu service run' is what Windows runs inside the service; it can't be started from a \
             command prompt. Use 'btu service start' to start the service, or 'btu agent' to run \
             the scheduler here"
                .into(),
        ),
        e => Err(fail("could not run as a service", e)),
    }
}

fn report(state: u32, wait_hint_ms: u32) {
    let h: SERVICE_STATUS_HANDLE = STATUS.load(Ordering::SeqCst);
    if h.is_null() {
        return;
    }
    let mut stopped = REPORTED_STOPPED.lock().unwrap_or_else(|e| e.into_inner());
    if *stopped {
        return;
    }
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: if pending { CHECKPOINT.fetch_add(1, Ordering::SeqCst) + 1 } else { 0 },
        dwWaitHint: wait_hint_ms,
    };
    // SAFETY: `h` came from RegisterServiceCtrlHandlerExW; `st` is valid.
    unsafe { SetServiceStatus(h, &st) };
    if state == SERVICE_STOPPED {
        *stopped = true;
    }
}

unsafe extern "system" fn handler(control: u32, _ty: u32, _data: *mut c_void, _ctx: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if !STOP.swap(true, Ordering::SeqCst) {
                applog::log("service: asked to stop");
                report(SERVICE_STOP_PENDING, 30_000);
                // Keep telling Windows we are making progress while a
                // running job winds down.
                std::thread::spawn(|| {
                    loop {
                        std::thread::sleep(Duration::from_secs(5));
                        if *REPORTED_STOPPED.lock().unwrap_or_else(|e| e.into_inner()) {
                            break;
                        }
                        report(SERVICE_STOP_PENDING, 30_000);
                    }
                });
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(argc: u32, argv: *mut windows_sys::core::PWSTR) {
    // Windows passes the service's name first.
    let mut n: Vec<u16> = if argc > 0 && !argv.is_null() {
        // SAFETY: Windows gives `argc` valid NUL-terminated strings.
        let p = unsafe { *argv };
        let mut len = 0;
        // SAFETY: as above.
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` characters were just read.
        let mut v = unsafe { std::slice::from_raw_parts(p, len) }.to_vec();
        v.push(0);
        v
    } else {
        wide(name())
    };
    // SAFETY: `n` is NUL-terminated; `handler` has the right signature.
    let h = unsafe { RegisterServiceCtrlHandlerExW(n.as_mut_ptr(), Some(handler), std::ptr::null()) };
    if h.is_null() {
        applog::log(&fail("service: could not talk to Windows", last_error()));
        return;
    }
    STATUS.store(h, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 10_000);
    let Some(store) = STORE.get() else {
        report(SERVICE_STOPPED, 0);
        return;
    };
    report(SERVICE_RUNNING, 0);
    applog::log(&format!(
        "service: started (btu {}, job file {})",
        env!("CARGO_PKG_VERSION"),
        store.config_path.display()
    ));
    // Each job in a process of its own: one can be stopped alone, and a job
    // on a network drive can move to a logon session of its own (see
    // `netsession`).
    if let Ok(exe) = std::env::current_exe() {
        runner::use_child_process(exe);
    }
    // The scheduler runs on its own thread; this one waits for it.
    let s = store.clone();
    let worker = std::thread::spawn(move || run_scheduler(&s));
    if worker.join().is_err() {
        applog::log("service: the scheduler stopped with an error");
    }
    applog::log("service: stopped");
    report(SERVICE_STOPPED, 0);
}

/// Run the scheduler until asked to stop. While another scheduler (the
/// window or `btu agent`) has this job file, wait and take over when it ends.
fn run_scheduler(store: &Store) {
    let mut said = false;
    while !STOP.load(Ordering::SeqCst) {
        if let Some(lock) = agent_lock(store) {
            if said {
                applog::log("service: the other scheduler has stopped; taking over");
            }
            runner::agent(store, &STOP, &mut |m| applog::log(&format!("service: {m}")));
            drop(lock);
            return;
        }
        if !said {
            applog::log(&format!("service: {LOCK_HELD}; waiting for it to stop"));
            said = true;
        }
        for _ in 0..30 {
            if STOP.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

// ---------------------------------------------------------------- one scheduler

/// Why [`agent_lock`] said no.
pub const LOCK_HELD: &str = "another scheduler is already running for this job file (the \
BackThatUp window, 'btu agent' or the BackThatUp service); only one may run at a time";

/// Proof that this process is the only scheduler for a job file. Released
/// when dropped (or when the process ends, however it ends).
pub struct AgentLock {
    _file: Option<File>,
}

/// Take the scheduler lock for `store`'s job file, or None if another
/// scheduler (in any process, session or user: the window, `btu agent` or
/// the service) holds it.
///
/// The lock is `scheduler.lock` next to the job file, held open with no
/// sharing. A file rather than a named mutex: it works the same for the
/// service (session 0, LocalSystem) and an unelevated window, and it is per
/// job file, so test runs with their own job files never block each other.
pub fn agent_lock(store: &Store) -> Option<AgentLock> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let dir = store.dir();
    let path = dir.join("scheduler.lock");
    let _ = std::fs::create_dir_all(&dir);
    let open = |write: bool| {
        let mut o = OpenOptions::new();
        o.read(true).share_mode(0);
        if write {
            o.append(true).create(true);
        }
        o.open(&path)
    };
    match open(true) {
        Ok(f) => Some(AgentLock { _file: Some(f) }),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => None,
        // Made by another account (say the service) that we may only read:
        // an exclusive read handle locks just as well.
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => match open(false) {
            Ok(f) => Some(AgentLock { _file: Some(f) }),
            Err(_) => None,
        },
        // The lock can't be made at all (odd folder): don't stop scheduling
        // over it.
        Err(e) => {
            applog::log(&format!("scheduler lock {}: {e}; going on without it", path.display()));
            Some(AgentLock { _file: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_fails_while_first_held() {
        let dir = std::env::temp_dir().join(format!("btu-lock-{}", std::process::id()));
        let store = Store::new(Some(dir.join("config.json")));
        let other = Store::new(Some(dir.join("other").join("config.json")));
        let first = agent_lock(&store).expect("first lock");
        assert!(agent_lock(&store).is_none(), "second lock must fail");
        // Another job file has its own lock.
        let o = agent_lock(&other).expect("other job file");
        drop(o);
        drop(first);
        let again = agent_lock(&store).expect("free again after drop");
        assert!(dir.join("scheduler.lock").exists());
        drop(again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn states_in_words() {
        assert_eq!(State::from_raw(SERVICE_RUNNING), State::Running);
        assert_eq!(State::NotInstalled.describe(), "not installed");
        assert_eq!(State::Other(7).describe(), "in state 7");
    }
}
