use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{Error, script::Script, util};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum RpcResponse {
    Ok(Value),
    Err(String),
}

pub(crate) struct RpcPending {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Sender<RpcResponse>>>,
}

impl Default for RpcPending {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }
}

impl RpcPending {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn insert(&self, id: u64, sender: Sender<RpcResponse>) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, sender);
        }
    }

    fn remove(&self, id: u64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&id);
        }
    }

    /// Consumes Frida's RPC wire messages and returns true when the message was
    /// handled internally. Other messages stay available to the caller.
    pub(crate) fn handle_message(&self, raw: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return false;
        };
        if value.get("type").and_then(Value::as_str) != Some("send") {
            return false;
        }
        let Some(payload) = value.get("payload").and_then(Value::as_array) else {
            return false;
        };
        if payload.first().and_then(Value::as_str) != Some("frida:rpc") {
            return false;
        }

        let Some(id) = payload.get(1).and_then(Value::as_u64) else {
            return true;
        };
        let operation = payload.get(2).and_then(Value::as_str).unwrap_or("");
        if operation != "ok" && operation != "error" {
            return true;
        }

        let sender = self
            .pending
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&id));
        if let Some(sender) = sender {
            let response = if operation == "ok" {
                RpcResponse::Ok(payload.get(3).cloned().unwrap_or(Value::Null))
            } else {
                let text = payload
                    .iter()
                    .skip(3)
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                RpcResponse::Err(if text.is_empty() {
                    "RPC error".to_owned()
                } else {
                    text
                })
            };
            let _ = sender.send(response);
        }
        true
    }
}

pub struct RpcClient<'a> {
    script: &'a Script<'a>,
    pending: Arc<RpcPending>,
}

impl<'a> RpcClient<'a> {
    pub(crate) fn new(script: &'a Script<'a>) -> Self {
        Self {
            script,
            pending: script.rpc_pending(),
        }
    }

    pub fn call(&self, method: &str, args: &[Value]) -> Result<Value, Error> {
        self.call_with_timeout(method, args, RPC_TIMEOUT)
    }

    /// Same wire protocol as `call`, with a caller-owned deadline. This is used
    /// by the native host so a hung JS method can release the actor loop.
    pub fn call_with_timeout(
        &self,
        method: &str,
        args: &[Value],
        timeout: Duration,
    ) -> Result<Value, Error> {
        let id = self.pending.next_id();
        let (sender, receiver) = mpsc::channel();
        self.pending.insert(id, sender);

        let request = Value::Array(vec![
            Value::String("frida:rpc".to_owned()),
            Value::Number(id.into()),
            Value::String("call".to_owned()),
            Value::String(method.to_owned()),
            Value::Array(args.to_vec()),
        ]);
        if let Err(error) = self.script.post_value(&request) {
            self.pending.remove(id);
            return Err(error);
        }

        let deadline = Instant::now() + timeout;
        loop {
            match receiver.try_recv() {
                Ok(RpcResponse::Ok(value)) => return Ok(value),
                Ok(RpcResponse::Err(message)) => return Err(Error::Rpc(message)),
                Err(TryRecvError::Disconnected) => {
                    self.pending.remove(id);
                    return Err(Error::State("RPC response channel disconnected"));
                }
                Err(TryRecvError::Empty) => {}
            }
            if Instant::now() >= deadline {
                self.pending.remove(id);
                return Err(Error::Timeout("Frida RPC call"));
            }
            util::pump_once();
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dispatches_ok_response() {
        let pending = RpcPending::default();
        let (sender, receiver) = mpsc::channel();
        pending.insert(7, sender);
        assert!(
            pending.handle_message(
                &json!({
                    "type": "send",
                    "payload": ["frida:rpc", 7, "ok", {"value": "收到"}]
                })
                .to_string()
            )
        );
        match receiver.try_recv().expect("response") {
            RpcResponse::Ok(value) => assert_eq!(value, json!({"value": "收到"})),
            RpcResponse::Err(message) => panic!("unexpected error: {message}"),
        }
    }

    #[test]
    fn dispatches_error_response() {
        let pending = RpcPending::default();
        let (sender, receiver) = mpsc::channel();
        pending.insert(8, sender);
        assert!(
            pending.handle_message(
                &json!({
                    "type": "send",
                    "payload": ["frida:rpc", 8, "error", "boom", "stack"]
                })
                .to_string()
            )
        );
        match receiver.try_recv().expect("response") {
            RpcResponse::Ok(value) => panic!("unexpected value: {value}"),
            RpcResponse::Err(message) => assert!(message.contains("boom")),
        }
    }

    #[test]
    fn ignores_unrelated_messages() {
        let pending = RpcPending::default();
        assert!(
            !pending
                .handle_message(&json!({"type": "send", "payload": {"k": "ready"}}).to_string())
        );
        assert!(pending.handle_message(
            &json!({"type": "send", "payload": ["frida:rpc", 99, "ok", true]}).to_string()
        ));
    }
}
