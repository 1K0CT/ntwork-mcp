//! DbgEng KDNET session used by the isolated `ntwork-kd-worker` process.
//!
//! The engine thread is the only thread that calls DbgEng. The worker command
//! loop talks to it through a small command channel, while `State`, `Break`
//! and `WaitEvent` use the shared state/condition variable so that waiting for
//! a debug event never interrupts the kernel.

use std::ffi::{CString, c_void};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libloading::Library;
use windows::Win32::System::Diagnostics::Debug::EXCEPTION_RECORD64;
use windows::Win32::System::Diagnostics::Debug::Extensions::{
    DEBUG_ATTACH_KERNEL_CONNECTION, DEBUG_BREAKPOINT_CODE, DEBUG_BREAKPOINT_DEFERRED,
    DEBUG_BREAKPOINT_ENABLED, DEBUG_BREAKPOINT_ONE_SHOT, DEBUG_CES_EXECUTION_STATUS,
    DEBUG_END_ACTIVE_DETACH, DEBUG_ENGOPT_INITIAL_BREAK, DEBUG_EVENT_BREAKPOINT,
    DEBUG_EVENT_CHANGE_ENGINE_STATE, DEBUG_EVENT_EXCEPTION, DEBUG_EVENT_SESSION_STATUS,
    DEBUG_EVENT_SYSTEM_ERROR, DEBUG_EXECUTE_DEFAULT, DEBUG_INTERRUPT_ACTIVE,
    DEBUG_OUTCTL_THIS_CLIENT, DEBUG_STATUS_MASK, DEBUG_WAIT_DEFAULT, IDebugBreakpoint,
    IDebugBreakpoint3, IDebugClient5, IDebugControl, IDebugEventCallbacks,
    IDebugEventCallbacks_Impl, IDebugOutputCallbacks, IDebugOutputCallbacks_Impl, IDebugSymbols3,
};
use windows::core::{HRESULT, Interface, PCSTR, Ref, implement};

use super::protocol::{
    BreakpointInfo, ConnectConfig, DEBUG_STATUS_BREAK, DEBUG_STATUS_GO, DEBUG_STATUS_NO_DEBUGGEE,
    KdState, blocked_command,
};

const INFINITE: u32 = 0xffff_ffff;
const EVENT_INTEREST: u32 = DEBUG_EVENT_BREAKPOINT
    | DEBUG_EVENT_EXCEPTION
    | DEBUG_EVENT_SYSTEM_ERROR
    | DEBUG_EVENT_SESSION_STATUS
    | DEBUG_EVENT_CHANGE_ENGINE_STATE;

type DebugCreateFn =
    unsafe extern "system" fn(*const windows::core::GUID, *mut *mut c_void) -> HRESULT;
type Reply = Sender<Result<serde_json::Value, String>>;

#[derive(Clone)]
struct ControlHandle(IDebugControl);

impl ControlHandle {
    fn interrupt_active(&self) {
        // SetInterrupt is the one DbgEng call documented as safe off-thread.
        unsafe {
            let _ = self.0.SetInterrupt(DEBUG_INTERRUPT_ACTIVE);
        }
    }
}

// DbgEng explicitly documents IDebugControl::SetInterrupt as callable from any
// thread. All other DbgEng calls stay on the engine thread.
unsafe impl Send for ControlHandle {}
unsafe impl Sync for ControlHandle {}

struct SharedInner {
    state: KdState,
    event_seq: u64,
    control: Option<ControlHandle>,
    output: String,
}

struct Shared {
    inner: Mutex<SharedInner>,
    cv: Condvar,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SharedInner {
                state: KdState::disconnected(),
                event_seq: 0,
                control: None,
                output: String::new(),
            }),
            cv: Condvar::new(),
        })
    }

    fn snapshot(&self) -> KdState {
        self.inner.lock().unwrap().state.clone()
    }

    fn control(&self) -> Option<IDebugControl> {
        self.inner
            .lock()
            .unwrap()
            .control
            .as_ref()
            .map(|c| c.0.clone())
    }

    fn set_control(&self, control: Option<IDebugControl>) {
        self.inner.lock().unwrap().control = control.map(ControlHandle);
    }

    fn set_connected(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.connected = true;
        inner.state.session_lost = false;
        self.cv.notify_all();
    }

    fn set_status(&self, status: u32) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.update_status(status);
        if status == DEBUG_STATUS_NO_DEBUGGEE {
            inner.state.connected = false;
        }
        self.cv.notify_all();
    }

    fn set_lost(&self, reason: impl Into<String>) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.connected = false;
        inner.state.session_lost = true;
        inner.state.frozen = false;
        inner
            .state
            .update_status(super::protocol::DEBUG_STATUS_NO_DEBUGGEE);
        inner.state.break_reason = None;
        inner.state.last_event = Some(reason.into());
        self.cv.notify_all();
    }

    fn record_event(&self, reason: String) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.update_status(DEBUG_STATUS_BREAK);
        inner.state.last_event = Some(reason.clone());
        inner.state.break_reason = Some(reason);
        inner.event_seq += 1;
        self.cv.notify_all();
    }

    fn event_seq(&self) -> u64 {
        self.inner.lock().unwrap().event_seq
    }

    fn set_extensions(&self, extensions: Vec<String>, warnings: Vec<String>) {
        let mut inner = self.inner.lock().unwrap();
        inner.state.extensions = extensions;
        inner.state.warnings = warnings;
    }

    fn clear_output(&self) {
        self.inner.lock().unwrap().output.clear();
    }

    fn take_output(&self) -> String {
        std::mem::take(&mut self.inner.lock().unwrap().output)
    }

    fn push_output(&self, text: &str) {
        self.inner.lock().unwrap().output.push_str(text);
    }

    fn breakpoints_changed(&self, count: usize) {
        self.inner.lock().unwrap().state.breakpoints = count;
    }

    fn wait_for_frozen(&self, timeout: Duration) -> KdState {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap();
        while !inner.state.session_lost && !inner.state.frozen {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .unwrap();
            inner = guard;
        }
        inner.state.clone()
    }

    /// Wait until a new event is attributed, even if the target was already
    /// stopped when this was called. Used after SetInterrupt so a break result
    /// carries the break-in event rather than the previous breakpoint's details.
    fn wait_for_new_event(&self, start_seq: u64, timeout: Duration) -> KdState {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap();
        loop {
            if inner.state.session_lost || inner.event_seq > start_seq {
                return inner.state.clone();
            }
            let now = Instant::now();
            if now >= deadline {
                return inner.state.clone();
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .unwrap();
            inner = guard;
        }
    }

    fn wait_for_event(&self, timeout: Duration) -> (KdState, bool) {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap();
        let start_seq = inner.event_seq;
        // Already stopped: report the stop that is held now, without waiting for a
        // new one. Otherwise wait for the engine thread to finish attributing a
        // fresh event; a callback that has set the status but not yet recorded the
        // description must not make this return stale details.
        if inner.state.frozen || inner.state.session_lost {
            return (inner.state.clone(), false);
        }
        loop {
            if inner.state.session_lost || inner.event_seq > start_seq {
                return (inner.state.clone(), false);
            }
            let now = Instant::now();
            if now >= deadline {
                return (inner.state.clone(), true);
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline.saturating_duration_since(now))
                .unwrap();
            inner = guard;
        }
    }
}

