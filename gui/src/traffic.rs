//! Activity traffic is read from retained logs, independently of the capped UI list.
pub mod identity;
pub mod read;
pub mod stats;

use crate::logs::Entry;
use crate::traffic::identity::{Identities, Reason, Resolution, Source, UNIDENTIFIED};
use crate::traffic::stats::count;
use chrono::{DateTime, Local};
use coport::routing::Service;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Endpoint category, not an assertion that the upstream actually charged quota.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum TrafficScope {
    All,
    #[default]
    Model,
}

/// Traffic counts requests to an app. A CONNECT has one only as the
/// configured client of its tunnel's first request; see the proxy's log.
fn included_in_scope(entry: &Entry, scope: TrafficScope) -> bool {
    if entry.service().is_none() {
        return false;
    }
    let model_event = entry.event.starts_with("model_call_");
    match scope {
        TrafficScope::All => !model_event,
        TrafficScope::Model => model_event || is_historical_http_call(entry),
    }
}

fn is_historical_http_call(entry: &Entry) -> bool {
    // One HTTP model request is one call even before per-call events existed.
    // Upgraded GET connections cannot tell us how many generations occurred.
    !entry.event.starts_with("model_call_")
        && !entry.fields.contains_key("model_call_id")
        && entry.get("method") == Some("POST")
        && coport::observability::model_calls::is_model_endpoint(
            "POST",
            entry.get("path").unwrap_or(""),
        )
}

// Later lifecycle stages supply the outcome and credential, but a request is
// counted from its first recorded event, including an open WebSocket connection.
fn lifecycle_rank(entry: &Entry) -> u8 {
    if entry.is_request_end() || entry.is_model_call_end() {
        return 4;
    }
    match entry.event.as_str() {
        "upstream_response" | "model_call_updated" => 3,
        "route_selected" => 2,
        "request_received" | "model_call_started" => 1,
        _ => 0,
    }
}

/// The fields traffic reads from log records; file summaries keep only these.
const FIELDS: [&str; 23] = [
    "account_id",
    "credential_ref",
    "account_label",
    "cache_creation_input_tokens",
    "cached_input_tokens",
    "duration_ms",
    "input_tokens",
    "method",
    "model_call_id",
    "output_tokens",
    "path",
    "provider",
    "received_bytes",
    "request_id",
    "service",
    "status",
    "upstream_base_url",
    "proxy_endpoint",
    "proxy",
    "first_token_ms",
    "forwarded_first_token_ms",
    "location_cooldown_actual_ms",
    "response_streaming",
];

/// A request or model call merged from its lifecycle records. The most
/// advanced stage names the outcome, and each field comes from the most
/// advanced record holding it, the one read first on a tie. Merging is
/// associative, so per-file summaries combine to the same result.
#[derive(Clone)]
struct Record {
    time: Option<DateTime<Local>>,
    rank: u8,
    event: Arc<str>,
    /// Index in `FIELDS`, rank of the record supplying it, and value.
    fields: Vec<(u8, u8, Arc<str>)>,
}

impl Record {
    fn new(entry: &Entry, strings: &mut Strings) -> Self {
        let rank = lifecycle_rank(entry);
        Self {
            time: entry.time,
            rank,
            event: strings.get(&entry.event),
            fields: FIELDS
                .iter()
                .enumerate()
                .filter_map(|(key, name)| Some((key as u8, rank, strings.get(entry.get(name)?))))
                .collect(),
        }
    }

    /// Adds a record read after this one.
    fn merge(&mut self, later: &Record) {
        self.time = self.time.into_iter().chain(later.time).min();
        if later.rank > self.rank {
            self.rank = later.rank;
            self.event = later.event.clone();
        }
        for (key, rank, value) in &later.fields {
            match self.fields.iter_mut().find(|field| field.0 == *key) {
                Some(field) if field.1 >= *rank => {}
                Some(field) => *field = (*key, *rank, value.clone()),
                None => self.fields.push((*key, *rank, value.clone())),
            }
        }
    }

    fn entry(&self) -> Entry {
        Entry {
            seq: 0,
            time: self.time,
            event: self.event.to_string(),
            fields: self
                .fields
                .iter()
                .map(|(key, _, value)| {
                    (
                        FIELDS[*key as usize].to_owned(),
                        Value::String(value.to_string()),
                    )
                })
                .collect(),
        }
    }
}

/// Shares the values a file repeats, such as services, paths and upstreams,
/// so cached summaries stay small.
#[derive(Default)]
struct Strings(HashSet<Arc<str>>);

impl Strings {
    fn get(&mut self, value: &str) -> Arc<str> {
        if let Some(shared) = self.0.get(value) {
            return shared.clone();
        }
        let shared: Arc<str> = value.into();
        self.0.insert(shared.clone());
        shared
    }
}

/// What one log file contributes to traffic in one scope, before the time
/// window and the current configuration apply.
#[derive(Clone, Default)]
struct FileTraffic {
    scan_end: i64,
    latest_event: Option<i64>,
    /// Logged account labels by service and ID, each at its first sighting.
    evidence: Vec<(String, String, String)>,
    requests: BTreeMap<String, Record>,
    /// Request ends without an ID, with a hash of the whole logged record so
    /// a line read from two files counts once.
    uncorrelated: Vec<(u64, Record)>,
    explicit_call_requests: HashSet<String>,
}

impl FileTraffic {
    /// Whether every event read so far lies before both this summary's end
    /// and `end`: then lines added later extend it to `end` exactly as a new
    /// scan to `end` would read the whole file.
    fn extendable_to(&self, end: i64) -> bool {
        self.latest_event
            .is_none_or(|last| last < self.scan_end && last < end)
    }
    fn scan_many(file: File, selections: &[(TrafficScope, i64)]) -> Result<Vec<Self>, String> {
        let mut traffic: Vec<_> = selections
            .iter()
            .map(|(_, end)| Self {
                scan_end: *end,
                ..Self::default()
            })
            .collect();
        let mut sighted: Vec<HashSet<_>> = selections.iter().map(|_| HashSet::new()).collect();
        let mut strings = Strings::default();
        for_each_line(file, |entry| {
            for ((traffic, sighted), (scope, _)) in
                traffic.iter_mut().zip(&mut sighted).zip(selections)
            {
                traffic.observe(&entry, *scope, sighted, &mut strings);
            }
        })?;
        Ok(traffic)
    }
    fn observe(
        &mut self,
        entry: &Entry,
        scope: TrafficScope,
        sighted: &mut HashSet<(String, String, String)>,
        strings: &mut Strings,
    ) {
        // Retain safe identity evidence even when the corresponding request is
        // outside the selected window. Current configuration mappings win.
        if let (Some(id), Some(label)) = (entry.get("account_id"), entry.get("account_label"))
            && !id.is_empty()
            && !label.is_empty()
            && let Some(service) = entry.service()
        {
            let evidence = (service.label().to_owned(), id.to_owned(), label.to_owned());
            if sighted.insert(evidence.clone()) {
                self.evidence.push(evidence);
            }
        }
        if !included_in_scope(entry, scope) || lifecycle_rank(entry) == 0 {
            return;
        }
        let Some(at) = entry.time.map(|t| t.timestamp_millis()) else {
            return;
        };
        // Even excluded events constrain reuse at another snapshot boundary.
        self.latest_event = Some(self.latest_event.map_or(at, |last| last.max(at)));
        if at >= self.scan_end {
            return;
        }
        let call = entry.event.starts_with("model_call_");
        if let Some(id) = entry
            .get(if call { "model_call_id" } else { "request_id" })
            .filter(|id| !id.is_empty())
        {
            if call && let Some(request_id) = entry.get("request_id").filter(|id| !id.is_empty()) {
                self.explicit_call_requests.insert(request_id.to_owned());
            }
            let id = format!("{}:{id}", if call { "call" } else { "request" });
            let record = Record::new(entry, strings);
            match self.requests.get_mut(&id) {
                Some(current) => current.merge(&record),
                None => {
                    self.requests.insert(id, record);
                }
            }
        } else if entry.is_request_end()
            && (scope == TrafficScope::All || is_historical_http_call(entry))
        {
            // Uncorrelated connection events can only be counted separately.
            // New model-call events always require their explicit call ID.
            use std::hash::{Hash, Hasher};
            let mut hash = std::hash::DefaultHasher::new();
            (
                &entry.event,
                entry.time,
                serde_json::to_string(&entry.fields).unwrap_or_default(),
            )
                .hash(&mut hash);
            self.uncorrelated
                .push((hash.finish(), Record::new(entry, strings)));
        }
    }
}

/// A log file that no longer changes, by its identity and contents' stamp.
#[derive(Clone, PartialEq, Eq, Hash)]
struct FileStamp {
    #[cfg(unix)]
    node: (u64, u64),
    #[cfg(not(unix))]
    path: std::path::PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// Summaries of rotated files, which do not change once written. Unused ones
/// are dropped, so a long range read once does not stay in memory.
type Summaries = HashMap<(FileStamp, bool), (Instant, Arc<FileTraffic>)>;
static SUMMARIES: Mutex<Option<Summaries>> = Mutex::new(None);
/// The live file's summary per scope up to its last complete line. A later
/// read parses only the lines added since; a rotated, truncated or replaced
/// file, or a summary that cut an event off at its end, is read again whole.
struct LiveTraffic {
    stamp: FileStamp,
    offset: u64,
    /// The bytes just before `offset`, so a file rewritten in place is noticed.
    before: Vec<u8>,
    used: Instant,
    traffic: Arc<FileTraffic>,
}
type LiveSummaries = HashMap<(std::path::PathBuf, bool), LiveTraffic>;
static LIVE: Mutex<Option<LiveSummaries>> = Mutex::new(None);
impl FileStamp {
    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        return self.node == other.node;
        #[cfg(not(unix))]
        return self.path == other.path;
    }
}
/// One lock per rotated file being summarized: a concurrent reader waits for
/// the scan in progress and reuses its cached result instead of parsing again.
static SCANNING: Mutex<Option<HashMap<FileStamp, Arc<Mutex<()>>>>> = Mutex::new(None);
#[cfg(test)]
static LIVE_SCANS: Mutex<Option<HashMap<std::path::PathBuf, usize>>> = Mutex::new(None);
#[cfg(test)]
static ARCHIVE_SCANS: Mutex<Option<HashMap<std::path::PathBuf, usize>>> = Mutex::new(None);
#[cfg(test)]
pub(crate) fn archive_scans(path: &Path) -> usize {
    ARCHIVE_SCANS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|counts| counts.get(path))
        .copied()
        .unwrap_or(0)
}
#[cfg(test)]
pub(crate) fn live_scans(path: &Path) -> usize {
    LIVE_SCANS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|counts| counts.get(path))
        .copied()
        .unwrap_or(0)
}
const SUMMARY_TTL: Duration = Duration::from_secs(600);

struct SnapshotFile {
    summary: Arc<FileTraffic>,
    archived_modified: Option<i64>,
}

/// One immutable scan per scope/end shared by all ranges in a refresh.
pub(crate) struct Snapshot {
    end: i64,
    all: Vec<SnapshotFile>,
    model: Vec<SnapshotFile>,
}
impl Snapshot {
    #[cfg(test)]
    pub(crate) fn load(path: &Path, end: i64) -> Result<Self, String> {
        Self::load_range(path, end, 43200)
    }
    #[cfg(test)]
    pub(crate) fn load_range(path: &Path, end: i64, minutes: u64) -> Result<Self, String> {
        Ok(Self::load_many(
            path,
            &[end],
            minutes,
            &[TrafficScope::All, TrafficScope::Model],
        )?
        .remove(0))
    }
    /// Read and parse each file once while retaining separate lifecycle state
    /// for every scope/boundary. Later events must not leak into older windows.
    pub(crate) fn load_many(
        path: &Path,
        ends: &[i64],
        minutes: u64,
        scopes: &[TrafficScope],
    ) -> Result<Vec<Self>, String> {
        let Some(first) = ends.iter().min() else {
            return Ok(Vec::new());
        };
        let selections: Vec<_> = ends
            .iter()
            .flat_map(|end| scopes.iter().map(move |scope| (*scope, *end)))
            .collect();
        let mut files =
            file_summaries_many(path, first - minutes as i64 * 60_000, &selections)?.into_iter();
        Ok(ends
            .iter()
            .map(|end| {
                let mut snapshot = Self {
                    end: *end,
                    all: Vec::new(),
                    model: Vec::new(),
                };
                for scope in scopes {
                    let selected = files.next().unwrap();
                    match scope {
                        TrafficScope::All => snapshot.all = selected,
                        TrafficScope::Model => snapshot.model = selected,
                    }
                }
                snapshot
            })
            .collect())
    }
}
#[derive(Clone, Copy)]
pub(crate) enum ReadSource<'a> {
    Path(&'a Path),
    Snapshot(&'a Snapshot),
}
impl ReadSource<'_> {
    fn entries(
        self,
        start: i64,
        end: i64,
        scope: TrafficScope,
        labels: &mut BTreeMap<(String, String), String>,
    ) -> Result<Vec<Entry>, String> {
        match self {
            Self::Path(path) => processed_entries(path, start, end, scope, labels),
            Self::Snapshot(snapshot) => {
                if end != snapshot.end {
                    return Err("Traffic snapshot boundary differs".into());
                }
                let files = match scope {
                    TrafficScope::All => &snapshot.all,
                    TrafficScope::Model => &snapshot.model,
                };
                Ok(entries_from_files(files, start, end, scope, labels))
            }
        }
    }
}

/// Each file's contribution, in file order; see `for_each_file`. A summary
/// is reusable across boundaries only when both include every relevant event.
/// Keep one summary per file/scope so historical snapshots cannot grow the cache.
fn file_summaries(
    path: &Path,
    start: i64,
    scope: TrafficScope,
    end: i64,
) -> Result<Vec<SnapshotFile>, String> {
    Ok(file_summaries_many(path, start, &[(scope, end)])?.remove(0))
}
fn file_summaries_many(
    path: &Path,
    start: i64,
    selections: &[(TrafficScope, i64)],
) -> Result<Vec<Vec<SnapshotFile>>, String> {
    let backup = path.with_file_name(format!(
        "{}.1",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    // Files are independent: parse them on a bounded set of threads and
    // combine the results in file order, exactly as a sequential read would.
    let jobs: Vec<_> = ordered_files(path, start)?
        .into_iter()
        .map(|job| Mutex::new(Some((job.0 == path, job))))
        .collect();
    let results: Vec<_> = jobs.iter().map(|_| Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = ParseWorkers::claim(jobs.len());
    std::thread::scope(|scope| {
        for _ in 0..workers.count {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else { break };
                    let Some((live, (file_path, file))) = job.lock().unwrap().take() else {
                        continue;
                    };
                    #[cfg(test)]
                    if live && !selections.is_empty() {
                        *LIVE_SCANS
                            .lock()
                            .unwrap()
                            .get_or_insert_with(HashMap::new)
                            .entry(path.to_owned())
                            .or_default() += 1;
                    }
                    let result = summarize_file(&backup, live, &file_path, file, selections);
                    *results[index].lock().unwrap() = Some(result);
                }
            });
        }
    });
    let mut summaries: Vec<Vec<SnapshotFile>> = selections.iter().map(|_| Vec::new()).collect();
    #[cfg(unix)]
    let mut identities = std::collections::HashSet::new();
    for result in results {
        let Some(scanned) = result.into_inner().unwrap().transpose()? else {
            continue;
        };
        let Some(scanned) = scanned else { continue };
        // Rotation between the two opens can return the same file twice.
        #[cfg(unix)]
        if !identities.insert(scanned.stamp.node) {
            continue;
        }
        for (summaries, summary) in summaries.iter_mut().zip(scanned.results) {
            summaries.push(SnapshotFile {
                summary,
                archived_modified: scanned.archived_modified,
            });
        }
    }
    Ok(summaries)
}

/// Parse threads across all concurrent reads stay within the machine's cores;
/// every read keeps at least its own thread, so it never waits for a budget.
static PARSE_WORKERS: Mutex<usize> = Mutex::new(0);
struct ParseWorkers {
    count: usize,
}
impl ParseWorkers {
    fn claim(files: usize) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let mut active = PARSE_WORKERS.lock().unwrap();
        let count = cores.saturating_sub(*active).clamp(1, 8).min(files.max(1));
        *active += count;
        Self { count }
    }
}
impl Drop for ParseWorkers {
    fn drop(&mut self) {
        *PARSE_WORKERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= self.count;
    }
}

struct ScannedFile {
    #[cfg(unix)]
    stamp: FileStamp,
    archived_modified: Option<i64>,
    results: Vec<Arc<FileTraffic>>,
}

