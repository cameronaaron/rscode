//! The seam where the workbench answers MainThread* requests that need its state (documents, editors,
//! clipboard), while `Session` keeps the ones it can answer alone.

use std::collections::VecDeque;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::rpc::{Arg, Reply};
use crate::session::Session;

/// Who serves a host call that the session does not answer in one of its own arms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    /// The session thread waits in `MainThread::handle`.
    Blocking,
    /// Sent on as a `ForwardedRequest` and answered later by `Session::reply`.
    Forwarded,
    /// The session answers it; the workbench gets a copy (`OBSERVED_REQ`).
    Observed,
}

/// The workbench's answer to "who serves `proxy.method`"; `None` leaves the call to the session. A `fn` pointer, not a
/// `MainThread` method: `Session::serve` takes the `MainThread` out while it is busy, and a forward must not queue behind it.
pub type PathOf = fn(proxy: &str, method: &str) -> Option<Path>;

pub trait MainThread: Send {
    /// Answers a host request, or `None` to leave it to the session or after `Session::defer_reply`. `Err` is a `SerializedError`.
    /// The handler may call the host through `session` while it works (a file system provider read).
    fn handle(&mut self, session: &mut Session, proxy: &'static str, method: &str, args: &[Arg]) -> Option<Result<Reply, Value>>;

    /// Sends what the workbench queued for the host since the last call.
    fn flush(&mut self, session: &mut Session);

    /// Whether the session must look again without a wake: an answer it deferred is still to come, or a cancellable
    /// request's caller may cancel it by dropping its receiver, which wakes nothing.
    fn polls(&self) -> bool {
        false
    }

    /// Takes over while a handler or `flush` itself waits for the host.
    fn while_waiting(&self) -> Option<Arc<dyn WhileWaiting>> {
        None
    }
}

/// Upstream's main thread is async: while it awaits the host it goes on answering it. A file system or content provider
/// may await such an answer before it gives its own.
pub trait WhileWaiting: Send + Sync {
    /// Whether the request itself has to wait for the host, with no limit. It is served after the handler that waits now:
    /// nested in it, it would hold that handler's answer back.
    fn waits_its_turn(&self, session: &Session, proxy: &str, method: &str, args: &[Arg]) -> bool;

    /// `MainThread::handle` of a request that arrives meanwhile.
    fn handle(&self, session: &mut Session, proxy: &'static str, method: &str, args: &[Arg]) -> Option<Result<Reply, Value>>;

    /// Sends what the workbench queued for the host and the answers that are ready. Never waits for the host. Returns
    /// whether to look again without a wake, as `MainThread::polls`.
    fn send(&self, session: &mut Session) -> bool;
}

/// What goes on while the main thread handler is calling the host.
#[derive(Default)]
pub(crate) struct Waiting {
    pub busy: bool,
    /// Of the handler that is busy.
    pub meanwhile: Option<Arc<dyn WhileWaiting>>,
    /// The request the handler answers now, taken when it answers later (`Session::defer_reply`).
    pub serving: Option<u32>,
    /// Requests that wait their turn, served once the handler returns.
    pub requests: VecDeque<(u32, u8, String, Vec<Arg>)>,
}

/// `errors.ts` `transformErrorForSerialization` of an `Error` with this message.
pub fn serialized_error(message: &str) -> Value {
    json!({ "$isError": true, "name": "Error", "message": message, "stack": format!("Error: {message}") })
}