#[implement(IDebugOutputCallbacks)]
struct OutputCallback {
    shared: Arc<Shared>,
}

impl IDebugOutputCallbacks_Impl for OutputCallback_Impl {
    fn Output(&self, _mask: u32, text: &PCSTR) -> windows::core::Result<()> {
        let bytes = unsafe { text.as_bytes() };
        let s = std::str::from_utf8(bytes).unwrap_or_default();
        self.shared.push_output(s);
        Ok(())
    }
}

#[implement(IDebugEventCallbacks)]
struct EventCallbacks {
    shared: Arc<Shared>,
}

fn event_status(status: u32) -> windows::core::Result<()> {
    // DbgEng event callbacks return DEBUG_STATUS values in the method HRESULT.
    // The windows crate's generated shim maps a Result's Ok to S_OK (status 0) and
    // an Err to its stored HRESULT, so any nonzero status travels as an Err even
    // though it is a success code. Returning 0 as Ok keeps the common path clear.
    if status == super::protocol::DEBUG_STATUS_NO_CHANGE {
        Ok(())
    } else {
        Err(windows::core::Error::from_hresult(HRESULT(status as i32)))
    }
}

impl IDebugEventCallbacks_Impl for EventCallbacks_Impl {
    fn GetInterestMask(&self) -> windows::core::Result<u32> {
        Ok(EVENT_INTEREST)
    }

    fn Breakpoint(&self, bp: Ref<IDebugBreakpoint>) -> windows::core::Result<()> {
        let mut reason = "Breakpoint hit".to_string();
        if let Some(bp) = bp.as_ref() {
            let id = unsafe { bp.GetId() }.unwrap_or(u32::MAX);
            let offset = unsafe { bp.GetOffset() }.unwrap_or(0);
            reason = if offset != 0 {
                format!("Breakpoint {id} hit at 0x{offset:X}")
            } else {
                format!("Breakpoint {id} hit")
            };
        }
        if cfg!(debug_assertions) {
            eprintln!("kd-worker: callback breakpoint: {reason}");
        }
        self.shared.record_event(reason);
        event_status(DEBUG_STATUS_BREAK)
    }

    fn Exception(
        &self,
        exception: *const EXCEPTION_RECORD64,
        firstchance: u32,
    ) -> windows::core::Result<()> {
        if firstchance != 0 {
            // Kernel first-chance exceptions are routine. Leave the engine's
            // default handling in place; DEBUG_ENGOPT_INITIAL_BREAK still stops
            // the first event, and an explicit break-in is delivered as a stop.
            if cfg!(debug_assertions)
                && !exception.is_null()
                && unsafe { (*exception).ExceptionCode.0 as u32 } == 0x8000_0003
            {
                eprintln!("kd-worker: callback first-chance break instruction");
            }
            Ok(())
        } else {
            let (code, address) = if exception.is_null() {
                (0, 0)
            } else {
                let record = unsafe { &*exception };
                (record.ExceptionCode.0 as u32, record.ExceptionAddress)
            };
            self.shared.record_event(format!(
                "Exception 0x{code:08X} at 0x{address:X} (second chance)"
            ));
            event_status(DEBUG_STATUS_BREAK)
        }
    }

