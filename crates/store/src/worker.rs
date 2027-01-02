//! The owned bounded store worker and its typed async handle.
//!
//! Exactly one thread owns the SQLite connection for the lifetime of a store. Every
//! request crosses one explicitly bounded queue, so store pressure is visible as a
//! typed overload error instead of unbounded memory growth, and blocking database
//! work can never execute on a network owner or downstream Tokio task.
use crate::{
    encryption::{StoreEncryption, StoreOpenOptions},
    error::{CommitState, StoreError, StoreErrorKind},
    model::*,
    ops, schema,
};
use i2pr_irc_core::{ActivitySchedule, BufferId, ClientId, HistoryEventId, NetworkId};
use i2pr_irc_wire::IrcTimestamp;
use rusqlite::Connection;
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
};
use tokio::sync::{mpsc, oneshot};

/// Applies a raw 256-bit SQLCipher key before any application schema access. rusqlite's
/// safe PRAGMA surface builds a short SQL string internally; our only temporary copy is
/// itself zeroizing, and neither SQL text nor SQLite errors are exposed publicly.
pub(crate) fn apply_encryption_key(
    connection: &Connection,
    key: crate::StoreKey,
) -> Result<(), StoreError> {
    let encoded = crate::encryption::key_hex_literal(key);

    connection
        .pragma_update(None, "key", encoded.as_str())
        .map_err(|_| StoreError::new(StoreErrorKind::KeyRejected))?;
    let cipher_version = connection
        .pragma_query_value(None, "cipher_version", |row| row.get::<_, String>(0))
        .map_err(|_| StoreError::new(StoreErrorKind::EncryptionUnavailable))?;
    if cipher_version.is_empty() {
        return Err(StoreError::new(StoreErrorKind::EncryptionUnavailable));
    }
    // SQLCipher defers authentication until a page is read. Force that read before
    // schema classification, WAL setup, migration, or worker startup.
    connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|_| StoreError::new(StoreErrorKind::KeyRejected))?;
    Ok(())
}

#[cfg(test)]
mod encryption_backend_tests {
    use rusqlite::Connection;

    #[test]
    fn bundled_backend_reports_a_cipher_version_and_fts5() {
        let connection = Connection::open_in_memory().expect("in-memory database opens");
        let version = connection
            .pragma_query_value(None, "cipher_version", |row| row.get::<_, String>(0))
            .expect("cipher_version pragma is available");
        assert!(!version.is_empty(), "SQLCipher version is non-empty");
        connection
            .execute_batch("CREATE VIRTUAL TABLE cipher_fts_probe USING fts5(body)")
            .expect("bundled SQLCipher build enables FTS5");
    }
}

/// Explicit ingress ceiling. A caller that finds it full gets
/// [`StoreErrorKind::QueueOverloaded`] and must degrade explicitly; it never spins,
/// allocates a secondary unbounded queue, or blocks IRC control traffic.
pub const STORE_QUEUE_CAPACITY: usize = 256;
/// Bounded SQLite busy timeout. Lock contention fails as an explicit error instead of
/// parking a network owner thread indefinitely.
pub const STORE_BUSY_TIMEOUT_MS: u32 = 5_000;

