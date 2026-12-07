use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread::sleep,
    time::{Duration, Instant},
};

use aelocalizer_frida::{
    Cancellable, DetachEvent, Device, DeviceManager, Error as FridaError, Runtime, Script, Session,
    pump_once,
};

use crate::{
    HostConfig, HostError, HostEvent, HostStartupTiming, HostState, HostStatus,
    cancel::{CancelSlot, with_cancel},
    event::EventSender,
    host::{Command, OpenReply, Reply, Response, panic_text, record_failure},
};

enum SupervisorExit {
    Terminate {
        reply: Reply,
        error: Option<HostError>,
    },
    ChannelClosed,
}

enum IdleExit {
    Stop {
        reply: Reply,
        error: Option<HostError>,
    },
    Terminate {
        reply: Reply,
        error: Option<HostError>,
    },
    ChannelClosed,
}

enum SessionExit {
    Detached(Reply),
    Stop {
        reply: Reply,
        error: Option<HostError>,
    },
    Terminate {
        reply: Reply,
        error: Option<HostError>,
    },
    Reconnect {
        pid: u32,
        reply: Reply,
    },
    TargetExited {
        detail: Option<DetachEvent>,
    },
    ScriptDestroyed,
}

enum LoadedExit {
    Unload(Reply),
    Detach(Reply),
    Stop(Reply),
    Terminate(Reply),
    Reconnect { pid: u32, reply: Reply },
    TargetExited { detail: Option<DetachEvent> },
    ScriptDestroyed,
}

enum OpenExit {
    Open {
        events: EventSender,
        cancel: std::sync::Arc<CancelSlot>,
        config: HostConfig,
        reply: OpenReply,
    },
    Terminate(Reply),
    ChannelClosed,
}

pub(crate) fn run(commands: Receiver<Command>) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        run_inner(&commands);
    })) {
        record_failure(panic_text(payload));
    }
}

fn run_inner(commands: &Receiver<Command>) {
    let started = Instant::now();
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            startup_failure_loop(commands, error.to_string());
            return;
        }
    };
    let version = match runtime.version() {
        Ok(version) => version,
        Err(error) => {
            let _ = runtime;
            startup_failure_loop(commands, error.to_string());
            return;
        }
    };
    let runtime_init = started.elapsed();

    let exit = {
        let started = Instant::now();
        let manager = match DeviceManager::new(&runtime) {
            Ok(manager) => manager,
            Err(error) => {
                startup_failure_loop(commands, error.to_string());
                return;
            }
        };
        let device_manager = started.elapsed();
        let started = Instant::now();
        let device = match manager.local_device() {
            Ok(device) => device,
            Err(error) => {
                startup_failure_loop(commands, error.to_string());
                return;
            }
        };
        let startup = HostStartupTiming {
            runtime_init,
            device_manager,
            local_device: started.elapsed(),
        };
        supervisor_loop(&device, commands, &version, startup)
    };

    // Final teardown is one-way and acknowledged only after deinit returns.
    drop(runtime);
    match exit {
        SupervisorExit::Terminate { reply, error } => {
            let _ = reply.send(match error {
                Some(error) => Err(error),
                None => Ok(Response::Unit),
            });
        }
        SupervisorExit::ChannelClosed => {}
    }
}

fn startup_failure_loop(commands: &Receiver<Command>, message: String) {
    loop {
        match commands.recv() {
            Ok(Command::Open { events, reply, .. }) => {
                events.send_critical(HostEvent::Fatal {
                    error: message.clone(),
                });
                let _ = reply.send(Err(HostError::ActorFailed(message.clone())));
            }
            Ok(Command::Close { reply }) => {
                let _ = reply.send(Ok(Response::Unit));
            }
            Ok(Command::Terminate { reply }) => {
                let _ = reply.send(Ok(Response::Unit));
                return;
            }
            Ok(other) => reject(other, "host failed to initialize"),
            Err(_) => return,
        }
    }
}

