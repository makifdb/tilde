//! Background writer and on-disk records for subagent tasks.

use super::*;

/// On-disk form of a finished task and its resumable child transcript.
/// Stored under `<session>.blobs/subagents/agent-<id>.json` so `--resume`
/// can restore the `/tasks` history and continue a partial agent. The child
/// transcript is kept in a sidecar file written only when a run reaches a
/// message boundary, so live turn/tool/usage updates stay small.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PersistedTask {
    pub(super) id: u64,
    pub(super) role: SubagentRole,
    pub(super) label: String,
    pub(super) prompt: String,
    pub(super) status: SubagentStatus,
    pub(super) background: bool,
    pub(super) turns: u32,
    pub(super) usage: Usage,
    pub(super) result: Option<SubagentResult>,
    pub(super) error: Option<String>,
    pub(super) model: String,
    pub(super) variant: Option<String>,
    pub(super) claimed_usage: bool,
    pub(super) search: bool,
    #[serde(default, skip_serializing)]
    pub(super) messages: Vec<Message>,
    pub(super) notify_agent: String,
    pub(super) context_window_tokens: usize,
    pub(super) worktree: Option<ResumeWorktree>,
    pub(super) cwd: PathBuf,
    pub(super) scope: Vec<String>,
    #[serde(default)]
    pub(super) profile: Option<AgentProfile>,
}

enum WriteJob {
    Write { path: PathBuf, bytes: Vec<u8> },
    Flush(Sender<()>),
}

#[derive(Default)]
pub(super) struct WriterState {
    tx: Option<Sender<WriteJob>>,
    pub(super) handle: Option<JoinHandle<()>>,
}

/// Debounced atomic writer for task metadata. The mutex-protected turn loop
/// only enqueues small snapshots; a dedicated thread coalesces updates and
/// replaces files atomically so readers never observe truncated JSON.
#[derive(Default)]
pub(super) struct TaskWriter {
    pub(super) state: Mutex<WriterState>,
}

impl TaskWriter {
    fn enqueue(&self, path: PathBuf, bytes: Vec<u8>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.tx.is_none() {
            let (tx, rx) = mpsc::channel::<WriteJob>();
            match std::thread::Builder::new()
                .name("tilde-task-writer".to_string())
                .spawn(move || writer_loop(rx))
            {
                Ok(handle) => {
                    state.handle = Some(handle);
                    state.tx = Some(tx);
                }
                Err(_) => {
                    drop(state);
                    let _ = write_atomic(&path, &bytes);
                    return;
                }
            }
        }
        if let Some(tx) = &state.tx {
            let job = WriteJob::Write {
                path: path.clone(),
                bytes,
            };
            if let Err(error) = tx.send(job) {
                if let WriteJob::Write { path, bytes } = error.0 {
                    drop(state);
                    let _ = write_atomic(&path, &bytes);
                }
            }
        }
    }