/// One typed store operation. The variant set is closed: a caller cannot submit SQL
/// text or a closure, so network input can never reach the database engine directly.
enum Request {
    LoadNetworks(Reply<Result<Vec<NetworkRecord>, StoreError>>),
    SaveNetwork {
        record: Box<NetworkRecord>,
        reply: Reply<Result<SavedNetwork, StoreError>>,
    },
    RemoveNetwork {
        network: NetworkId,
        reply: Reply<Result<bool, StoreError>>,
    },
    AddDesiredChannel {
        network: NetworkId,
        channel: String,
        reply: Reply<Result<bool, StoreError>>,
    },
    /// The bouncer-owned presentation flag on one desired channel.
    ///
    /// It is its own request rather than a `SaveNetwork` because this is a presentation
    /// decision about membership the bouncer already holds: rewriting the whole record
    /// would race with a concurrent configuration edit and could resurrect stale fields.
    SetDesiredChannelDetached {
        network: NetworkId,
        channel: String,
        detached: bool,
        reply: Reply<Result<bool, StoreError>>,
    },
    RemoveDesiredChannel {
        network: NetworkId,
        channel: String,
        reply: Reply<Result<bool, StoreError>>,
    },
    LoadActivitySchedule {
        network: NetworkId,
        reply: Reply<Result<Option<ActivitySchedule>, StoreError>>,
    },
    SaveActivitySchedule {
        network: NetworkId,
        schedule: Option<ActivitySchedule>,
        reply: Reply<Result<(), StoreError>>,
    },
    /// One Network's stored registration actions, in replay order.
    LoadRegistrationActions {
        network: NetworkId,
        reply: Reply<Result<Vec<StoredRegistrationAction>, StoreError>>,
    },
    /// Replaces one Network's stored registration actions wholesale.
    SaveRegistrationActions {
        network: NetworkId,
        actions: Vec<StoredRegistrationAction>,
        reply: Reply<Result<usize, StoreError>>,
    },
    CreateClient {
        login: String,
        reply: Reply<Result<(ClientId, bool), StoreError>>,
    },
    ResolveBuffer {
        network: NetworkId,
        kind: BufferKind,
        target: String,
        reply: Reply<Result<BufferRecord, StoreError>>,
    },
    AppendHistory {
        events: Vec<NewHistoryEvent>,
        reply: Reply<Result<HistoryAppendResult, StoreError>>,
    },
    ResolveMsgId {
        network: NetworkId,
        msgid: String,
        reply: oneshot::Sender<Result<MsgidLookup, StoreError>>,
    },
    NearestEvent {
        buffer: BufferId,
        reference: IrcTimestamp,
        reply: oneshot::Sender<Result<NearestEvent, StoreError>>,
    },
    Search {
        query: Box<SearchQuery>,
        reply: oneshot::Sender<Result<Vec<SearchHit>, StoreError>>,
    },
    QueryHistory {
        query: Box<HistoryQuery>,
        reply: Reply<Result<Vec<HistoryEvent>, StoreError>>,
    },
    /// One bounded window centred on an anchor, for `AROUND`.
    HistoryAround {
        request: Box<HistoryAround>,
        reply: Reply<Result<Vec<HistoryEvent>, StoreError>>,
    },
    GetCursor {
        client: ClientId,
        buffer: BufferId,
        reply: Reply<Result<Option<HistoryEventId>, StoreError>>,
    },
    AdvanceCursor {
        client: ClientId,
        buffer: BufferId,
        to: HistoryEventId,
        reply: Reply<Result<HistoryEventId, StoreError>>,
    },
    AdvanceCursorIfNext {
        client: ClientId,
        buffer: BufferId,
        to: HistoryEventId,
        reply: Reply<Result<bool, StoreError>>,
    },
    GetReadMarker {
        buffer: BufferId,
        reply: Reply<Result<Option<HistoryEventId>, StoreError>>,
    },
    AdvanceReadMarker {
        buffer: BufferId,
        to: HistoryEventId,
        reply: Reply<Result<HistoryEventId, StoreError>>,
    },
    Retain {
        request: Box<RetentionRequest>,
        reply: Reply<Result<RetentionReport, StoreError>>,
    },
    /// Buffers with retained history inside a time window, for `TARGETS`.
    RecentTargets {
        network: NetworkId,
        /// Canonical protocol timestamps, matching what the `server_time` column holds.
        ///
        /// Named for the column, not for a unit: the value is text, and an i64 here would
        /// be compared against text by SQLite type order rather than by time.
        lower_unix_millis: IrcTimestamp,
        upper_unix_millis: IrcTimestamp,
        limit: usize,
        reply: Reply<Result<Vec<RecentTarget>, StoreError>>,
    },
    Health(Reply<Result<StoreHealth, StoreError>>),
    Flush(Reply<Result<(), StoreError>>),
}