fn supervisor_loop<'a>(
    device: &'a Device<'a>,
    commands: &Receiver<Command>,
    version: &str,
    startup: HostStartupTiming,
) -> SupervisorExit {
    let mut startup = Some(startup);
    loop {
        let (events, cancel, config, reply) = match next_open(commands) {
            OpenExit::Open {
                events,
                cancel,
                config,
                reply,
            } => (events, cancel, config, reply),
            OpenExit::Terminate(reply) => {
                return SupervisorExit::Terminate { reply, error: None };
            }
            OpenExit::ChannelClosed => return SupervisorExit::ChannelClosed,
        };

        events.send_critical(HostEvent::Ready {
            frida_version: version.to_owned(),
        });
        if reply.send(Ok(startup)).is_err() {
            continue;
        }
        startup = None;

        match run_idle(device, commands, &events, &config, version, &cancel) {
            IdleExit::Stop { reply, error } => {
                events.send_critical(HostEvent::Stopped);
                let _ = reply.send(match error {
                    Some(error) => Err(error),
                    None => Ok(Response::Unit),
                });
            }
            IdleExit::Terminate { reply, error } => {
                return SupervisorExit::Terminate { reply, error };
            }
            IdleExit::ChannelClosed => return SupervisorExit::ChannelClosed,
        }
    }
}

fn next_open(commands: &Receiver<Command>) -> OpenExit {
    loop {
        match commands.recv() {
            Ok(Command::Open {
                events,
                cancel,
                config,
                reply,
            }) => {
                return OpenExit::Open {
                    events,
                    cancel,
                    config,
                    reply,
                };
            }
            Ok(Command::Close { reply }) => {
                let _ = reply.send(Ok(Response::Unit));
            }
            Ok(Command::Terminate { reply }) => return OpenExit::Terminate(reply),
            Ok(other) => reject(other, "host is not open"),
            Err(_) => return OpenExit::ChannelClosed,
        }
    }
}

fn run_idle<'a>(
    device: &'a Device<'a>,
    commands: &Receiver<Command>,
    events: &EventSender,
    config: &HostConfig,
    version: &str,
    cancel: &CancelSlot,
) -> IdleExit {
    let mut next_attach: Option<(u32, Reply)> = None;
    loop {
        pump_once();
        let (pid, reply) = match next_attach.take() {
            Some(pair) => pair,
            None => {
                let command = match next_command(commands, config) {
                    Ok(command) => command,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        return IdleExit::ChannelClosed;
                    }
                };
                match command {
                    Command::Attach { pid, reply } | Command::Reconnect { pid, reply } => {
                        next_attach = Some((pid, reply));
                        continue;
                    }
                    Command::Status { reply } => {
                        send_status(reply, version, HostState::Idle, None, false);
                        continue;
                    }
                    Command::UnloadScript { reply } => {
                        let _ = reply.send(Ok(Response::Unit));
                        continue;
                    }
                    Command::Close { reply } => {
                        return IdleExit::Stop { reply, error: None };
                    }
                    Command::Terminate { reply } => {
                        return IdleExit::Terminate { reply, error: None };
                    }
                    other => {
                        reject(other, "host is idle; attach a target first");
                        continue;
                    }
                }
            }
        };

        let session = match attach_with_retry(device, pid, config, cancel) {
            Ok(session) => session,
            Err(error) => {
                let _ = reply.send(Err(HostError::Frida(error)));
                continue;
            }
        };
        events.send_critical(HostEvent::Attached { pid });
        let _ = reply.send(Ok(Response::Attached(pid)));

        let exit = run_session(&session, commands, events, config, version, cancel);
        let detach_result = with_cancel(cancel, |token| session.detach_with_cancel(token));
        events.send_critical(match &exit {
            SessionExit::ScriptDestroyed => HostEvent::ScriptDestroyed,
            SessionExit::TargetExited { detail } => HostEvent::SessionDetached {
                expected: false,
                detail: *detail,
            },
            _ => HostEvent::SessionDetached {
                expected: true,
                detail: None,
            },
        });

        match exit {
            SessionExit::Detached(reply) => {
                let result = detach_result
                    .map(|_| Response::Unit)
                    .map_err(HostError::Frida);
                let _ = reply.send(result);
            }
            SessionExit::Stop { reply, error } => {
                let error = error.or_else(|| detach_result.err().map(HostError::Frida));
                return IdleExit::Stop { reply, error };
            }
            SessionExit::Terminate { reply, error } => {
                let error = error.or_else(|| detach_result.err().map(HostError::Frida));
                return IdleExit::Terminate { reply, error };
            }
            SessionExit::Reconnect { pid, reply } => {
                if let Err(error) = detach_result {
                    let _ = reply.send(Err(HostError::Frida(error)));
                    continue;
                }
                next_attach = Some((pid, reply));
            }
            SessionExit::TargetExited { .. } | SessionExit::ScriptDestroyed => {}
        }
    }
}