/// Summarize one file for every selection, reusing cached archive summaries.
/// A missing archive (pruned meanwhile) yields `None`.
fn summarize_file(
    backup: &Path,
    live: bool,
    file_path: &Path,
    file: Option<File>,
    selections: &[(TrafficScope, i64)],
) -> Result<Option<ScannedFile>, String> {
    let file = match file {
        Some(file) => file,
        None => match File::open(file_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot read traffic history".to_owned()),
        },
    };
    let meta = file
        .metadata()
        .map_err(|_| "Cannot read traffic history".to_owned())?;
    let archived_modified = if live || file_path == backup {
        None
    } else {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_millis() as i64)
    };
    let stamp = FileStamp {
        #[cfg(unix)]
        node: {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        },
        #[cfg(not(unix))]
        path: file_path.to_owned(),
        len: meta.len(),
        modified: meta.modified().ok(),
    };
    if live {
        let results = summarize_live(file_path, &file, &stamp, selections)?;
        return Ok(Some(ScannedFile {
            #[cfg(unix)]
            stamp,
            archived_modified,
            results,
        }));
    }
    // The live file is summarized on its own, so it needs no scan lock.
    let scan_lock = (!live).then(|| {
        SCANNING
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .entry(stamp.clone())
            .or_default()
            .clone()
    });
    let guard = scan_lock.as_ref().map(|lock| lock.lock().unwrap());
    let mut results: Vec<Option<Arc<FileTraffic>>> = selections.iter().map(|_| None).collect();
    if !live {
        let mut cache = SUMMARIES.lock().unwrap();
        let cache = cache.get_or_insert_with(HashMap::new);
        cache.retain(|_, (used, _)| used.elapsed() < SUMMARY_TTL);
        for (result, (scope, end)) in results.iter_mut().zip(selections) {
            if let Some((used, summary)) =
                cache.get_mut(&(stamp.clone(), *scope == TrafficScope::Model))
            {
                let complete = summary
                    .latest_event
                    .is_none_or(|last| last < summary.scan_end && last < *end);
                if summary.scan_end == *end || complete {
                    *used = Instant::now();
                    *result = Some(summary.clone());
                }
            }
        }
    }
    let missing: Vec<_> = results
        .iter()
        .enumerate()
        .filter_map(|(i, value)| value.is_none().then_some(i))
        .collect();
    if !missing.is_empty() {
        #[cfg(test)]
        if !live {
            *ARCHIVE_SCANS
                .lock()
                .unwrap()
                .get_or_insert_with(HashMap::new)
                .entry(file_path.to_owned())
                .or_default() += 1;
        }
        let pending: Vec<_> = missing.iter().map(|i| selections[*i]).collect();
        let scanned = FileTraffic::scan_many(file, &pending)?;
        for (i, summary) in missing.into_iter().zip(scanned) {
            let summary = Arc::new(summary);
            if !live {
                SUMMARIES
                    .lock()
                    .unwrap()
                    .get_or_insert_with(HashMap::new)
                    .insert(
                        (stamp.clone(), selections[i].0 == TrafficScope::Model),
                        (Instant::now(), summary.clone()),
                    );
            }
            results[i] = Some(summary);
        }
    }
    drop(guard);
    if let Some(lock) = scan_lock {
        let mut scanning = SCANNING.lock().unwrap();
        // Only the registry and this reader hold it: nobody else is waiting.
        if Arc::strong_count(&lock) == 2
            && let Some(map) = scanning.as_mut()
        {
            map.remove(&stamp);
        }
    }
    Ok(Some(ScannedFile {
        #[cfg(unix)]
        stamp,
        archived_modified,
        results: results.into_iter().map(Option::unwrap).collect(),
    }))
}

/// Logged configuration identity counted in a group without an exact match.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceTraffic {
    name: String,
    base: Option<String>,
    /// `None` when the user's choice applies exactly.
    reason: Option<Reason>,
    requests: u64,
}
#[cfg(test)]
impl SourceTraffic {
    pub fn new(name: &str, base: Option<String>, reason: Option<Reason>, requests: u64) -> Self {
        Self {
            name: name.into(),
            base,
            reason,
            requests,
        }
    }
}

/// One account's totals while a window is counted.
struct CredentialTraffic {
    service: Service,
    credential: String,
    stats: crate::data_api::Stats,
    source_counts: BTreeMap<Source, (Option<Reason>, u64)>,
}
impl CredentialTraffic {
    fn into_account(self) -> crate::traffic::stats::Account {
        let sources = self
            .source_counts
            .into_iter()
            .map(|(source, (reason, requests))| SourceTraffic {
                name: source.name,
                base: source.base,
                reason,
                requests,
            })
            .collect();
        crate::traffic::stats::Account::new(self.service, self.credential, sources, self.stats)
    }
}

pub fn read(
    path: &Path,
    minutes: u64,
    labels: &BTreeMap<(String, String), String>,
    scope: TrafficScope,
    identities: &Identities,
) -> Result<crate::traffic::stats::View, String> {
    read_at(
        ReadSource::Path(path),
        minutes,
        labels,
        scope,
        identities,
        Local::now().timestamp_millis(),
    )
}
fn read_at(
    source: ReadSource<'_>,
    minutes: u64,
    labels: &BTreeMap<(String, String), String>,
    scope: TrafficScope,
    identities: &Identities,
    end: i64,
) -> Result<crate::traffic::stats::View, String> {
    let bucket_minutes = match minutes {
        30 => 1,
        360 => 15,
        720 => 30,
        1440 => 60,
        10080 => 360,
        43200 => 1440,
        _ => return Err("Unsupported traffic range".into()),
    };
    let start = end - minutes as i64 * 60_000;
    let mut groups = BTreeMap::new();
    let mut labels = labels.clone();
    for entry in source.entries(start, end, scope, &mut labels)? {
        let Some(service) = entry.service() else {
            continue;
        };
        let resolved = identities.resolve(&entry, service.label(), &labels);
        aggregate(
            &mut groups,
            &entry,
            service,
            Span {
                start,
                end,
                bucket_minutes,
            },
            &labels,
            resolved,
        );
    }
    Ok(crate::traffic::stats::View::counted_here(
        scope,
        crate::traffic::stats::Window {
            start,
            end,
            bucket_minutes,
        },
        groups
            .into_values()
            .map(CredentialTraffic::into_account)
            .collect(),
        identities.targets(),
    ))
}

fn add_tokens(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

fn credential_name(
    entry: &Entry,
    service: &str,
    labels: &BTreeMap<(String, String), String>,
    resolved: Option<&Resolution>,
) -> String {
    resolved.map(|r| r.label.clone()).unwrap_or_else(|| {
        ["provider", "account_id", "account_label"]
            .into_iter()
            .filter_map(|key| entry.get(key))
            .find_map(|name| labels.get(&(service.to_owned(), name.to_owned())).cloned())
            .or_else(|| {
                // Google routing treats email case-insensitively; traffic must
                // do the same when a configured address has different casing.
                if service != Service::Antigravity.label() {
                    return None;
                }
                let account = entry.get("account_id").filter(|id| id.contains('@'))?;
                let matches: BTreeSet<_> = labels
                    .iter()
                    .filter(|((s, id), _)| s == service && id.eq_ignore_ascii_case(account.trim()))
                    .map(|(_, label)| label.clone())
                    .collect();
                (matches.len() == 1).then(|| matches.into_iter().next().unwrap())
            })
            .unwrap_or_else(|| UNIDENTIFIED.into())
    })
}

/// A traffic window's bounds in milliseconds and its bucket width.
#[derive(Clone, Copy)]
struct Span {
    start: i64,
    end: i64,
    bucket_minutes: u64,
}

fn aggregate(
    groups: &mut BTreeMap<(Service, String), CredentialTraffic>,
    e: &Entry,
    service: Service,
    span: Span,
    labels: &BTreeMap<(String, String), String>,
    resolved: Option<Resolution>,
) {
    let Span {
        start,
        end,
        bucket_minutes,
    } = span;
    if lifecycle_rank(e) == 0 {
        return;
    }
    let Some(time) = e.time.map(|t| t.timestamp_millis()) else {
        return;
    };
    if time < start || time >= end {
        return;
    }
    let credential = credential_name(e, service.label(), labels, resolved.as_ref());
    let source = resolved.and_then(|r| r.source);
    let bucket_count = ((end - start) as u64).div_ceil(bucket_minutes * 60_000) as usize;
    let claude = service == Service::Claude;
    let traffic = groups
        .entry((service, credential.clone()))
        .or_insert_with(|| CredentialTraffic {
            service,
            credential,
            stats: crate::traffic::stats::empty(bucket_count),
            source_counts: BTreeMap::new(),
        });
    if let Some((source, reason)) = source {
        traffic.source_counts.entry(source).or_insert((reason, 0)).1 += 1;
    }
    let group = &mut traffic.stats;
    let slot = ((time - start) / (bucket_minutes as i64 * 60_000)) as usize;
    group.counts[slot] += 1;
    group.requests += 1;
    if e.is_error() {
        group.errors += 1;
        group.error_counts[slot] += 1;
    }
    group.bytes += e.bytes();
    let token = |key| e.get(key).and_then(|v| v.parse().ok());
    let cached = token("cached_input_tokens");
    // Input counts the whole prompt for every service, so cached input is part of it.
    // OpenAI input_tokens already includes cached tokens; Anthropic input_tokens
    // excludes cache reads and writes, which are added here.
    let input = if claude {
        [
            token("input_tokens"),
            cached,
            token("cache_creation_input_tokens"),
        ]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add)
    } else {
        token("input_tokens")
    };
    let output = token("output_tokens");
    add_tokens(&mut group.input_tokens, input);
    add_tokens(&mut group.output_tokens, output);
    group.token_counts[slot] = group.token_counts[slot]
        .saturating_add(input.unwrap_or(0).saturating_add(output.unwrap_or(0)));
    add_tokens(&mut group.cached_input_tokens, cached);
    if claude {
        add_tokens(&mut group.uncached_input_tokens, token("input_tokens"));
        add_tokens(
            &mut group.cache_write_tokens,
            token("cache_creation_input_tokens"),
        );
    }
    // Only calls reporting both counts contribute to the hit rate.
    if let (Some(input), Some(cached), Some(_)) = (input, cached, token("input_tokens")) {
        group.cache_read = group.cache_read.saturating_add(cached);
        group.cache_prompt = group.cache_prompt.saturating_add(input);
    }
    // A CONNECT's duration measures its tunnel, not a response.
    if let Some(ms) = e
        .duration_ms()
        .filter(|_| e.get("method") != Some("CONNECT"))
    {
        group.latency_total_ms += ms;
        group.latency_samples += 1;
    }
    // Output before cancellation/failure is still logged, but only completed
    // successful calls contribute to first-token and cooldown averages.
    let successful_call = (e.event == "model_call_finished"
        || (e.event == "request_finished" && is_historical_http_call(e)))
        && !e.is_error()
        && !e.status().is_some_and(|status| status >= 400);
    // Older observers mislabeled buffered Gemini completion as first output.
    // Its non-streaming endpoint is unambiguous, even in historical records.
    let buffered_gemini = e
        .get("path")
        .unwrap_or("")
        .split('?')
        .next()
        .is_some_and(|path| path.ends_with(":generateContent"));
    // New records carry observed framing for every HTTP protocol. The endpoint
    // fallback only repairs old Gemini records; mixed-mode endpoints cannot
    // reveal whether a historical response was streamed.
    let streaming = match e.get("response_streaming") {
        Some("true") => true,
        Some("false") => false,
        _ => !buffered_gemini,
    };
    let first = token("first_token_ms").filter(|_| streaming);
    let forwarded =
        token("forwarded_first_token_ms").filter(|ms| first.is_some_and(|first| *ms <= first));
    if let Some(ms) = first.filter(|_| successful_call) {
        // Select a timing for each call before adding it. Choosing a whole
        // forwarded-only aggregate would silently discard historic samples.
        count(&mut group.first_token_total_ms, forwarded.unwrap_or(ms));
        count(&mut group.first_token_samples, 1);
    }
    if let Some(ms) = forwarded.filter(|_| successful_call) {
        count(&mut group.forwarded_first_token_total_ms, ms);
        count(&mut group.forwarded_first_token_samples, 1);
    }
    if let Some(ms) = token("location_cooldown_actual_ms").filter(|_| successful_call) {
        count(&mut group.cooldown_total_ms, ms);
        count(&mut group.cooldown_samples, 1);
    }
    // Use paired measurements, never divide all usage by timings from only
    // some calls. Active, failed and non-streaming calls have no output rate.
    if successful_call
        && let (Some(output), Some(first), Some(duration)) =
            (output.filter(|n| *n > 1), first, e.duration_ms())
        && let Some(duration) = duration.checked_sub(first).filter(|ms| *ms > 0)
    {
        // The first token precedes the measured interval. Request completion
        // approximates the last token, so this includes any stream tail delay.
        count(&mut group.output_tps_tokens, output - 1);
        count(&mut group.output_tps_duration_ms, duration);
    }
}

fn processed_entries(
    path: &Path,
    start: i64,
    end: i64,
    scope: TrafficScope,
    labels: &mut BTreeMap<(String, String), String>,
) -> Result<Vec<Entry>, String> {
    let files = file_summaries(path, start, scope, end)?;
    Ok(entries_from_files(&files, start, end, scope, labels))
}
/// Evidence only adds ids to label values already present for a service, so
/// the result does not depend on file order or on the window's entries.
fn apply_identity_evidence(
    files: &[SnapshotFile],
    start: i64,
    labels: &mut BTreeMap<(String, String), String>,
) {
    for file in files
        .iter()
        .filter(|f| f.archived_modified.is_none_or(|modified| modified >= start))
    {
        for (service, id, label) in &file.summary.evidence {
            if labels
                .iter()
                .any(|((s, _), current)| s == service && current == label)
            {
                labels
                    .entry((service.clone(), id.clone()))
                    .or_insert_with(|| label.clone());
            }
        }
    }
}
fn entries_from_files(
    files: &[SnapshotFile],
    start: i64,
    end: i64,
    scope: TrafficScope,
    labels: &mut BTreeMap<(String, String), String>,
) -> Vec<Entry> {
    let mut seen_requests = HashSet::new();
    let mut entries = Vec::<&Record>::new();
    // Most requests lie within one file; only those in several are copied.
    let mut requests = BTreeMap::<&str, std::borrow::Cow<Record>>::new();
    let mut explicit_call_requests = HashSet::new();
    apply_identity_evidence(files, start, labels);
    for file in files
        .iter()
        .filter(|f| f.archived_modified.is_none_or(|modified| modified >= start))
    {
        let file = &file.summary;
        for (id, record) in &file.requests {
            match requests.get_mut(id.as_str()) {
                Some(current) => current.to_mut().merge(record),
                None => {
                    requests.insert(id, std::borrow::Cow::Borrowed(record));
                }
            }
        }
        for (identity, record) in &file.uncorrelated {
            if seen_requests.insert(*identity) {
                entries.push(record);
            }
        }
        explicit_call_requests.extend(file.explicit_call_requests.iter().map(String::as_str));
    }
    let in_window = |record: &&Record| {
        record
            .time
            .is_some_and(|t| (start..end).contains(&t.timestamp_millis()))
    };
    let mut result = Vec::new();
    for entry in entries
        .into_iter()
        .chain(requests.values().map(|record| record.as_ref()))
        .filter(in_window)
        .map(Record::entry)
    {
        if scope == TrafficScope::Model
            && is_historical_http_call(&entry)
            && entry
                .get("request_id")
                .is_some_and(|id| explicit_call_requests.contains(id))
        {
            continue;
        }
        result.push(entry);
    }
    result
}

/// Already observed identities belong to this device; matching them to a peer
/// does not import any peer configuration or expose names in a shared snapshot.
pub(crate) fn observed_identity_labels_range(
    path: &Path,
    mut labels: BTreeMap<(String, String), String>,
    minutes: u64,
) -> Result<BTreeMap<(String, String), String>, String> {
    let end = chrono::Utc::now().timestamp_millis();
    let start = end - minutes as i64 * 60_000;
    // Only identity evidence is needed; do not materialize the window's entries.
    // Both scopes are summarized in the same pass, so a concurrent snapshot
    // read reuses the cached archives instead of parsing them again.
    let files = file_summaries_many(
        path,
        start,
        &[(TrafficScope::Model, end), (TrafficScope::All, end)],
    )?
    .remove(0);
    apply_identity_evidence(&files, start, &mut labels);
    Ok(labels)
}
/// Only numeric results and keyed opaque references leave the device.
#[derive(Clone, Copy)]
pub(crate) struct ExportOptions {
    pub end: i64,
    pub minutes: u64,
    pub scope: TrafficScope,
    pub limit: usize,
}
pub(crate) struct ExportIdentities {
    labels: BTreeMap<(String, String), String>,
    identities: Identities,
    references: Vec<coport::identity::TrafficProviderReference>,
}

impl ExportIdentities {
    pub(crate) fn from_config(
        config: &coport::config::Config,
        assignments: &[crate::traffic::identity::TrafficAssignment],
    ) -> Self {
        let identities = Identities::from_config(config, assignments);
        let config = config.clone();
        let (labels, references) = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .map(|rt| {
                    rt.block_on(async {
                        (
                            config.local_traffic_credential_labels().await,
                            config.traffic_provider_references().await,
                        )
                    })
                })
                .unwrap_or_default()
        })
        .join()
        .unwrap_or_default();
        Self {
            labels,
            identities,
            references,
        }
    }
}
pub(crate) fn export_window_limit(
    source: ReadSource<'_>,
    config: &coport::config::Config,
    key: &coport::external_access::DataKey,
    options: ExportOptions,
    context: &ExportIdentities,
) -> Result<Vec<coport_gui::data_api::Group>, String> {
    Ok(export_windows_limit(source, config, key, &[options], context)?.remove(0))
}

