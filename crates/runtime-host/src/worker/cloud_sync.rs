use super::{Callback, LiveRuntime, RuntimeControls, event, live_status, method};
use serde_json::json;
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Vtable slots for Valve's fingerprint-pinned arm64 `CUserRemoteStorage` wrapper.
pub const STORAGE_LAYOUT_SLOTS: [usize; 15] =
    [23, 24, 25, 69, 70, 71, 72, 73, 74, 75, 77, 78, 79, 80, 81];

const SLOT_IS_CLOUD_ENABLED_FOR_ACCOUNT: usize = 23;
const SLOT_IS_CLOUD_ENABLED_FOR_APP: usize = 24;
const SLOT_SET_CLOUD_ENABLED_FOR_APP: usize = 25;
const SLOT_SET_CLOUD_ENABLED_FOR_ACCOUNT: usize = 69;
const SLOT_LOAD_LOCAL_FILE_INFO_CACHE: usize = 70;
const SLOT_EVALUATE_SYNC_STATE: usize = 71;
const SLOT_GET_SYNC_STATE: usize = 73;
const SLOT_GET_CONFLICTING_FILE_TIMESTAMPS: usize = 75;
const SLOT_RESOLVE_SYNC_CONFLICT: usize = 77;
const SLOT_SYNCHRONIZE_APP: usize = 78;
const SLOT_IS_APP_SYNC_IN_PROGRESS: usize = 79;
const SLOT_RUN_AUTO_CLOUD_ON_APP_LAUNCH: usize = 80;
const SLOT_RUN_AUTO_CLOUD_ON_APP_EXIT: usize = 81;

const SYNC_MODE_DOWNLOAD: u32 = 1;
const SYNC_MODE_UPLOAD: u32 = 2;
const SYNC_MODE_BIDIRECTIONAL: u32 = 3;

const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
const UNKNOWN_STATE_GRACE: Duration = Duration::from_secs(4);
const POST_AUTO_CLOUD_PUMP: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Cloud,
    Local,
    Cancel,
}

impl ConflictChoice {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cloud" => Some(Self::Cloud),
            "local" => Some(Self::Local),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
    PreLaunch,
    PostExit,
}