/// One-shot bounded response path. Dropping it is a canceled request, which is why
/// mutations report an explicit [`CommitState`] rather than assuming rollback.
type Reply<T> = oneshot::Sender<T>;

struct Shared {
    health: Mutex<StoreHealth>,
    closing: Mutex<bool>,
    ready: Condvar,
    /// Test-only: an artificial per-request delay, used to simulate a slow or
    /// stalling disk so liveness under storage pressure can be qualified.
    ///
    /// This is a `#[doc(hidden)]` fixture affordance, not a production setting. It is
    /// never settable from a production path and defaults to zero.
    stall: Mutex<Option<std::time::Duration>>,
}

impl Shared {
    fn set_health(&self, value: StoreHealth) {
        *self.health.lock().expect("store health lock poisoned") = value;
    }
}

/// Typed async handle to the owned worker. Cloning it shares the one worker and the
/// one bounded queue; it never creates a second database connection.
#[derive(Clone)]
pub struct StoreHandle {
    sender: mpsc::Sender<Request>,
    shared: Arc<Shared>,
}

impl StoreHandle {
    /// Submits one typed request across the bounded ingress queue.
    ///
    /// Returns immediately when the queue is full rather than awaiting capacity, so a
    /// storage hiccup cannot stall the network owner's control path. Dropping the
    /// returned future cancels the request; a mutation may still have committed, so
    /// the caller must re-read durable state instead of assuming it rolled back.
    async fn submit<T>(
        &self,
        build: impl FnOnce(Reply<Result<T, StoreError>>) -> Request,
    ) -> Result<T, StoreError> {
        let (reply, response) = oneshot::channel();
        self.enqueue(build(reply))?;
        match response.await {
            Ok(value) => value,
            // The worker ended without answering. A mutation's commit state is
            // genuinely unknown, so that is exactly what the caller is told.
            Err(_) => Err(StoreError::mutating(
                StoreErrorKind::Stopped,
                CommitState::Unknown,
            )),
        }
    }

    fn enqueue(&self, request: Request) -> Result<(), StoreError> {
        let closing = self
            .shared
            .closing
            .lock()
            .expect("store admission lock poisoned");
        if *closing {
            return Err(StoreError::new(StoreErrorKind::Stopped));
        }
        self.sender
            .try_send(request)
            .map_err(|_| StoreError::new(StoreErrorKind::QueueOverloaded))?;
        self.shared.ready.notify_one();
        Ok(())
    }

    pub async fn load_networks(&self) -> Result<Vec<NetworkRecord>, StoreError> {
        self.submit(Request::LoadNetworks).await
    }
    pub async fn save_network(&self, record: &NetworkRecord) -> Result<SavedNetwork, StoreError> {
        self.submit(|reply| Request::SaveNetwork {
            record: Box::new(record.clone()),
            reply,
        })
        .await
    }
    pub async fn remove_network(&self, network: NetworkId) -> Result<bool, StoreError> {
        self.submit(|reply| Request::RemoveNetwork { network, reply })
            .await
    }
    /// Returns None only for a known Network without an enabled policy.
    pub async fn load_activity_schedule(
        &self,
        network: NetworkId,
    ) -> Result<Option<ActivitySchedule>, StoreError> {
        self.submit(|reply| Request::LoadActivitySchedule { network, reply })
            .await
    }

    /// Replaces the whole policy atomically; None disables it.
    pub async fn save_activity_schedule(
        &self,
        network: NetworkId,
        schedule: Option<&ActivitySchedule>,
    ) -> Result<(), StoreError> {
        self.submit(|reply| Request::SaveActivitySchedule {
            network,
            schedule: schedule.cloned(),
            reply,
        })
        .await
    }

