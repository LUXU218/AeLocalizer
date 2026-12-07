use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    HostConfig, HostError, HostEvent, HostReady, HostStartupTiming, HostStatus, actor,
    cancel::CancelSlot,
    event::{self, EventReceiver, EventSender},
};

const COMMAND_CAPACITY: usize = 64;

static SUPERVISOR: Mutex<Option<SyncSender<Command>>> = Mutex::new(None);
static ACTOR_FAILURE: Mutex<Option<String>> = Mutex::new(None);

pub(crate) type Reply = mpsc::Sender<Result<Response, HostError>>;
pub(crate) type OpenReply = SyncSender<Result<Option<HostStartupTiming>, HostError>>;

pub(crate) enum RpcTimeout {
    Execution(Duration),
    Deadline(Instant),
}

impl RpcTimeout {
    pub(crate) fn for_dispatch(self) -> Option<Duration> {
        match self {
            Self::Execution(timeout) => Some(timeout),
            Self::Deadline(deadline) => deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero()),
        }
    }
}

pub(crate) enum Command {
    Open {
        events: EventSender,
        cancel: Arc<CancelSlot>,
        config: HostConfig,
        reply: OpenReply,
    },
    Close {
        reply: Reply,
    },
    Terminate {
        reply: Reply,
    },
    Attach {
        pid: u32,
        reply: Reply,
    },
    Reconnect {
        pid: u32,
        reply: Reply,
    },
    LoadScript {
        source: String,
        name: String,
        reply: Reply,
    },
    UnloadScript {
        reply: Reply,
    },
    Post {
        json: String,
        reply: Reply,
    },
    Rpc {
        method: String,
        args: Vec<Value>,
        timeout: RpcTimeout,
        reply: Reply,
    },
    Detach {
        reply: Reply,
    },
    Status {
        reply: Reply,
    },
}

pub(crate) enum Response {
    Unit,
    Attached(u32),
    Status(HostStatus),
    Value(Value),
}

/// A handle to the process-wide Frida actor.
///
/// Frida core is initialized once per process. `shutdown` closes the current
/// host session (script, session, device manager stay reusable); `terminate`
/// performs the final deinit and cannot be followed by another host in this
/// process. This matches Frida's process-scoped runtime and avoids relying on
/// unsupported re-initialization after `frida_deinit`.
pub struct Host {
    commands: SyncSender<Command>,
    events: EventReceiver,
    cancel: Arc<CancelSlot>,
    config: HostConfig,
    startup: Option<HostStartupTiming>,
    closed_flag: Arc<AtomicBool>,
    closed: bool,
}

/// Cloneable RPC-only view of an open [`Host`].
///
/// The production guard serves the paint agent and auxiliary popup operations
/// from one loaded script. The auxiliary owner holds this handle instead of a
/// second `Host`; it can only issue RPCs while the session is open and never
/// takes ownership of events, cancellation, or teardown.
#[derive(Clone)]
pub struct HostRpcHandle {
    commands: SyncSender<Command>,
    closed: Arc<AtomicBool>,
    command_timeout: Duration,
}

impl HostRpcHandle {
    /// Identify handles issued by the same logical Host, even though its
    /// supervisor thread is shared between successive hosts.
    pub fn same_host(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.closed, &other.closed)
    }

    pub fn rpc(
        &self,
        method: impl Into<String>,
        args: &[Value],
        timeout: Duration,
    ) -> Result<Value, HostError> {
        let response = self.queue_rpc(method, args, RpcTimeout::Execution(timeout))?;
        let wait = self
            .command_timeout
            .max(timeout.saturating_add(Duration::from_secs(1)));
        wait_rpc(response, wait)
    }

    /// Bound a read-only observation's queue and response wait by one deadline.
    /// A request that has already reached the script may still complete there.
    pub fn observe_before(
        &self,
        method: impl Into<String>,
        args: &[Value],
        deadline: Instant,
    ) -> Result<Value, HostError> {
        if Instant::now() >= deadline {
            return Err(HostError::Timeout("RPC"));
        }
        let response = self.queue_rpc(method, args, RpcTimeout::Deadline(deadline))?;
        let result = wait_rpc(response, deadline.saturating_duration_since(Instant::now()));
        if Instant::now() >= deadline {
            return Err(HostError::Timeout("RPC"));
        }
        result
    }

    fn queue_rpc(
        &self,
        method: impl Into<String>,
        args: &[Value],
        timeout: RpcTimeout,
    ) -> Result<Receiver<Result<Response, HostError>>, HostError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HostError::InvalidState("host session closed".to_owned()));
        }
        let (reply, response) = mpsc::channel();
        self.commands
            .try_send(Command::Rpc {
                method: method.into(),
                args: args.to_vec(),
                timeout,
                reply,
            })
            .map_err(send_error)?;
        Ok(response)
    }

    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
}