fn run_session<'a>(
    session: &'a Session<'a>,
    commands: &Receiver<Command>,
    events: &EventSender,
    config: &HostConfig,
    version: &str,
    cancel: &CancelSlot,
) -> SessionExit {
    loop {
        pump_once();
        if let Some(detail) = detached_event(session) {
            return SessionExit::TargetExited {
                detail: Some(detail),
            };
        }
        if session.is_detached() {
            return SessionExit::TargetExited { detail: None };
        }

        let command = match next_command(commands, config) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return SessionExit::Stop {
                    reply: closed_reply(),
                    error: None,
                };
            }
        };

        match command {
            Command::LoadScript {
                source,
                name,
                reply,
            } => {
                let mut script = match with_cancel(cancel, |token| {
                    session.create_script_with_cancel(&source, &name, token)
                }) {
                    Ok(script) => script,
                    Err(error) => {
                        let _ = reply.send(Err(HostError::Frida(error)));
                        continue;
                    }
                };
                if let Err(error) = with_cancel(cancel, |token| script.load_with_cancel(token)) {
                    let _ = reply.send(Err(HostError::Frida(error)));
                    continue;
                }
                events.send_critical(HostEvent::ScriptLoaded);
                let _ = reply.send(Ok(Response::Unit));

                match run_loaded(
                    &mut script,
                    session,
                    commands,
                    events,
                    config,
                    version,
                    cancel,
                ) {
                    LoadedExit::Unload(reply) => {
                        let result = with_cancel(cancel, |token| script.unload_with_cancel(token))
                            .map(|_| Response::Unit)
                            .map_err(HostError::Frida);
                        let _ = reply.send(result);
                    }
                    LoadedExit::Detach(reply) => {
                        let _ = with_cancel(cancel, |token| script.unload_with_cancel(token));
                        return SessionExit::Detached(reply);
                    }
                    LoadedExit::Stop(reply) => {
                        let _ = with_cancel(cancel, |token| script.unload_with_cancel(token));
                        return SessionExit::Stop { reply, error: None };
                    }
                    LoadedExit::Terminate(reply) => {
                        let _ = with_cancel(cancel, |token| script.unload_with_cancel(token));
                        return SessionExit::Terminate { reply, error: None };
                    }
                    LoadedExit::Reconnect { pid, reply } => {
                        let _ = with_cancel(cancel, |token| script.unload_with_cancel(token));
                        return SessionExit::Reconnect { pid, reply };
                    }
                    LoadedExit::TargetExited { detail } => {
                        return SessionExit::TargetExited { detail };
                    }
                    LoadedExit::ScriptDestroyed => return SessionExit::ScriptDestroyed,
                }
            }
            Command::UnloadScript { reply } => {
                let _ = reply.send(Ok(Response::Unit));
            }
            other @ (Command::Post { .. }
            | Command::Rpc { .. }
            | Command::Attach { .. }
            | Command::Open { .. }) => {
                reject(other, "script is not loaded");
            }
            Command::Detach { reply } => {
                return SessionExit::Detached(reply);
            }
            Command::Reconnect { pid, reply } => {
                return SessionExit::Reconnect { pid, reply };
            }
            Command::Close { reply } => {
                return SessionExit::Stop { reply, error: None };
            }
            Command::Terminate { reply } => {
                return SessionExit::Terminate { reply, error: None };
            }
            Command::Status { reply } => {
                send_status(
                    reply,
                    version,
                    HostState::Attached,
                    Some(session.pid()),
                    false,
                );
            }
        }
    }
}