    /// Reads one Network's stored registration actions, in replay order.
    ///
    /// Bounded by the store's own ceiling, so a caller replaying them cannot be handed a
    /// list larger than the runtime is willing to emit.
    pub async fn load_registration_actions(
        &self,
        network: NetworkId,
    ) -> Result<Vec<StoredRegistrationAction>, StoreError> {
        self.submit(|reply| Request::LoadRegistrationActions { network, reply })
            .await
    }

    /// Replaces one Network's stored registration actions wholesale.
    pub async fn save_registration_actions(
        &self,
        network: NetworkId,
        actions: &[StoredRegistrationAction],
    ) -> Result<usize, StoreError> {
        self.submit(|reply| Request::SaveRegistrationActions {
            network,
            actions: actions.to_vec(),
            reply,
        })
        .await
    }

    pub async fn add_desired_channel(
        &self,
        network: NetworkId,
        channel: &str,
    ) -> Result<bool, StoreError> {
        self.submit(|reply| Request::AddDesiredChannel {
            network,
            channel: channel.to_owned(),
            reply,
        })
        .await
    }
    /// Records or clears one desired channel's detached presentation flag.
    ///
    /// Returns false when the channel is not desired on this Network. An ambiguous
    /// commit is reported as [`CommitState::Unknown`], never as success: the caller must
    /// re-read durable state to learn whether the flag landed.
    pub async fn set_desired_channel_detached(
        &self,
        network: NetworkId,
        channel: &str,
        detached: bool,
    ) -> Result<bool, StoreError> {
        self.submit(|reply| Request::SetDesiredChannelDetached {
            network,
            channel: channel.to_owned(),
            detached,
            reply,
        })
        .await
    }
    pub async fn remove_desired_channel(
        &self,
        network: NetworkId,
        channel: &str,
    ) -> Result<bool, StoreError> {
        self.submit(|reply| Request::RemoveDesiredChannel {
            network,
            channel: channel.to_owned(),
            reply,
        })
        .await
    }
    pub async fn create_client(&self, login: &str) -> Result<(ClientId, bool), StoreError> {
        self.submit(|reply| Request::CreateClient {
            login: login.to_owned(),
            reply,
        })
        .await
    }
    pub async fn resolve_buffer(
        &self,
        network: NetworkId,
        kind: BufferKind,
        target: &str,
    ) -> Result<BufferRecord, StoreError> {
        self.submit(|reply| Request::ResolveBuffer {
            network,
            kind,
            target: target.to_owned(),
            reply,
        })
        .await
    }
    pub async fn append_history(
        &self,
        events: &[NewHistoryEvent],
    ) -> Result<HistoryAppendResult, StoreError> {
        self.submit(|reply| Request::AppendHistory {
            events: events.to_vec(),
            reply,
        })
        .await
    }
    /// Resolves a `msgid=` reference within one Network.
    pub async fn resolve_msgid(
        &self,
        network: NetworkId,
        msgid: &str,
    ) -> Result<MsgidLookup, StoreError> {
        self.submit(|reply| Request::ResolveMsgId {
            network,
            msgid: msgid.to_owned(),
            reply,
        })
        .await
    }

    /// Finds the events bracketing one canonical protocol timestamp in one buffer.
    pub async fn nearest_event(
        &self,
        buffer: BufferId,
        reference: IrcTimestamp,
    ) -> Result<NearestEvent, StoreError> {
        self.submit(|reply| Request::NearestEvent {
            buffer,
            reference,
            reply,
        })
        .await
    }

    /// Runs one bounded search over one Network's retained history.
    pub async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, StoreError> {
        self.submit(|reply| Request::Search {
            query: Box::new(query.clone()),
            reply,
        })
        .await
    }

    pub async fn query_history(
        &self,
        query: &HistoryQuery,
    ) -> Result<Vec<HistoryEvent>, StoreError> {
        self.submit(|reply| Request::QueryHistory {
            query: Box::new(*query),
            reply,
        })
        .await
    }

