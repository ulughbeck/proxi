use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use tracing_subscriber::layer::Context as LayerContext;

use super::{Prefix, Record};
use crate::pricing::{Catalog, Price};
use crate::quota::Sample;

/// Retention runs this often, and whenever the writer is flushed.
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
/// Prompt prefixes remembered for comparison, one per session, account, and model.
const PREFIX_SESSIONS: usize = 512;

enum Write {
    Record(Box<Record>),
    Log { at: i64, level: String, target: String, request_id: Option<String>, fields: Value },
    Prices(Catalog),
    Quota(Sample),
    Flush(tokio::sync::oneshot::Sender<std::result::Result<(), String>>),
}

/// The last prompt's prefix segment hashes for one key, and when it was seen.
type Remembered = (Instant, Vec<u64>);

#[derive(Clone)]
pub struct LogStore {
    path: std::path::PathBuf,
    sender: mpsc::SyncSender<Write>,
    lost: Arc<AtomicU64>,
    prices: Arc<RwLock<Catalog>>,
    prefixes: Arc<Mutex<HashMap<String, Remembered>>>,
    quota_samples: Arc<Mutex<HashMap<(String, String), i64>>>,
    capture_content: bool,
}

impl LogStore {
    pub fn open(path: &Path, config: &crate::config::Observability) -> Result<Self> {
        Self::open_with(path, config, true)
    }

    /// Opens the log database without pruning historical rows, for short-lived startup error logging when the user's
    /// configured retention could not be loaded.
    pub fn open_without_prune(path: &Path) -> Result<Self> {
        Self::open_with(path, &crate::config::Observability::default(), false)
    }

