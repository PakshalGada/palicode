//! Background checkpoint writer.
//!
//! Agent checkpoints are called from hot async paths. Writing a full snapshot
//! of the conversation on every tool result makes long sessions progressively
//! slower, so the writer only stores the new tail and coalesces bursts. A
//! dedicated thread keeps SQLite work off the UI and provider tasks.
//!
//! Durability: intermediate writes use `synchronous=NORMAL`; turn boundaries
//! (and compaction/import rewrites) upgrade to `FULL`. Every write is a single
//! transaction, so `kill -9` can only lose the write that was in flight — the
//! previous checkpoint is always readable.

use super::{Message, StateStore};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
struct Write {
    session_id: String,
    /// First message sequence contained in `messages`.
    start_seq: i64,
    messages: Vec<Message>,
    kind: String,
    /// `true` when `messages` is the whole conversation.
    full: bool,
    /// Bumped on full rewrites so stale tails can be discarded.
    generation: u64,
}

enum Request {
    Write(Write),
    Flush(Sender<()>),
    Shutdown,
}

#[derive(Debug, Clone, Default)]
struct Committed {
    session_id: String,
    /// Next sequence number to write (message count).
    seq: i64,
    generation: u64,
}

pub struct CheckpointWriter {
    tx: Sender<Request>,
    committed: Arc<Mutex<Committed>>,
    store: StateStore,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl CheckpointWriter {
    pub fn spawn(store: StateStore) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let committed = Arc::new(Mutex::new(Committed::default()));
        let worker_committed = Arc::clone(&committed);
        let writer_store = store.clone();
        let handle = std::thread::Builder::new()
            .name("checkpoint-writer".to_string())
            .spawn(move || run(store, rx, worker_committed))
            .expect("cannot spawn checkpoint writer");
        Arc::new(Self {
            tx,
            committed,
            store: writer_store,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Align the writer with messages already persisted for `session_id`.
    ///
    /// Without this the first checkpoint after a restart would resend the whole
    /// conversation; with it, only the new tail is written.
    pub fn prime(&self, session_id: &str) {
        let seq = self
            .store
            .last_seq(session_id)
            .map(|seq| seq + 1)
            .unwrap_or(0);
        if let Ok(mut committed) = self.committed.lock() {
            committed.session_id = session_id.to_string();
            committed.seq = seq;
            committed.generation = 0;
        }
    }

    /// Queue a checkpoint. Returns immediately; the writer decides whether the
    /// tail can be appended or a full rewrite is required.
    pub fn enqueue(&self, session_id: &str, messages: &[Message], kind: &str) {
        if messages.is_empty() {
            return;
        }
        let mut full = matches!(kind, "compaction" | "import" | "reset" | "rewind");
        let (mut start, mut generation) = {
            let committed = match self.committed.lock() {
                Ok(committed) => committed,
                Err(_) => return,
            };
            if committed.session_id == session_id {
                (committed.seq, committed.generation)
            } else {
                (0, 0)
            }
        };
        if (messages.len() as i64) < start {
            // The conversation was rewound without a full-rewrite kind.
            full = true;
        }
        if full {
            start = 0;
            generation += 1;
        }
        let start_index = start.clamp(0, messages.len() as i64) as usize;
        let delta = messages[start_index..].to_vec();
        let write = Write {
            session_id: session_id.to_string(),
            start_seq: start,
            messages: delta,
            kind: kind.to_string(),
            full,
            generation,
        };
        let _ = self.tx.send(Request::Write(write));
        // Turn boundaries and rewrites are durability points: do not let the
        // caller observe a finished turn before it is readable on disk.
        if durable_kind(kind, full) {
            self.flush();
        }
    }

    /// Block until every previously queued checkpoint is durable.
    pub fn flush(&self) {
        let (ack, wait) = mpsc::channel();
        if self.tx.send(Request::Flush(ack)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }
    }

    /// Flush and stop the writer thread.
    pub fn shutdown(&self) {
        self.flush();
        let _ = self.tx.send(Request::Shutdown);
        if let Ok(mut thread) = self.thread.lock()
            && let Some(handle) = thread.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for CheckpointWriter {
    fn drop(&mut self) {
        let _ = self.tx.send(Request::Shutdown);
        if let Ok(thread) = self.thread.get_mut()
            && let Some(handle) = thread.take()
        {
            let _ = handle.join();
        }
    }
}

fn durable_kind(kind: &str, full: bool) -> bool {
    full || matches!(
        kind,
        "turn_end" | "compaction" | "import" | "reset" | "rewind"
    )
}

fn run(store: StateStore, rx: Receiver<Request>, committed: Arc<Mutex<Committed>>) {
    let mut pending: Vec<Write> = Vec::new();
    loop {
        let Ok(request) = rx.recv() else {
            flush_all(&store, &mut pending, &committed);
            return;
        };
        match request {
            Request::Write(write) => {
                merge(&mut pending, write);
                // Coalesce everything already queued before touching SQLite.
                let mut controls = Vec::new();
                while let Ok(next) = rx.try_recv() {
                    match next {
                        Request::Write(write) => merge(&mut pending, write),
                        other => controls.push(other),
                    }
                }
                flush_all(&store, &mut pending, &committed);
                for control in controls {
                    match control {
                        Request::Flush(ack) => {
                            let _ = ack.send(());
                        }
                        Request::Shutdown => return,
                        Request::Write(_) => {}
                    }
                }
            }
            Request::Flush(ack) => {
                flush_all(&store, &mut pending, &committed);
                let _ = ack.send(());
            }
            Request::Shutdown => {
                flush_all(&store, &mut pending, &committed);
                return;
            }
        }
    }
}

fn merge(pending: &mut Vec<Write>, write: Write) {
    if write.full {
        pending.retain(|slot| slot.session_id != write.session_id);
        pending.push(write);
        return;
    }
    if let Some(slot) = pending
        .iter_mut()
        .find(|slot| slot.session_id == write.session_id && slot.generation == write.generation)
    {
        // Newer slices start at or after older ones; keep the longest tail.
        if write.start_seq <= slot.start_seq {
            *slot = write;
        } else if write.start_seq >= slot.start_seq + slot.messages.len() as i64 {
            slot.messages.extend(write.messages);
            slot.start_seq = slot.start_seq.min(write.start_seq);
            slot.kind = write.kind;
        } else {
            let skip = (write.start_seq - slot.start_seq) as usize;
            if skip < slot.messages.len() {
                slot.messages.truncate(skip);
                slot.messages.extend(write.messages);
                slot.kind = write.kind;
            } else {
                *slot = write;
            }
        }
        return;
    }
    pending.push(write);
}

fn flush_all(store: &StateStore, pending: &mut Vec<Write>, committed: &Arc<Mutex<Committed>>) {
    for write in pending.drain(..) {
        if let Err(err) = write_one(store, &write, committed) {
            warn!(
                error = %err,
                session = %write.session_id,
                kind = %write.kind,
                "checkpoint write failed"
            );
        }
    }
}

fn write_one(
    store: &StateStore,
    write: &Write,
    committed: &Arc<Mutex<Committed>>,
) -> anyhow::Result<()> {
    let current = match committed.lock() {
        Ok(current) => current.clone(),
        Err(_) => Committed::default(),
    };

    // A newer generation means this write is a pre-compaction leftover.
    if write.session_id == current.session_id && write.generation < current.generation {
        debug!(
            session = %write.session_id,
            "dropping stale checkpoint generation"
        );
        return Ok(());
    }

    let durable = write.kind == "turn_end" || write.full || write.kind == "compaction";
    let level = if durable { "FULL" } else { "NORMAL" };
    let _ = store.set_synchronous(level);

    let end = if write.full {
        store.save_checkpoint(&write.session_id, &write.messages, &write.kind)?;
        write.messages.len() as i64
    } else {
        let same = current.session_id == write.session_id;
        let written = if same { current.seq } else { 0 };
        if !same {
            // New session: the buffered slice starts at zero by construction.
            store.append_messages(&write.session_id, write.start_seq, &write.messages)?;
            write.start_seq + write.messages.len() as i64
        } else if write.start_seq > written {
            // A gap means a stale write raced a compaction; a later checkpoint
            // will replay the tail from the newest committed position.
            debug!(
                session = %write.session_id,
                expected = written,
                got = write.start_seq,
                "skipping checkpoint with a sequence gap"
            );
            return Ok(());
        } else {
            let skip = (written - write.start_seq).max(0) as usize;
            if skip < write.messages.len() {
                store.append_messages(&write.session_id, written, &write.messages[skip..])?;
            }
            written.max(write.start_seq + write.messages.len() as i64)
        }
    };

    if let Ok(mut committed) = committed.lock() {
        committed.session_id = write.session_id.clone();
        committed.seq = end;
        committed.generation = write.generation;
    }
    if !write.full {
        store.save_checkpoint_marker(&write.session_id, &write.kind)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Message;

    fn store() -> (StateStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("test.db")).unwrap();
        (store, dir)
    }

    #[test]
    fn appends_only_the_tail() {
        let (store, _dir) = store();
        store
            .insert_session(&crate::state::SessionRecord {
                id: "s".to_string(),
                title: "t".to_string(),
                provider: String::new(),
                model: String::new(),
                cwd: "/tmp".to_string(),
                status: "idle".to_string(),
                turns: 0,
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        let writer = CheckpointWriter::spawn(store.clone());
        let messages = vec![Message::user("one"), Message::assistant(None, vec![])];
        writer.enqueue("s", &messages, "turn_start");
        writer.flush();
        assert_eq!(store.load_messages("s").unwrap().len(), 2);
        assert_eq!(store.last_seq("s").unwrap(), 1);

        let mut messages = messages;
        messages.push(Message::tool_result("1", "two"));
        writer.enqueue("s", &messages, "tool_result");
        writer.flush();
        assert_eq!(store.load_messages("s").unwrap().len(), 3);
        assert_eq!(store.last_seq("s").unwrap(), 2);
        writer.shutdown();
    }

    #[test]
    fn rewind_drops_stale_rows() {
        let (store, _dir) = store();
        let writer = CheckpointWriter::spawn(store.clone());
        let messages = vec![
            Message::user("one"),
            Message::user("two"),
            Message::user("three"),
        ];
        writer.enqueue("s", &messages, "turn_start");
        writer.flush();
        assert_eq!(store.load_messages("s").unwrap().len(), 3);

        writer.enqueue("s", &messages[..1], "turn_start");
        writer.flush();
        assert_eq!(store.load_messages("s").unwrap().len(), 1);
        writer.shutdown();
    }

    #[test]
    fn prime_keeps_restart_writes_incremental() {
        let (store, _dir) = store();
        let base: Vec<Message> = (0..200)
            .map(|index| Message::user(format!("m{index}")))
            .collect();
        store.append_messages("s", 0, &base).unwrap();
        assert_eq!(store.last_seq("s").unwrap(), 199);

        let writer = CheckpointWriter::spawn(store.clone());
        writer.prime("s");
        let mut messages = base.clone();
        messages.push(Message::user("new"));
        writer.enqueue("s", &messages, "turn_start");
        writer.flush();
        let loaded = store.load_messages("s").unwrap();
        assert_eq!(loaded.len(), 201);
        assert_eq!(loaded[200].content.as_deref(), Some("new"));
        writer.shutdown();
    }

    #[test]
    fn coalesces_bursts() {
        let (store, _dir) = store();
        let writer = CheckpointWriter::spawn(store.clone());
        let mut messages = vec![Message::user("one")];
        for index in 0..50 {
            messages.push(Message::user(format!("m{index}")));
            writer.enqueue("s", &messages, "tool_result");
        }
        writer.flush();
        let loaded = store.load_messages("s").unwrap();
        assert_eq!(loaded.len(), 51);
        assert_eq!(
            loaded.last().and_then(|message| message.content.as_deref()),
            Some("m49")
        );
        writer.shutdown();
    }
}