    /// A bounded window centred on one anchor event.
    pub async fn history_around(
        &self,
        request: &HistoryAround,
    ) -> Result<Vec<HistoryEvent>, StoreError> {
        self.submit(|reply| Request::HistoryAround {
            request: Box::new(*request),
            reply,
        })
        .await
    }
    /// Buffers whose newest retained event falls inside a time window.
    pub async fn recent_targets(
        &self,
        network: NetworkId,
        lower: IrcTimestamp,
        upper: IrcTimestamp,
        limit: usize,
    ) -> Result<Vec<RecentTarget>, StoreError> {
        self.submit(|reply| Request::RecentTargets {
            network,
            lower_unix_millis: lower,
            upper_unix_millis: upper,
            limit,
            reply,
        })
        .await
    }
    pub async fn get_cursor(
        &self,
        client: ClientId,
        buffer: BufferId,
    ) -> Result<Option<HistoryEventId>, StoreError> {
        self.submit(|reply| Request::GetCursor {
            client,
            buffer,
            reply,
        })
        .await
    }
    pub async fn advance_cursor(
        &self,
        client: ClientId,
        buffer: BufferId,
        to: HistoryEventId,
    ) -> Result<HistoryEventId, StoreError> {
        self.submit(|reply| Request::AdvanceCursor {
            client,
            buffer,
            to,
            reply,
        })
        .await
    }
    /// Queues a conditional cursor commit without waiting for storage.
    /// The result is true only after the next retained event was durably retired.
    pub fn try_advance_cursor_if_next(
        &self,
        client: ClientId,
        buffer: BufferId,
        to: HistoryEventId,
    ) -> Result<oneshot::Receiver<Result<bool, StoreError>>, StoreError> {
        let (reply, response) = oneshot::channel();
        self.enqueue(Request::AdvanceCursorIfNext {
            client,
            buffer,
            to,
            reply,
        })?;
        Ok(response)
    }
    pub async fn get_read_marker(
        &self,
        buffer: BufferId,
    ) -> Result<Option<HistoryEventId>, StoreError> {
        self.submit(|reply| Request::GetReadMarker { buffer, reply })
            .await
    }
    pub async fn advance_read_marker(
        &self,
        buffer: BufferId,
        to: HistoryEventId,
    ) -> Result<HistoryEventId, StoreError> {
        self.submit(|reply| Request::AdvanceReadMarker { buffer, to, reply })
            .await
    }
    pub async fn retain(&self, request: &RetentionRequest) -> Result<RetentionReport, StoreError> {
        self.submit(|reply| Request::Retain {
            request: Box::new(*request),
            reply,
        })
        .await
    }
    /// Current bounded store health. Never reports a payload, endpoint, or secret.
    pub async fn health(&self) -> Result<StoreHealth, StoreError> {
        self.submit(Request::Health).await
    }
    /// Waits until every request queued before this call has completed.
    ///
    /// Because the queue is FIFO, a barrier submitted now can only be answered after
    /// all earlier work. A test can therefore use this to reach a deterministic
    /// point without sleeping.
    pub async fn flush(&self) -> Result<(), StoreError> {
        self.submit(Request::Flush).await
    }
    /// Installs or clears the test-only per-request stall.
    #[doc(hidden)]
    pub fn set_stall(&self, stall: Option<std::time::Duration>) {
        *self.shared.stall.lock().expect("stall lock poisoned") = stall;
    }

    /// Remaining ingress capacity, for bounded-load assertions.
    pub fn queue_capacity(&self) -> usize {
        self.sender.capacity()
    }
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

/// Owns the worker thread and the database it opens.
pub struct Store {
    handle: StoreHandle,
    worker: Option<JoinHandle<()>>,
}

impl Store {
    /// Opens (creating if absent) the database and starts the owned worker.
    ///
    /// Startup validates application identity and schema compatibility *before* any
    /// normal request is served. A database this build cannot serve is a startup
    /// failure, not a runtime condition the bouncer tries to work around.
    pub fn open(path: &StorePath) -> Result<Self, StoreError> {
        Self::open_with_options(path, StoreOpenOptions::plaintext())
    }