impl SyncPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::PreLaunch => "pre_launch",
            Self::PostExit => "post_exit",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreLaunchOutcome {
    Proceed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Choice(ConflictChoice),
    Stopped,
    StdinClosed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncAction {
    Complete,
    Wait,
    Evaluate,
    Synchronize(u32),
    ResolveConflict,
}

#[derive(Default)]
struct SyncProgress {
    evaluated_after_unknown: bool,
    issued_mode: Option<u32>,
    saw_in_progress: bool,
}

impl SyncProgress {
    fn decide(&mut self, state: i32, in_progress: bool, unknown_elapsed: bool) -> SyncAction {
        if in_progress || state == 3 {
            self.saw_in_progress = true;
            return SyncAction::Wait;
        }
        match state {
            0 | 2 => {
                self.issued_mode = None;
                self.evaluated_after_unknown = false;
                SyncAction::Complete
            }
            4..=6 => {
                let mode = match state {
                    4 => SYNC_MODE_DOWNLOAD,
                    5 => SYNC_MODE_UPLOAD,
                    _ => SYNC_MODE_BIDIRECTIONAL,
                };
                if self.issued_mode == Some(mode) {
                    if self.saw_in_progress {
                        // A finished sync that lands right back on an unsynced state
                        // needs a fresh evaluation rather than looping infinitely.
                        self.issued_mode = None;
                        self.saw_in_progress = false;
                        SyncAction::Evaluate
                    } else {
                        SyncAction::Wait
                    }
                } else {
                    self.issued_mode = Some(mode);
                    self.saw_in_progress = false;
                    SyncAction::Synchronize(mode)
                }
            }
            7 => {
                self.issued_mode = None;
                self.saw_in_progress = false;
                SyncAction::ResolveConflict
            }
            1 | 8 => {
                if !self.evaluated_after_unknown {
                    self.evaluated_after_unknown = true;
                    SyncAction::Evaluate
                } else if unknown_elapsed {
                    SyncAction::Complete
                } else {
                    SyncAction::Wait
                }
            }
            _ => SyncAction::Complete,
        }
    }

    fn reset_after_conflict_resolution(&mut self) {
        self.issued_mode = None;
        self.evaluated_after_unknown = false;
        self.saw_in_progress = false;
    }
}

pub fn wait_conflict_choice(
    controls: &RuntimeControls,
    mut pump_tick: impl FnMut(),
) -> WaitOutcome {
    loop {
        pump_tick();
        if controls.stop.load(Ordering::SeqCst) {
            return WaitOutcome::Stopped;
        }
        let guard = controls.conflict.lock().unwrap();
        if let Some(choice) = *guard {
            drop(guard);
            *controls.conflict.lock().unwrap() = None;
            return WaitOutcome::Choice(choice);
        }
        if controls.stdin_closed.load(Ordering::SeqCst) {
            return WaitOutcome::StdinClosed;
        }
        let (mut guard, _) = controls
            .conflict_cv
            .wait_timeout(guard, Duration::from_millis(50))
            .unwrap();
        if let Some(choice) = guard.take() {
            return WaitOutcome::Choice(choice);
        }
    }
}

pub fn signal_conflict_choice(
    conflict: &Mutex<Option<ConflictChoice>>,
    cv: &Condvar,
    choice: ConflictChoice,
) {
    if let Ok(mut guard) = conflict.lock() {
        *guard = Some(choice);
    }
    cv.notify_all();
}

unsafe fn get_storage(engine: *mut c_void, user: i32, pipe: i32) -> Result<*mut c_void, String> {
    let getter: unsafe extern "C" fn(*mut c_void, i32, i32) -> *mut c_void =
        unsafe { std::mem::transmute(method(engine, 24)) };
    let storage = unsafe { getter(engine, user, pipe) };
    if storage.is_null() {
        return Err("Remote storage interface unavailable".into());
    }
    Ok(storage)
}

unsafe fn is_cloud_enabled_for_account(storage: *mut c_void) -> bool {
    let f: unsafe extern "C" fn(*mut c_void) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_IS_CLOUD_ENABLED_FOR_ACCOUNT)) };
    unsafe { f(storage) }
}

unsafe fn set_cloud_enabled_for_account(storage: *mut c_void, enabled: bool) {
    let f: unsafe extern "C" fn(*mut c_void, bool) =
        unsafe { std::mem::transmute(method(storage, SLOT_SET_CLOUD_ENABLED_FOR_ACCOUNT)) };
    unsafe { f(storage, enabled) }
}

unsafe fn is_cloud_enabled_for_app(storage: *mut c_void, appid: u32) -> bool {
    let f: unsafe extern "C" fn(*mut c_void, u32) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_IS_CLOUD_ENABLED_FOR_APP)) };
    unsafe { f(storage, appid) }
}

unsafe fn set_cloud_enabled_for_app(storage: *mut c_void, appid: u32, enabled: bool) {
    let f: unsafe extern "C" fn(*mut c_void, u32, bool) =
        unsafe { std::mem::transmute(method(storage, SLOT_SET_CLOUD_ENABLED_FOR_APP)) };
    unsafe { f(storage, appid, enabled) }
}

unsafe fn load_local_file_info_cache(storage: *mut c_void, appid: u32) {
    let f: unsafe extern "C" fn(*mut c_void, u32) =
        unsafe { std::mem::transmute(method(storage, SLOT_LOAD_LOCAL_FILE_INFO_CACHE)) };
    unsafe { f(storage, appid) }
}