impl Host {
    pub fn spawn(config: HostConfig) -> Result<Self, HostError> {
        let commands = supervisor()?;
        let (events, event_rx) = event::channel();
        let cancel = CancelSlot::new();
        // A timed-out caller must not leave an open session in the actor.
        let (reply, response) = mpsc::sync_channel(0);
        commands
            .try_send(Command::Open {
                events,
                cancel: Arc::clone(&cancel),
                config,
                reply,
            })
            .map_err(send_error)?;

        match response.recv_timeout(config.command_timeout) {
            Ok(Ok(startup)) => Ok(Self {
                commands,
                events: event_rx,
                cancel,
                config,
                startup,
                closed_flag: Arc::new(AtomicBool::new(false)),
                closed: false,
            }),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => Err(HostError::Timeout("open")),
            Err(RecvTimeoutError::Disconnected) => Err(actor_error()),
        }
    }

    /// Wait for the actor's Frida runtime and device to become ready for this
    /// host session.
    pub fn wait_ready(&self, timeout: Duration) -> Result<HostReady, HostError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(remaining) {
                Ok(HostEvent::Ready { frida_version }) => {
                    return Ok(HostReady {
                        frida_version,
                        startup: self.startup,
                    });
                }
                Ok(HostEvent::Fatal { error }) => return Err(HostError::ActorFailed(error)),
                Ok(HostEvent::Stopped) => return Err(HostError::ActorStopped),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return Err(HostError::Timeout("ready"));
                }
                Err(RecvTimeoutError::Disconnected) => return Err(actor_error()),
            }
        }
    }

    pub fn attach(&self, pid: u32) -> Result<(), HostError> {
        match self.request("attach", |reply| Command::Attach { pid, reply })? {
            Response::Attached(got) if got == pid => Ok(()),
            Response::Attached(got) => Err(HostError::InvalidState(format!(
                "attached to unexpected pid {got}"
            ))),
            _ => Err(HostError::InvalidState(
                "unexpected attach response".to_owned(),
            )),
        }
    }

    pub fn reconnect(&self, pid: u32) -> Result<(), HostError> {
        match self.request("reconnect", |reply| Command::Reconnect { pid, reply })? {
            Response::Attached(got) if got == pid => Ok(()),
            Response::Attached(got) => Err(HostError::InvalidState(format!(
                "reconnected to unexpected pid {got}"
            ))),
            _ => Err(HostError::InvalidState(
                "unexpected reconnect response".to_owned(),
            )),
        }
    }

    pub fn load_script(
        &self,
        source: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<(), HostError> {
        match self.request("load script", |reply| Command::LoadScript {
            source: source.into(),
            name: name.into(),
            reply,
        })? {
            Response::Unit => Ok(()),
            _ => Err(HostError::InvalidState(
                "unexpected script load response".to_owned(),
            )),
        }
    }

    pub fn unload_script(&self) -> Result<(), HostError> {
        match self.request("unload script", |reply| Command::UnloadScript { reply })? {
            Response::Unit => Ok(()),
            _ => Err(HostError::InvalidState(
                "unexpected script unload response".to_owned(),
            )),
        }
    }

    pub fn post(&self, json: impl Into<String>) -> Result<(), HostError> {
        match self.request("post", |reply| Command::Post {
            json: json.into(),
            reply,
        })? {
            Response::Unit => Ok(()),
            _ => Err(HostError::InvalidState(
                "unexpected post response".to_owned(),
            )),
        }
    }

    pub fn rpc(
        &self,
        method: impl Into<String>,
        args: &[Value],
        timeout: Duration,
    ) -> Result<Value, HostError> {
        match self.request("RPC", |reply| Command::Rpc {
            method: method.into(),
            args: args.to_vec(),
            timeout: RpcTimeout::Execution(timeout),
            reply,
        })? {
            Response::Value(value) => Ok(value),
            _ => Err(HostError::InvalidState(
                "unexpected RPC response".to_owned(),
            )),
        }
    }

    /// Cloneable RPC-only view for auxiliary owners (popup definitions,
    /// effect titles) that must share this session's single loaded script.
    pub fn rpc_handle(&self) -> HostRpcHandle {
        HostRpcHandle {
            commands: self.commands.clone(),
            closed: Arc::clone(&self.closed_flag),
            command_timeout: self.config.command_timeout,
        }
    }

    pub fn detach(&self) -> Result<(), HostError> {
        match self.request("detach", |reply| Command::Detach { reply })? {
            Response::Unit => Ok(()),
            _ => Err(HostError::InvalidState(
                "unexpected detach response".to_owned(),
            )),
        }
    }

    pub fn status(&self) -> Result<HostStatus, HostError> {
        match self.request("status", |reply| Command::Status { reply })? {
            Response::Status(status) => Ok(status),
            _ => Err(HostError::InvalidState(
                "unexpected status response".to_owned(),
            )),
        }
    }

    pub fn try_event(&self) -> Result<Option<HostEvent>, HostError> {
        match self.events.try_recv() {
            Ok(event) => Ok(event),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(actor_error()),
        }
    }

    pub fn wait_for_event(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&HostEvent) -> bool,
    ) -> Result<HostEvent, HostError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(remaining) {
                Ok(event) => {
                    if let HostEvent::Fatal { error } = &event {
                        return Err(HostError::ActorFailed(error.clone()));
                    }
                    if predicate(&event) {
                        return Ok(event);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(HostError::Timeout("event"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(actor_error());
                }
            }
        }
    }

    /// Close this host session while keeping the process-wide Frida runtime
    /// available for the next `Host::spawn`. The actor releases script, session,
    /// and pooled device references before acknowledging.
    pub fn shutdown(mut self) -> Result<(), HostError> {
        let (reply, response) = mpsc::channel();
        self.closed_flag.store(true, Ordering::Release);
        self.send(Command::Close { reply })?;
        self.closed = true;
        let result = wait_unit(response, self.config.shutdown_timeout, "shutdown");
        if matches!(&result, Err(HostError::Timeout(_))) {
            self.cancel.cancel();
        }
        result
    }

    /// Final, one-way teardown. The acknowledgement is sent only after Frida
    /// runtime deinitialization returns, so a deinit hang surfaces as a timeout.
    pub fn terminate(mut self) -> Result<(), HostError> {
        let (reply, response) = mpsc::channel();
        self.closed_flag.store(true, Ordering::Release);
        self.send(Command::Terminate { reply })?;
        self.closed = true;
        let result = wait_unit(response, self.config.shutdown_timeout, "terminate");
        if matches!(&result, Err(HostError::Timeout(_))) {
            self.cancel.cancel();
        }
        result
    }

    pub fn cancel_pending(&self) {
        self.cancel.cancel();
    }

    fn request(
        &self,
        context: &'static str,
        make: impl FnOnce(Reply) -> Command,
    ) -> Result<Response, HostError> {
        let (reply, response) = mpsc::channel();
        self.send(make(reply))?;
        match response.recv_timeout(self.config.command_timeout) {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => {
                self.cancel.cancel();
                Err(HostError::Timeout(context))
            }
            Err(RecvTimeoutError::Disconnected) => Err(actor_error()),
        }
    }

    fn send(&self, command: Command) -> Result<(), HostError> {
        self.commands.try_send(command).map_err(send_error)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed_flag.store(true, Ordering::Release);
        let (reply, _) = mpsc::channel();
        let _ = self.commands.try_send(Command::Close { reply });
    }
}