    pub fn open_with(path: &StorePath, busy_timeout_ms: u32) -> Result<Self, StoreError> {
        Self::open_stalled(path, busy_timeout_ms, None)
    }

    /// Opens with an explicit encryption policy. The encrypted key is consumed and
    /// zeroized after SQLCipher accepts it, before schema validation or migration.
    pub fn open_with_options(
        path: &StorePath,
        options: StoreOpenOptions,
    ) -> Result<Self, StoreError> {
        Self::open_stalled_with_options(path, STORE_BUSY_TIMEOUT_MS, None, options)
    }

    /// Opens a store that delays every request by `stall`.
    ///
    /// Test-only: it exists so integrated qualification can prove that a stalled
    /// store degrades storage without starving IRC control traffic. It is not part of
    /// the production request surface and no production path can set it.
    #[doc(hidden)]
    pub fn open_stalled(
        path: &StorePath,
        busy_timeout_ms: u32,
        stall: Option<std::time::Duration>,
    ) -> Result<Self, StoreError> {
        Self::open_stalled_with_options(path, busy_timeout_ms, stall, StoreOpenOptions::plaintext())
    }

    /// Opens with an explicit encryption policy. The artificial delay is test-only.
    #[doc(hidden)]
    pub fn open_stalled_with_options(
        path: &StorePath,
        busy_timeout_ms: u32,
        stall: Option<std::time::Duration>,
        options: StoreOpenOptions,
    ) -> Result<Self, StoreError> {
        let mut connection = match path {
            StorePath::Memory => Connection::open_in_memory(),
            StorePath::File(location) => {
                if let Some(parent) = location.parent()
                    && !parent.as_os_str().is_empty()
                    && !parent.exists()
                {
                    return Err(StoreError::new(StoreErrorKind::Open));
                }
                Connection::open(location)
            }
        }
        .map_err(|_| StoreError::new(StoreErrorKind::Open))?;
        if let StoreEncryption::Encrypted(key) = options.encryption {
            apply_encryption_key(&connection, key)?;
        }
        schema::open_and_migrate(&connection, busy_timeout_ms)?;
        let shared = Arc::new(Shared {
            health: Mutex::new(StoreHealth::Ready),
            closing: Mutex::new(false),
            ready: Condvar::new(),
            stall: Mutex::new(stall),
        });
        let (sender, mut receiver) = mpsc::channel::<Request>(STORE_QUEUE_CAPACITY);
        let worker = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("i2pr-irc-store".to_owned())
                .spawn(move || {
                    run_worker(&mut connection, &mut receiver, &shared);
                })
                .map_err(|_| StoreError::new(StoreErrorKind::Open))?
        };
        Ok(Self {
            handle: StoreHandle { sender, shared },
            worker: Some(worker),
        })
    }

    pub fn handle(&self) -> &StoreHandle {
        &self.handle
    }

    /// Clones the shared typed handle. Every clone shares the one bounded queue and
    /// the one connection.
    pub fn handle_clone(&self) -> StoreHandle {
        self.handle.clone()
    }

    /// Stops the worker after draining queued work, then joins it so no database
    /// call outlives the store.
    pub fn shutdown(mut self) -> Result<(), StoreError> {
        self.close()
    }