    pub(super) fn flush(&self) {
        let tx = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tx.clone()
        };
        let Some(tx) = tx else {
            return;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        if tx.send(WriteJob::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

impl Drop for TaskWriter {
    fn drop(&mut self) {
        let (tx, handle) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.tx.take(), state.handle.take())
        };
        drop(tx);
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn writer_loop(rx: Receiver<WriteJob>) {
    let mut batch: HashMap<PathBuf, Vec<u8>> = HashMap::new();
    let mut flushes: Vec<Sender<()>> = Vec::new();
    loop {
        match rx.recv() {
            Ok(WriteJob::Write { path, bytes }) => {
                batch.insert(path, bytes);
            }
            Ok(WriteJob::Flush(ack)) => {
                flushes.push(ack);
            }
            Err(_) => {
                flush_write_batch(&mut batch);
                break;
            }
        }
        while let Ok(job) = rx.try_recv() {
            match job {
                WriteJob::Write { path, bytes } => {
                    batch.insert(path, bytes);
                }
                WriteJob::Flush(ack) => flushes.push(ack),
            }
        }
        flush_write_batch(&mut batch);
        for ack in flushes.drain(..) {
            let _ = ack.send(());
        }
    }
}

fn flush_write_batch(batch: &mut HashMap<PathBuf, Vec<u8>>) {
    for (path, bytes) in batch.drain() {
        let _ = write_atomic(&path, &bytes);
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("task");
    let temp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = std::fs::write(&temp, bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn task_file(blob_dir: &Path, id: u64) -> PathBuf {
    blob_dir.join("subagents").join(format!("agent-{id}.json"))
}

pub(super) fn task_messages_file(blob_dir: &Path, id: u64) -> PathBuf {
    blob_dir
        .join("subagents")
        .join(format!("agent-{id}.messages.json"))
}

pub(super) fn persist_messages_locked(inner: &Inner, id: u64) {
    let Some(state) = inner.resumes.get(&id) else {
        return;
    };
    let path = task_messages_file(state.context.blob_dir(), id);
    if let Ok(bytes) = serde_json::to_vec(&state.messages) {
        let _ = write_atomic(&path, &bytes);
    }
}

pub(super) fn persist_locked(inner: &Inner, id: u64) {
    let Some(entry) = inner.entries.get(&id) else {
        return;
    };
    let state = inner.resumes.get(&id);
    let meta = inner.meta.get(&id);
    if state.is_none() && meta.is_none() {
        return;
    }
    let Some(blob_dir) = state
        .map(|state| state.context.blob_dir().to_path_buf())
        .or_else(|| meta.map(|meta| meta.blob_dir.clone()))
    else {
        return;
    };
    let path = task_file(&blob_dir, id);
    let payload = PersistedTask {
        id: entry.id,
        role: entry.role,
        label: entry.label.clone(),
        prompt: entry.prompt.clone(),
        status: entry.status,
        background: entry.background,
        turns: entry.turns,
        usage: entry.usage,
        result: entry.result.clone(),
        error: entry.error.clone(),
        model: entry.model.clone(),
        variant: entry.variant.clone(),
        claimed_usage: inner.claimed_usage.contains(&id),
        search: state
            .map(|state| state.search)
            .or_else(|| meta.map(|meta| meta.search))
            .unwrap_or(false),
        messages: Vec::new(),
        notify_agent: state
            .map(|state| state.notify_agent.clone())
            .or_else(|| meta.map(|meta| meta.notify_agent.clone()))
            .unwrap_or_else(|| "main".to_string()),
        context_window_tokens: state
            .map(|state| state.context_window_tokens)
            .or_else(|| meta.map(|meta| meta.context_window_tokens))
            .unwrap_or(0),
        worktree: state
            .and_then(|state| state.worktree.clone())
            .or_else(|| meta.and_then(|meta| meta.worktree.clone())),
        cwd: state
            .map(|state| state.context.cwd().to_path_buf())
            .or_else(|| meta.map(|meta| meta.cwd.clone()))
            .unwrap_or_default(),
        scope: state
            .and_then(|state| {
                state
                    .context
                    .write_scope()
                    .map(|scope| scope.patterns().to_vec())
            })
            .or_else(|| meta.map(|meta| meta.scope.clone()))
            .unwrap_or_default(),
        profile: state
            .and_then(|state| state.profile.clone())
            .or_else(|| meta.and_then(|meta| meta.profile.clone())),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
        inner.writer.enqueue(path, bytes);
    }
}

pub(super) fn remove_persisted_locked(inner: &Inner, id: u64) {
    let blob_dir = inner
        .resumes
        .get(&id)
        .map(|state| state.context.blob_dir().to_path_buf())
        .or_else(|| inner.meta.get(&id).map(|meta| meta.blob_dir.clone()));
    if let Some(blob_dir) = blob_dir {
        inner.writer.flush();
        let _ = std::fs::remove_file(task_file(&blob_dir, id));
        let _ = std::fs::remove_file(task_messages_file(&blob_dir, id));
    }
}