fn run_loaded<'a>(
    script: &mut Script<'a>,
    session: &'a Session<'a>,
    commands: &Receiver<Command>,
    events: &EventSender,
    config: &HostConfig,
    version: &str,
    _cancel: &CancelSlot,
) -> LoadedExit {
    loop {
        pump_once();
        if let Some(detail) = detached_event(session) {
            return LoadedExit::TargetExited {
                detail: Some(detail),
            };
        }
        if session.is_detached() {
            return LoadedExit::TargetExited { detail: None };
        }
        if script.is_destroyed() {
            return LoadedExit::ScriptDestroyed;
        }
        loop {
            match script.try_next_message() {
                Ok(Some(message)) => {
                    events.send_message(HostEvent::Message(message));
                }
                Ok(None) => break,
                Err(_) => {
                    return LoadedExit::TargetExited { detail: None };
                }
            }
        }
        let command = match next_command(commands, config) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return LoadedExit::Stop(closed_reply());
            }
        };

        match command {
            Command::UnloadScript { reply } => return LoadedExit::Unload(reply),
            Command::Post { json, reply } => {
                let result = script
                    .post(&json)
                    .map(|_| Response::Unit)
                    .map_err(HostError::Frida);
                let _ = reply.send(result);
            }
            Command::Rpc {
                method,
                args,
                timeout,
                reply,
            } => {
                let Some(timeout) = timeout.for_dispatch() else {
                    let _ = reply.send(Err(HostError::Timeout("RPC")));
                    continue;
                };
                let result = match script.rpc_client() {
                    Ok(client) => client
                        .call_with_timeout(&method, &args, timeout)
                        .map(Response::Value)
                        .map_err(HostError::Frida),
                    Err(error) => Err(HostError::Frida(error)),
                };
                let _ = reply.send(result);
            }
            other
            @ (Command::Attach { .. } | Command::LoadScript { .. } | Command::Open { .. }) => {
                reject(other, "a script is already loaded");
            }
            Command::Detach { reply } => return LoadedExit::Detach(reply),
            Command::Reconnect { pid, reply } => {
                return LoadedExit::Reconnect { pid, reply };
            }
            Command::Close { reply } => return LoadedExit::Stop(reply),
            Command::Terminate { reply } => return LoadedExit::Terminate(reply),
            Command::Status { reply } => {
                send_status(
                    reply,
                    version,
                    HostState::ScriptLoaded,
                    Some(session.pid()),
                    true,
                );
            }
        }
    }
}

fn attach_with_retry<'a>(
    device: &'a Device<'a>,
    pid: u32,
    config: &HostConfig,
    cancel: &CancelSlot,
) -> Result<Session<'a>, FridaError> {
    let attempts = config.attach_retries.max(1);
    let token = Arc::new(Cancellable::new()?);
    cancel.set(Some(Arc::clone(&token)));
    let mut last_error = None;
    for attempt in 0..attempts {
        match device.attach_with_cancel(pid, Some(&token)) {
            Ok(session) => {
                cancel.clear();
                return Ok(session);
            }
            Err(error) => {
                last_error = Some(error);
                if token.is_cancelled() || attempt + 1 >= attempts {
                    break;
                }
                sleep(config.attach_retry_delay);
            }
        }
    }
    cancel.clear();
    Err(last_error.unwrap_or(FridaError::Null("attach")))
}

fn next_command(
    commands: &Receiver<Command>,
    config: &HostConfig,
) -> Result<Command, RecvTimeoutError> {
    let poll = config.poll_interval.max(Duration::from_millis(1));
    commands.recv_timeout(poll)
}

fn detached_event(session: &Session<'_>) -> Option<DetachEvent> {
    session.detach_events().try_recv().ok()
}

fn send_status(
    reply: Reply,
    version: &str,
    state: HostState,
    pid: Option<u32>,
    script_loaded: bool,
) {
    let _ = reply.send(Ok(Response::Status(HostStatus {
        frida_version: version.to_owned(),
        state,
        pid,
        script_loaded,
    })));
}

fn reject(command: Command, message: &str) {
    let error = HostError::InvalidState(message.to_owned());
    let reply = match command {
        Command::Open { reply, .. } => {
            let _ = reply.send(Err(error));
            return;
        }
        Command::Close { reply }
        | Command::Terminate { reply }
        | Command::Attach { reply, .. }
        | Command::Reconnect { reply, .. }
        | Command::LoadScript { reply, .. }
        | Command::UnloadScript { reply }
        | Command::Post { reply, .. }
        | Command::Rpc { reply, .. }
        | Command::Detach { reply }
        | Command::Status { reply } => reply,
    };
    let _ = reply.send(Err(error));
}

fn closed_reply() -> Reply {
    let (sender, _) = std::sync::mpsc::channel();
    sender
}