    fn close(&mut self) -> Result<(), StoreError> {
        {
            let mut closing = self
                .handle
                .shared
                .closing
                .lock()
                .expect("store admission lock poisoned");
            *closing = true;
            self.handle.shared.ready.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| StoreError::new(StoreErrorKind::Stopped))?;
        }
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// The single owner of the connection. It never leaves this loop.
fn run_worker(
    connection: &mut Connection,
    receiver: &mut mpsc::Receiver<Request>,
    shared: &Shared,
) {
    loop {
        let request = {
            // The predicate and admission share a short lock, so a request cannot
            // arrive between observing an empty queue and sleeping or closing.
            let mut closing = shared
                .closing
                .lock()
                .expect("store admission lock poisoned");
            loop {
                match receiver.try_recv() {
                    Ok(request) => break Some(request),
                    Err(mpsc::error::TryRecvError::Empty) if !*closing => {
                        closing = shared
                            .ready
                            .wait(closing)
                            .expect("store admission lock poisoned");
                    }
                    Err(_) => break None,
                }
            }
        };
        let Some(request) = request else { break };
        // The worker executes every accepted request, including a request already
        // removed from the queue when shutdown begins. No database call holds
        // the admission lock.
        let stall = *shared.stall.lock().expect("stall lock poisoned");
        if let Some(stall) = stall {
            std::thread::sleep(stall);
        }
        execute(connection, request);
    }
    shared.set_health(StoreHealth::Stopped);
}

macro_rules! answer {
    ($reply:expr, $value:expr) => {{
        // A canceled caller simply drops its reply. The operation already ran, which
        // is exactly why mutations report their own commit state.
        let _ = $reply.send($value);
    }};
}

/// Runs one request against the owned connection.
fn execute(connection: &mut Connection, request: Request) {
    match request {
        Request::LoadNetworks(reply) => answer!(reply, ops::load_networks(connection)),
        Request::SaveNetwork { record, reply } => {
            answer!(reply, ops::save_network(connection, &record))
        }
        Request::RemoveNetwork { network, reply } => {
            answer!(reply, ops::remove_network(connection, network))
        }
        Request::AddDesiredChannel {
            network,
            channel,
            reply,
        } => answer!(
            reply,
            ops::add_desired_channel(connection, network, &channel)
        ),
        Request::SetDesiredChannelDetached {
            network,
            channel,
            detached,
            reply,
        } => answer!(
            reply,
            ops::set_desired_channel_detached(connection, network, &channel, detached)
        ),
        Request::RemoveDesiredChannel {
            network,
            channel,
            reply,
        } => answer!(
            reply,
            ops::remove_desired_channel(connection, network, &channel)
        ),
        Request::LoadActivitySchedule { network, reply } => {
            answer!(reply, ops::load_activity_schedule(connection, network))
        }
        Request::SaveActivitySchedule {
            network,
            schedule,
            reply,
        } => answer!(
            reply,
            ops::save_activity_schedule(connection, network, schedule.as_ref())
        ),
        Request::LoadRegistrationActions { network, reply } => {
            answer!(reply, ops::load_registration_actions(connection, network))
        }
        Request::SaveRegistrationActions {
            network,
            actions,
            reply,
        } => answer!(
            reply,
            ops::save_registration_actions(connection, network, &actions)
        ),
        Request::CreateClient { login, reply } => {
            answer!(reply, ops::create_client(connection, &login))
        }
        Request::ResolveBuffer {
            network,
            kind,
            target,
            reply,
        } => answer!(
            reply,
            ops::resolve_buffer(connection, network, kind, &target)
        ),
        Request::AppendHistory { events, reply } => {
            answer!(reply, ops::append_history(connection, &events))
        }
        Request::ResolveMsgId {
            network,
            msgid,
            reply,
        } => {
            answer!(reply, ops::resolve_msgid(connection, network, &msgid))
        }
        Request::NearestEvent {
            buffer,
            reference,
            reply,
        } => {
            answer!(reply, ops::nearest_event(connection, buffer, &reference))
        }
        Request::Search { query, reply } => {
            answer!(reply, ops::search(connection, query.as_ref()))
        }
        Request::QueryHistory { query, reply } => {
            answer!(reply, ops::query_history(connection, &query))
        }
        Request::HistoryAround { request, reply } => {
            answer!(reply, ops::history_around(connection, &request))
        }
        Request::GetCursor {
            client,
            buffer,
            reply,
        } => answer!(reply, ops::get_cursor(connection, client, buffer)),
        Request::AdvanceCursor {
            client,
            buffer,
            to,
            reply,
        } => answer!(reply, ops::advance_cursor(connection, client, buffer, to)),
        Request::AdvanceCursorIfNext {
            client,
            buffer,
            to,
            reply,
        } => answer!(
            reply,
            ops::advance_cursor_if_next(connection, client, buffer, to)
        ),
        Request::GetReadMarker { buffer, reply } => {
            answer!(reply, ops::get_read_marker(connection, buffer))
        }
        Request::AdvanceReadMarker { buffer, to, reply } => {
            answer!(reply, ops::advance_read_marker(connection, buffer, to))
        }
        Request::RecentTargets {
            network,
            lower_unix_millis,
            upper_unix_millis,
            limit,
            reply,
        } => {
            answer!(
                reply,
                ops::recent_targets(
                    connection,
                    network,
                    &lower_unix_millis,
                    &upper_unix_millis,
                    limit
                )
            )
        }
        Request::Retain { request, reply } => answer!(reply, ops::retain(connection, &request)),
        Request::Health(reply) => {
            let _ = reply.send(Ok(StoreHealth::Ready));
        }
        // The queue is FIFO, so answering this proves every earlier request has
        // already been answered. That makes it a deterministic test barrier.
        Request::Flush(reply) => {
            let _ = reply.send(Ok(()));
        }
    }
}

#[cfg(test)]
mod ingress_tests {
    use super::*;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
        time::{Duration, Instant},
    };

