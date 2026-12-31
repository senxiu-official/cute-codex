//! Connection-private adapter. Bypass the public server-request registry,
//! including broadcast, approval replay, transcript and telemetry paths.
use crate::transport::OutgoingMessage;
use crate::transport::QueuedOutgoingMessage;
use codex_app_server_protocol::JSONRPCRequest;
use codex_app_server_protocol::RequestId;
use codex_core::MemoryWriter;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const PREFIX: &str = "cutex-memory-";

pub(crate) struct Capability {
    pub directory: PathUri,
    pub pause_on_rewind: bool,
}

pub(crate) fn take_capability(request: &mut JSONRPCRequest) -> Option<Capability> {
    if request.method != "initialize" {
        return None;
    }
    let capability = request
        .params
        .as_mut()?
        .get_mut("capabilities")?
        .as_object_mut()?
        .remove("cutexMemoryWriteV1")?;
    Some(Capability {
        directory: PathUri::from_host_native_path(capability.get("directory")?.as_str()?).ok()?,
        pause_on_rewind: capability.get("pauseOnRewind").and_then(Value::as_bool) == Some(true),
    })
}

#[derive(Debug, Default)]
pub(crate) struct MemoryConnection {
    writer: Option<mpsc::WeakSender<QueuedOutgoingMessage>>,
    peer: OnceLock<Arc<Peer>>,
}

#[derive(Debug)]
struct Peer {
    directory: PathUri,
    pause_on_rewind: bool,
    writer: mpsc::WeakSender<QueuedOutgoingMessage>,
    pending: Mutex<HashMap<RequestId, oneshot::Sender<Option<Value>>>>,
}

impl MemoryConnection {
    pub(crate) fn set_writer(&mut self, writer: &mpsc::Sender<QueuedOutgoingMessage>) {
        self.writer = Some(writer.downgrade());
    }

    pub(crate) fn activate(&self, capability: &Capability) -> bool {
        let Some(writer) = self.writer.clone() else {
            return false;
        };
        self.peer
            .set(Arc::new(Peer {
                directory: capability.directory.clone(),
                pause_on_rewind: capability.pause_on_rewind,
                writer,
                pending: Mutex::default(),
            }))
            .is_ok()
    }

    pub(crate) fn for_turn(&self, disconnect: CancellationToken) -> Option<MemoryWriter> {
        let peer = self.peer.get()?;
        let directory = peer.directory.clone();
        let weak = Arc::downgrade(peer);
        Some(MemoryWriter::new(
            directory,
            peer.pause_on_rewind,
            disconnect.clone(),
            move |method, params| {
                let peer = weak.upgrade();
                let disconnect = disconnect.clone();
                Box::pin(async move {
                    let peer = peer?;
                    tokio::select! {
                        biased;
                        _ = disconnect.cancelled() => None,
                        reply = peer.request(method, params) => reply,
                    }
                })
            },
        ))
    }

    pub(crate) fn receive(&self, id: &RequestId, reply: Option<&Value>) -> bool {
        if !matches!(id, RequestId::String(s) if s.starts_with(PREFIX)) {
            return false;
        }
        // Consume late replies too. No other connection has this waiter.
        if let Some(peer) = self.peer.get()
            && let Ok(mut pending) = peer.pending.lock()
            && let Some(sender) = pending.remove(id)
        {
            let _ = sender.send(reply.cloned());
        }
        true
    }
}

struct Waiter<'a> {
    peer: &'a Peer,
    id: RequestId,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.peer.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

impl Peer {
    async fn request(&self, method: &'static str, params: Value) -> Option<Value> {
        let writer = self.writer.upgrade()?;
        // Leave room for normal replies. A full queue cannot stall tool execution.
        if writer.capacity() <= 1 {
            return None;
        }
        let id = RequestId::String(format!("{PREFIX}{}", uuid::Uuid::now_v7()));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().ok()?.insert(id.clone(), tx);
        let _waiter = Waiter {
            peer: self,
            id: id.clone(),
        };
        let request = JSONRPCRequest {
            id,
            method: method.to_string(),
            params: Some(params),
            trace: None,
        };
        writer
            .try_send(QueuedOutgoingMessage::new(OutgoingMessage::MemoryWrite(
                request,
            )))
            .ok()?;
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .ok()?
            .ok()?
    }
}

#[cfg(test)]
mod tests;
