//! FS delegation for the ACP adapter (design: docs/plans/2026-07-11-acp-adapter-phase5-design.md).
//!
//! Two pieces: `ClientFsCaps` — a connection-level record of which fs methods the
//! client advertised at `initialize`; and `AcpFsDelegate` (Task 2) — the
//! `gait_core::embed::FsDelegate` impl that proxies buffer reads/writes to the
//! client. The adapter does NO scope checking: the spine authorizes every path
//! before the delegate is ever called (src/turn/spine/handlers/tool.rs:74-97).
use std::sync::atomic::{AtomicBool, Ordering};

/// Which filesystem methods the connected client advertised at `initialize`.
/// Connection-scoped: written once by the `initialize` handler, read by each
/// `session/prompt` before it spawns its turn. Ordered write-then-read on the
/// same dispatch task, so `Release`/`Acquire` is belt-and-suspenders.
#[derive(Default)]
pub struct ClientFsCaps {
    read: AtomicBool,
    write: AtomicBool,
}

impl ClientFsCaps {
    /// Record the client's advertised fs capabilities. Last write wins.
    pub fn set(&self, read: bool, write: bool) {
        self.read.store(read, Ordering::Release);
        self.write.store(write, Ordering::Release);
    }

    /// Delegation is installable iff the client supports BOTH read and write.
    /// All-or-nothing: a client that supports only one gets disk fallback, never
    /// a mixed buffer/disk delegate (design §1, Global Constraints).
    pub fn delegable(&self) -> bool {
        self.read.load(Ordering::Acquire) && self.write.load(Ordering::Acquire)
    }
}

use agent_client_protocol::{
    Client, ConnectionTo,
    schema::v1::{ReadTextFileRequest, SessionId, WriteTextFileRequest},
};
use std::path::Path;

/// A `FsDelegate` that proxies buffer reads/writes to the connected ACP client.
/// Holds a clone of the connection handle (`Send + Sync + Clone`) and the
/// session id; every call is one agent→client JSON-RPC round-trip — the same
/// shape the permission loop uses (turn_io.rs). Does NO scope checking (the
/// spine already authorized the path).
pub struct AcpFsDelegate {
    pub cx: ConnectionTo<Client>,
    pub session_id: SessionId,
}

/// Sends one delegated file request. `send` sends as soon as it is called, so
/// it is called only once the exit is known not to be held.
async fn file_request<T, F>(send: impl FnOnce() -> F) -> Result<T, agent_client_protocol::Error>
where
    F: std::future::Future<Output = Result<T, agent_client_protocol::Error>>,
{
    crate::turn_io::park_if_held().await; // nothing is sent while held
    let result = send().await;
    if result.is_err() {
        crate::turn_io::park_if_held().await; // a failure while held is not reported
    }
    result
}

#[async_trait::async_trait]
impl gait_core::embed::FsDelegate for AcpFsDelegate {
    async fn read_text_file(&self, path: &Path) -> anyhow::Result<Option<String>> {
        let req = ReadTextFileRequest::new(self.session_id.clone(), path.to_path_buf());
        match file_request(|| self.cx.send_request(req).block_task()).await {
            Ok(resp) => Ok(Some(resp.content)),
            // Only the client's explicit missing-resource answer means new file.
            Err(e) if e.code == agent_client_protocol::ErrorCode::ResourceNotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn write_text_file(&self, path: &Path, content: &str) -> anyhow::Result<()> {
        let req = WriteTextFileRequest::new(
            self.session_id.clone(),
            path.to_path_buf(),
            content.to_string(),
        );
        file_request(|| self.cx.send_request(req).block_task())
            .await
            .map(|_resp| ())
            // Write error -> hard Err. A failed persist must not report success;
            // the spine withholds the tool's provisional success on Err.
            .map_err(|e| coded_error::into_anyhow(crate::error::PromptError::FsWriteFailed(e)))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegable_requires_both_flags() {
        let c = ClientFsCaps::default();
        assert!(!c.delegable(), "default: no capabilities");
        c.set(true, false);
        assert!(!c.delegable(), "read-only is not delegable");
        c.set(false, true);
        assert!(!c.delegable(), "write-only is not delegable");
        c.set(true, true);
        assert!(c.delegable(), "both -> delegable");
    }

    #[test]
    fn set_last_write_wins() {
        let c = ClientFsCaps::default();
        c.set(true, true);
        c.set(false, false);
        assert!(!c.delegable(), "a later set overrides an earlier one");
    }
}