fn supervisor() -> Result<SyncSender<Command>, HostError> {
    let mut guard = SUPERVISOR
        .lock()
        .map_err(|_| HostError::ActorPanicked("supervisor lock poisoned".to_owned()))?;
    if let Some(commands) = guard.as_ref() {
        return Ok(commands.clone());
    }

    let (commands, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
    if let Ok(mut failure) = ACTOR_FAILURE.lock() {
        *failure = None;
    }
    let actor_commands = commands.clone();
    thread::Builder::new()
        .name("aeloc-frida-supervisor".to_owned())
        .spawn(move || actor::run(receiver))
        .map_err(HostError::Spawn)?;
    *guard = Some(actor_commands);
    Ok(commands)
}

fn send_error(error: TrySendError<Command>) -> HostError {
    match error {
        TrySendError::Full(_) => HostError::Busy,
        TrySendError::Disconnected(_) => actor_error(),
    }
}

fn actor_error() -> HostError {
    let message = ACTOR_FAILURE
        .lock()
        .ok()
        .and_then(|mut failure| failure.take());
    match message {
        Some(message) => HostError::ActorPanicked(message),
        None => HostError::ActorStopped,
    }
}

pub(crate) fn record_failure(message: String) {
    if let Ok(mut failure) = ACTOR_FAILURE.lock() {
        *failure = Some(message);
    }
}

fn wait_unit(
    response: Receiver<Result<Response, HostError>>,
    timeout: Duration,
    context: &'static str,
) -> Result<(), HostError> {
    match response.recv_timeout(timeout) {
        Ok(Ok(Response::Unit)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Ok(Ok(_)) => Err(HostError::InvalidState(format!(
            "unexpected {context} response"
        ))),
        Err(RecvTimeoutError::Timeout) => Err(HostError::Timeout(context)),
        Err(RecvTimeoutError::Disconnected) => Err(actor_error()),
    }
}

fn wait_rpc(
    response: Receiver<Result<Response, HostError>>,
    wait: Duration,
) -> Result<Value, HostError> {
    match response.recv_timeout(wait) {
        Ok(Ok(Response::Value(value))) => Ok(value),
        Ok(Err(error)) => Err(error),
        Ok(Ok(_)) => Err(HostError::InvalidState(
            "unexpected RPC response".to_owned(),
        )),
        Err(RecvTimeoutError::Timeout) => Err(HostError::Timeout("RPC")),
        Err(RecvTimeoutError::Disconnected) => Err(actor_error()),
    }
}

pub(crate) fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown actor panic".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_expires_behind_an_in_flight_rpc() {
        let (commands, queue) = mpsc::sync_channel(COMMAND_CAPACITY);
        let handle = HostRpcHandle {
            commands,
            closed: Arc::new(AtomicBool::new(false)),
            command_timeout: Duration::from_secs(2),
        };
        let (in_flight, started) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();

        thread::scope(|scope| {
            let actor = scope.spawn(move || {
                let Command::Rpc { reply, .. } = queue.recv().unwrap() else {
                    panic!("expected the blocking RPC");
                };
                in_flight.send(()).unwrap();
                blocked.recv().unwrap();
                let _ = reply.send(Ok(Response::Value(Value::Bool(true))));

                let Command::Rpc { timeout, .. } = queue.recv().unwrap() else {
                    panic!("expected the queued observation");
                };
                assert!(timeout.for_dispatch().is_none());

                let Command::Rpc { timeout, reply, .. } = queue.recv().unwrap() else {
                    panic!("expected the next ordinary RPC");
                };
                assert_eq!(timeout.for_dispatch(), Some(Duration::from_secs(1)));
                reply.send(Ok(Response::Value(Value::Bool(true)))).unwrap();
            });
            let first = scope.spawn(|| handle.rpc("ordinary", &[], Duration::from_secs(1)));
            started.recv().unwrap();
            let start = Instant::now();
            let result = handle.observe_before("observe", &[], start + Duration::from_millis(16));
            let spent = start.elapsed();
            resume.send(()).unwrap();
            let next = handle.rpc("ordinary", &[], Duration::from_secs(1));
            assert_eq!(first.join().unwrap().unwrap(), Value::Bool(true));
            actor.join().unwrap();
            assert_eq!(next.unwrap(), Value::Bool(true));
            assert!(matches!(result, Err(HostError::Timeout("RPC"))));
            assert!(
                spent < Duration::from_millis(250),
                "observation took {spent:?}"
            );
        });
    }
}