unsafe fn evaluate_sync_state(storage: *mut c_void, appid: u32, create_if_missing: bool) {
    let f: unsafe extern "C" fn(*mut c_void, u32, bool) =
        unsafe { std::mem::transmute(method(storage, SLOT_EVALUATE_SYNC_STATE)) };
    unsafe { f(storage, appid, create_if_missing) }
}

unsafe fn get_sync_state(storage: *mut c_void, appid: u32) -> i32 {
    let f: unsafe extern "C" fn(*mut c_void, u32) -> i32 =
        unsafe { std::mem::transmute(method(storage, SLOT_GET_SYNC_STATE)) };
    unsafe { f(storage, appid) }
}

unsafe fn get_conflicting_file_timestamps(storage: *mut c_void, appid: u32) -> (u32, u32) {
    let mut server_ts = 0u32;
    let mut local_ts = 0u32;
    let f: unsafe extern "C" fn(*mut c_void, u32, *mut u32, *mut u32) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_GET_CONFLICTING_FILE_TIMESTAMPS)) };
    let ok = unsafe { f(storage, appid, &mut server_ts, &mut local_ts) };
    if ok { (server_ts, local_ts) } else { (0, 0) }
}

unsafe fn resolve_sync_conflict(storage: *mut c_void, appid: u32, accept_remote: bool) -> bool {
    let f: unsafe extern "C" fn(*mut c_void, u32, bool) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_RESOLVE_SYNC_CONFLICT)) };
    unsafe { f(storage, appid, accept_remote) }
}

unsafe fn synchronize_app(storage: *mut c_void, appid: u32, mode: u32) -> bool {
    let f: unsafe extern "C" fn(*mut c_void, u32, u32, u64) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_SYNCHRONIZE_APP)) };
    unsafe { f(storage, appid, mode, 0) }
}

unsafe fn is_app_sync_in_progress(storage: *mut c_void, appid: u32) -> bool {
    let f: unsafe extern "C" fn(*mut c_void, u32) -> bool =
        unsafe { std::mem::transmute(method(storage, SLOT_IS_APP_SYNC_IN_PROGRESS)) };
    unsafe { f(storage, appid) }
}

unsafe fn run_auto_cloud_on_app_launch(storage: *mut c_void, appid: u32) {
    let f: unsafe extern "C" fn(*mut c_void, u32) =
        unsafe { std::mem::transmute(method(storage, SLOT_RUN_AUTO_CLOUD_ON_APP_LAUNCH)) };
    unsafe { f(storage, appid) }
}

unsafe fn run_auto_cloud_on_app_exit(storage: *mut c_void, appid: u32) {
    let f: unsafe extern "C" fn(*mut c_void, u32) =
        unsafe { std::mem::transmute(method(storage, SLOT_RUN_AUTO_CLOUD_ON_APP_EXIT)) };
    unsafe { f(storage, appid) }
}

unsafe fn run_frame(engine: *mut c_void) {
    let f: unsafe extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(method(engine, 19)) };
    unsafe { f(engine) };
}

/// Steam client pipe + callback queue accessors needed while pumping cloud syncs.
#[derive(Clone, Copy)]
pub struct CallbackPump {
    pub pipe: i32,
    pub get_callback: unsafe extern "C" fn(i32, *mut Callback) -> bool,
    pub free_callback: unsafe extern "C" fn(i32),
}

unsafe fn pump_callbacks(engine: *mut c_void, callbacks: CallbackPump) {
    unsafe { run_frame(engine) };
    let mut callback = Callback {
        user: 0,
        callback: 0,
        parameter: std::ptr::null_mut(),
        parameter_bytes: 0,
    };
    while unsafe { (callbacks.get_callback)(callbacks.pipe, &mut callback) } {
        unsafe { (callbacks.free_callback)(callbacks.pipe) };
    }
}