    fn CreateThread(
        &self,
        _handle: u64,
        _dataoffset: u64,
        _startoffset: u64,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn ExitThread(&self, _exitcode: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn CreateProcessA(
        &self,
        _imagefilehandle: u64,
        _handle: u64,
        _baseoffset: u64,
        _modulesize: u32,
        _modulename: &PCSTR,
        _imagename: &PCSTR,
        _checksum: u32,
        _timedatestamp: u32,
        _initialthreadhandle: u64,
        _threaddataoffset: u64,
        _startoffset: u64,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn ExitProcess(&self, _exitcode: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn LoadModule(
        &self,
        _imagefilehandle: u64,
        _baseoffset: u64,
        _modulesize: u32,
        _modulename: &PCSTR,
        _imagename: &PCSTR,
        _checksum: u32,
        _timedatestamp: u32,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn UnloadModule(&self, _imagebasename: &PCSTR, _baseoffset: u64) -> windows::core::Result<()> {
        Ok(())
    }

    fn SystemError(&self, error: u32, level: u32) -> windows::core::Result<()> {
        self.shared
            .record_event(format!("System error 0x{error:08X} (level {level})"));
        event_status(DEBUG_STATUS_BREAK)
    }

    fn SessionStatus(&self, status: u32) -> windows::core::Result<()> {
        // Session end/status changes are also detected by WaitForEvent errors.
        if status != 0 {
            // DEBUG_SESSION_END_SESSION_ACTIVE_DETACH and friends are nonzero.
        }
        Ok(())
    }

    fn ChangeDebuggeeState(&self, _flags: u32, _argument: u64) -> windows::core::Result<()> {
        Ok(())
    }

    fn ChangeEngineState(&self, flags: u32, argument: u64) -> windows::core::Result<()> {
        if flags & DEBUG_CES_EXECUTION_STATUS != 0 {
            if cfg!(debug_assertions) {
                eprintln!("kd-worker: ChangeEngineState status={argument:#x}");
            }
            self.shared.set_status(argument as u32);
        }
        Ok(())
    }

    fn ChangeSymbolState(&self, _flags: u32, _argument: u64) -> windows::core::Result<()> {
        Ok(())
    }
}

struct Session {
    client: IDebugClient5,
    control: IDebugControl,
    _output: IDebugOutputCallbacks,
    _events: IDebugEventCallbacks,
    // Keep the loaded engine DLL alive for the lifetime of the session.
    _library: Library,
}

enum EngineCommand {
    Connect(ConnectConfig, Reply),
    Execute(String, Reply),
    Continue(Reply),
    Step(String, Reply),
    SetBreakpoint {
        target: String,
        command: Option<String>,
        one_shot: bool,
        reply: Reply,
    },
    ListBreakpoints(Reply),
    DeleteBreakpoint(u32, Reply),
    SetBreakpointEnabled(u32, bool, Reply),
    Disconnect(Reply),
    Shutdown(Reply),
}

struct EngineRequest {
    command: EngineCommand,
}

pub struct EngineHandle {
    shared: Arc<Shared>,
    tx: Sender<EngineRequest>,
    join: Option<JoinHandle<()>>,
}

impl EngineHandle {
    pub fn spawn() -> Self {
        let shared = Shared::new();
        let (tx, rx) = mpsc::channel();
        let engine_shared = shared.clone();
        let join = thread::Builder::new()
            .name("ntwork-kd-engine".to_string())
            .spawn(move || engine_loop(rx, engine_shared))
            .expect("failed to start KD engine thread");
        Self {
            shared,
            tx,
            join: Some(join),
        }
    }

    pub fn state(&self) -> KdState {
        self.shared.snapshot()
    }

    pub fn connect(&self, cfg: ConnectConfig, timeout: Duration) -> Result<KdState, String> {
        let value = self.request(|reply| EngineCommand::Connect(cfg, reply), timeout)?;
        serde_json::from_value(value).map_err(|err| format!("invalid worker state: {err}"))
    }

    pub fn execute(&self, command: &str, timeout: Duration) -> Result<String, String> {
        if let Some(blocked) = blocked_command(command) {
            return Err(format!(
                "BLOCKED: '{blocked}' changes execution state; use kd_control instead."
            ));
        }
        let value = self.request(
            |reply| EngineCommand::Execute(command.to_string(), reply),
            timeout,
        )?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn continue_execution(&self, timeout: Duration) -> Result<KdState, String> {
        let value = self.request(EngineCommand::Continue, timeout)?;
        serde_json::from_value(value).map_err(|err| format!("invalid worker state: {err}"))
    }

    pub fn step(&self, mode: &str, timeout: Duration) -> Result<KdState, String> {
        let value = self.request(
            |reply| EngineCommand::Step(mode.to_string(), reply),
            timeout,
        )?;
        serde_json::from_value(value).map_err(|err| format!("invalid worker state: {err}"))
    }

    pub fn set_breakpoint(
        &self,
        target: &str,
        command: Option<String>,
        one_shot: bool,
        timeout: Duration,
    ) -> Result<BreakpointInfo, String> {
        let value = self.request(
            |reply| EngineCommand::SetBreakpoint {
                target: target.to_string(),
                command,
                one_shot,
                reply,
            },
            timeout,
        )?;
        serde_json::from_value(value).map_err(|err| format!("invalid breakpoint: {err}"))
    }

    pub fn list_breakpoints(&self, timeout: Duration) -> Result<Vec<BreakpointInfo>, String> {
        let value = self.request(EngineCommand::ListBreakpoints, timeout)?;
        serde_json::from_value(value).map_err(|err| format!("invalid breakpoints: {err}"))
    }

    pub fn delete_breakpoint(&self, id: u32, timeout: Duration) -> Result<(), String> {
        self.request(|reply| EngineCommand::DeleteBreakpoint(id, reply), timeout)?;
        Ok(())
    }

    pub fn set_breakpoint_enabled(
        &self,
        id: u32,
        enabled: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        self.request(
            |reply| EngineCommand::SetBreakpointEnabled(id, enabled, reply),
            timeout,
        )?;
        Ok(())
    }

    pub fn break_execution(&self, timeout: Duration) -> Result<KdState, String> {
        let state = self.shared.snapshot();
        if !state.connected {
            return Err("Kernel debugger is not connected.".to_string());
        }
        if state.frozen {
            return Ok(state);
        }
        let start_seq = self.shared.event_seq();
        let control = self
            .shared
            .control()
            .ok_or_else(|| "DbgEng control is not available.".to_string())?;
        unsafe {
            control
                .SetInterrupt(DEBUG_INTERRUPT_ACTIVE)
                .map_err(|err| format!("SetInterrupt failed: {err}"))?;
        }
        let state = self.shared.wait_for_frozen(timeout);
        if state.frozen {
            // SetInterrupt can return before the engine thread has described the
            // stop. Give it a short moment so a break result does not repeat the
            // previous breakpoint's event.
            let remaining = timeout.min(Duration::from_secs(2));
            Ok(self.shared.wait_for_new_event(start_seq, remaining))
        } else if state.session_lost {
            Err("Kernel debug session was lost while breaking.".to_string())
        } else {
            Err(format!(
                "Target did not break within {}s. The target may be non-interruptible; \
                 call kd_wait_for_event or inspect the VM.",
                timeout.as_secs()
            ))
        }
    }

    pub fn wait_event(&self, timeout: Duration) -> (KdState, bool) {
        self.shared.wait_for_event(timeout)
    }

    pub fn disconnect(&mut self, timeout: Duration) -> Result<KdState, String> {
        if !self.shared.snapshot().connected {
            let _ = self.request(EngineCommand::Shutdown, timeout);
            self.finish();
            return Ok(KdState::disconnected());
        }
        // Break first so the engine thread can process the detach request.
        let _ = self.break_execution(Duration::from_secs(5));
        let state = self.request(EngineCommand::Disconnect, timeout);
        self.finish();
        match state {
            Ok(value) => {
                Ok(serde_json::from_value(value).unwrap_or_else(|_| KdState::disconnected()))
            }
            Err(err) => Err(err),
        }
    }

    pub fn shutdown(&mut self) {
        if self.shared.snapshot().connected {
            let _ = self.break_execution(Duration::from_secs(3));
        }
        let _ = self.request(EngineCommand::Shutdown, Duration::from_secs(3));
        // The worker process exits after its command loop; do not block on a
        // potentially wedged KDNET wait here. The parent kills the worker if
        // the graceful request cannot complete.
    }

    fn finish(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    fn request<F>(&self, build: F, timeout: Duration) -> Result<serde_json::Value, String>
    where
        F: FnOnce(Sender<Result<serde_json::Value, String>>) -> EngineCommand,
    {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(EngineRequest {
                command: build(reply_tx),
            })
            .map_err(|_| "KD engine thread is not running.".to_string())?;
        reply_rx
            .recv_timeout(timeout)
            .map_err(|_| format!("KD request timed out after {}s.", timeout.as_secs()))?
    }
}

fn engine_loop(rx: Receiver<EngineRequest>, shared: Arc<Shared>) {
    let mut session: Option<Session> = None;
    loop {
        if let Some(current) = session.as_ref() {
            let state = shared.snapshot();
            if state.session_lost {
                shared.set_control(None);
                session = None;
                continue;
            }
            if state.connected && !state.frozen {
                if let Err(reason) = wait_for_native_event(current, &shared) {
                    // The transport may still be usable enough to detach and
                    // resume the target. Never leave a broken-in kernel frozen
                    // merely because the engine reported an event error.
                    end_session(current, &shared);
                    shared.set_lost(reason);
                    session = None;
                }
                continue;
            }
        }

        let request = if session.is_some() {
            rx.recv_timeout(Duration::from_millis(100))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let request = match request {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        match request.command {
            EngineCommand::Connect(cfg, reply) => {
                if session.is_some() {
                    let _ = reply.send(Err("Already connected.".to_string()));
                    continue;
                }
                match connect_session(&cfg, &shared) {
                    Ok(new_session) => {
                        shared.set_connected();
                        let state = shared.snapshot();
                        session = Some(new_session);
                        let _ = reply.send(Ok(serde_json::to_value(state).unwrap_or_default()));
                    }
                    Err(err) => {
                        shared.set_lost(err.clone());
                        let _ = reply.send(Err(err));
                    }
                }
            }
            EngineCommand::Disconnect(reply) => {
                if let Some(current) = session.as_ref() {
                    end_session(current, &shared);
                }
                shared.set_control(None);
                shared.set_lost("Disconnected");
                let _ = reply.send(Ok(serde_json::to_value(KdState::disconnected()).unwrap()));
                break;
            }
            EngineCommand::Shutdown(reply) => {
                if let Some(current) = session.as_ref() {
                    end_session(current, &shared);
                }
                shared.set_control(None);
                let _ = reply.send(Ok(serde_json::Value::Null));
                break;
            }
            other => {
                let Some(current) = session.as_mut() else {
                    send_engine_error(other, "Kernel debugger is not connected.");
                    continue;
                };
                handle_engine_command(current, other, &shared);
            }
        }
    }
}

fn send_engine_error(command: EngineCommand, message: &str) {
    let reply = match command {
        EngineCommand::Execute(_, reply)
        | EngineCommand::Continue(reply)
        | EngineCommand::Step(_, reply)
        | EngineCommand::ListBreakpoints(reply)
        | EngineCommand::DeleteBreakpoint(_, reply)
        | EngineCommand::SetBreakpointEnabled(_, _, reply)
        | EngineCommand::SetBreakpoint { reply, .. }
        | EngineCommand::Connect(_, reply)
        | EngineCommand::Disconnect(reply)
        | EngineCommand::Shutdown(reply) => reply,
    };
    let _ = reply.send(Err(message.to_string()));
}

fn handle_engine_command(current: &mut Session, command: EngineCommand, shared: &Arc<Shared>) {
    match command {
        EngineCommand::Execute(command, reply) => {
            if !shared.snapshot().frozen {
                let _ = reply.send(Err(
                    "Target is running. Call kd_control break first.".to_string()
                ));
                return;
            }
            shared.clear_output();
            let result = execute(&current.control, &command);
            let _ = unsafe { current.client.FlushCallbacks() };
            let output = shared.take_output();
            match result {
                Ok(()) => {
                    let _ =
                        reply.send(Ok(serde_json::Value::String(if output.trim().is_empty() {
                            "(no output)".to_string()
                        } else {
                            output
                        })));
                }
                Err(err) => {
                    let _ = reply.send(Err(format!("{err}; output: {}", output.trim())));
                }
            }
        }
        EngineCommand::Continue(reply) => {
            if !shared.snapshot().frozen {
                let _ = reply.send(Err("Target is already running.".to_string()));
                return;
            }
            match unsafe {
                current
                    .control
                    .SetExecutionStatus(super::protocol::DEBUG_STATUS_GO)
            } {
                Ok(()) => {
                    shared.set_status(super::protocol::DEBUG_STATUS_GO);
                    let _ = reply.send(Ok(serde_json::to_value(shared.snapshot()).unwrap()));
                }
                Err(err) => {
                    let _ = reply.send(Err(format!("SetExecutionStatus(GO) failed: {err}")));
                }
            }
        }
        EngineCommand::Step(mode, reply) => {
            if !shared.snapshot().frozen {
                let _ = reply.send(Err(
                    "Target is running. Call kd_control break first.".to_string()
                ));
                return;
            }
            let status = if mode.eq_ignore_ascii_case("into") {
                super::protocol::DEBUG_STATUS_STEP_INTO
            } else {
                super::protocol::DEBUG_STATUS_STEP_OVER
            };
            if let Err(err) = unsafe { current.control.SetExecutionStatus(status) } {
                let _ = reply.send(Err(format!("SetExecutionStatus(step) failed: {err}")));
                return;
            }
            shared.set_status(status);
            let result = wait_for_native_event(current, shared);
            match result {
                Ok(()) => {
                    let _ = reply.send(Ok(serde_json::to_value(shared.snapshot()).unwrap()));
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                }
            }
        }
        EngineCommand::SetBreakpoint {
            target,
            command,
            one_shot,
            reply,
        } => {
            if !shared.snapshot().frozen {
                let _ = reply.send(Err(
                    "Target is running. Break before setting a breakpoint.".to_string()
                ));
                return;
            }
            match create_breakpoint(current, &target, command, one_shot, shared) {
                Ok(info) => {
                    let _ = reply.send(Ok(serde_json::to_value(info).unwrap()));
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                }
            }
        }
        EngineCommand::ListBreakpoints(reply) => match list_breakpoints(current, shared) {
            Ok(list) => {
                let _ = reply.send(Ok(serde_json::to_value(list).unwrap()));
            }
            Err(err) => {
                let _ = reply.send(Err(err));
            }
        },
        EngineCommand::DeleteBreakpoint(id, reply) => {
            let result = (|| -> Result<(), String> {
                let bp = unsafe { current.control.GetBreakpointById(id) }
                    .map_err(|err| format!("Breakpoint {id} not found: {err}"))?;
                unsafe { current.control.RemoveBreakpoint(&bp) }
                    .map_err(|err| format!("RemoveBreakpoint failed: {err}"))?;
                let count = unsafe { current.control.GetNumberBreakpoints() }.unwrap_or(0) as usize;
                shared.breakpoints_changed(count);
                Ok(())
            })();
            let _ = reply.send(result.map(|_| serde_json::Value::Null));
        }
        EngineCommand::SetBreakpointEnabled(id, enabled, reply) => {
            let result = (|| -> Result<(), String> {
                let bp: IDebugBreakpoint3 = unsafe { current.control.GetBreakpointById(id) }
                    .map_err(|err| format!("Breakpoint {id} not found: {err}"))?
                    .cast()
                    .map_err(|err| format!("Breakpoint interface: {err}"))?;
                let mut flags =
                    unsafe { bp.GetFlags() }.map_err(|err| format!("GetFlags failed: {err}"))?;
                if enabled {
                    flags |= DEBUG_BREAKPOINT_ENABLED;
                } else {
                    flags &= !DEBUG_BREAKPOINT_ENABLED;
                }
                unsafe { bp.SetFlags(flags) }.map_err(|err| format!("SetFlags failed: {err}"))?;
                Ok(())
            })();
            let _ = reply.send(result.map(|_| serde_json::Value::Null));
        }
        EngineCommand::Connect(_, reply) => {
            let _ = reply.send(Err("Already connected.".to_string()));
        }
        EngineCommand::Disconnect(reply) | EngineCommand::Shutdown(reply) => {
            let _ = reply.send(Err(
                "Session command reached the command handler.".to_string()
            ));
        }
    }
}

fn connect_session(cfg: &ConnectConfig, shared: &Arc<Shared>) -> Result<Session, String> {
    let root = PathBuf::from(cfg.engine_path.trim());
    if cfg.engine_path.trim().is_empty() {
        return Err(
            "KernelDebug:EnginePath is not configured. Point it at the debugger root that \
             contains dbgeng.dll, winext\\, and winxp\\."
                .to_string(),
        );
    }
    let dll = root.join("dbgeng.dll");
    if !dll.is_file() {
        return Err(format!(
            "dbgeng.dll was not found at '{}'. Set KernelDebug:EnginePath to the debugger root.",
            dll.display()
        ));
    }

    // Let dbgeng.dll find DbgModel.dll/dbghelp.dll and the extension DLLs from
    // the selected debugger root.
    set_dll_directory(&root);

    let library = unsafe {
        Library::new(&dll).map_err(|err| format!("Cannot load '{}': {err}", dll.display()))?
    };
    let debug_create: libloading::Symbol<'_, DebugCreateFn> = unsafe {
        library
            .get(b"DebugCreate\0")
            .map_err(|err| format!("dbgeng.dll has no DebugCreate: {err}"))?
    };
    let mut raw_client: *mut c_void = null_mut();
    let hr = unsafe { debug_create(&<IDebugClient5 as Interface>::IID, &mut raw_client) };
    if hr.is_err() {
        return Err(format!("DebugCreate failed: {}", hr_message(hr)));
    }
    let client = unsafe { IDebugClient5::from_raw(raw_client) };
    let control: IDebugControl = client
        .cast()
        .map_err(|err| format!("IDebugControl is unavailable: {err}"))?;

    let output = OutputCallback {
        shared: shared.clone(),
    };
    let output_iface: IDebugOutputCallbacks = output.into();
    unsafe {
        client
            .SetOutputCallbacks(&output_iface)
            .map_err(|err| format!("SetOutputCallbacks failed: {err}"))?;
    }
    let events = EventCallbacks {
        shared: shared.clone(),
    };
    let events_iface: IDebugEventCallbacks = events.into();
    unsafe {
        client
            .SetEventCallbacks(&events_iface)
            .map_err(|err| format!("SetEventCallbacks failed: {err}"))?;
    }

    unsafe {
        control
            .SetEngineOptions(DEBUG_ENGOPT_INITIAL_BREAK)
            .map_err(|err| format!("SetEngineOptions failed: {err}"))?;
    }
    let symbol_path = if cfg.symbol_path.trim().is_empty() {
        r"srv*C:\ProgramData\Dbg\sym*https://msdl.microsoft.com/download/symbols"
    } else {
        cfg.symbol_path.trim()
    };
    let symbols: IDebugSymbols3 = client
        .cast()
        .map_err(|err| format!("IDebugSymbols3 is unavailable: {err}"))?;
    if let Ok(path) = CString::new(symbol_path) {
        unsafe {
            symbols
                .SetSymbolPath(PCSTR::from_raw(path.as_ptr() as *const u8))
                .map_err(|err| format!("SetSymbolPath failed: {err}"))?;
        }
    }

    let extension_path = if cfg.extension_path.trim().is_empty() {
        format!(
            "{};{}",
            root.join("winext").display(),
            root.join("winxp").display()
        )
    } else {
        cfg.extension_path.clone()
    };
    // Required by DbgEng's extension loader. The worker process is dedicated to
    // this session, so changing its environment is safe.
    unsafe {
        std::env::set_var("_NT_DEBUGGER_EXTENSION_PATH", &extension_path);
    }

    let connection = format!("net:port={},key={}", cfg.port, cfg.key);
    let connection_c =
        CString::new(connection).map_err(|err| format!("Invalid connection: {err}"))?;
    if cfg!(debug_assertions) {
        eprintln!("kd-worker: AttachKernel start port={}", cfg.port);
    }
    unsafe {
        client
            .AttachKernel(
                DEBUG_ATTACH_KERNEL_CONNECTION,
                PCSTR::from_raw(connection_c.as_ptr() as *const u8),
            )
            .map_err(|err| format!("AttachKernel failed: {err}"))?;
    }
    if cfg!(debug_assertions) {
        eprintln!("kd-worker: AttachKernel returned");
    }

    // A live kernel requires WaitForEvent(INFINITE). The parent enforces the
    // startup timeout by killing this worker if the target never breaks.
    if cfg!(debug_assertions) {
        eprintln!("kd-worker: WaitForEvent start");
    }
    let wait = unsafe { control.WaitForEvent(DEBUG_WAIT_DEFAULT, INFINITE) };
    if cfg!(debug_assertions) {
        eprintln!(
            "kd-worker: WaitForEvent returned {:?}",
            wait.as_ref().err().map(|e| e.code().0)
        );
    }
    if let Err(err) = wait {
        return Err(format!("WaitForEvent (initial break) failed: {err}"));
    }
    let status = unsafe { control.GetExecutionStatus() }.unwrap_or(DEBUG_STATUS_BREAK);
    if cfg!(debug_assertions) {
        eprintln!("kd-worker: initial status={status:#x}");
    }
    shared.set_connected();
    shared.set_status(status);
    shared.set_control(Some(control.clone()));
    if status & DEBUG_STATUS_MASK != DEBUG_STATUS_BREAK {
        // Try to force the initial break so extensions/symbols can be loaded.
        unsafe {
            let _ = control.SetInterrupt(DEBUG_INTERRUPT_ACTIVE);
            let _ = control.WaitForEvent(DEBUG_WAIT_DEFAULT, INFINITE);
        }
        let forced = unsafe { control.GetExecutionStatus() }.unwrap_or(status);
        if cfg!(debug_assertions) {
            eprintln!("kd-worker: forced status={forced:#x}");
        }
        shared.set_status(forced);
    }
    if shared.snapshot().frozen {
        let reason = capture_lastevent(&control, shared);
        shared.record_event(reason);
    }

    let mut warnings = Vec::new();
    let extensions = load_extensions(&root, cfg, &client, &control, shared, &mut warnings);
    shared.set_extensions(extensions, warnings);
    shared.breakpoints_changed(unsafe { control.GetNumberBreakpoints() }.unwrap_or(0) as usize);

    // DEBUG_ENGOPT_INITIAL_BREAK leaves a synthetic break-in pending. If it is
    // not consumed here, the first user-visible resume stops immediately at
    // nt!DbgBreakPointWithStatus instead of at a breakpoint the caller set, and
    // the engine can report a spurious WaitForEvent error during that re-break.
    // Consume it now and leave the target cleanly stopped.
    if shared.snapshot().frozen {
        absorb_initial_break_artifact(&control, shared)?;
    }

    Ok(Session {
        client,
        control,
        _output: output_iface,
        _events: events_iface,
        _library: library,
    })
}

fn load_extensions(
    root: &Path,
    cfg: &ConnectConfig,
    client: &IDebugClient5,
    control: &IDebugControl,
    shared: &Arc<Shared>,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut loaded = Vec::new();
    let candidates = [
        ("winxp", "kdexts.dll"),
        ("winext", "ext.dll"),
        ("winext", "kext.dll"),
        ("winext", "uext.dll"),
        ("winext", "DbgEngCoreDMExt.dll"),
        ("winext", "DbgModelApiXtn.dll"),
        ("winext", "JsProvider.dll"),
    ];
    for (dir, file) in candidates {
        let path = root.join(dir).join(file);
        if !path.is_file() {
            continue;
        }
        let command = format!(".load {}", path.display());
        match execute_capture(client, control, shared, &command) {
            Ok(output) if !looks_like_extension_failure(&output) => loaded.push(file.to_string()),
            Ok(output) => warnings.push(format!(".load {file}: {}", first_line(&output))),
            Err(err) => warnings.push(format!(".load {file}: {err}")),
        }
    }
    for script in &cfg.scripts {
        let path = PathBuf::from(script);
        if !path.is_file() {
            warnings.push(format!("script not found: {}", path.display()));
            continue;
        }
        let command = format!(".scriptload {}", path.display());
        match execute_capture(client, control, shared, &command) {
            Ok(output) if !looks_like_extension_failure(&output) => {
                loaded.push(format!("script:{}", path.display()));
            }
            Ok(output) => warnings.push(format!(
                ".scriptload {}: {}",
                path.display(),
                first_line(&output)
            )),
            Err(err) => warnings.push(format!(".scriptload {}: {err}", path.display())),
        }
    }
    loaded
}

/// Resume once and wait for the synthetic break-in that
/// `DEBUG_ENGOPT_INITIAL_BREAK` leaves behind, leaving the target stopped. The
/// option is cleared first so later resumes are not intercepted by a second
/// synthetic stop. A watchdog bounds each wait: if the expected stop does not
/// arrive, SetInterrupt asks for one.
fn absorb_initial_break_artifact(
    control: &IDebugControl,
    shared: &Arc<Shared>,
) -> Result<(), String> {
    let options = unsafe { control.GetEngineOptions() }
        .map_err(|err| format!("GetEngineOptions failed: {err}"))?;
    unsafe { control.SetEngineOptions(options & !DEBUG_ENGOPT_INITIAL_BREAK) }
        .map_err(|err| format!("SetEngineOptions failed: {err}"))?;
    let start_seq = shared.event_seq();

    // If the initial stop is already gone, do not manufacture a new stop.
    let status = unsafe { control.GetExecutionStatus() }
        .map_err(|err| format!("GetExecutionStatus failed: {err}"))?;
    if cfg!(debug_assertions) {
        eprintln!(
            "kd-worker: absorb start status={status:#x} options={options:#x} seq={start_seq}"
        );
    }
    if status & DEBUG_STATUS_MASK != DEBUG_STATUS_BREAK {
        if cfg!(debug_assertions) {
            eprintln!("kd-worker: absorb skipped; not at a break");
        }
        return Ok(());
    }
    unsafe { control.SetExecutionStatus(DEBUG_STATUS_GO) }
        .map_err(|err| format!("SetExecutionStatus(GO) failed: {err}"))?;
    shared.set_status(DEBUG_STATUS_GO);

    let mut status = DEBUG_STATUS_GO;
    for attempt in 0..3 {
        status = wait_for_stop_bounded(control, Duration::from_secs(5))?;
        shared.set_status(status);
        if cfg!(debug_assertions) {
            eprintln!(
                "kd-worker: absorb wait {attempt} status={status:#x} seq={}",
                shared.event_seq()
            );
        }
        if status & DEBUG_STATUS_MASK == DEBUG_STATUS_BREAK
            || status & DEBUG_STATUS_MASK == DEBUG_STATUS_NO_DEBUGGEE
        {
            break;
        }
    }
    if status & DEBUG_STATUS_MASK != DEBUG_STATUS_BREAK {
        return Err(format!(
            "The target did not reach a stable break after the initial break-in (status {}).",
            super::protocol::exec_status_text(status)
        ));
    }
    if shared.event_seq() == start_seq {
        let reason = capture_lastevent(control, shared);
        if cfg!(debug_assertions) {
            eprintln!("kd-worker: absorb recorded {reason:?}");
        }
        shared.record_event(reason);
    }
    Ok(())
}

fn wait_for_stop_bounded(control: &IDebugControl, timeout: Duration) -> Result<u32, String> {
    let done = Arc::new(AtomicBool::new(false));
    let watchdog_control = ControlHandle(control.clone());
    let watchdog_done = done.clone();
    let watchdog = thread::spawn(move || {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            if watchdog_done.load(Ordering::SeqCst) {
                return;
            }
        }
        watchdog_control.interrupt_active();
    });
    let wait = unsafe { control.WaitForEvent(DEBUG_WAIT_DEFAULT, INFINITE) };
    done.store(true, Ordering::SeqCst);
    let _ = watchdog.join();
    wait.map_err(|err| format!("WaitForEvent failed: {err}"))?;
    unsafe { control.GetExecutionStatus() }
        .map_err(|err| format!("GetExecutionStatus failed: {err}"))
}

fn looks_like_extension_failure(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("failed")
        || lower.contains("error")
        || lower.contains("not found")
        || lower.contains("no export")
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(no output)")
        .chars()
        .take(240)
        .collect()
}

fn wait_for_native_event(session: &Session, shared: &Arc<Shared>) -> Result<(), String> {
    let start_seq = shared.event_seq();
    let result = unsafe { session.control.WaitForEvent(DEBUG_WAIT_DEFAULT, INFINITE) };
    if cfg!(debug_assertions) {
        eprintln!(
            "kd-worker: native wait returned {:?}",
            result.as_ref().err().map(|err| err.code().0)
        );
    }
    if let Err(err) = result {
        return Err(format!("WaitForEvent failed: {err}"));
    }
    let status =
        unsafe { session.control.GetExecutionStatus() }.unwrap_or(shared.snapshot().exec_status);
    if cfg!(debug_assertions) {
        eprintln!("kd-worker: native status={status:#x} seq={start_seq}");
    }
    shared.set_status(status);
    if status & DEBUG_STATUS_MASK == DEBUG_STATUS_BREAK {
        // The breakpoint/exception callbacks attribute the events they stop on.
        // Events the engine stops on without a callback (for example a manual
        // break-in) are described from the engine's last-event slot here.
        if shared.event_seq() == start_seq {
            let reason = capture_lastevent(&session.control, shared);
            shared.record_event(reason);
        }
    } else if status & DEBUG_STATUS_MASK == DEBUG_STATUS_NO_DEBUGGEE {
        return Err("The debug target ended.".to_string());
    }
    Ok(())
}

fn capture_lastevent(control: &IDebugControl, shared: &Arc<Shared>) -> String {
    shared.clear_output();
    let result = execute(control, ".lastevent");
    let _ = result;
    clean_event_text(&shared.take_output())
}

fn clean_event_text(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("Last event:").unwrap_or(text).trim();
    if text.is_empty() || text.eq_ignore_ascii_case("<no event>") {
        "no debug event".to_string()
    } else {
        text.to_string()
    }
}

fn end_session(session: &Session, shared: &Arc<Shared>) {
    // A detach resumes a broken target.
    unsafe {
        let _ = session.client.EndSession(DEBUG_END_ACTIVE_DETACH);
    }
    shared.set_control(None);
}

fn create_breakpoint(
    session: &Session,
    target: &str,
    command: Option<String>,
    one_shot: bool,
    shared: &Arc<Shared>,
) -> Result<BreakpointInfo, String> {
    if target.trim().is_empty() {
        return Err("Breakpoint target must not be empty.".to_string());
    }
    let bp = unsafe {
        session
            .control
            .AddBreakpoint(DEBUG_BREAKPOINT_CODE, 0xffff_ffff)
    }
    .map_err(|err| format!("AddBreakpoint failed: {err}"))?;
    let remove = |bp: &IDebugBreakpoint| unsafe {
        let _ = session.control.RemoveBreakpoint(bp);
    };
    let bp3: IDebugBreakpoint3 = match bp.cast() {
        Ok(bp3) => bp3,
        Err(err) => {
            remove(&bp);
            return Err(format!("IDebugBreakpoint3 is unavailable: {err}"));
        }
    };
    let expression = match CString::new(target.trim()) {
        Ok(expression) => expression,
        Err(err) => {
            remove(&bp);
            return Err(format!("Invalid breakpoint target: {err}"));
        }
    };
    let expression_result =
        unsafe { bp3.SetOffsetExpression(PCSTR::from_raw(expression.as_ptr() as *const u8)) };
    if let Err(err) = expression_result {
        remove(&bp);
        return Err(format!("SetOffsetExpression failed: {err}"));
    }
    let mut flags = DEBUG_BREAKPOINT_ENABLED;
    if one_shot {
        flags |= DEBUG_BREAKPOINT_ONE_SHOT;
    }
    if let Err(err) = unsafe { bp3.SetFlags(flags) } {
        remove(&bp);
        return Err(format!("SetFlags failed: {err}"));
    }
    if let Some(command) = command.filter(|c| !c.trim().is_empty()) {
        let c = match CString::new(command) {
            Ok(c) => c,
            Err(err) => {
                remove(&bp);
                return Err(format!("Invalid breakpoint command: {err}"));
            }
        };
        if let Err(err) = unsafe { bp3.SetCommand(PCSTR::from_raw(c.as_ptr() as *const u8)) } {
            remove(&bp);
            return Err(format!("SetCommand failed: {err}"));
        }
    }
    let current_flags = unsafe { bp.GetFlags() }.unwrap_or(flags);
    if current_flags & DEBUG_BREAKPOINT_DEFERRED != 0 {
        // A deferred breakpoint has no address yet. Enabling one against a live
        // kernel can make the engine fail the next WaitForEvent instead of
        // reaching a stop, which looks like a lost session even though the VM is
        // still running. Refuse it and ask for symbols or an explicit address.
        remove(&bp);
        return Err(format!(
            "Breakpoint '{target}' did not resolve to an address (deferred). Load kernel symbols \
             first (for example kd_execute command=\".reload /f nt\") or use an exported symbol or \
             an explicit address. The breakpoint was removed."
        ));
    }
    let info = breakpoint_info(&bp3, &bp)?;
    let count = unsafe { session.control.GetNumberBreakpoints() }.unwrap_or(0) as usize;
    shared.breakpoints_changed(count);
    Ok(info)
}

fn list_breakpoints(
    session: &Session,
    shared: &Arc<Shared>,
) -> Result<Vec<BreakpointInfo>, String> {
    let count = unsafe { session.control.GetNumberBreakpoints() }
        .map_err(|err| format!("GetNumberBreakpoints failed: {err}"))?;
    shared.breakpoints_changed(count as usize);
    let mut result = Vec::with_capacity(count as usize);
    for index in 0..count {
        let bp = unsafe { session.control.GetBreakpointByIndex(index) }
            .map_err(|err| format!("GetBreakpointByIndex({index}) failed: {err}"))?;
        let bp3: IDebugBreakpoint3 = bp
            .cast()
            .map_err(|err| format!("IDebugBreakpoint3 is unavailable: {err}"))?;
        result.push(breakpoint_info(&bp3, &bp)?);
    }
    Ok(result)
}

fn breakpoint_info(
    bp3: &IDebugBreakpoint3,
    bp: &IDebugBreakpoint,
) -> Result<BreakpointInfo, String> {
    let id = unsafe { bp.GetId() }.map_err(|err| format!("GetId failed: {err}"))?;
    let offset = unsafe { bp.GetOffset() }.unwrap_or(0);
    let flags = unsafe { bp.GetFlags() }.map_err(|err| format!("GetFlags failed: {err}"))?;
    let mut buffer = [0u8; 512];
    let mut size = 0u32;
    let expression = unsafe { bp3.GetOffsetExpression(Some(&mut buffer), Some(&mut size)) }
        .ok()
        .map(|_| c_string_from_buffer(&buffer, size));
    let mut command_buffer = [0u8; 1024];
    let mut command_size = 0u32;
    let command = unsafe { bp3.GetCommand(Some(&mut command_buffer), Some(&mut command_size)) }
        .ok()
        .map(|_| c_string_from_buffer(&command_buffer, command_size))
        .filter(|s| !s.is_empty());
    Ok(BreakpointInfo {
        id,
        offset,
        expression,
        command,
        enabled: flags & DEBUG_BREAKPOINT_ENABLED != 0,
        one_shot: flags & DEBUG_BREAKPOINT_ONE_SHOT != 0,
        flags,
    })
}

fn c_string_from_buffer(buffer: &[u8], size: u32) -> String {
    let end = (size as usize).min(buffer.len());
    let bytes = &buffer[..end];
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

fn execute(control: &IDebugControl, command: &str) -> Result<(), String> {
    let c = CString::new(command).map_err(|err| format!("Invalid command: {err}"))?;
    unsafe {
        control
            .Execute(
                DEBUG_OUTCTL_THIS_CLIENT,
                PCSTR::from_raw(c.as_ptr() as *const u8),
                DEBUG_EXECUTE_DEFAULT,
            )
            .map_err(|err| format!("Execute failed: {err}"))
    }
}

fn execute_capture(
    client: &IDebugClient5,
    control: &IDebugControl,
    shared: &Arc<Shared>,
    command: &str,
) -> Result<String, String> {
    shared.clear_output();
    let result = execute(control, command);
    let _ = unsafe { client.FlushCallbacks() };
    let output = shared.take_output();
    result.map(|_| output)
}

fn hr_message(hr: HRESULT) -> String {
    format!("0x{:08X}", hr.0 as u32)
}

fn set_dll_directory(path: &Path) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::SetDllDirectoryW;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        unsafe {
            let _ = SetDllDirectoryW(wide.as_ptr());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::clean_event_text;

    #[test]
    fn strips_the_lastevent_prefix() {
        assert_eq!(
            clean_event_text("Last event: Breakpoint 1 hit at 0x1000\n"),
            "Breakpoint 1 hit at 0x1000"
        );
        assert_eq!(clean_event_text("Last event: <no event>"), "no debug event");
        assert_eq!(clean_event_text(""), "no debug event");
    }
}