    #[tokio::test]
    async fn the_ingress_queue_is_bounded_and_overload_is_typed() {
        let store = Store::open(&StorePath::Memory).expect("store opens");
        let handle = store.handle_clone();
        assert_eq!(handle.queue_capacity(), STORE_QUEUE_CAPACITY);
        let (first, accepted, flush) = {
            // Hold the existing fixture stall lock across admission, not a timed
            // race against the worker. It cannot execute the first request yet.
            let _gate = handle.shared.stall.lock().expect("stall lock");
            let mut cx = Context::from_waker(Waker::noop());
            let mut first = Box::pin(handle.health());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let deadline = Instant::now() + Duration::from_secs(10);
            while handle.queue_capacity() != STORE_QUEUE_CAPACITY {
                assert!(
                    Instant::now() < deadline,
                    "worker did not dequeue first request"
                );
                std::thread::yield_now();
            }
            let mut accepted = Vec::with_capacity(STORE_QUEUE_CAPACITY - 1);
            for _ in 0..STORE_QUEUE_CAPACITY - 1 {
                let mut request = Box::pin(handle.health());
                assert!(request.as_mut().poll(&mut cx).is_pending());
                accepted.push(request);
            }
            // The final slot is a FIFO barrier behind all earlier health requests.
            let mut flush = Box::pin(handle.flush());
            assert!(flush.as_mut().poll(&mut cx).is_pending());
            assert_eq!(handle.queue_capacity(), 0);
            let mut refused = Box::pin(handle.health());
            match refused.as_mut().poll(&mut cx) {
                Poll::Ready(Err(error)) => {
                    assert_eq!(*error.kind(), StoreErrorKind::QueueOverloaded)
                }
                _ => panic!("a full queue must refuse without waiting"),
            }
            (first, accepted, flush)
        };

        flush.await.expect("flush drains every queued request");
        // A barrier receipt proves each preceding reply is already ready; disable
        // cooperative poll deferral solely for this readiness observation.
        tokio::task::unconstrained(async {
            let mut cx = Context::from_waker(Waker::noop());
            for mut request in std::iter::once(first).chain(accepted) {
                assert!(
                    matches!(
                        request.as_mut().poll(&mut cx),
                        Poll::Ready(Ok(StoreHealth::Ready))
                    ),
                    "flush must follow every accepted reply"
                );
            }
        })
        .await;
        assert_eq!(handle.queue_capacity(), STORE_QUEUE_CAPACITY);
        assert_eq!(handle.health().await.expect("ready"), StoreHealth::Ready);
        store.shutdown().expect("store shuts down");
    }
}