/// Windows can share lifecycle merging and identity resolution only if they
/// include exactly the same archives. Older archives can change both merged
/// fields and identity evidence, even when their events lie outside a window.
pub(crate) fn export_windows_limit(
    source: ReadSource<'_>,
    config: &coport::config::Config,
    key: &coport::external_access::DataKey,
    options: &[ExportOptions],
    context: &ExportIdentities,
) -> Result<Vec<Vec<coport_gui::data_api::Group>>, String> {
    let mut cohorts: Vec<Vec<usize>> = Vec::new();
    let signature = |option: &ExportOptions| match source {
        ReadSource::Snapshot(snapshot) => {
            let files = match option.scope {
                TrafficScope::All => &snapshot.all,
                TrafficScope::Model => &snapshot.model,
            };
            let start = option.end - option.minutes as i64 * 60_000;
            Some(
                files
                    .iter()
                    .map(|file| file.archived_modified.is_none_or(|at| at >= start))
                    .collect::<Vec<_>>(),
            )
        }
        // Path reads have no immutable file set; keep their independent reads.
        ReadSource::Path(_) => None,
    };
    for (index, option) in options.iter().enumerate() {
        crate::data_api::bucket_minutes(option.minutes).ok_or("Unsupported traffic range")?;
        let found = cohorts.iter_mut().find(|cohort| {
            let first = &options[cohort[0]];
            first.end == option.end
                && first.scope == option.scope
                && signature(option).is_some_and(|files| Some(files) == signature(first))
        });
        if let Some(cohort) = found {
            cohort.push(index);
        } else {
            cohorts.push(vec![index]);
        }
    }
    let mut output = vec![Vec::new(); options.len()];
    let mut references_cache = ExportReferences {
        key,
        proxy: HashMap::new(),
        upstream: HashMap::new(),
    };
    for cohort in cohorts {
        let first = options[cohort[0]];
        let start = cohort
            .iter()
            .map(|i| options[*i].end - options[*i].minutes as i64 * 60_000)
            .min()
            .unwrap();
        let mut labels = context.labels.clone();
        let entries = source.entries(start, first.end, first.scope, &mut labels)?;
        let identities = &context.identities;
        let references = &context.references;
        let mut windows: Vec<_> = cohort
            .iter()
            .map(|i| ExportWindow {
                options: options[*i],
                groups: BTreeMap::new(),
                account_refs: BTreeMap::new(),
            })
            .collect();
        for entry in entries {
            let Some(group_service) = entry.service() else {
                continue;
            };
            let service = group_service.label();
            let resolved = identities.resolve(&entry, service, &labels);
            let credential = credential_name(&entry, service, &labels, resolved.as_ref());
            let proxy = entry
                .get("proxy_endpoint")
                .map(str::to_owned)
                .or_else(|| {
                    entry
                        .get("proxy")
                        .and_then(|name| config.proxies.get(name))
                        .cloned()
                })
                .unwrap_or_else(|| {
                    if entry.get("proxy") == Some("none") {
                        "none"
                    } else {
                        "unknown"
                    }
                    .into()
                });
            let proxy_ref =
                references_cache.reference("proxy", &coport_gui::data_api::canonical(&proxy));
            // Resolve/group locally first. Historical endpoints and names cannot
            // create extra upstream accounts in the exported result.
            let upstream_ref =
                references_cache.reference("upstream", &format!("{service}\0{credential}"));
            let account_ref = identities
                .provider_reference(service, &credential, references)
                .or_else(|| {
                    coport_gui::data_api::account_reference(
                        service,
                        entry.get("account_id").unwrap_or(""),
                    )
                })
                .or_else(|| {
                    if resolved.is_some() {
                        return None;
                    }
                    entry
                        .get("credential_ref")
                        .filter(|r| r.len() == 64 && r.bytes().all(|c| c.is_ascii_hexdigit()))
                        .map(str::to_owned)
                });

            for window in &mut windows {
                let ExportOptions {
                    end,
                    minutes,
                    limit,
                    ..
                } = window.options;
                let start = end - minutes as i64 * 60_000;
                if !entry
                    .time
                    .is_some_and(|at| (start..end).contains(&at.timestamp_millis()))
                {
                    continue;
                }
                let mut proxy_ref = proxy_ref.clone();
                let mut upstream_ref = upstream_ref.clone();
                let mut account_ref = account_ref.clone();
                let label = format!("{proxy_ref}/{upstream_ref}");
                if window.groups.len() >= limit
                    && !window.groups.contains_key(&(group_service, label))
                {
                    proxy_ref = references_cache.reference("proxy", "overflow");
                    upstream_ref = references_cache.reference("upstream", "overflow");
                    account_ref = None;
                }
                let label = format!("{proxy_ref}/{upstream_ref}");
                window
                    .account_refs
                    .entry((group_service, label.clone()))
                    .or_default()
                    .insert(account_ref);
                aggregate(
                    &mut window.groups,
                    &entry,
                    group_service,
                    Span {
                        start,
                        end,
                        bucket_minutes: crate::data_api::bucket_minutes(minutes).unwrap(),
                    },
                    &labels,
                    Some(Resolution {
                        label,
                        source: None,
                    }),
                );
            }
        }
        for (index, window) in cohort.into_iter().zip(windows) {
            output[index] = finish_export(window);
        }
    }
    Ok(output)
}

/// This bounded cache lives for one export and one data key. Neither raw
/// identities nor keyed references survive a refresh or a key change.
struct ExportReferences<'a> {
    key: &'a coport::external_access::DataKey,
    proxy: HashMap<String, String>,
    upstream: HashMap<String, String>,
}
impl ExportReferences<'_> {
    fn reference(&mut self, kind: &str, value: &str) -> String {
        let cache = if kind == "proxy" {
            &mut self.proxy
        } else {
            &mut self.upstream
        };
        if let Some(reference) = cache.get(value) {
            return reference.clone();
        }
        let reference = self.key.reference(kind, value);
        if cache.len() < 1024 && value.len() <= 4096 {
            cache.insert(value.to_owned(), reference.clone());
        }
        reference
    }
}
struct ExportWindow {
    options: ExportOptions,
    groups: BTreeMap<(Service, String), CredentialTraffic>,
    account_refs: BTreeMap<(Service, String), BTreeSet<Option<String>>>,
}
fn finish_export(window: ExportWindow) -> Vec<crate::data_api::Group> {
    let ExportWindow {
        options,
        groups,
        mut account_refs,
    } = window;
    let scope = options.scope;
    groups
        .into_iter()
        .map(|((service, _), g)| {
            let (proxy_ref, upstream_ref) = g.credential.split_once('/').unwrap();
            coport_gui::data_api::Group {
                service,
                proxy_ref: proxy_ref.into(),
                upstream_ref: upstream_ref.into(),
                account_ref: account_refs
                    .remove(&(service, g.credential.clone()))
                    .filter(|refs| refs.len() == 1)
                    .and_then(|refs| refs.into_iter().next().flatten()),
                stats: {
                    let mut stats = g.stats;
                    crate::traffic::stats::reported(&mut stats, scope);
                    stats
                },
            }
        })
        .collect()
}

/// Calls `visit` for every entry of the log at `path` and its rotated history,
/// in file order. Archives last written before `start` (epoch milliseconds)
/// cannot hold later entries and are skipped.
pub fn for_each_entry(path: &Path, start: i64, mut visit: impl FnMut(Entry)) -> Result<(), String> {
    for_each_file(path, start, |file, _, _| for_each_line(file, &mut visit))
}

/// Calls `visit` with each file of the log at `path`: the live log first
/// (marked `true`), then the rotated backup and archives, as for
/// `for_each_entry`. A file is never visited twice.
fn for_each_file(
    path: &Path,
    start: i64,
    mut visit: impl FnMut(File, bool, &Path) -> Result<(), String>,
) -> Result<(), String> {
    #[cfg(unix)]
    let mut identities = std::collections::HashSet::new();
    let files = ordered_files(path, start)?;
    for (file_path, file) in files {
        let file = match file {
            Some(file) => file,
            None => match File::open(&file_path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("Cannot read traffic history".to_owned()),
            },
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file
                .metadata()
                .map_err(|_| "Cannot read traffic history".to_owned())?;
            // Rotation between the two opens can return the same file twice.
            if !identities.insert((meta.dev(), meta.ino())) {
                continue;
            }
        }
        visit(file, file_path == path, &file_path)?;
    }
    Ok(())
}

/// The log's files in read order: the live log, its backup, then archives.
/// The live log and backup are opened at once so appends and rotations do not
/// restart a scan; archives (`None`) are opened on use, one at a time per
/// reader, so long histories cannot exhaust file descriptors. Archives last
/// written before `start` (epoch milliseconds) are skipped.
fn ordered_files(
    path: &Path,
    start: i64,
) -> Result<Vec<(std::path::PathBuf, Option<File>)>, String> {
    let backup = path.with_file_name(format!(
        "{}.1",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut files = Vec::new();
    for current in [path, backup.as_path()] {
        match File::open(current) {
            Ok(file) => files.push((current.to_owned(), Some(file))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Cannot read traffic history".to_owned()),
        }
    }
    let archives = coport::observability::logger::history_paths(path)
        .map_err(|_| "Cannot read traffic archives".to_owned())?;
    files.extend(
        archives
            .into_iter()
            .filter(|p| {
                p.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .is_none_or(|t| t.as_millis() as i64 >= start)
            })
            .map(|p| (p, None)),
    );
    Ok(files)
}

/// Summarizes the live file for every selection, continuing the cached
/// summary of its scope where that reads the same as a whole new scan.
fn summarize_live(
    file_path: &Path,
    file: &File,
    stamp: &FileStamp,
    selections: &[(TrafficScope, i64)],
) -> Result<Vec<Arc<FileTraffic>>, String> {
    // Concurrent readers wait here and continue from the summary just made.
    let mut cache = LIVE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    cache.retain(|_, live| live.used.elapsed() < SUMMARY_TTL);
    let key = |scope: TrafficScope| (file_path.to_owned(), scope == TrafficScope::Model);
    let unchanged = |live: &LiveTraffic| {
        live.stamp.same_file(stamp)
            && stamp.len >= live.offset
            && bytes_before(file, live.offset).is_ok_and(|bytes| bytes == live.before)
    };
    let mut states: Vec<(u64, FileTraffic)> = selections
        .iter()
        .map(|(scope, end)| match cache.get(&key(*scope)) {
            Some(live) if live.traffic.extendable_to(*end) && unchanged(live) => {
                let mut traffic = (*live.traffic).clone();
                traffic.scan_end = *end;
                (live.offset, traffic)
            }
            _ => (
                0,
                FileTraffic {
                    scan_end: *end,
                    ..FileTraffic::default()
                },
            ),
        })
        .collect();
    let mut results: Vec<Option<Arc<FileTraffic>>> = selections.iter().map(|_| None).collect();
    let starts: BTreeSet<u64> = states.iter().map(|(offset, _)| *offset).collect();
    for start in starts {
        let indices: Vec<usize> = (0..states.len())
            .filter(|i| states[*i].0 == start)
            .collect();
        let mut sighted: Vec<HashSet<_>> = indices
            .iter()
            .map(|i| states[*i].1.evidence.iter().cloned().collect())
            .collect();
        let mut strings = Strings::default();
        let mut tail = Vec::new();
        let end = read_appended(
            file,
            start,
            |entry| {
                for (k, i) in indices.iter().enumerate() {
                    states[*i]
                        .1
                        .observe(&entry, selections[*i].0, &mut sighted[k], &mut strings);
                }
            },
            |entry| tail.push(entry),
        )?;
        let before = bytes_before(file, end)?;
        for (k, i) in indices.iter().enumerate() {
            let scope = selections[*i].0;
            let committed = Arc::new(std::mem::take(&mut states[*i].1));
            // Only a summary that cut nothing off can be continued later.
            if committed.extendable_to(i64::MAX) {
                cache.insert(
                    key(scope),
                    LiveTraffic {
                        stamp: stamp.clone(),
                        offset: end,
                        before: before.clone(),
                        used: Instant::now(),
                        traffic: committed.clone(),
                    },
                );
            }
            // A last line still being written counts in this read only.
            results[*i] = Some(if tail.is_empty() {
                committed
            } else {
                let mut traffic = (*committed).clone();
                for entry in &tail {
                    traffic.observe(entry, scope, &mut sighted[k], &mut strings);
                }
                Arc::new(traffic)
            });
        }
    }
    Ok(results.into_iter().map(Option::unwrap).collect())
}

/// Up to 256 bytes of `file` just before `offset`.
fn bytes_before(file: &File, offset: u64) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let error = |_| "Cannot read traffic history".to_owned();
    let start = offset.saturating_sub(256);
    let mut handle = file;
    handle.seek(SeekFrom::Start(start)).map_err(error)?;
    let mut bytes = Vec::new();
    handle
        .take(offset - start)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    Ok(bytes)
}

/// Reads `file` from byte `offset`: each complete line goes to `committed`
/// and a last line without its newline yet to `tail`. Returns the offset
/// after the last complete line.
fn read_appended(
    file: &File,
    offset: u64,
    mut committed: impl FnMut(Entry),
    mut tail: impl FnMut(Entry),
) -> Result<u64, String> {
    use std::io::{Seek, SeekFrom};
    let error = |_| "Cannot read traffic history".to_owned();
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset)).map_err(error)?;
    let mut reader = BufReader::new(handle);
    let mut line = Vec::new();
    let mut offset = offset;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).map_err(error)?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&b'\n') {
            offset += read as u64;
            line.pop();
            if let Some(entry) = parse_line(&line) {
                committed(entry);
            }
        } else {
            if let Some(entry) = parse_line(&line) {
                tail(entry);
            }
            break;
        }
    }
    Ok(offset)
}

fn parse_line(line: &[u8]) -> Option<Entry> {
    let Ok(Value::Object(mut fields)) = serde_json::from_slice(line) else {
        return None;
    };
    let Some(Value::String(event)) = fields.remove("event") else {
        return None;
    };
    let time = fields
        .remove("timestamp")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        })
        .map(|t| t.with_timezone(&Local));
    Some(Entry {
        seq: crate::logs::line_key(line),
        event,
        time,
        fields,
    })
}