unsafe fn pump_until_settled(
    storage: *mut c_void,
    appid: u32,
    engine: *mut c_void,
    callbacks: CallbackPump,
    min_duration: Duration,
    max_duration: Duration,
) {
    let started = Instant::now();
    loop {
        unsafe { pump_callbacks(engine, callbacks) };
        let elapsed = started.elapsed();
        let in_progress = unsafe { is_app_sync_in_progress(storage, appid) };
        if elapsed >= max_duration || (elapsed >= min_duration && !in_progress) {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Applies the requested Steam Cloud policy in Valve's `IClientRemoteStorage`.
/// Returns `Ok(true)` if Steam Cloud is enabled for both account and app.
pub fn configure_cloud_for_launch(
    runtime: &LiveRuntime<'_>,
    pipe: i32,
    appid: u32,
    steam_cloud: bool,
) -> Result<bool, String> {
    unsafe {
        let storage = get_storage(runtime.engine, runtime.user, pipe)?;
        set_cloud_enabled_for_account(storage, steam_cloud);
        set_cloud_enabled_for_app(storage, appid, steam_cloud);
        if !steam_cloud {
            if is_cloud_enabled_for_app(storage, appid) {
                return Err("Could not disable Steam Cloud for this launch".into());
            }
            event("cloud_sync_disabled", true, json!({ "appid": appid }));
            return Ok(false);
        }
        let account_enabled = is_cloud_enabled_for_account(storage);
        let app_enabled = is_cloud_enabled_for_app(storage, appid);
        let active = account_enabled && app_enabled;
        event(
            "cloud_sync_configured",
            true,
            json!({
                "appid": appid,
                "account_enabled": account_enabled,
                "app_enabled": app_enabled,
                "active": active,
            }),
        );
        Ok(active)
    }
}

fn drive_sync(
    storage: *mut c_void,
    runtime: &LiveRuntime<'_>,
    callbacks: CallbackPump,
    appid: u32,
    steamid: u64,
    phase: SyncPhase,
) -> Result<PreLaunchOutcome, String> {
    unsafe {
        load_local_file_info_cache(storage, appid);
        evaluate_sync_state(storage, appid, false);
    }
    let started = Instant::now();
    let mut progress = SyncProgress::default();
    let mut last_state: Option<i32> = None;

    loop {
        if runtime.controls.stop.load(Ordering::SeqCst) {
            return Ok(PreLaunchOutcome::Cancelled);
        }
        if started.elapsed() > SYNC_TIMEOUT {
            event(
                "cloud_sync_timeout",
                false,
                json!({ "appid": appid, "phase": phase.as_str(), "last_state": last_state }),
            );
            return Err("Steam Cloud synchronization timed out".into());
        }

        unsafe { pump_callbacks(runtime.engine, callbacks) };
        let state = unsafe { get_sync_state(storage, appid) };
        let in_progress = unsafe { is_app_sync_in_progress(storage, appid) };
        if last_state != Some(state) {
            last_state = Some(state);
            event(
                "cloud_sync_state",
                true,
                json!({
                    "appid": appid,
                    "phase": phase.as_str(),
                    "state": state,
                    "in_progress": in_progress,
                }),
            );
        }

        match progress.decide(state, in_progress, started.elapsed() >= UNKNOWN_STATE_GRACE) {
            SyncAction::Complete => return Ok(PreLaunchOutcome::Proceed),
            SyncAction::Wait => {
                std::thread::sleep(Duration::from_millis(50));
            }
            SyncAction::Evaluate => {
                unsafe { evaluate_sync_state(storage, appid, false) };
                std::thread::sleep(Duration::from_millis(50));
            }
            SyncAction::Synchronize(mode) => {
                let started_sync = unsafe { synchronize_app(storage, appid, mode) };
                event(
                    "cloud_sync_started",
                    started_sync,
                    json!({ "appid": appid, "phase": phase.as_str(), "mode": mode }),
                );
                if !started_sync {
                    progress.issued_mode = None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            SyncAction::ResolveConflict => {
                let (server_ts, local_ts) =
                    unsafe { get_conflicting_file_timestamps(storage, appid) };
                live_status(appid, "cloud_conflict", Some(steamid), None);
                emit_live_conflict(appid, phase, server_ts, local_ts);
                let outcome = wait_conflict_choice(&runtime.controls, || unsafe {
                    pump_callbacks(runtime.engine, callbacks);
                });
                match outcome {
                    WaitOutcome::Choice(ConflictChoice::Cloud) => {
                        let resolved = unsafe { resolve_sync_conflict(storage, appid, true) };
                        event(
                            "cloud_conflict_resolved",
                            resolved,
                            json!({ "appid": appid, "phase": phase.as_str(), "choice": "cloud" }),
                        );
                        live_status(appid, "syncing", Some(steamid), None);
                        progress.reset_after_conflict_resolution();
                    }
                    WaitOutcome::Choice(ConflictChoice::Local) => {
                        let resolved = unsafe { resolve_sync_conflict(storage, appid, false) };
                        event(
                            "cloud_conflict_resolved",
                            resolved,
                            json!({ "appid": appid, "phase": phase.as_str(), "choice": "local" }),
                        );
                        live_status(appid, "syncing", Some(steamid), None);
                        progress.reset_after_conflict_resolution();
                    }
                    WaitOutcome::Choice(ConflictChoice::Cancel)
                    | WaitOutcome::Stopped
                    | WaitOutcome::StdinClosed => {
                        event(
                            "cloud_conflict_cancelled",
                            true,
                            json!({ "appid": appid, "phase": phase.as_str() }),
                        );
                        return Ok(PreLaunchOutcome::Cancelled);
                    }
                }
            }
        }
    }
}

fn emit_live_conflict(appid: u32, phase: SyncPhase, server_timestamp: u32, local_timestamp: u32) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stdout(),
        "SKINOS_LIVE {}",
        json!({
            "event": "cloud_conflict",
            "payload": {
                "appid": appid,
                "phase": phase.as_str(),
                "server_timestamp": server_timestamp,
                "local_timestamp": local_timestamp,
            }
        })
    );
    let _ = std::io::stdout().flush();
}

/// Synchronizes Steam Cloud saves and applies Auto-Cloud launch rules before starting the game.
pub fn prepare_before_launch(
    runtime: &LiveRuntime<'_>,
    callbacks: CallbackPump,
    appid: u32,
    steamid: u64,
    cloud_active: bool,
) -> Result<PreLaunchOutcome, String> {
    if !cloud_active {
        return Ok(PreLaunchOutcome::Proceed);
    }
    let storage = unsafe { get_storage(runtime.engine, runtime.user, callbacks.pipe)? };
    live_status(appid, "syncing", Some(steamid), None);
    let outcome = drive_sync(
        storage,
        runtime,
        callbacks,
        appid,
        steamid,
        SyncPhase::PreLaunch,
    )?;
    if outcome == PreLaunchOutcome::Cancelled {
        live_status(appid, "exited", Some(steamid), Some("cancelled"));
        return Ok(PreLaunchOutcome::Cancelled);
    }
    unsafe {
        run_auto_cloud_on_app_launch(storage, appid);
        pump_until_settled(
            storage,
            appid,
            runtime.engine,
            callbacks,
            POST_AUTO_CLOUD_PUMP,
            Duration::from_secs(10),
        );
    }
    event(
        "cloud_sync_complete",
        true,
        json!({ "appid": appid, "phase": SyncPhase::PreLaunch.as_str() }),
    );
    Ok(PreLaunchOutcome::Proceed)
}

/// Runs Auto-Cloud exit rules and uploads modified Steam Cloud saves after the game exits.
pub fn sync_after_exit(
    runtime: &LiveRuntime<'_>,
    callbacks: CallbackPump,
    appid: u32,
    steamid: u64,
    cloud_active: bool,
) -> Result<(), String> {
    if !cloud_active {
        return Ok(());
    }
    let storage = unsafe { get_storage(runtime.engine, runtime.user, callbacks.pipe)? };
    live_status(appid, "syncing", Some(steamid), None);
    unsafe {
        run_auto_cloud_on_app_exit(storage, appid);
        pump_until_settled(
            storage,
            appid,
            runtime.engine,
            callbacks,
            POST_AUTO_CLOUD_PUMP,
            Duration::from_secs(10),
        );
    }
    let _ = drive_sync(
        storage,
        runtime,
        callbacks,
        appid,
        steamid,
        SyncPhase::PostExit,
    )?;
    event(
        "cloud_sync_complete",
        true,
        json!({ "appid": appid, "phase": SyncPhase::PostExit.as_str() }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_progress_maps_steam_states_and_guards_repeat_sync_calls() {
        let mut progress = SyncProgress::default();
        assert_eq!(progress.decide(0, false, false), SyncAction::Complete);
        assert_eq!(progress.decide(2, false, false), SyncAction::Complete);

        assert_eq!(progress.decide(1, false, false), SyncAction::Evaluate);
        assert_eq!(progress.decide(1, false, false), SyncAction::Wait);
        assert_eq!(progress.decide(1, false, true), SyncAction::Complete);

        let mut progress = SyncProgress::default();
        assert_eq!(
            progress.decide(4, false, false),
            SyncAction::Synchronize(SYNC_MODE_DOWNLOAD)
        );
        // Same mode before InProgress starts simply waits instead of spamming SynchronizeApp.
        assert_eq!(progress.decide(4, false, false), SyncAction::Wait);
        assert_eq!(progress.decide(3, true, false), SyncAction::Wait);
        // If state returned to unsynced after InProgress settled, re-evaluate once.
        assert_eq!(
            progress.decide(5, false, false),
            SyncAction::Synchronize(SYNC_MODE_UPLOAD)
        );
        assert_eq!(progress.decide(3, true, false), SyncAction::Wait);
        assert_eq!(progress.decide(5, false, false), SyncAction::Evaluate);
        assert_eq!(progress.decide(2, false, false), SyncAction::Complete);
    }

    #[test]
    fn sync_progress_requests_user_decision_on_conflict_and_resets() {
        let mut progress = SyncProgress::default();
        assert_eq!(
            progress.decide(7, false, false),
            SyncAction::ResolveConflict
        );
        progress.reset_after_conflict_resolution();
        assert_eq!(
            progress.decide(6, false, false),
            SyncAction::Synchronize(SYNC_MODE_BIDIRECTIONAL)
        );
        assert_eq!(ConflictChoice::parse("cloud"), Some(ConflictChoice::Cloud));
        assert_eq!(ConflictChoice::parse("local"), Some(ConflictChoice::Local));
        assert_eq!(
            ConflictChoice::parse("cancel"),
            Some(ConflictChoice::Cancel)
        );
        assert_eq!(ConflictChoice::parse("bad"), None);
    }

    #[test]
    fn wait_conflict_choice_reacts_to_choice_stop_and_stdin_close() {
        let controls = RuntimeControls::default();
        signal_conflict_choice(
            &controls.conflict,
            &controls.conflict_cv,
            ConflictChoice::Cloud,
        );
        assert_eq!(
            wait_conflict_choice(&controls, || {}),
            WaitOutcome::Choice(ConflictChoice::Cloud)
        );
        // Second call sees consumed choice and observes stop/eof cleanly.
        controls.stop.store(true, Ordering::SeqCst);
        assert_eq!(wait_conflict_choice(&controls, || {}), WaitOutcome::Stopped);

        let closed = RuntimeControls::default();
        closed.stdin_closed.store(true, Ordering::SeqCst);
        assert_eq!(
            wait_conflict_choice(&closed, || {}),
            WaitOutcome::StdinClosed
        );
    }
}
