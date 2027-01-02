//! Bounded MSP JSON-RPC frame queue and reader thread.

use super::MAX_MSP_FRAME;
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{BufRead, Read};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

struct MspFrameQueue {
    capacity: usize,
    state: Mutex<MspFrameState>,
    ready: Condvar,
}

struct MspFrameState {
    frames: VecDeque<Value>,
    reader_open: bool,
}

pub(super) struct MspFrameWriter(Arc<MspFrameQueue>);
pub(super) struct MspFrameReader(Arc<MspFrameQueue>);

#[derive(Debug)]
pub(super) enum MspRecvError {
    Timeout,
    Disconnected,
}

pub(super) fn msp_frame_channel(capacity: usize) -> (MspFrameWriter, MspFrameReader) {
    let queue = Arc::new(MspFrameQueue {
        capacity: capacity.max(1),
        state: Mutex::new(MspFrameState {
            frames: VecDeque::new(),
            reader_open: true,
        }),
        ready: Condvar::new(),
    });
    (MspFrameWriter(queue.clone()), MspFrameReader(queue))
}

impl MspFrameWriter {
    pub(super) fn send(&self, value: Value) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.frames.len() == self.0.capacity {
            let notification = state
                .frames
                .iter()
                .position(|frame| frame.get("id").is_none());
            if value.get("id").is_some() {
                // Keep RPC progress ahead of live notifications. With only
                // responses buffered, retain the newest one.
                let _ = state.frames.remove(notification.unwrap_or(0));
            } else if let Some(index) = notification {
                let _ = state.frames.remove(index);
            } else {
                // Never evict a response merely for a notification.
                return;
            }
        }
        state.frames.push_back(value);
        self.0.ready.notify_one();
    }
}

impl Drop for MspFrameWriter {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.reader_open = false;
        self.0.ready.notify_all();
    }
}

impl MspFrameReader {
    pub(super) fn recv_timeout(&self, timeout: Duration) -> Result<Value, MspRecvError> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(frame) = state.frames.pop_front() {
                return Ok(frame);
            }
            if !state.reader_open {
                return Err(MspRecvError::Disconnected);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(MspRecvError::Timeout);
            };
            let waited = self
                .0
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            state = waited.0;
            if waited.1.timed_out() && state.frames.is_empty() {
                return Err(MspRecvError::Timeout);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn try_recv(&self) -> Option<Value> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .frames
            .pop_front()
    }
}

pub(super) fn read_msp_frames<R: BufRead>(reader: R, sender: MspFrameWriter) {
    read_msp_frames_with_limit(reader, sender, MAX_MSP_FRAME);
}

pub(super) fn read_msp_frames_with_limit<R: BufRead>(
    mut reader: R,
    sender: MspFrameWriter,
    limit: usize,
) {
    loop {
        let mut bytes = Vec::new();
        let read = match (&mut reader)
            .take(limit.saturating_add(2) as u64)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
        }
        // `Take` bounds allocation even when a compromised child never emits
        // a delimiter. Reject the whole reader after an oversized frame so a
        // suffix cannot be mistaken for a new JSON message.
        if bytes.len() > limit || read > limit.saturating_add(1) {
            break;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if !msp_frame_is_relevant(&value) {
                continue;
            }
            // Keep the reader and Muse's stdout live without unbounded memory
            // or stdio backpressure. Overflow evicts the oldest notification;
            // losing evidence can only leave the exact correlated receipt
            // incomplete, while a later same-generation replay can page
            // Muse's durable view for the exact command.
            sender.send(value);
        }
    }
}

fn msp_frame_is_relevant(frame: &Value) -> bool {
    frame.get("id").is_some()
        || matches!(
            text(frame, &["method"]),
            Some("item/completed" | "turn/completed" | "turn/unqueued")
        )
}

pub(super) fn text<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut value = value;
    for component in path {
        value = value.get(*component)?;
    }
    value.as_str()
}