fn for_each_line(file: File, mut visit: impl FnMut(Entry)) -> Result<(), String> {
    for line in BufReader::new(file).split(b'\n') {
        let line = line.map_err(|_| "Cannot read traffic history".to_owned())?;
        if let Some(entry) = parse_line(&line) {
            visit(entry);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_reads_continue_where_the_last_left_off_exactly_as_a_new_scan() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let minute = 60_000;
        let base = chrono::Utc::now().timestamp_millis() / minute * minute - 20 * minute;
        let line = |m: i64, event: &str, id: &str, extra: serde_json::Value| {
            let mut value = serde_json::json!({
                "timestamp": chrono::DateTime::from_timestamp_millis(base + m * minute).unwrap().to_rfc3339(),
                "event": event, "service": "codex", "request_id": id,
                "method": "POST", "path": "/v1/responses", "account_id": "acct", "account_label": "work",
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            value.to_string()
        };
        let append = |text: &str| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        let read = |dir: &Path, scope, end| {
            serde_json::to_value(
                read_at(
                    ReadSource::Path(&dir.join("proxy.log")),
                    30,
                    &BTreeMap::new(),
                    scope,
                    &Default::default(),
                    end,
                )
                .unwrap(),
            )
            .unwrap()
        };
        // A whole new scan reads a copy of every file at another path.
        let fresh = |scope, end| {
            let copy = tempfile::tempdir().unwrap();
            for file in std::fs::read_dir(dir.path()).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), copy.path().join(file.file_name())).unwrap();
            }
            read(copy.path(), scope, end)
        };
        let check = |end: i64, step: &str| {
            for scope in [TrafficScope::All, TrafficScope::Model] {
                let cached = read(dir.path(), scope, end);
                assert_eq!(cached, fresh(scope, end), "{step}, {scope:?}");
            }
        };
        let end = base + 25 * minute;
        let finished =
            serde_json::json!({"status": "200", "duration_ms": "500", "received_bytes": "10"});
        let call = serde_json::json!({"model_call_id": "c1"});
        append(&format!(
            "{}\n{}\n{}\n",
            line(1, "request_received", "r1", serde_json::json!({})),
            line(2, "request_finished", "r1", finished.clone()),
            line(3, "model_call_started", "r2", call.clone()),
        ));
        check(end, "first read");
        // A call finishing later merges with its start read before.
        let mut done = call.clone();
        done.as_object_mut().unwrap().extend(
            serde_json::json!({"status": "200", "duration_ms": "1000", "first_token_ms": "100", "output_tokens": "50"})
                .as_object()
                .unwrap()
                .clone(),
        );
        append(&format!(
            "{}\n{}",
            line(4, "model_call_finished", "r2", done),
            line(5, "request_received", "r3", serde_json::json!({})),
        ));
        check(end, "a last line without its newline");
        append(&format!(
            "\n{}\n",
            line(6, "request_finished", "r3", finished.clone())
        ));
        check(end, "the line completed");
        check(end + minute, "a later end");
        // An event after the end is cut off; the next read starts over.
        append(&format!(
            "{}\n",
            line(26, "request_received", "late", serde_json::json!({}))
        ));
        check(end, "an event after the end");
        check(end + 2 * minute, "after a cut");
        // Rotation leaves a new live file; truncation a shorter one.
        std::fs::rename(&path, dir.path().join("proxy.log.1")).unwrap();
        append(&format!(
            "{}\n",
            line(7, "request_received", "r4", serde_json::json!({}))
        ));
        check(end + 2 * minute, "after rotation");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                line(8, "request_received", "r5", serde_json::json!({}))
            ),
        )
        .unwrap();
        check(end + 2 * minute, "after truncation");
        append(&format!(
            "{}\n",
            line(9, "request_finished", "r5", finished)
        ));
        check(end + 2 * minute, "after truncation and growth");
        // The summary continues from its offset: rewriting lines well before
        // it, which the logger never does, goes unnoticed; see `before`.
        for i in 0..4 {
            append(&format!(
                "{}\n",
                line(
                    10 + i,
                    "request_received",
                    &format!("pad{i}"),
                    serde_json::json!({})
                )
            ));
        }
        check(end + 2 * minute, "before a rewrite");
        // Blank r5's two lines, keeping every byte offset.
        let text = std::fs::read_to_string(&path).unwrap();
        let r5: usize = text.lines().take(2).map(|line| line.len() + 1).sum();
        std::fs::write(&path, format!("{}\n{}", " ".repeat(r5 - 1), &text[r5..])).unwrap();
        let cached = read(dir.path(), TrafficScope::All, end + 2 * minute);
        let rescanned = fresh(TrafficScope::All, end + 2 * minute);
        assert_eq!(
            cached["requests"].as_u64().unwrap(),
            rescanned["requests"].as_u64().unwrap() + 1
        );
    }
    // Keep the pre-batching implementation as an independent semantic oracle.
    fn independent_export_reference(
        source: ReadSource<'_>,
        config: &coport::config::Config,
        key: &coport::external_access::DataKey,
        options: ExportOptions,
        context: &ExportIdentities,
    ) -> Result<Vec<coport_gui::data_api::Group>, String> {
        let ExportOptions {
            end,
            minutes,
            scope,
            limit,
        } = options;
        let bucket =
            coport_gui::data_api::bucket_minutes(minutes).ok_or("Unsupported traffic range")?;
        let start = end - minutes as i64 * 60_000;
        let identities = &context.identities;
        let references = &context.references;
        let mut labels = context.labels.clone();
        let entries = source.entries(start, end, scope, &mut labels)?;
        let mut account_refs = BTreeMap::<_, BTreeSet<Option<String>>>::new();
        let mut groups = BTreeMap::new();
        for entry in entries {
            let Some(group_service) = entry.service() else {
                continue;
            };
            let service = group_service.label();
            let resolved = identities.resolve(&entry, service, &labels);
            let credential = credential_name(&entry, service, &labels, resolved.as_ref());
            let proxy = entry
                .get("proxy_endpoint")
                .map(str::to_owned)
                .or_else(|| {
                    entry
                        .get("proxy")
                        .and_then(|name| config.proxies.get(name))
                        .cloned()
                })
                .unwrap_or_else(|| {
                    if entry.get("proxy") == Some("none") {
                        "none"
                    } else {
                        "unknown"
                    }
                    .into()
                });
            let mut proxy_ref = key.reference("proxy", &coport_gui::data_api::canonical(&proxy));
            // Resolve/group locally first. Historical endpoints and names cannot
            // create extra upstream accounts in the exported result.
            let mut upstream_ref = key.reference("upstream", &format!("{service}\0{credential}"));
            let mut account_ref = identities
                .provider_reference(service, &credential, references)
                .or_else(|| {
                    coport_gui::data_api::account_reference(
                        service,
                        entry.get("account_id").unwrap_or(""),
                    )
                })
                .or_else(|| {
                    if resolved.is_some() {
                        return None;
                    }
                    entry
                        .get("credential_ref")
                        .filter(|r| r.len() == 64 && r.bytes().all(|c| c.is_ascii_hexdigit()))
                        .map(str::to_owned)
                });
            let label = format!("{proxy_ref}/{upstream_ref}");
            if groups.len() >= limit && !groups.contains_key(&(group_service, label)) {
                proxy_ref = key.reference("proxy", "overflow");
                upstream_ref = key.reference("upstream", "overflow");
                account_ref = None;
            }
            let label = format!("{proxy_ref}/{upstream_ref}");
            account_refs
                .entry((group_service, label.clone()))
                .or_default()
                .insert(account_ref);
            aggregate(
                &mut groups,
                &entry,
                group_service,
                Span {
                    start,
                    end,
                    bucket_minutes: bucket,
                },
                &labels,
                Some(Resolution {
                    label,
                    source: None,
                }),
            );
        }
        Ok(groups
            .into_iter()
            .map(|((service, _), g)| {
                let (proxy_ref, upstream_ref) = g.credential.split_once('/').unwrap();
                coport_gui::data_api::Group {
                    service,
                    proxy_ref: proxy_ref.into(),
                    upstream_ref: upstream_ref.into(),
                    account_ref: account_refs
                        .remove(&(service, g.credential.clone()))
                        .filter(|refs| refs.len() == 1)
                        .and_then(|refs| refs.into_iter().next().flatten()),
                    stats: {
                        let mut stats = g.stats;
                        crate::traffic::stats::reported(&mut stats, scope);
                        stats
                    },
                }
            })
            .collect())
    }

    #[test]
    fn batched_exports_match_independent_windows_across_archives_and_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let history = dir.path().join("history");
        std::fs::create_dir(&history).unwrap();
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
        let mut old = String::new();
        let mut current = String::new();
        for i in 0..1200 {
            let minutes = [
                1, 29, 30, 31, 359, 360, 361, 719, 721, 1439, 1441, 10079, 10081, 43199,
            ][i % 14];
            let at = end - minutes * 60_000;
            let service = if i % 3 == 0 { "claude" } else { "codex" };
            let timestamp = chrono::DateTime::from_timestamp_millis(at)
                .unwrap()
                .to_rfc3339();
            let mut row = serde_json::json!({"timestamp":timestamp,"event":"request_received","request_id":format!("r-{i}"),"service":service,"provider":format!("private-provider-{}",i%40),"method":"POST","path":"/v1/responses","proxy_endpoint":format!("http://private-proxy-{i}.invalid:7890"),"account_id":format!("00000000-0000-4000-8000-{i:012}"),"credential_ref":"a".repeat(64)});
            old.push_str(&format!("{row}\n"));
            row["event"] = "request_finished".into();
            row["status"] = if i % 4 == 0 { "500" } else { "200" }.into();
            row["input_tokens"] = "10".into();
            row["output_tokens"] = "3".into();
            row["cached_input_tokens"] = "4".into();
            row["cache_creation_input_tokens"] = "2".into();
            row["duration_ms"] = "120".into();
            row["received_bytes"] = "1024".into();
            current.push_str(&format!("{row}\n"));
            if i % 7 == 0 {
                // Requests only in the archive: windows that include it must count
                // them; the 30-minute window, which excludes it, must not.
                let archived = serde_json::json!({"timestamp":chrono::DateTime::from_timestamp_millis(end - 5 * 60_000).unwrap().to_rfc3339(),"event":"request_finished","request_id":format!("o-{i}"),"service":service,"provider":format!("private-provider-{}",i%40),"method":"POST","path":"/v1/responses","proxy":"none","status":"200","received_bytes":"10"});
                old.push_str(&format!("{archived}\n"));
            }
            if i % 5 == 0 {
                // Requests merge in id order: one CONNECT group exists before the
                // limit is reached, later CONNECT requests must still join it.
                let connect = serde_json::json!({"timestamp":timestamp,"event":"request_finished","request_id":if i == 0 { "a-0".to_owned() } else { format!("z-{i}") },"service":"connect","method":"CONNECT","path":"example.com:443","proxy":"none","status":"200"});
                current.push_str(&format!("{connect}\n"));
            }
            if i % 2 == 0 {
                row["model_call_id"] = format!("call-{i}").into();
                row["event"] = "model_call_finished".into();
                current.push_str(&format!("{row}\n"));
            }
        }
        std::fs::write(history.join("proxy.log.1.fixture.jsonl"), old).unwrap();
        std::fs::write(&path, current).unwrap();
        let config = coport::config::Config::parse("listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n").unwrap();
        let context = ExportIdentities {
            labels: (0..40)
                .flat_map(|i| {
                    ["Codex", "Claude"].map(move |service| {
                        (
                            (service.to_owned(), format!("private-provider-{i}")),
                            format!("private-provider-{i}"),
                        )
                    })
                })
                .collect(),
            identities: Identities::default(),
            references: Vec::new(),
        };
        for at in [end, end - 60_000, end - 120_000] {
            let mut snapshot = Snapshot::load(&path, at).unwrap();
            // Simulate an archive excluded by short windows, including its
            // identity evidence and lifecycle fields, but included by long ones.
            for file in snapshot.all.iter_mut().chain(&mut snapshot.model) {
                if file.archived_modified.is_some() {
                    file.archived_modified = Some(end - 60 * 60_000);
                }
            }
            let options: Vec<_> = crate::data_api::RANGES
                .into_iter()
                .rev()
                .flat_map(|minutes| {
                    [TrafficScope::All, TrafficScope::Model]
                        .into_iter()
                        .flat_map(move |scope| {
                            [8, 24, 2048].map(move |limit| ExportOptions {
                                end: at,
                                minutes,
                                scope,
                                limit,
                            })
                        })
                })
                .collect();
            for token in ["a", "b"] {
                let key = coport::external_access::DataKey::new(&token.repeat(64)).unwrap();
                let expected: Vec<_> = options
                    .iter()
                    .map(|option| {
                        independent_export_reference(
                            ReadSource::Snapshot(&snapshot),
                            &config,
                            &key,
                            *option,
                            &context,
                        )
                        .unwrap()
                    })
                    .collect();
                let actual = export_windows_limit(
                    ReadSource::Snapshot(&snapshot),
                    &config,
                    &key,
                    &options,
                    &context,
                )
                .unwrap();
                assert_eq!(
                    serde_json::to_value(&actual).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
                let encoded = serde_json::to_string(&actual).unwrap();
                assert!(!encoded.contains("private-provider"));
                assert!(!encoded.contains("private-proxy"));
                assert!(
                    export_windows_limit(
                        ReadSource::Snapshot(&snapshot),
                        &config,
                        &key,
                        &[],
                        &context
                    )
                    .unwrap()
                    .is_empty()
                );
                let invalid = ExportOptions {
                    minutes: 5,
                    ..options[0]
                };
                assert!(
                    export_windows_limit(
                        ReadSource::Snapshot(&snapshot),
                        &config,
                        &key,
                        &[invalid],
                        &context
                    )
                    .is_err()
                );
            }
        }
    }

    // Evict only this fixture: parallel tests may be checking their own caches.
    fn evict_test_summaries(directory: &Path) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                evict_test_summaries(&entry.path());
                continue;
            }
            #[cfg(unix)]
            let node = {
                use std::os::unix::fs::MetadataExt;
                let meta = entry.metadata().unwrap();
                (meta.dev(), meta.ino())
            };
            if let Some(cache) = SUMMARIES.lock().unwrap().as_mut() {
                cache.retain(|(stamp, _), _| {
                    #[cfg(unix)]
                    {
                        stamp.node != node
                    }
                    #[cfg(not(unix))]
                    {
                        stamp.path != entry.path()
                    }
                });
            }
        }
    }
    #[test]
    fn synthetic_log_performance() {
        use std::io::Write;
        // Use the larger matrix explicitly for release performance measurements;
        // normal CI still exercises the same assertions and repeated exports.
        let sizes = if std::env::var_os("COPORT_LOG_BENCH_LARGE").is_some() {
            [2_000, 20_000, 100_000]
        } else {
            [20, 200, 1_200]
        };
        for requests in sizes {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("proxy.log");
            let history = dir.path().join("history");
            std::fs::create_dir(&history).unwrap();
            let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
            let timestamp = chrono::DateTime::from_timestamp_millis(end - 300_000)
                .unwrap()
                .to_rfc3339();
            let mut file = File::create(&path).unwrap();
            let mut length = 0;
            let mut total = 0;
            let mut archives = 0;
            for index in 0..requests {
                for event in ["model_call_started", "model_call_finished"] {
                    let row = serde_json::json!({"timestamp":timestamp,"event":event,"request_id":format!("req-{index}"),"model_call_id":format!("call-{index}"),"service":"codex","method":"POST","path":"/v1/responses","input_tokens":"10","output_tokens":"5","status":"200"}).to_string() + "\n";
                    if length + row.len() > 5 * 1024 * 1024 {
                        drop(file);
                        std::fs::rename(
                            &path,
                            history.join(format!("proxy.log.{archives}.bench.jsonl")),
                        )
                        .unwrap();
                        archives += 1;
                        file = File::create(&path).unwrap();
                        length = 0;
                    }
                    file.write_all(row.as_bytes()).unwrap();
                    length += row.len();
                    total += row.len();
                }
            }
            drop(file);
            for boundaries in [1, 3] {
                evict_test_summaries(dir.path());
                let ends: Vec<_> = (0..boundaries).map(|i| end - i * 60_000).collect();
                for refresh in 0..4 {
                    let begin = Instant::now();
                    let snapshots = Snapshot::load_many(
                        &path,
                        &ends,
                        30,
                        &[TrafficScope::All, TrafficScope::Model],
                    )
                    .unwrap();
                    let preparation = begin.elapsed();
                    let mut queries = 0;
                    for snapshot in &snapshots {
                        for scope in [TrafficScope::All, TrafficScope::Model] {
                            for minutes in crate::data_api::RANGES {
                                let result = read_at(
                                    ReadSource::Snapshot(snapshot),
                                    minutes,
                                    &BTreeMap::new(),
                                    scope,
                                    &Identities::default(),
                                    snapshot.end,
                                )
                                .unwrap();
                                if scope == TrafficScope::Model && minutes == 30 {
                                    assert_eq!(
                                        result.stats.input_tokens,
                                        Some(requests as u64 * 10)
                                    );
                                }
                                std::hint::black_box(result);
                                queries += 1;
                            }
                        }
                    }
                    eprintln!(
                        "BENCH requests={requests} bytes={total} archives={archives} boundaries={boundaries} refresh={refresh} preparation_ms={:.3} total_ms={:.3} queries={queries}",
                        preparation.as_secs_f64() * 1000.0,
                        begin.elapsed().as_secs_f64() * 1000.0
                    );
                }
            }
            let config = coport::config::Config::parse("listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n").unwrap();
            let key = coport::external_access::DataKey::new(crate::test_support::DATA_KEY).unwrap();
            evict_test_summaries(dir.path());
            for refresh in 0..4 {
                let begin = Instant::now();
                let bytes = crate::data_api::publish(
                    &config,
                    &path,
                    &key,
                    "00000000-0000-4000-8000-000000000001",
                    &[],
                )
                .unwrap();
                eprintln!(
                    "EXPORT requests={requests} refresh={refresh} total_ms={:.3} output_bytes={}",
                    begin.elapsed().as_secs_f64() * 1000.0,
                    bytes.len()
                );
                assert!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
            }
            #[cfg(unix)]
            {
                struct Frames {
                    started: Instant,
                    first: Option<Duration>,
                    bytes: Vec<u8>,
                }
                impl std::io::Write for Frames {
                    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                        self.bytes.extend_from_slice(bytes);
                        Ok(bytes.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        self.first.get_or_insert_with(|| self.started.elapsed());
                        Ok(())
                    }
                }
                let logs = dir.path().join("logs");
                std::fs::create_dir(&logs).unwrap();
                std::fs::rename(&path, logs.join("proxy.log")).unwrap();
                std::fs::rename(&history, logs.join("history")).unwrap();
                std::fs::write(dir.path().join("config.yaml"), "listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n").unwrap();
                crate::data_api::prepare_identity(dir.path()).unwrap();
                evict_test_summaries(dir.path());
                for refresh in 0..4 {
                    let mut frames = Frames {
                        started: Instant::now(),
                        first: None,
                        bytes: Vec::new(),
                    };
                    crate::data_api::stream_summary(
                        dir.path(),
                        30,
                        TrafficScope::Model,
                        crate::data_api::ReaderServices::ALL,
                        &mut frames,
                    )
                    .unwrap();
                    let total = frames.started.elapsed();
                    let summaries: Vec<crate::data_api::Summary> = frames
                        .bytes
                        .split(|b| *b == b'\n')
                        .filter(|line| !line.is_empty())
                        .map(|line| serde_json::from_slice(line).unwrap())
                        .collect();
                    assert_eq!(summaries.len(), 2);
                    for summary in &summaries {
                        summary.validate().unwrap();
                    }
                    assert_eq!(summaries[0].window_end, summaries[1].window_end);
                    for summary in &summaries {
                        assert_eq!(
                            summary.groups.iter().map(|g| g.stats.requests).sum::<u64>(),
                            requests as u64
                        );
                    }
                    eprintln!(
                        "STREAM requests={requests} refresh={refresh} first_frame_ms={:.3} total_ms={:.3}",
                        frames.first.unwrap().as_secs_f64() * 1000.0,
                        total.as_secs_f64() * 1000.0
                    );
                }
            }
        }
    }
    #[test]
    fn batched_boundaries_match_independent_scans_without_future_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
        let mut rows = String::new();
        for index in 0..3000 {
            for (event, offset) in [
                ("model_call_started", 180_000),
                ("model_call_finished", (index % 3) * 60_000 + 1000),
            ] {
                let mut row = serde_json::json!({"timestamp":chrono::DateTime::from_timestamp_millis(end-offset).unwrap().to_rfc3339(),"event":event,"request_id":format!("req-{index}"),"model_call_id":format!("call-{index}"),"service":"codex","method":"POST","path":"/v1/responses"});
                if event == "model_call_finished" {
                    row["input_tokens"] = "10".into();
                    row["output_tokens"] = "5".into();
                    row["status"] = "200".into();
                }
                rows.push_str(&row.to_string());
                rows.push('\n');
            }
        }
        std::fs::write(&path, rows).unwrap();
        let ends = [end, end - 60_000, end - 120_000];
        let scopes = [TrafficScope::Model, TrafficScope::All];
        let labels = BTreeMap::new();
        let identities = Identities::default();
        let before = live_scans(&path);
        let started = Instant::now();
        let mut expected = Vec::new();
        for at in ends {
            for scope in scopes {
                expected.push(
                    serde_json::to_value(
                        read_at(ReadSource::Path(&path), 30, &labels, scope, &identities, at)
                            .unwrap(),
                    )
                    .unwrap(),
                );
            }
        }
        let separate_time = started.elapsed();
        assert_eq!(live_scans(&path) - before, 6);
        let before = live_scans(&path);
        let started = Instant::now();
        let snapshots = Snapshot::load_many(&path, &ends, 30, &scopes).unwrap();
        let mut actual = Vec::new();
        for snapshot in &snapshots {
            for scope in scopes {
                actual.push(
                    serde_json::to_value(
                        read_at(
                            ReadSource::Snapshot(snapshot),
                            30,
                            &labels,
                            scope,
                            &identities,
                            snapshot.end,
                        )
                        .unwrap(),
                    )
                    .unwrap(),
                );
            }
        }
        let batch_time = started.elapsed();
        assert_eq!(live_scans(&path) - before, 1);
        assert_eq!(actual, expected);
        eprintln!("6000 lifecycle rows: separate={separate_time:?}, batched={batch_time:?}");
        // Finished lifecycle information after a boundary must stay excluded.
        assert_eq!(actual[0]["inputTokens"], 30000);
        assert_eq!(actual[2]["inputTokens"], 20000);
        assert_eq!(actual[4]["inputTokens"], 10000);
    }

    #[test]
    fn rotated_cache_preserves_requests_after_earlier_snapshot_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        std::fs::write(&path, "").unwrap();
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000 - 60_000;
        let row = |id: &str, at: i64| {
            serde_json::json!({
                "timestamp": chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
                "event": "model_call_finished", "model_call_id": id, "request_id": id,
                "service": "claude", "path": "/v1/messages", "method": "POST", "status": "200"
            })
            .to_string()
                + "\n"
        };
        std::fs::write(
            path.with_file_name("proxy.log.1"),
            row("before", end - 1000) + &row("after", end + 1000),
        )
        .unwrap();
        let labels = BTreeMap::new();
        let identities = Identities::default();
        let first = Snapshot::load(&path, end).unwrap();
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&first),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            1
        );
        let next_end = end + 60_000;
        let next = Snapshot::load(&path, next_end).unwrap();
        let count = read_at(
            ReadSource::Snapshot(&next),
            30,
            &labels,
            TrafficScope::Model,
            &identities,
            next_end,
        )
        .unwrap()
        .stats
        .requests;
        assert_eq!(
            count, 2,
            "advancing the snapshot lost a request from the unchanged rotated log"
        );
        let older = Snapshot::load(&path, end).unwrap();
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&older),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            1
        );
        // A previously returned snapshot stays immutable after cache replacements.
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&first),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            1
        );
    }

    #[test]
    fn shared_snapshot_matches_every_range_and_remains_immutable_across_log_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
        let row = |id: &str| {
            serde_json::json!({"timestamp":chrono::DateTime::from_timestamp_millis(end - 120_000).unwrap().to_rfc3339(), "event":"request_finished", "request_id":id, "method":"POST", "path":"/v1/responses", "service":"codex", "status":"200", "received_bytes":"42", "input_tokens":"12", "duration_ms":"100"}).to_string()+"\n"
        };
        std::fs::write(&path, row("first")).unwrap();
        let before = live_scans(&path);
        let snapshot = Snapshot::load(&path, end).unwrap();
        assert_eq!(live_scans(&path) - before, 1);
        let labels = BTreeMap::new();
        let identities = Identities::default();
        for minutes in crate::data_api::RANGES {
            for scope in [TrafficScope::All, TrafficScope::Model] {
                let shared = read_at(
                    ReadSource::Snapshot(&snapshot),
                    minutes,
                    &labels,
                    scope,
                    &identities,
                    end,
                )
                .unwrap();
                let direct = read_at(
                    ReadSource::Path(&path),
                    minutes,
                    &labels,
                    scope,
                    &identities,
                    end,
                )
                .unwrap();
                assert_eq!(
                    serde_json::to_value(shared).unwrap(),
                    serde_json::to_value(direct).unwrap()
                );
            }
        }
        std::fs::write(&path, row("first") + &row("second")).unwrap();
        let frozen = read_at(
            ReadSource::Snapshot(&snapshot),
            30,
            &labels,
            TrafficScope::Model,
            &identities,
            end,
        )
        .unwrap();
        assert_eq!(frozen.stats.requests, 1);
        let fresh = Snapshot::load(&path, end).unwrap();
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&fresh),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            2
        );
        std::fs::rename(&path, path.with_file_name("proxy.log.1")).unwrap();
        std::fs::write(&path, row("third")).unwrap();
        let rotated = Snapshot::load(&path, end).unwrap();
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&rotated),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            3
        );
        std::fs::write(&path, "").unwrap();
        let truncated = Snapshot::load(&path, end).unwrap();
        assert_eq!(
            read_at(
                ReadSource::Snapshot(&truncated),
                30,
                &labels,
                TrafficScope::Model,
                &identities,
                end
            )
            .unwrap()
            .stats
            .requests,
            2
        );
    }

    #[test]
    fn changed_configurations_merge_with_reasons_and_unmatched_requests_are_unidentified() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[model_providers.myServer]\nbase_url = 'https://api.example.com/v1'\nenv_key = 'TEST_KEY'\n[model_providers.twinA]\nbase_url = 'https://shared.example.com/v1'\nenv_key = 'TEST_KEY'\n[model_providers.twinB]\nbase_url = 'https://shared.example.com/v1'\nenv_key = 'TEST_KEY'\n").unwrap();
        std::fs::write(dir.path().join("newSettings.json"), r#"{"env":{"ANTHROPIC_BASE_URL":"https://api.example.com/v1","ANTHROPIC_API_KEY":"test-only"}}"#).unwrap();
        let home = serde_json::to_string(dir.path()).unwrap();
        let config = coport::config::Config::parse(&format!("listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: [{home}]\n  routing:\n    api_key: {{myServer: none, twinA: none, twinB: none}}\nclaude:\n  config_dirs: [{home}]\n  routing:\n    api_key: {{newSettings: none}}\n")).unwrap();
        let identities = Identities::from_config(&config, &[]);
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let row = |id, service, provider, base: Option<&str>| {
            let mut row = serde_json::json!({"event":"request_finished", "timestamp":timestamp, "request_id":id, "service":service, "provider":provider, "method":"POST", "path":"/v1/responses", "status":"200", "received_bytes":"10"});
            if let Some(base) = base {
                row["upstream_base_url"] = base.into();
            }
            row.to_string()
        };
        let current = [
            row(
                "new",
                "codex",
                "myServer",
                Some("https://api.example.com/v1"),
            ),
            row(
                "claude",
                "claude",
                "oldSettings",
                Some("https://api.example.com/v1"),
            ),
            row(
                "different-path",
                "codex",
                "myServer",
                Some("https://api.example.com/v2"),
            ),
            row("missing", "codex", "my", None),
            row("existing-name", "codex", "myServer", None),
            row(
                "deleted",
                "codex",
                "deleted",
                Some("https://deleted.example.com/v1"),
            ),
            row(
                "invalid",
                "codex",
                "myServer",
                Some("https://api.example.com/v1?secret=no"),
            ),
            row(
                "twin",
                "codex",
                "twinA",
                Some("https://shared.example.com/v1"),
            ),
            row(
                "shared",
                "codex",
                "gone",
                Some("https://shared.example.com/v1"),
            ),
        ];
        for newline in ["\n", "\r\n"] {
            let path = dir.path().join("proxy.log");
            let backup = dir.path().join("proxy.log.1");
            let current = current.join(newline) + newline;
            let old = row(
                "old",
                "codex",
                "my",
                Some("https://API.example.com:443/v1/"),
            ) + newline;
            std::fs::write(&path, &current).unwrap();
            std::fs::write(&backup, &old).unwrap();
            let labels = configured(&["myServer"]);
            for scope in [TrafficScope::All, TrafficScope::Model] {
                let traffic = super::read(&path, 30, &labels, scope, &identities).unwrap();
                assert_eq!(traffic.stats.requests, 10);
                assert_eq!(traffic.stats.bytes, 100);
                assert_eq!(traffic.credentials.len(), 4);
                assert_eq!(traffic.targets.len(), 4);
                use Reason::*;
                let api = || Some("https://api.example.com/v1");
                for (service, label, count, sources) in [
                    (
                        "Codex",
                        "myServer",
                        4,
                        vec![
                            ("my", api(), Some(Renamed)),
                            ("myServer", None, Some(Legacy)),
                            (
                                "myServer",
                                Some("https://api.example.com/v2"),
                                Some(BaseChanged),
                            ),
                        ],
                    ),
                    (
                        "Claude",
                        "newSettings",
                        1,
                        vec![("oldSettings", api(), Some(Renamed))],
                    ),
                    ("Codex", "twinA", 1, vec![]),
                    (
                        "Codex",
                        "Unidentified",
                        4,
                        vec![
                            (
                                "deleted",
                                Some("https://deleted.example.com/v1"),
                                Some(Unmatched),
                            ),
                            (
                                "gone",
                                Some("https://shared.example.com/v1"),
                                Some(Ambiguous),
                            ),
                            ("my", None, Some(Unmatched)),
                        ],
                    ),
                ] {
                    let group = traffic
                        .credentials
                        .iter()
                        .find(|g| g.service.label() == service && g.credential == label)
                        .unwrap();
                    assert_eq!(group.stats.requests, count);
                    assert_eq!(group.stats.counts.iter().sum::<u64>(), count);
                    assert_eq!(logged_sources(group), sources);
                }
            }
            let unknown = super::read(
                &path,
                30,
                &BTreeMap::new(),
                TrafficScope::All,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(unknown.stats.requests, 10);
            assert!(
                unknown
                    .credentials
                    .iter()
                    .all(|g| g.credential == "Unidentified")
            );
            assert_eq!(std::fs::read(&path).unwrap(), current.as_bytes());
            assert_eq!(std::fs::read(&backup).unwrap(), old.as_bytes());
        }
    }

    fn logged_sources(
        group: &crate::traffic::stats::Account,
    ) -> Vec<(&str, Option<&str>, Option<Reason>)> {
        group
            .sources
            .iter()
            .map(|s| (s.name.as_str(), s.base.as_deref(), s.reason))
            .collect()
    }

    #[test]
    fn user_assignments_override_inference_until_their_target_disappears() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[model_providers.main]\nbase_url = 'https://api.example.com/v1'\nenv_key = 'TEST_KEY'\n[model_providers.twinA]\nbase_url = 'https://shared.example.com/v1'\nenv_key = 'TEST_KEY'\n[model_providers.twinB]\nbase_url = 'https://shared.example.com/v1'\nenv_key = 'TEST_KEY'\n").unwrap();
        let home = serde_json::to_string(dir.path()).unwrap();
        let config = coport::config::Config::parse(&format!("listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: [{home}]\n  routing:\n    api_key: {{main: none, twinA: none, twinB: none}}\n")).unwrap();
        let assign = |name: &str, base: Option<&str>, target: Option<(&str, &str)>| {
            crate::traffic::identity::TrafficAssignment {
                service: "Codex".into(),
                name: name.into(),
                base: base.map(Into::into),
                target: target.map(|(name, base)| crate::traffic::identity::TrafficTarget {
                    name: name.into(),
                    base: base.into(),
                }),
            }
        };
        let (api, shared) = (
            "https://api.example.com/v1",
            "https://shared.example.com/v1",
        );
        let identities = Identities::from_config(
            &config,
            &[
                assign("gone", Some(shared), Some(("twinB", shared))),
                assign("renamed", Some(api), None),
                assign(
                    "deleted",
                    Some("https://deleted.example.com"),
                    Some(("main", api)),
                ),
                assign(
                    "legacy",
                    None,
                    Some(("removed", "https://removed.example.com")),
                ),
            ],
        );
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let row = |provider: &str, base: Option<&str>| {
            let mut row = serde_json::json!({"event":"request_finished", "timestamp":timestamp, "service":"codex", "provider":provider, "method":"POST", "path":"/v1/responses", "status":"200"});
            if let Some(base) = base {
                row["upstream_base_url"] = base.into();
            }
            format!("{row}\n")
        };
        let path = dir.path().join("proxy.log");
        std::fs::write(
            &path,
            [
                row("gone", Some(shared)),
                row("renamed", Some(api)),
                row("deleted", Some("https://deleted.example.com")),
                row("legacy", None),
            ]
            .concat(),
        )
        .unwrap();
        let labels = BTreeMap::new();
        let traffic = super::read(&path, 30, &labels, TrafficScope::All, &identities).unwrap();
        let sources = |label| {
            let group = traffic
                .credentials
                .iter()
                .find(|g| g.credential == label)
                .unwrap();
            logged_sources(group)
        };
        assert_eq!(sources("twinB"), [("gone", Some(shared), None)]);
        assert_eq!(
            sources("main"),
            [("deleted", Some("https://deleted.example.com"), None)]
        );
        // A choice whose target no longer exists is reviewed again.
        assert_eq!(
            sources("Unidentified"),
            [
                ("legacy", None, Some(Reason::Unmatched)),
                ("renamed", Some(api), None),
            ]
        );
        let key = coport::external_access::DataKey::new(&"e".repeat(64)).unwrap();
        let context = ExportIdentities {
            labels,
            identities,
            references: Vec::new(),
        };
        let exported = export_window_limit(
            ReadSource::Path(&path),
            &config,
            &key,
            ExportOptions {
                end: traffic.window.end,
                minutes: 30,
                scope: TrafficScope::All,
                limit: 24,
            },
            &context,
        )
        .unwrap();
        assert_eq!(exported.len(), traffic.credentials.len());
        for local in &traffic.credentials {
            let reference = key.reference(
                "upstream",
                &format!("{}\0{}", local.service.label(), local.credential),
            );
            let remote = exported
                .iter()
                .find(|g| g.upstream_ref == reference)
                .unwrap();
            assert_eq!(remote.stats.requests, local.stats.requests);
            assert_eq!(remote.stats.bytes, local.stats.bytes);
            assert_eq!(remote.stats.counts, local.stats.counts);
            assert_eq!(remote.stats.token_counts, local.stats.token_counts);
        }
    }

    fn configured(names: &[&str]) -> BTreeMap<(String, String), String> {
        names
            .iter()
            .map(|name| (("Codex".into(), (*name).into()), (*name).into()))
            .collect()
    }

    fn read(
        path: &Path,
        minutes: u64,
        labels: &BTreeMap<(String, String), String>,
        scope: TrafficScope,
    ) -> Result<crate::traffic::stats::View, String> {
        super::read(path, minutes, labels, scope, &Default::default())
    }

    #[test]
    fn historical_http_calls_survive_rotation_without_double_counting_new_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let mut records = vec![
            serde_json::json!({"event":"request_received", "request_id":"responses", "method":"POST", "path":"/v1/responses", "provider":"old"}),
            serde_json::json!({"event":"request_finished", "request_id":"responses", "method":"POST", "path":"/v1/responses", "status":"200", "received_bytes":"100", "provider":"old"}),
            serde_json::json!({"event":"request_failed", "method":"POST", "path":"/anthropic/v1/messages", "status":"502", "provider":"old"}),
            serde_json::json!({"event":"request_finished", "request_id":"chat", "method":"POST", "path":"/codex/https://example.invalid/v1/chat/completions", "status":"200", "provider":"old"}),
            serde_json::json!({"event":"request_finished", "request_id":"compact", "method":"POST", "path":"/responses/compact", "status":"200", "provider":"old"}),
            serde_json::json!({"event":"request_finished", "request_id":"tokens", "method":"POST", "path":"/anthropic/v1/messages/count_tokens", "status":"200"}),
            serde_json::json!({"event":"request_finished", "request_id":"ws", "method":"GET", "path":"/v1/responses", "status":"101"}),
            serde_json::json!({"event":"request_finished", "request_id":"modern", "model_call_id":"modern-call", "method":"POST", "path":"/v1/responses", "status":"200"}),
            serde_json::json!({"event":"model_call_finished", "request_id":"modern", "model_call_id":"modern-call", "method":"POST", "path":"/v1/responses", "status":"200", "provider":"new", "input_tokens":"10"}),
        ];
        for row in &mut records {
            row["timestamp"] = serde_json::json!(timestamp);
        }
        let raw = records.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(&path, &raw).unwrap();
        std::fs::write(path.with_file_name("proxy.log.1"), &raw).unwrap();
        let model = read(
            &path,
            30,
            &BTreeMap::from([
                (("Codex".into(), "old".into()), "old".into()),
                (("Codex".into(), "new".into()), "new".into()),
                (("Claude".into(), "old".into()), "old".into()),
            ]),
            TrafficScope::Model,
        )
        .unwrap();
        assert_eq!(model.stats.requests, 5);
        assert_eq!(model.stats.errors, 1);
        assert_eq!(model.stats.bytes, 100);
        assert_eq!(model.stats.input_tokens, Some(10));
        assert_eq!(model.stats.counts.iter().sum::<u64>(), 5);
        let old = model
            .credentials
            .iter()
            .filter(|c| c.credential == "old")
            .collect::<Vec<_>>();
        assert_eq!(old.iter().map(|c| c.stats.requests).sum::<u64>(), 4);
        assert!(old.iter().all(|c| c.stats.input_tokens.is_none()));
    }

    #[test]
    fn export_limit_keeps_existing_groups_out_of_overflow_and_tunnels_out_of_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let end = chrono::Utc::now().timestamp_millis() / 60_000 * 60_000;
        let timestamp = chrono::DateTime::from_timestamp_millis(end - 60_000)
            .unwrap()
            .to_rfc3339();
        let row = |id: &str| serde_json::json!({"event":"request_finished", "timestamp":timestamp, "request_id":id, "method":"POST", "path":"/v1/responses", "service":"codex", "proxy":"none", "status":"200"});
        // Tunnels as logged before and after they stopped naming a service;
        // the requests inside them are logged on their own.
        let tunnel = |id: &str, event: &str, service: Option<&str>| {
            let mut row = serde_json::json!({"event":event, "timestamp":timestamp, "request_id":id, "method":"CONNECT", "path":"chatgpt.com:443", "proxy":"none", "status":"200"});
            if let Some(service) = service {
                row["service"] = service.into();
            }
            row
        };
        let rows = [
            tunnel("old-tunnel", "request_received", None),
            tunnel("old-tunnel", "request_finished", Some("connect")),
            tunnel("tunnel", "request_received", None),
            tunnel("tunnel", "request_finished", None),
            row("first"),
            row("second"),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let config = coport::config::Config::parse(
            "listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n",
        )
        .unwrap();
        let key = coport::external_access::DataKey::new(&"e".repeat(64)).unwrap();
        let context = ExportIdentities {
            labels: BTreeMap::new(),
            identities: Default::default(),
            references: Vec::new(),
        };
        let exported = export_window_limit(
            ReadSource::Path(&path),
            &config,
            &key,
            ExportOptions {
                end,
                minutes: 30,
                scope: TrafficScope::All,
                limit: 1,
            },
            &context,
        )
        .unwrap();
        assert_eq!(
            exported.len(),
            1,
            "The full group must not split into overflow"
        );
        assert_eq!(exported[0].service, Service::Codex);
        assert_eq!(exported[0].stats.requests, 2);
        assert_ne!(
            exported[0].upstream_ref,
            key.reference("upstream", "overflow")
        );
    }

    #[test]
    fn a_connect_counts_once_for_the_configured_client_of_its_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let connect = |id: &str, host: &str, end: &str, extra: serde_json::Value| {
            let received = serde_json::json!({"event":"request_received", "request_id":id, "method":"CONNECT", "path":host});
            let mut ended = serde_json::json!({"event":end, "request_id":id, "method":"CONNECT", "path":host, "duration_ms":"9000"});
            for (key, value) in extra.as_object().unwrap() {
                ended[key] = value.clone();
            }
            [received, ended]
        };
        let usage = "/codex/https://chatgpt.com/backend-api/wham/usage";
        let records: Vec<serde_json::Value> = [
            // Logged before a CONNECT could show whose it was.
            connect("old", "chatgpt.com:443", "request_finished", serde_json::json!({"service":"connect", "routing":"credential", "status":"200"})),
            connect("old-failed", "platform.claude.com:443", "request_failed", serde_json::json!({"routing":"credential", "reason":"client_tls_failed"})),
            connect("refused", "www.cloudflare.com:443", "request_rejected", serde_json::json!({"service":"connect", "status":"403"})),
            // Without a configured first request: no app, whatever the host.
            connect("failed", "api.anthropic.com:443", "request_failed", serde_json::json!({"routing":"credential", "reason":"client_tls_failed"})),
            connect("fallback", "chatgpt.com:443", "request_finished", serde_json::json!({"routing":"credential", "status":"200"})),
            // Named by its configured first request.
            connect("new", "chatgpt.com:443", "request_finished", serde_json::json!({"service":"codex", "routing":"credential", "account_id":"acct", "status":"200"})),
            [
                serde_json::json!({"event":"request_received", "request_id":"usage", "method":"GET", "path":usage, "service":"codex"}),
                serde_json::json!({"event":"request_finished", "request_id":"usage", "method":"GET", "path":usage, "service":"codex", "credential_match":"configured", "account_id":"acct", "status":"200", "duration_ms":"100"}),
            ],
        ]
        .into_iter()
        .flatten()
        .collect();
        std::fs::write(
            &path,
            records
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    r["timestamp"] = timestamp.clone().into();
                    format!("{r}\n")
                })
                .collect::<String>(),
        )
        .unwrap();
        let labels = BTreeMap::from([(
            ("Codex".to_owned(), "acct".to_owned()),
            "acct@example.invalid".to_owned(),
        )]);
        let all = read(&path, 30, &labels, TrafficScope::All).unwrap();
        let groups: Vec<_> = all
            .credentials
            .iter()
            .map(|c| {
                (
                    c.service.label(),
                    c.credential.as_str(),
                    c.stats.requests,
                    c.metrics.avg_ms,
                )
            })
            .collect();
        // The CONNECT and its first request share the account; a tunnel's
        // duration never enters the latency.
        assert_eq!(groups, [("Codex", "acct@example.invalid", 2, Some(100))]);
        assert_eq!(all.stats.requests, 2);
        assert_eq!(
            read(&path, 30, &labels, TrafficScope::Model)
                .unwrap()
                .stats
                .requests,
            0
        );
    }

    #[test]
    fn traffic_counts_requests_of_the_two_apps_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let usage = "/codex/https://chatgpt.com/backend-api/wham/usage";
        let refresh = "/anthropic/https://platform.claude.com/v1/oauth/token";
        let gateway = "/https://gateway.invalid/v1/messages";
        let records = [
            // Tunnels logged before a CONNECT could show whose it was, one
            // still open: no app.
            serde_json::json!({"event":"request_received", "request_id":"tunnel", "method":"CONNECT", "path":"chatgpt.com:443"}),
            serde_json::json!({"event":"request_finished", "request_id":"tunnel", "method":"CONNECT", "path":"chatgpt.com:443", "service":"connect", "routing":"credential", "status":"200"}),
            serde_json::json!({"event":"request_received", "request_id":"open-tunnel", "method":"CONNECT", "path":"api.anthropic.com:443"}),
            // From before Codex records named their app.
            serde_json::json!({"event":"request_received", "request_id":"usage", "method":"GET", "path":usage}),
            serde_json::json!({"event":"request_finished", "request_id":"usage", "method":"GET", "path":usage, "account_id":"acct", "status":"200"}),
            // A token refresh under its former service name.
            serde_json::json!({"event":"request_received", "request_id":"refresh", "method":"POST", "path":refresh}),
            serde_json::json!({"event":"request_finished", "request_id":"refresh", "method":"POST", "path":refresh, "service":"claude_auth", "status":"200"}),
            // A Claude call that failed before any record named its app.
            serde_json::json!({"event":"request_received", "request_id":"gateway", "model_call_id":"gateway-call", "method":"POST", "path":gateway}),
            serde_json::json!({"event":"request_failed", "request_id":"gateway", "model_call_id":"gateway-call", "method":"POST", "path":gateway, "status":"502"}),
            serde_json::json!({"event":"model_call_failed", "request_id":"gateway", "model_call_id":"gateway-call", "method":"POST", "path":gateway, "status":"502"}),
            // In progress, named from its first record on.
            serde_json::json!({"event":"request_received", "request_id":"current", "method":"GET", "path":"/backend-api/wham/usage", "service":"codex"}),
        ];
        std::fs::write(
            &path,
            records
                .iter()
                .map(|r| {
                    let mut r = r.clone();
                    r["timestamp"] = timestamp.clone().into();
                    format!("{r}\n")
                })
                .collect::<String>(),
        )
        .unwrap();
        let by_service = |scope| {
            let traffic = read(&path, 30, &BTreeMap::new(), scope).unwrap();
            let mut services = BTreeMap::new();
            for credential in &traffic.credentials {
                *services
                    .entry(credential.service.label().to_owned())
                    .or_insert(0) += credential.stats.requests;
            }
            assert_eq!(traffic.stats.requests, services.values().sum::<u64>());
            services
        };
        assert_eq!(
            by_service(TrafficScope::All),
            BTreeMap::from([("Claude".to_owned(), 2), ("Codex".to_owned(), 2)])
        );
        assert_eq!(
            by_service(TrafficScope::Model),
            BTreeMap::from([("Claude".to_owned(), 1)])
        );
    }

    #[test]
    fn model_scope_counts_historical_http_but_not_connections_or_orphan_call_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let records = [
            serde_json::json!({"event":"request_finished", "timestamp":timestamp, "request_id":"http", "method":"POST", "path":"/v1/responses", "status":"200"}),
            serde_json::json!({"event":"request_finished", "timestamp":timestamp, "request_id":"ws", "method":"GET", "path":"/v1/responses", "status":"101"}),
            serde_json::json!({"event":"model_call_finished", "timestamp":timestamp, "request_id":"missing-call-id"}),
        ];
        std::fs::write(
            &path,
            records.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            read(&path, 30, &BTreeMap::new(), TrafficScope::Model)
                .unwrap()
                .stats
                .requests,
            1
        );
        assert_eq!(
            read(&path, 30, &BTreeMap::new(), TrafficScope::All)
                .unwrap()
                .stats
                .requests,
            2
        );
    }

    #[test]
    fn counts_websocket_turns_and_http_calls_without_counting_their_connections_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let mut rows = vec![
            serde_json::json!({"event":"request_received", "request_id":"ws", "method":"GET", "path":"/v1/responses"}),
            serde_json::json!({"event":"request_finished", "request_id":"ws", "method":"GET", "path":"/v1/responses", "status":"101"}),
            serde_json::json!({"event":"request_finished", "request_id":"http", "model_call_id":"http-call", "method":"POST", "path":"/v1/responses", "status":"200"}),
            serde_json::json!({"event":"request_finished", "request_id":"handshake-only", "method":"GET", "path":"/v1/responses", "status":"101"}),
        ];
        for (call, request, event) in [
            ("one", "ws", "model_call_finished"),
            ("two", "ws", "model_call_cancelled"),
            ("http-call", "http", "model_call_failed"),
        ] {
            rows.push(serde_json::json!({"event":"model_call_started", "request_id":request, "model_call_id":call, "provider":"account", "method":"GET", "path":"/v1/responses"}));
            rows.push(serde_json::json!({"event":event, "request_id":request, "model_call_id":call, "provider":"account", "method":"GET", "path":"/v1/responses", "input_tokens":"10", "output_tokens":"5", "cached_input_tokens":"2"}));
        }
        for row in &mut rows {
            row["timestamp"] = serde_json::json!(timestamp);
        }
        let raw = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(&path, &raw).unwrap();
        std::fs::write(path.with_file_name("proxy.log.1"), &raw).unwrap();
        let all = read(&path, 30, &BTreeMap::new(), TrafficScope::All).unwrap();
        let model = read(&path, 30, &BTreeMap::new(), TrafficScope::Model).unwrap();
        assert_eq!(all.stats.requests, 3);
        assert_eq!(model.stats.requests, 3);
        assert_eq!(model.stats.errors, 1);
        assert_eq!(model.stats.input_tokens, Some(30));
        assert_eq!(model.stats.output_tokens, Some(15));
        assert_eq!(model.stats.token_counts.iter().sum::<u64>(), 45);
        assert_eq!(model.stats.cached_input_tokens, Some(6));
        assert_eq!(model.metrics.cache_hit_rate, Some(0.2));
        assert_eq!(model.credentials.len(), 1);
    }

    #[test]
    fn output_tps_uses_paired_completed_streams_and_excludes_first_tokens() {
        for newline in ["\n", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("proxy.log");
            let at = (Local::now() - chrono::Duration::minutes(2)).to_rfc3339();
            let call = |id: &str,
                        event: &str,
                        output: Option<&str>,
                        first: Option<&str>,
                        duration: Option<&str>| {
                let mut row = serde_json::json!({"timestamp":at,"event":event,"service":"codex",
                    "model_call_id":id,"provider":id,"method":"POST","path":"/v1/responses","status":"200"});
                for (key, value) in [
                    ("output_tokens", output),
                    ("first_token_ms", first),
                    ("duration_ms", duration),
                ] {
                    if let Some(value) = value {
                        row[key] = value.into();
                    }
                }
                row.to_string()
            };
            let mut rows = vec![
                call(
                    "a",
                    "model_call_finished",
                    Some("101"),
                    Some("1000"),
                    Some("3000"),
                ),
                call(
                    "b",
                    "model_call_finished",
                    Some("301"),
                    Some("2000"),
                    Some("10000"),
                ),
                call(
                    "no-first",
                    "model_call_finished",
                    Some("999"),
                    None,
                    Some("5000"),
                ),
                call(
                    "no-output",
                    "model_call_finished",
                    None,
                    Some("1000"),
                    Some("5000"),
                ),
                call(
                    "no-duration",
                    "model_call_finished",
                    Some("999"),
                    Some("1000"),
                    None,
                ),
                call(
                    "zero-time",
                    "model_call_finished",
                    Some("999"),
                    Some("5000"),
                    Some("5000"),
                ),
                call(
                    "negative-time",
                    "model_call_finished",
                    Some("999"),
                    Some("5001"),
                    Some("5000"),
                ),
                call(
                    "zero-output",
                    "model_call_finished",
                    Some("0"),
                    Some("1000"),
                    Some("5000"),
                ),
                call(
                    "one-output",
                    "model_call_finished",
                    Some("1"),
                    Some("1000"),
                    Some("5000"),
                ),
                call(
                    "failed",
                    "model_call_failed",
                    Some("999"),
                    Some("1000"),
                    Some("5000"),
                ),
                call(
                    "active",
                    "model_call_updated",
                    Some("999"),
                    Some("1000"),
                    Some("5000"),
                ),
            ];
            // A duplicated terminal event and an earlier lifecycle stage must
            // not add another sample when the retained files are scanned again.
            rows.push(rows[0].clone());
            rows.push(call("a", "model_call_started", None, None, None));
            std::fs::write(&path, rows.join(newline) + newline).unwrap();
            for _ in 0..2 {
                let traffic =
                    read(&path, 30, &configured(&["a", "b"]), TrafficScope::Model).unwrap();
                assert_eq!(traffic.stats.output_tps_tokens, Some(400));
                assert_eq!(traffic.stats.output_tps_duration_ms, Some(10_000));
                assert_eq!(traffic.metrics.output_tps, Some(40.0));
                assert_eq!(
                    traffic
                        .credentials
                        .iter()
                        .find(|c| c.credential == "a")
                        .unwrap()
                        .metrics
                        .output_tps,
                    Some(50.0)
                );
                let config = coport::config::Config::parse("listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n").unwrap();
                let key = coport::external_access::DataKey::new(&"e".repeat(64)).unwrap();
                let context = ExportIdentities {
                    labels: configured(&["a", "b"]),
                    identities: Default::default(),
                    references: Vec::new(),
                };
                let exported = export_window_limit(
                    ReadSource::Path(&path),
                    &config,
                    &key,
                    ExportOptions {
                        end: traffic.window.end,
                        minutes: 30,
                        scope: TrafficScope::Model,
                        limit: 24,
                    },
                    &context,
                )
                .unwrap();
                assert_eq!(
                    exported
                        .iter()
                        .filter_map(|g| g.stats.output_tps_tokens)
                        .sum::<u64>(),
                    400
                );
                assert_eq!(
                    exported
                        .iter()
                        .filter_map(|g| g.stats.output_tps_duration_ms)
                        .sum::<u64>(),
                    10_000
                );
            }
            std::fs::write(
                &path,
                call(
                    "old",
                    "model_call_finished",
                    Some("100"),
                    None,
                    Some("5000"),
                ) + newline,
            )
            .unwrap();
            assert_eq!(
                read(&path, 30, &BTreeMap::new(), TrafficScope::Model)
                    .unwrap()
                    .metrics
                    .output_tps,
                None
            );
        }
    }

    #[test]
    fn first_token_timing_counts_only_successful_calls_across_refreshes() {
        for newline in ["\n", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("proxy.log");
            let at = (Local::now() - chrono::Duration::minutes(2)).to_rfc3339();
            let mut rows = vec![
                serde_json::json!({"model_call_id":"waited", "event":"model_call_finished", "first_token_ms":"123000", "forwarded_first_token_ms":"3000", "location_cooldown_actual_ms":"120000"}),
                serde_json::json!({"model_call_id":"cancelled", "event":"model_call_cancelled", "location_cooldown_actual_ms":"17000", "location_cooldown_wait_ms":"180000"}),
                serde_json::json!({"model_call_id":"old", "event":"model_call_finished", "first_token_ms":"900", "location_cooldown_wait_ms":"600"}),
                serde_json::json!({"model_call_id":"rejected", "event":"model_call_failed", "status":"400"}),
                serde_json::json!({"model_call_id":"failed-after-output", "event":"model_call_failed", "first_token_ms":"1000", "forwarded_first_token_ms":"800", "location_cooldown_actual_ms":"50000"}),
                serde_json::json!({"model_call_id":"cancelled-after-output", "event":"model_call_cancelled", "first_token_ms":"2000", "forwarded_first_token_ms":"1800", "location_cooldown_actual_ms":"20000"}),
                serde_json::json!({"model_call_id":"incomplete", "event":"model_call_incomplete", "first_token_ms":"2000", "forwarded_first_token_ms":"1800", "location_cooldown_actual_ms":"20000"}),
                serde_json::json!({"model_call_id":"unknown", "event":"model_call_unknown", "first_token_ms":"2000", "forwarded_first_token_ms":"1800", "location_cooldown_actual_ms":"20000"}),
                serde_json::json!({"model_call_id":"active", "event":"model_call_updated", "first_token_ms":"2000", "forwarded_first_token_ms":"1800", "location_cooldown_actual_ms":"20000"}),
                serde_json::json!({"model_call_id":"error-status", "event":"model_call_finished", "status":"500", "first_token_ms":"2000", "forwarded_first_token_ms":"1800", "location_cooldown_actual_ms":"20000"}),
            ];
            for row in &mut rows {
                row["timestamp"] = at.clone().into();
                row["service"] = "codex".into();
                row["provider"] = "work".into();
                row["method"] = "POST".into();
                row["path"] = "/v1/responses".into();
            }
            let raw = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(newline)
                + newline;
            std::fs::write(&path, &raw).unwrap();
            // Rotated copies and repeated reads must not double count a call.
            std::fs::write(path.with_file_name("proxy.log.1"), &raw).unwrap();
            for _ in 0..2 {
                let traffic = read(&path, 30, &configured(&["work"]), TrafficScope::Model).unwrap();
                for (stats, metrics) in [
                    (&traffic.stats, &traffic.metrics),
                    (
                        &traffic.credentials[0].stats,
                        &traffic.credentials[0].metrics,
                    ),
                ] {
                    assert_eq!(stats.requests, 10);
                    assert_eq!(stats.first_token_samples, Some(2));
                    assert_eq!(stats.first_token_total_ms, Some(3900));
                    assert_eq!(metrics.first_token_ms, Some(1950));
                    assert_eq!(stats.forwarded_first_token_samples, Some(1));
                    assert_eq!(stats.forwarded_first_token_total_ms, Some(3000));
                    assert_eq!(stats.cooldown_samples, Some(1));
                    assert_eq!(stats.cooldown_total_ms, Some(120000));
                }
                // HTTP and SSH export the same success-only populations.
                let config = coport::config::Config::parse(
                    "listen_port: 8787\nrequest_timeout_seconds: 30\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\n",
                )
                .unwrap();
                let key = coport::external_access::DataKey::new(&"e".repeat(64)).unwrap();
                let exported = export_window_limit(
                    ReadSource::Path(&path),
                    &config,
                    &key,
                    ExportOptions {
                        end: traffic.window.end,
                        minutes: 30,
                        scope: TrafficScope::Model,
                        limit: 24,
                    },
                    &ExportIdentities {
                        labels: configured(&["work"]),
                        identities: Default::default(),
                        references: Vec::new(),
                    },
                )
                .unwrap();
                assert_eq!(exported.len(), 1);
                let stats = &exported[0].stats;
                assert_eq!(stats.requests, 10);
                assert_eq!(stats.first_token_samples, Some(2));
                assert_eq!(stats.first_token_total_ms, Some(3900));
                assert_eq!(stats.forwarded_first_token_samples, Some(1));
                assert_eq!(stats.forwarded_first_token_total_ms, Some(3000));
                assert_eq!(stats.cooldown_samples, Some(1));
                assert_eq!(stats.cooldown_total_ms, Some(120000));
            }
        }
    }

    #[test]
    fn historical_first_token_timing_excludes_failed_and_cancelled_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let at = (Local::now() - chrono::Duration::minutes(2)).to_rfc3339();
        let rows = [("ok", "request_finished", "200"),
            ("http-error", "request_finished", "400"),
            ("failed", "request_failed", "200"),
            ("cancelled", "request_cancelled", "200")]
            .into_iter().map(|(id, event, status)| serde_json::json!({
                "timestamp":at, "request_id":id, "event":event, "status":status,
                "method":"POST", "path":"/v1/responses", "service":"codex", "provider":"work",
                "first_token_ms":"500", "forwarded_first_token_ms":"300", "location_cooldown_actual_ms":"100"
            }).to_string()).collect::<Vec<_>>();
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();
        let traffic = read(&path, 30, &configured(&["work"]), TrafficScope::Model).unwrap();
        assert_eq!(traffic.stats.requests, 4);
        assert_eq!(traffic.stats.errors, 2);
        assert_eq!(traffic.stats.first_token_samples, Some(1));
        assert_eq!(traffic.metrics.first_token_ms, Some(300));
        assert_eq!(traffic.stats.forwarded_first_token_samples, Some(1));
        assert_eq!(traffic.stats.forwarded_first_token_total_ms, Some(300));
        assert_eq!(traffic.stats.cooldown_samples, Some(1));
        assert_eq!(traffic.stats.cooldown_total_ms, Some(100));
    }

    #[test]
    fn response_framing_controls_timings_for_every_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let at = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        for (service, endpoint) in [
            ("codex", "/v1/responses"),
            ("claude", "/v1/messages"),
            ("grok", "/v1/chat/completions"),
            ("antigravity", "/v1internal:generateContent"),
        ] {
            for streaming in [false, true] {
                // Explicit framing takes precedence even over legacy endpoint
                // inference, and survives the per-file summary cache.
                let row = serde_json::json!({
                    "timestamp":at, "event":"model_call_finished", "model_call_id":"call",
                    "method":"POST", "service":service, "path":endpoint, "status":"200",
                    "response_streaming":streaming.to_string(), "output_tokens":"101",
                    "first_token_ms":"1000", "forwarded_first_token_ms":"900", "duration_ms":"3000"
                });
                std::fs::write(&path, format!("{row}\n")).unwrap();
                for _ in 0..2 {
                    let view = read(&path, 30, &BTreeMap::new(), TrafficScope::Model).unwrap();
                    assert_eq!(
                        view.metrics.first_token_ms,
                        streaming.then_some(900),
                        "{service}"
                    );
                    assert_eq!(
                        view.metrics.output_tps,
                        streaming.then_some(50.0),
                        "{service}"
                    );
                    assert_eq!(view.metrics.output_tps_from_start, Some(101_000.0 / 3000.0));
                }
            }
        }
    }

    #[test]
    fn buffered_gemini_history_does_not_supply_streaming_timings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let at = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        // A one-millisecond parsing tail must not turn a buffered response
        // into an apparent 13,000 tok/s streaming measurement either.
        for duration in [1751, 1752] {
            let buffered = serde_json::json!({
                "timestamp":at, "event":"model_call_finished", "model_call_id":"buffered",
                "method":"POST", "service":"antigravity", "status":"200",
                "path":"/antigravity/https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent?alt=json",
                "output_tokens":"14", "first_token_ms":"1751", "forwarded_first_token_ms":"1669",
                "duration_ms":duration.to_string()
            }).to_string();
            std::fs::write(&path, format!("{buffered}\n")).unwrap();
            let read = || read(&path, 30, &BTreeMap::new(), TrafficScope::Model).unwrap();
            let traffic = read();
            assert_eq!(traffic.metrics.first_token_ms, None);
            assert_eq!(traffic.metrics.output_tps, None);
            assert_eq!(
                traffic.metrics.output_tps_from_start,
                Some(14_000.0 / duration as f64)
            );
            let streamed = serde_json::json!({
                "timestamp":at, "event":"model_call_finished", "model_call_id":"streamed",
                "method":"POST", "service":"antigravity", "status":"200",
                "path":"/antigravity/v1internal:streamGenerateContent",
                "output_tokens":"101", "first_token_ms":"1000", "duration_ms":"3000"
            });
            std::fs::write(&path, format!("{buffered}\n{streamed}\n")).unwrap();
            let traffic = read();
            assert_eq!(traffic.stats.requests, 2);
            assert_eq!(traffic.metrics.first_token_ms, Some(1000));
            assert_eq!(traffic.metrics.output_tps, Some(50.0));
        }
    }

    #[test]
    fn first_token_time_averages_only_calls_that_streamed_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let at = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let call = |id: &str, account: &str, first: Option<&str>| {
            let mut row = serde_json::json!({
                "timestamp":at, "event":"model_call_finished", "model_call_id":id,
                "method":"POST", "path":"/v1/responses", "service":"codex",
                "provider":account, "status":"200", "duration_ms":"5000",
            });
            if let Some(first) = first {
                row["first_token_ms"] = first.into();
            }
            row.to_string()
        };
        // A call without streamed output (non-streaming or failed early) is not a zero.
        let rows = [
            call("a", "first", Some("300")),
            call("b", "first", Some("500")),
            call("c", "second", Some("1000")),
            call("d", "second", None),
        ];
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();
        let traffic = read(
            &path,
            30,
            &configured(&["first", "second"]),
            TrafficScope::Model,
        )
        .unwrap();
        assert_eq!(traffic.stats.requests, 4);
        assert_eq!(traffic.metrics.first_token_ms, Some(600));
        assert_eq!(traffic.metrics.avg_ms, Some(5000));
        let by_name = |name: &str| {
            traffic
                .credentials
                .iter()
                .find(|c| c.credential == name)
                .unwrap()
        };
        assert_eq!(by_name("first").metrics.first_token_ms, Some(400));
        assert_eq!(by_name("second").metrics.first_token_ms, Some(1000));
        let json = serde_json::to_value(&traffic).unwrap();
        assert_eq!(json["firstTokenMs"], 600);
        assert_eq!(json["firstTokenTotalMs"], 1800);
        assert_eq!(json["firstTokenSamples"], 3);
        std::fs::write(&path, call("e", "first", None) + "\n").unwrap();
        let none = read(&path, 30, &configured(&["first"]), TrafficScope::Model).unwrap();
        assert_eq!(none.metrics.first_token_ms, None);
    }

    #[test]
    fn active_model_requests_are_counted_once_and_updated_on_completion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let start = (Local::now() - chrono::Duration::seconds(150)).to_rfc3339();
        let finish = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let received = serde_json::json!({
            "timestamp":start, "event":"model_call_started", "model_call_id":"call", "request_id":"ws",
            "method":"GET", "path":"/v1/responses",
        });
        let routed = serde_json::json!({
            "timestamp":start, "event":"model_call_updated", "model_call_id":"call", "request_id":"ws",
            "method":"GET", "path":"/v1/responses", "provider":"model-account",
        });
        let response = serde_json::json!({
            "timestamp":start, "event":"model_call_updated", "model_call_id":"call", "request_id":"ws",
            "method":"GET", "path":"/v1/responses", "status":"101",
        });
        let history = format!("{received}\n{routed}\n{response}\n");
        std::fs::write(&path, &history).unwrap();
        let active = read(
            &path,
            30,
            &configured(&["model-account"]),
            TrafficScope::Model,
        )
        .unwrap();
        assert_eq!(active.stats.requests, 1);
        assert_eq!(active.stats.errors, 0);
        assert_eq!(active.metrics.avg_ms, None);
        assert_eq!(active.credentials[0].credential, "model-account");

        // The end is read before its start in the rotated file, and duplicated
        // history must not count a second request or overwrite its final result.
        std::fs::write(path.with_file_name("proxy.log.1"), &history).unwrap();
        let finished = serde_json::json!({
            "timestamp":finish, "event":"model_call_failed", "model_call_id":"call", "request_id":"ws",
            "method":"GET", "path":"/v1/responses", "status":"101",
            "received_bytes":"128", "duration_ms":"60000",
        });
        std::fs::write(&path, format!("{finished}\n{history}{finished}\n")).unwrap();
        let completed = read(
            &path,
            30,
            &configured(&["model-account"]),
            TrafficScope::Model,
        )
        .unwrap();
        assert_eq!(completed.stats.requests, 1);
        assert_eq!(completed.stats.errors, 1);
        assert_eq!(completed.stats.bytes, 128);
        assert_eq!(completed.metrics.avg_ms, Some(60000));
        assert_eq!(completed.credentials[0].credential, "model-account");
        assert_eq!(completed.stats.counts, active.stats.counts);
    }

    #[test]
    fn requests_are_bucketed_by_start_and_management_is_excluded_from_model_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let old = (Local::now() - chrono::Duration::minutes(40)).to_rfc3339();
        let now = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let records = [
            serde_json::json!({"timestamp":old, "event":"request_received",
                "request_id":"old", "method":"GET", "path":"/v1/responses"}),
            serde_json::json!({"timestamp":now, "event":"request_finished",
                "request_id":"old", "method":"GET", "path":"/v1/responses", "status":"101"}),
            serde_json::json!({"timestamp":now, "event":"request_received",
                "request_id":"new", "method":"POST", "path":"/anthropic/v1/messages"}),
            serde_json::json!({"timestamp":now, "event":"model_call_started",
                "request_id":"new", "model_call_id":"new-call", "method":"POST", "path":"/anthropic/v1/messages"}),
            serde_json::json!({"timestamp":now, "event":"request_received",
                "request_id":"usage", "method":"GET", "path":"/backend-api/wham/usage"}),
        ];
        std::fs::write(
            &path,
            records.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        let model = read(&path, 30, &BTreeMap::new(), TrafficScope::Model).unwrap();
        let all = read(&path, 30, &BTreeMap::new(), TrafficScope::All).unwrap();
        assert_eq!(model.stats.requests, 1);
        assert_eq!(all.stats.requests, 2);
    }

    #[test]
    fn scope_filters_both_summary_and_credential_buckets_across_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let row = |event: &str, method: &str, path: &str, status, bytes, duration, provider| {
            let mut record = serde_json::json!({
                "timestamp":timestamp, "event":event, "method":method, "path":path,
                "status":status, "received_bytes":bytes, "duration_ms":duration,
                "provider":provider, "service":"codex", "request_id":uuid::Uuid::new_v4().to_string(),
            });
            let model_event = match (method, path, event) {
                ("POST", "/v1/responses", "request_finished") => Some("model_call_finished"),
                ("POST", "/v1/responses", "request_failed") => Some("model_call_failed"),
                ("POST", "/v1/responses", "request_cancelled") => Some("model_call_cancelled"),
                _ => None,
            };
            if let Some(model_event) = model_event {
                record["model_call_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
                let connection = format!("{record}\n");
                record["event"] = serde_json::json!(model_event);
                format!("{connection}{record}\n")
            } else {
                format!("{record}\n")
            }
        };
        std::fs::write(
            &path,
            row(
                "request_finished",
                "POST",
                "/v1/responses",
                "200",
                "100",
                "10",
                "model",
            ) + &row(
                "request_finished",
                "GET",
                "/backend-api/wham/usage",
                "200",
                "500",
                "100",
                "management",
            ) + &row(
                "request_failed",
                "POST",
                "/v1/responses",
                "502",
                "0",
                "40",
                "model",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("proxy.log.1"),
            row(
                "request_finished",
                "GET",
                "/v1/responses",
                "101",
                "50",
                "20",
                "model",
            ) + &row(
                "request_cancelled",
                "POST",
                "/v1/responses",
                "200",
                "10",
                "30",
                "model",
            ) + &row(
                "request_finished",
                "POST",
                "/oauth/token",
                "200",
                "300",
                "100",
                "management",
            ),
        )
        .unwrap();
        let all = read(
            &path,
            30,
            &configured(&["model", "management"]),
            TrafficScope::All,
        )
        .unwrap();
        let model = read(
            &path,
            30,
            &configured(&["model", "management"]),
            TrafficScope::Model,
        )
        .unwrap();
        assert_eq!(all.stats.requests, 6);
        assert_eq!(all.credentials.len(), 2);
        assert_eq!(model.stats.requests, 3);
        assert_eq!(model.stats.errors, 1);
        assert_eq!(model.stats.bytes, 110);
        assert_eq!(model.metrics.avg_ms, Some(26));
        let summary = serde_json::to_value(&model.stats).unwrap();
        assert_eq!(
            summary["latencyTotalMs"].as_u64().unwrap()
                / summary["latencySamples"].as_u64().unwrap(),
            26
        );
        assert_eq!(model.stats.counts.iter().sum::<u64>(), 3);
        assert_eq!(model.stats.error_counts.iter().sum::<u64>(), 1);
        assert_eq!(model.credentials.len(), 1);
        assert_eq!(model.credentials[0].credential, "model");
        assert_eq!(model.credentials[0].stats.counts, model.stats.counts);
    }

    #[test]
    fn codex_docs_and_mcp_requests_share_codex_without_inventing_an_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let records = [
            serde_json::json!({"event":"request_finished", "timestamp":timestamp,
                "service":"codex", "account_id":"account", "path":"/v1/responses"}),
            serde_json::json!({"event":"request_finished", "timestamp":timestamp,
                "service":"codex", "path":"/mcp/openaiDeveloperDocs"}),
            serde_json::json!({"event":"request_rejected", "timestamp":timestamp,
                "path":"/mcp/openaiDeveloperDocs/.well-known/openid-configuration"}),
        ];
        std::fs::write(
            &path,
            records
                .iter()
                .map(|r| r.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let result = read(&path, 30, &configured(&["account"]), TrafficScope::All).unwrap();
        assert_eq!(result.stats.requests, 3);
        assert_eq!(result.credentials.len(), 2);
        assert!(
            result
                .credentials
                .iter()
                .all(|group| group.service.label() == "Codex")
        );
        assert_eq!(
            result
                .credentials
                .iter()
                .find(|group| group.credential == "Unidentified")
                .unwrap()
                .stats
                .requests,
            2
        );
    }

    #[test]
    fn thirty_day_traffic_reads_archives_without_counting_imported_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let history = dir.path().join("history");
        std::fs::create_dir(&history).unwrap();
        let row = |days: i64, id: &str| {
            serde_json::json!({
            "timestamp": (Local::now() - chrono::Duration::days(days) - chrono::Duration::minutes(1)).to_rfc3339(),
            "event":"request_finished", "service":"claude", "request_id":id,
            "account_id":"retained-account", "status":"200", "received_bytes":"100"
        }).to_string() + "\n"
        };
        let recent = row(0, "recent");
        std::fs::write(&path, &recent).unwrap();
        std::fs::write(
            history.join("proxy.log.1.imported.jsonl"),
            recent + &row(29, "history") + &row(31, "expired"),
        )
        .unwrap();
        let monthly = read(&path, 43200, &BTreeMap::new(), TrafficScope::All).unwrap();
        assert_eq!(monthly.stats.requests, 2);
        assert_eq!(monthly.credentials[0].service.label(), "Claude");
        assert_eq!(
            read(&path, 30, &BTreeMap::new(), TrafficScope::All)
                .unwrap()
                .stats
                .requests,
            1
        );
    }
    #[test]
    fn concurrent_cold_reads_parse_each_archive_once_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let history = dir.path().join("history");
        std::fs::create_dir(&history).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let row = |id: usize, at: i64| {
            serde_json::json!({"timestamp":chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),"event":"request_finished","request_id":format!("r{id}"),"method":"POST","path":"/v1/responses","service":"codex","status":"200","received_bytes":"1"}).to_string() + "\n"
        };
        let mut archives = Vec::new();
        for k in 0..6 {
            let at = now - (k as i64 + 2) * 3_600_000;
            let archive = history.join(format!("proxy.log.{at}.{k}.jsonl"));
            std::fs::write(
                &archive,
                (0..20_000)
                    .map(|i| row(k * 100_000 + i, at - 60_000))
                    .collect::<String>(),
            )
            .unwrap();
            archives.push(archive);
        }
        std::fs::write(&path, row(9_999_999, now - 60_000)).unwrap();
        let end = now / 60_000 * 60_000;
        let barrier = std::sync::Barrier::new(2);
        let [first, second] = std::thread::scope(|scope| {
            [TrafficScope::Model, TrafficScope::Model]
                .map(|scope_kind| {
                    let (barrier, path) = (&barrier, &path);
                    scope.spawn(move || {
                        barrier.wait();
                        read_at(
                            ReadSource::Path(path),
                            43200,
                            &BTreeMap::new(),
                            scope_kind,
                            &Identities::default(),
                            end,
                        )
                        .unwrap()
                        .stats
                        .requests
                    })
                })
                .map(|handle| handle.join().unwrap())
        });
        assert_eq!(first, 6 * 20_000 + 1);
        assert_eq!(second, first);
        // A concurrent reader waits for a scan in progress rather than
        // parsing the archive again.
        for archive in &archives {
            assert_eq!(archive_scans(archive), 1, "{}", archive.display());
        }
        let before: Vec<_> = archives.iter().map(|a| archive_scans(a)).collect();
        assert_eq!(
            read_at(
                ReadSource::Path(&path),
                43200,
                &BTreeMap::new(),
                TrafficScope::Model,
                &Identities::default(),
                end
            )
            .unwrap()
            .stats
            .requests,
            first
        );
        assert_eq!(
            archives
                .iter()
                .map(|a| archive_scans(a))
                .collect::<Vec<_>>(),
            before
        );
    }

    #[test]
    fn parse_threads_stay_within_the_core_budget() {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let first = ParseWorkers::claim(100);
        assert!((1..=cores.min(8)).contains(&first.count));
        let second = ParseWorkers::claim(100);
        assert!(second.count >= 1, "A read always keeps its own thread");
        assert!(first.count + second.count <= cores.max(first.count + 1));
        assert_eq!(ParseWorkers::claim(1).count, 1);
    }

    #[test]
    fn rotated_files_are_summarized_once_until_they_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let history = dir.path().join("history");
        std::fs::create_dir(&history).unwrap();
        let timestamp = (Local::now() - chrono::Duration::days(2)).to_rfc3339();
        let row = |status: &str, id: &str| {
            serde_json::json!({
                "timestamp": timestamp,
                "event":"request_finished", "service":"claude", "request_id":id,
                "status":status, "received_bytes":"100"
            })
            .to_string()
                + "\n"
        };
        let archive = history.join("proxy.log.1.archived.jsonl");
        let original = row("200", "a");
        let changed = row("500", "a");
        assert_eq!(original.len(), changed.len());
        std::fs::write(&archive, &original).unwrap();
        let modified = std::fs::metadata(&archive).unwrap().modified().unwrap();
        let errors = || {
            read(&path, 43200, &BTreeMap::new(), TrafficScope::All)
                .unwrap()
                .stats
                .errors
        };
        assert_eq!(errors(), 0);
        // Rotated files never change in place, so the summary is reused: an
        // edit keeping the length and modification time is not read.
        std::fs::write(&archive, &changed).unwrap();
        let file = std::fs::File::options().write(true).open(&archive).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        let unchanged = std::fs::metadata(&archive).unwrap();
        assert_eq!(unchanged.len(), original.len() as u64);
        assert_eq!(unchanged.modified().unwrap(), modified);
        assert_eq!(errors(), 0);
        // A different stamp is a different file.
        std::fs::write(&archive, row("500", "ab")).unwrap();
        assert_eq!(errors(), 1);
    }

    #[test]
    fn merged_fields_do_not_depend_on_how_files_split_a_request() {
        let mut strings = Strings::default();
        let mut record = |event: &str, fields: serde_json::Value| {
            let entry = Entry {
                seq: 0,
                time: Some(Local::now()),
                event: event.into(),
                fields: fields.as_object().unwrap().clone(),
            };
            Record::new(&entry, &mut strings)
        };
        let records = [
            record("request_received", serde_json::json!({"provider":"first"})),
            record("upstream_response", serde_json::json!({})),
            record("route_selected", serde_json::json!({"provider":"routed"})),
            record("request_finished", serde_json::json!({"status":"200"})),
        ];
        let fold = |records: &[Record]| {
            let mut merged = records[0].clone();
            for record in &records[1..] {
                merged.merge(record);
            }
            merged
        };
        for split in 1..records.len() {
            let mut merged = fold(&records[..split]);
            merged.merge(&fold(&records[split..]));
            let entry = merged.entry();
            assert_eq!(entry.event, "request_finished");
            // The most advanced record holding a field supplies it.
            assert_eq!(entry.get("provider"), Some("routed"));
            assert_eq!(entry.get("status"), Some("200"));
        }
    }

    #[test]
    fn reads_rotated_history_groups_credentials_and_excludes_outside_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let line = |age, account: &str, status| {
            serde_json::json!({
            "event": "request_finished", "timestamp": (Local::now() - chrono::Duration::minutes(age)).to_rfc3339(),
            "service": "codex", "account_id": account, "status": status,
            "duration_ms": "20", "received_bytes": "100"
        }).to_string() + "\n"
        };
        std::fs::write(
            &path,
            line(1, "a", "200") + &line(1, "b", "500") + &line(-10, "a", "200"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("proxy.log.1"),
            line(100, "a", "200") + &line(43201, "a", "200") + "invalid\n",
        )
        .unwrap();
        for (range, bucket_minutes, bars) in [
            (30, 1, 30),
            (360, 15, 24),
            (720, 30, 24),
            (1440, 60, 24),
            (10080, 360, 28),
            (43200, 1440, 30),
        ] {
            let traffic = read(&path, range, &configured(&["a", "b"]), TrafficScope::All).unwrap();
            assert_eq!(traffic.window.bucket_minutes, bucket_minutes);
            assert_eq!(traffic.stats.counts.len(), bars);
            assert_eq!(traffic.stats.error_counts.len(), bars);
            assert_eq!(
                traffic.stats.counts.iter().sum::<u64>(),
                traffic.stats.requests
            );
            for group in &traffic.credentials {
                assert_eq!(group.stats.counts.len(), bars);
                assert_eq!(group.stats.error_counts.len(), bars);
                assert_eq!(
                    group.stats.error_counts.iter().sum::<u64>(),
                    group.stats.errors
                );
            }
            assert_eq!(traffic.credentials.len(), 2);
            assert_eq!(traffic.stats.requests, if range == 30 { 2 } else { 3 });
            assert_eq!(traffic.stats.errors, 1);
            assert_eq!(traffic.metrics.avg_ms, Some(20));
            let a = &traffic.credentials[0];
            assert_eq!(a.stats.requests, if range == 30 { 1 } else { 2 });
            assert_eq!(a.stats.counts.iter().sum::<u64>(), a.stats.requests);
            assert_eq!(a.stats.bytes, a.stats.requests * 100);
            assert_eq!(a.metrics.avg_ms, Some(20));
            assert_eq!(traffic.credentials[1].stats.errors, 1);
        }
        assert!(read(&path, 31, &configured(&["a", "b"]), TrafficScope::All).is_err());
        assert!(
            read(
                &dir.path().join("missing"),
                30,
                &configured(&["a", "b"]),
                TrafficScope::All
            )
            .unwrap()
            .credentials
            .is_empty()
        );
    }

    #[tokio::test]
    async fn shows_routing_selectors_for_saved_accounts_and_api_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"tokens":{"account_id":"opaque-id","access_token":"test-token"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"claude-id","emailAddress":"user@example.test"}}"#,
        )
        .unwrap();
        let config = coport::config::Config::parse(&format!(
            "listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: [{0}]\n  routing:\n    account_fallback: none\n    api_key: {{MY_API_KEY: none}}\nclaude:\n  config_dirs: [{0}]\n  routing:\n    account: {{'user@example.test': none}}\n",
            serde_json::to_string(dir.path()).unwrap()
        )).unwrap();
        let labels = config.local_traffic_credential_labels().await;
        assert_eq!(
            labels[&("Codex".into(), "opaque-id".into())],
            "account_fallback"
        );
        assert_eq!(
            labels[&("Claude".into(), "claude-id".into())],
            "user@example.test"
        );
        let mut groups = BTreeMap::new();
        for (service, account, provider) in [
            ("codex", "opaque-id", ""),
            ("claude", "claude-id", "personal"),
            ("codex", "opaque-id", "MY_API_KEY"),
        ] {
            let e = Entry { seq: 0, time: DateTime::from_timestamp_millis(1000).map(|t| t.with_timezone(&Local)), event: "request_finished".into(), fields: serde_json::from_value(serde_json::json!({"service": service, "account_id": account, "provider": provider})).unwrap() };
            aggregate(
                &mut groups,
                &e,
                e.service().unwrap(),
                Span {
                    start: 0,
                    end: 1_800_000,
                    bucket_minutes: 1,
                },
                &labels,
                None,
            );
        }
        assert!(groups.contains_key(&(Service::Codex, "account_fallback".into())));
        assert!(groups.contains_key(&(Service::Codex, "MY_API_KEY".into())));
        assert!(groups.contains_key(&(Service::Claude, "user@example.test".into())));
    }

    /// Antigravity routes Google logins only. A saved login whose email is not
    /// known yet logs no account, and is still named by its account route,
    /// never matched against API configurations by its Cloud Code origin.
    /// Its Gemini API key records are matched as Claude's are.
    #[tokio::test]
    async fn antigravity_api_key_records_are_identified_and_reviewed_as_claudes() {
        let api = "https://generativelanguage.googleapis.com";
        let config = coport::config::Config::parse(
            "listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\nantigravity:\n  saved_login: false\n  account_auth_file_only: false\n  routing:\n    account: {'user@example.test': none}\n    api_key:\n      GEMINI_API_KEY: none\n      relay.example.com/gemini: none\n",
        )
        .unwrap();
        let labels = config.local_traffic_credential_labels().await;
        let entry = |fields: serde_json::Value| Entry {
            seq: 0,
            time: DateTime::from_timestamp_millis(1000).map(|t| t.with_timezone(&Local)),
            event: "request_finished".into(),
            fields: serde_json::from_value(fields).unwrap(),
        };
        let resolve = |identities: &Identities, provider: &str, base: &str| {
            identities
                .resolve(
                    &entry(serde_json::json!({"service": "antigravity", "provider": provider, "upstream_base_url": base})),
                    "Antigravity",
                    &labels,
                )
                .map(|r| (r.label, r.source.map(|(source, reason)| (source.name, reason))))
        };
        let identities = Identities::from_config(&config, &[]);
        let targets: Vec<_> = identities
            .targets()
            .iter()
            .map(|t| serde_json::to_value(t).unwrap())
            .filter(|t| t["service"] == "Antigravity")
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(targets, ["GEMINI_API_KEY", "relay.example.com/gemini"]);
        // A named key, at its API base or an upstream its request named.
        for base in [api, "https://relay.invalid"] {
            assert_eq!(
                resolve(&identities, "GEMINI_API_KEY", base),
                Some(("GEMINI_API_KEY".into(), None))
            );
        }
        assert_eq!(
            resolve(
                &identities,
                "relay.example.com/gemini",
                "https://relay.example.com/gemini"
            ),
            Some(("relay.example.com/gemini".into(), None))
        );
        // A renamed key at the same base is matched and reviewed.
        assert_eq!(
            resolve(&identities, "OLD_GEMINI_KEY", api),
            Some((
                "GEMINI_API_KEY".into(),
                Some(("OLD_GEMINI_KEY".into(), Some(Reason::Renamed)))
            ))
        );
        // The user's choice for it applies.
        let assigned = Identities::from_config(
            &config,
            &[crate::traffic::identity::TrafficAssignment {
                service: "Antigravity".into(),
                name: "OLD_GEMINI_KEY".into(),
                base: Some(api.into()),
                target: Some(crate::traffic::identity::TrafficTarget {
                    name: "relay.example.com/gemini".into(),
                    base: "https://relay.example.com/gemini".into(),
                }),
            }],
        );
        assert_eq!(
            resolve(&assigned, "OLD_GEMINI_KEY", api),
            Some((
                "relay.example.com/gemini".into(),
                Some(("OLD_GEMINI_KEY".into(), None))
            ))
        );
        // Login records stay with their account routes.
        let base = "https://daily-cloudcode-pa.googleapis.com";
        for provider in ["default", "antigravity-profile", "antigravity-account"] {
            assert_eq!(resolve(&identities, provider, base), None, "{provider}");
        }
        let login = entry(
            serde_json::json!({"service": "antigravity", "provider": "fallback",
            "account_label": "fallback", "upstream_base_url": base}),
        );
        assert!(identities.resolve(&login, "Antigravity", &labels).is_none());
    }

    #[tokio::test]
    async fn antigravity_records_without_an_account_keep_their_route() {
        let base = "https://daily-cloudcode-pa.googleapis.com";
        for (routes, provider, label, expected) in [
            ("account: {default: none}", "default", "default", "default"),
            ("fallback: none", "default", "fallback", "fallback"),
            (
                "account: {'user@example.test': none}\n    account_fallback: none",
                "antigravity-account",
                "user@example.test",
                "user@example.test",
            ),
        ] {
            let config = coport::config::Config::parse(&format!(
                "listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\nantigravity:\n  saved_login: false\n  account_auth_file_only: false\n  routing:\n    {routes}\n"
            ))
            .unwrap();
            let labels = config.local_traffic_credential_labels().await;
            let identities = Identities::from_config(&config, &[]);
            let mut fields = serde_json::json!({"service": "antigravity", "provider": provider,
                "account_label": label, "upstream_base_url": base});
            if provider == "antigravity-account" {
                fields["account_id"] = "user@example.test".into();
            }
            let e = Entry {
                seq: 0,
                time: DateTime::from_timestamp_millis(1000).map(|t| t.with_timezone(&Local)),
                event: "request_finished".into(),
                fields: serde_json::from_value(fields).unwrap(),
            };
            let resolved = identities.resolve(&e, "Antigravity", &labels);
            assert!(resolved.is_none(), "{routes}");
            let mut groups = BTreeMap::new();
            aggregate(
                &mut groups,
                &e,
                e.service().unwrap(),
                Span {
                    start: 0,
                    end: 1_800_000,
                    bucket_minutes: 1,
                },
                &labels,
                resolved,
            );
            let group = &groups[&(Service::Antigravity, expected.to_owned())];
            assert!(group.source_counts.is_empty(), "{routes}");
        }
    }

    /// Grok's login records name their account and route, as Codex's; its
    /// API key records name their key, as Antigravity's.
    #[tokio::test]
    async fn grok_records_keep_their_login_route_or_api_key() {
        const USER_ID: &str = "8f6b2c1e-3d4a-4b5c-9d6e-7f8091a2b3c4";
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("auth.json"),
            format!(r#"{{"https://auth.x.ai::client":{{"key":"t","user_id":"{USER_ID}","email":"me@example.test"}}}}"#),
        )
        .unwrap();
        let config = coport::config::Config::parse(&format!(
            "listen_port: 8787\nrequest_timeout_seconds: 3\ncodex:\n  homes: []\nclaude:\n  config_dirs: []\ngrok:\n  homes: [{:?}]\n  routing:\n    account:\n      me@example.test: none\n      default: none\n    api_key:\n      XAI_API_KEY: none\n    fallback: none\n",
            home.path().to_string_lossy()
        ))
        .unwrap();
        let labels = config.local_traffic_credential_labels().await;
        let identities = Identities::from_config(&config, &[]);
        let span = Span {
            start: 0,
            end: 1_800_000,
            bucket_minutes: 1,
        };
        for (fields, expected) in [
            // A saved login: its account names its route, not `default`.
            (
                serde_json::json!({"account_id": USER_ID, "account_label": "me@example.test",
                    "upstream_base_url": "https://cli-chat-proxy.grok.com"}),
                "me@example.test",
            ),
            // A saved login without an account keeps its route.
            (
                serde_json::json!({"account_label": "default",
                    "upstream_base_url": "https://cli-chat-proxy.grok.com"}),
                "default",
            ),
            // API keys, named or carried by `fallback`.
            (
                serde_json::json!({"provider": "XAI_API_KEY", "upstream_base_url": "https://api.x.ai/v1"}),
                "XAI_API_KEY",
            ),
            (
                serde_json::json!({"provider": "XAI_API_KEY", "upstream_base_url": "https://gateway.invalid"}),
                "XAI_API_KEY",
            ),
            (
                serde_json::json!({"provider": coport::grok::API_KEY_FALLBACK, "upstream_base_url": "https://api.x.ai/v1"}),
                "fallback",
            ),
        ] {
            let mut fields = fields;
            fields["service"] = "grok".into();
            let e = Entry {
                seq: 0,
                time: DateTime::from_timestamp_millis(1000).map(|t| t.with_timezone(&Local)),
                event: "request_finished".into(),
                fields: serde_json::from_value(fields.clone()).unwrap(),
            };
            assert_eq!(e.service(), Some(Service::Grok));
            let resolved = identities.resolve(&e, "Grok", &labels);
            let mut groups = BTreeMap::new();
            aggregate(&mut groups, &e, Service::Grok, span, &labels, resolved);
            assert!(
                groups.contains_key(&(Service::Grok, expected.to_owned())),
                "{fields}: {:?}",
                groups.keys().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn restores_old_ids_from_logged_routing_names_across_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let line = |age, service, id, label| {
            serde_json::json!({
                "event": "request_finished",
                "timestamp": (Local::now() - chrono::Duration::minutes(age)).to_rfc3339(),
                "service": service, "account_id": id, "account_label": label, "status": "200"
            })
            .to_string()
                + "\n"
        };
        std::fs::write(
            &path,
            line(40, "codex", "123456", "user@example.test") + &line(1, "codex", "123456", ""),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("proxy.log.1"),
            line(2, "codex", "123456", "") + &line(2, "claude", "123456", ""),
        )
        .unwrap();
        let traffic = read(
            &path,
            30,
            &configured(&["user@example.test"]),
            TrafficScope::All,
        )
        .unwrap();
        let codex = traffic
            .credentials
            .iter()
            .find(|g| g.service.label() == "Codex")
            .unwrap();
        assert_eq!(codex.credential, "user@example.test");
        assert_eq!(codex.stats.requests, 2);
        assert_eq!(
            traffic
                .credentials
                .iter()
                .find(|g| g.service.label() == "Claude")
                .unwrap()
                .credential,
            "Unidentified"
        );
        let labels = BTreeMap::from([(("Codex".into(), "123456".into()), "current-name".into())]);
        let traffic = read(&path, 30, &labels, TrafficScope::All).unwrap();
        assert_eq!(
            traffic
                .credentials
                .iter()
                .find(|g| g.service.label() == "Codex")
                .unwrap()
                .credential,
            "current-name"
        );
    }

    #[test]
    fn buckets_boundaries_and_keeps_services_separate() {
        let mut groups = BTreeMap::new();
        for (time, service) in [
            (0, "codex"),
            (59_999, "codex"),
            (60_000, "claude"),
            (1_799_999, "codex"),
            (1_800_000, "codex"),
            (-1, "codex"),
        ] {
            let e = Entry {
                seq: 0,
                time: DateTime::from_timestamp_millis(time).map(|t| t.with_timezone(&Local)),
                event: "request_failed".into(),
                fields: serde_json::from_value(
                    serde_json::json!({"service": service, "provider": "key"}),
                )
                .unwrap(),
            };
            aggregate(
                &mut groups,
                &e,
                e.service().unwrap(),
                Span {
                    start: 0,
                    end: 1_800_000,
                    bucket_minutes: 1,
                },
                &BTreeMap::new(),
                None,
            );
        }
        assert_eq!(groups.len(), 2);
        let codex = &groups[&(Service::Codex, "Unidentified".into())];
        assert_eq!(codex.stats.counts[0], 2);
        assert_eq!(codex.stats.counts[29], 1);
        assert_eq!(codex.stats.errors, 3);
    }

    #[test]
    fn claude_input_counts_cache_reads_and_writes_like_openai() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let timestamp = (Local::now() - chrono::Duration::minutes(1)).to_rfc3339();
        let mut raw = String::new();
        for (service, call, path, usage) in [
            (
                "claude",
                "claude-call",
                "/v1/messages",
                serde_json::json!({"input_tokens":"10", "cached_input_tokens":"30", "cache_creation_input_tokens":"10"}),
            ),
            (
                "codex",
                "codex-call",
                "/v1/responses",
                serde_json::json!({"input_tokens":"40", "cached_input_tokens":"10"}),
            ),
            ("codex", "no-usage", "/v1/responses", serde_json::json!({})),
        ] {
            let mut row = serde_json::json!({"timestamp":timestamp, "event":"model_call_finished", "request_id":call, "model_call_id":call, "service":service, "provider":"account", "method":"POST", "path":path, "status":"200"});
            row.as_object_mut()
                .unwrap()
                .extend(usage.as_object().unwrap().clone());
            raw.push_str(&format!("{row}\n"));
        }
        std::fs::write(&path, raw).unwrap();
        let model = read(&path, 30, &BTreeMap::new(), TrafficScope::Model).unwrap();
        let rate = |service| {
            model
                .credentials
                .iter()
                .find(|c| c.service.label() == service)
                .unwrap()
                .metrics
                .cache_hit_rate
        };
        assert_eq!(rate("Claude"), Some(0.6));
        assert_eq!(rate("Codex"), Some(0.25));
        assert_eq!(model.metrics.cache_hit_rate, Some(40.0 / 90.0));
        // Raw totals use the peer `Stats` names, so Merged Traffic adds them exactly.
        let summary = serde_json::to_value(&model.stats).unwrap();
        assert_eq!(
            (
                summary["cacheRead"].as_u64(),
                summary["cachePrompt"].as_u64()
            ),
            (Some(40), Some(90))
        );
        let input = |service| {
            let group = model
                .credentials
                .iter()
                .find(|c| c.service.label() == service)
                .unwrap();
            (group.stats.input_tokens, group.stats.cached_input_tokens)
        };
        // Claude: 10 uncached + 30 read + 10 written; Codex input already includes its 10 cached.
        assert_eq!(input("Claude"), (Some(50), Some(30)));
        assert_eq!(input("Codex"), (Some(40), Some(10)));
        assert_eq!(model.stats.input_tokens, Some(90));
        assert_eq!(model.stats.cached_input_tokens, Some(40));
        // Bars use the same input plus output tokens; the call without usage adds nothing.
        assert_eq!(model.stats.token_counts.iter().sum::<u64>(), 90);
        let claude = model
            .credentials
            .iter()
            .find(|c| c.service.label() == "Claude")
            .unwrap();
        assert_eq!(claude.stats.token_counts.iter().sum::<u64>(), 50);
        // The parts of Claude input are kept for its tooltip; Codex has none.
        assert_eq!(
            (
                claude.stats.uncached_input_tokens,
                claude.stats.cache_write_tokens
            ),
            (Some(10), Some(10))
        );
        let codex = model
            .credentials
            .iter()
            .find(|c| c.service.label() == "Codex")
            .unwrap();
        assert_eq!(
            (
                codex.stats.uncached_input_tokens,
                codex.stats.cache_write_tokens
            ),
            (None, None)
        );
        // The summary's totals are its accounts' sums, Claude's included.
        assert_eq!(model.stats.uncached_input_tokens, Some(10));
    }
}