    fn open_with(path: &Path, config: &crate::config::Observability, retention: bool) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        // One writer owns recovery and retention. Readers may open the database at any time.
        let lock_path = path.with_extension("sqlite.lock");
        let lock = private_file(&lock_path)?;
        lock.try_lock().context("another proxi owns this log database")?;
        private_file(path)?;
        let connection = Connection::open(path).context("open log database")?;
        connection.busy_timeout(Duration::from_secs(2))?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > 1 {
            bail!("log database uses a newer schema ({version})");
        }
        connection.execute_batch(SCHEMA)?;
        let quota_samples = {
            let mut query = connection.prepare(
                "SELECT account,provider,MAX(at) AS latest FROM quota_samples GROUP BY account,provider ORDER BY latest DESC LIMIT 4096",
            )?;
            query
                .query_map([], |row| Ok(((row.get::<_, String>(0)?, row.get::<_, String>(1)?), row.get::<_, i64>(2)?)))?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?
        };
        connection.execute(
            "UPDATE requests SET outcome='interrupted',detail=json_set(detail,'$.outcome','interrupted') WHERE outcome='in_progress'",
            [],
        )?;
        let cached: Option<String> =
            connection.query_row("SELECT data FROM prices WHERE id=1", [], |row| row.get(0)).optional()?;
        let prices = cached.and_then(|data| serde_json::from_str(&data).ok()).unwrap_or_default();
        let (sender, receiver) = mpsc::sync_channel(1024);
        let lost = Arc::new(AtomicU64::new(0));
        let worker_lost = lost.clone();
        let config = config.clone();
        let capture_content = config.capture_content;
        std::thread::Builder::new().name("proxi-logs".into()).spawn(move || {
            let _lock = lock;
            writer(connection, &receiver, &worker_lost, &config, retention);
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            sender,
            lost,
            prices: Arc::new(RwLock::new(prices)),
            prefixes: Default::default(),
            quota_samples: Arc::new(Mutex::new(quota_samples)),
            capture_content,
        })
    }

    pub fn capture_content(&self) -> bool {
        self.capture_content
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Updates lost to a full queue or a failed write since the server started.
    pub fn lost_records(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    fn send(&self, write: Write) {
        if self.sender.try_send(write).is_err() {
            report_loss(&self.lost, &"the log queue is full");
        }
    }

    pub(super) fn record(&self, record: Record) {
        self.send(Write::Record(Box::new(record)));
    }

    /// Compares a prompt's prefix segments with the previous prompt under the same key, and remembers them.
    pub(super) fn prefix(&self, key: String, segments: Vec<(String, u64)>) -> Option<Prefix> {
        let hashes = segments.iter().map(|(_, hash)| *hash).collect();
        let mut prefixes = self.prefixes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if prefixes.len() >= PREFIX_SESSIONS
            && !prefixes.contains_key(&key)
            && let Some(oldest) = prefixes.iter().min_by_key(|(_, (at, _))| *at).map(|(key, _)| key.clone())
        {
            prefixes.remove(&oldest);
        }
        let (_, previous) = prefixes.insert(key, (Instant::now(), hashes))?;
        let reused = previous.iter().zip(&segments).take_while(|(old, (_, new))| *old == new).count();
        Some(Prefix {
            segments: segments.len(),
            previous: previous.len(),
            reused,
            changed: (reused < previous.len())
                .then(|| segments.get(reused).map_or_else(|| "truncated".into(), |(name, _)| name.clone())),
        })
    }

    pub fn price(&self, provider: &str, model: &str) -> Option<Price> {
        let vendor = provider.split('-').next()?;
        let vendor = if vendor == "gemini" { "google" } else { vendor };
        self.prices.read().unwrap_or_else(std::sync::PoisonError::into_inner).get(&format!("{vendor}/{model}")).cloned()
    }

    pub fn set_prices(&self, catalog: Catalog) {
        *self.prices.write().unwrap_or_else(std::sync::PoisonError::into_inner) = catalog.clone();
        self.send(Write::Prices(catalog));
    }

    /// Queues one valid quota reading per account and provider every five minutes.
    pub fn quota_sample(&self, account: &str, provider: &str, usage: &crate::usage::Usage) {
        let Some(sample) = Sample::from_usage(account, provider, usage) else { return };
        let key = (account.to_string(), provider.to_string());
        let mut samples = self.quota_samples.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if samples.get(&key).is_some_and(|at| sample.at <= *at || sample.at - *at < 300_000) {
            return;
        }
        if samples.len() >= 4096
            && !samples.contains_key(&key)
            && let Some(oldest) = samples.iter().min_by_key(|(_, at)| *at).map(|(key, _)| key.clone())
        {
            samples.remove(&oldest);
        }
        if self.sender.try_send(Write::Quota(sample.clone())).is_ok() {
            samples.insert(key, sample.at);
        } else {
            report_loss(&self.lost, &"the log queue is full");
        }
    }

    /// Cached prices are usable offline. Updating them never holds an inference request.
    pub async fn refresh_prices(&self) -> Result<()> {
        let fetched =
            self.prices.read().unwrap_or_else(std::sync::PoisonError::into_inner).values().map(|p| p.fetched_at).max();
        if fetched.is_some_and(|at| chrono::Utc::now().timestamp_millis() - at < 24 * 3600 * 1000) {
            return Ok(());
        }
        let value = tokio::time::timeout(Duration::from_secs(30), async {
            let client = crate::gateway::http_client()?;
            let response = client.get("https://models.dev/api.json").send().await?;
            if !response.status().is_success() {
                bail!("models.dev returned HTTP {}", response.status());
            }
            let bytes = crate::auth::oauth::read_body(response, 32 * 1024 * 1024).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
        })
        .await
        .context("models.dev price refresh timed out")??;
        let prices = crate::pricing::catalog(&value, chrono::Utc::now().timestamp_millis());
        if prices.is_empty() {
            bail!("models.dev returned no supported model prices");
        }
        self.set_prices(prices);
        Ok(())
    }

    /// Waits until everything queued so far is written and retention has run.
    pub async fn flush(&self) -> Result<()> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut write = Write::Flush(sender);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self.sender.try_send(write) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => bail!("log writer stopped"),
                Err(mpsc::TrySendError::Full(value)) => write = value,
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("log writer queue did not drain");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::timeout_at(deadline, receiver)
            .await
            .context("log writer flush timed out")?
            .context("log writer stopped")?
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    pub fn layer<S>(&self) -> impl tracing_subscriber::Layer<S>
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        LogLayer(self.clone())
    }
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn report_loss(lost: &AtomicU64, error: &dyn std::fmt::Display) {
    let count = lost.fetch_add(1, Ordering::Relaxed) + 1;
    if count == 1 || count.is_multiple_of(128) {
        eprintln!("proxi: log storage lost {count} updates ({error}); check disk space and writer load");
    }
}

/// Writes whatever is queued in one transaction, so a burst of requests costs one commit.
fn writer(
    mut db: Connection,
    receiver: &mpsc::Receiver<Write>,
    lost: &AtomicU64,
    config: &crate::config::Observability,
    retention: bool,
) {
    let mut pruned = Instant::now();
    if retention && let Err(error) = prune(&mut db, config) {
        eprintln!("proxi: log retention failed: {error}");
    }
    loop {
        let mut batch = match receiver.recv_timeout(PRUNE_INTERVAL) {
            Ok(write) => vec![write],
            Err(mpsc::RecvTimeoutError::Timeout) => vec![],
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        while batch.len() < 256
            && let Ok(write) = receiver.try_recv()
        {
            batch.push(write);
        }
        let mut flushes = Vec::new();
        // Keep only the latest snapshot for each request ID when multiple updates arrive in the same batch.
        let mut latest_record = HashMap::<String, usize>::new();
        for (index, write) in batch.iter().enumerate() {
            if let Write::Record(record) = write {
                latest_record.insert(record.id.clone(), index);
            }
        }
        match db.transaction() {
            Ok(transaction) => {
                for (index, write) in batch.into_iter().enumerate() {
                    let result = match write {
                        Write::Record(record) => {
                            if latest_record.get(&record.id).copied() == Some(index) {
                                save_record(&transaction, &record)
                            } else {
                                Ok(())
                            }
                        }
                        Write::Log { at, level, target, request_id, fields } => transaction
                            .prepare_cached(
                                "INSERT INTO logs(at,level,target,request_id,fields) VALUES(?1,?2,?3,?4,?5)",
                            )
                            .and_then(|mut stmt| {
                                stmt.execute(params![at, level, target, request_id, fields.to_string()])
                            })
                            .map(|_| ()),
                        Write::Prices(prices) => transaction
                            .prepare_cached("INSERT OR REPLACE INTO prices(id,data) VALUES(1,?1)")
                            .and_then(|mut stmt| stmt.execute([serde_json::to_string(&prices).unwrap_or_default()]))
                            .map(|_| ()),
                        Write::Quota(sample) => transaction
                            .prepare_cached(
                                "INSERT INTO quota_samples(account,provider,at,windows)
                                 SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (
                                   SELECT 1 FROM quota_samples WHERE account=?1 AND provider=?2
                                   AND at>?3-300000
                                 )",
                            )
                            .and_then(|mut stmt| {
                                stmt.execute(params![
                                    sample.account,
                                    sample.provider,
                                    sample.at,
                                    serde_json::to_string(&sample.windows).unwrap_or_default()
                                ])
                            })
                            .map(|_| ()),
                        Write::Flush(done) => {
                            flushes.push(done);
                            Ok(())
                        }
                    };
                    if let Err(error) = result {
                        report_loss(lost, &error);
                    }
                }
                if let Err(error) = transaction.commit() {
                    report_loss(lost, &error);
                }
            }
            Err(error) => report_loss(lost, &error),
        }
        if !flushes.is_empty() || (retention && pruned.elapsed() >= PRUNE_INTERVAL) {
            let result = if retention {
                pruned = Instant::now();
                let result = prune(&mut db, config).map_err(|error| error.to_string());
                if let Err(error) = &result {
                    eprintln!("proxi: log retention failed: {error}");
                }
                result
            } else {
                Ok(())
            };
            for done in flushes {
                let _ = done.send(result.clone());
            }
        }
    }
    let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
}

fn save_record(db: &Connection, record: &Record) -> rusqlite::Result<()> {
    let ms = |n: Option<u64>| n.and_then(|n| i64::try_from(n).ok());
    let mut request_stmt = db.prepare_cached(
        "INSERT OR REPLACE INTO requests(id,parent_id,started_at,path,transport,operation,client,client_ip,user_agent,session_id,model,status,outcome,duration_ms,first_output_ms,detail)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
    )?;
    request_stmt.execute(params![
        record.id,
        record.parent_id,
        record.started_at,
        record.path,
        record.transport,
        record.operation,
        record.caller.client,
        record.caller.client_ip.map(|ip| ip.to_string()),
        record.caller.user_agent,
        record.session_id,
        record.requested_model,
        record.status,
        record.outcome.as_str(),
        ms(record.duration_ms),
        ms(record.first_output_ms),
        serde_json::to_string(record).unwrap_or_default(),
    ])?;
    if !record.attempts.is_empty() {
        let mut attempt_stmt = db.prepare_cached(
            "INSERT OR REPLACE INTO attempts(request_id,number,account,billing,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,estimated_usd,detail)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?;
        for attempt in &record.attempts {
            attempt_stmt.execute(params![
                record.id,
                attempt.number as i64,
                attempt.account,
                attempt.billing,
                ms(attempt.tokens.input),
                ms(attempt.tokens.output),
                ms(attempt.tokens.cache_read),
                ms(attempt.tokens.cache_write),
                attempt.estimated_usd,
                serde_json::to_string(attempt).unwrap_or_default(),
            ])?;
        }
    }
    Ok(())
}

fn prune(db: &mut Connection, config: &crate::config::Observability) -> rusqlite::Result<()> {
    let before = chrono::Utc::now().timestamp_millis() - i64::from(config.retention_days) * 86400 * 1000;
    let tx = db.transaction()?;
    tx.execute("DELETE FROM quota_samples WHERE at<?1", [before])?;
    let deleted_requests = tx.execute(
        "DELETE FROM requests WHERE started_at<?1 OR (outcome!='in_progress' AND id IN
         (SELECT id FROM requests WHERE outcome!='in_progress' ORDER BY started_at DESC, rowid DESC LIMIT -1 OFFSET ?2))",
        params![before, config.max_requests],
    )?;
    if deleted_requests > 0 {
        tx.execute("DELETE FROM attempts WHERE request_id NOT IN (SELECT id FROM requests)", [])?;
    }
    tx.execute(
        "DELETE FROM logs WHERE at<?1 OR id IN (SELECT id FROM logs ORDER BY id DESC LIMIT -1 OFFSET ?2)",
        params![before, i64::from(config.max_requests) * 10],
    )?;
    tx.commit()
}

struct LogLayer(LogStore);
#[derive(Default)]
struct Fields(BTreeMap<String, Value>);
impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if matches!(field.name(), "authorization" | "api_key" | "access_token" | "refresh_token") {
            return;
        }
        self.0.insert(field.name().into(), format!("{value:?}").chars().take(4096).collect::<String>().into());
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record_debug(field, &tracing::field::display(value));
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().into(), value.into());
    }
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.0.insert(field.name().into(), value.into());
    }
    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.0.insert(field.name().into(), value.into());
    }
}
impl<S> tracing_subscriber::Layer<S> for LogLayer
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &tracing::span::Attributes<'_>, id: &tracing::Id, context: LayerContext<'_, S>) {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        if let Some(span) = context.span(id) {
            span.extensions_mut().insert(fields);
        }
    }
    fn on_event(&self, event: &tracing::Event<'_>, context: LayerContext<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut request_id = None;
        if let Some(scope) = context.event_scope(event) {
            for span in scope.from_root() {
                if let Some(span_fields) = span.extensions().get::<Fields>()
                    && let Some(id) = span_fields.0.get("request_id").and_then(Value::as_str)
                {
                    request_id = Some(id.to_string());
                }
            }
        }
        self.0.send(Write::Log {
            at: chrono::Utc::now().timestamp_millis(),
            level: event.metadata().level().to_string(),
            target: event.metadata().target().into(),
            request_id,
            fields: serde_json::to_value(fields.0).unwrap_or_default(),
        });
    }
}

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS requests (
 id TEXT PRIMARY KEY, parent_id TEXT, started_at INTEGER NOT NULL, path TEXT NOT NULL, transport TEXT NOT NULL,
 operation TEXT, client TEXT NOT NULL, client_ip TEXT, user_agent TEXT, session_id TEXT, model TEXT,
 status INTEGER, outcome TEXT NOT NULL, duration_ms INTEGER, first_output_ms INTEGER, detail TEXT NOT NULL
);
DROP INDEX IF EXISTS requests_time;
CREATE INDEX IF NOT EXISTS requests_time_id ON requests(started_at, id);
CREATE INDEX IF NOT EXISTS requests_parent ON requests(parent_id);
CREATE TABLE IF NOT EXISTS attempts (
 request_id TEXT NOT NULL, number INTEGER NOT NULL, account TEXT NOT NULL, billing TEXT NOT NULL,
 input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER,
 estimated_usd REAL, detail TEXT NOT NULL,
 PRIMARY KEY(request_id, number)
) WITHOUT ROWID;
-- Every total the reports sum, so they never read the large details, which lie scattered across the file.
CREATE INDEX IF NOT EXISTS attempts_totals ON attempts(request_id, account, input_tokens, output_tokens,
 cache_read_tokens, cache_write_tokens, estimated_usd);
CREATE TABLE IF NOT EXISTS logs(id INTEGER PRIMARY KEY, at INTEGER NOT NULL, level TEXT NOT NULL, target TEXT NOT NULL, request_id TEXT, fields TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS logs_request ON logs(request_id);
CREATE INDEX IF NOT EXISTS logs_time ON logs(at);
CREATE TABLE IF NOT EXISTS prices(id INTEGER PRIMARY KEY CHECK(id=1), data TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS quota_samples (
 account TEXT NOT NULL, provider TEXT NOT NULL, at INTEGER NOT NULL, windows TEXT NOT NULL,
 PRIMARY KEY(account,provider,at)
);
CREATE INDEX IF NOT EXISTS quota_samples_time ON quota_samples(at);
PRAGMA user_version=1;
";
