//! Tails the proxy's JSON-lines log file and keeps recent events in memory.

use crate::proxy::Notify;
use chrono::{DateTime, Local};
use coport::routing::Service;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const CAPACITY: usize = 5000;
/// How much existing history to load when a log file is first opened.
const BACKFILL: u64 = 512 * 1024;
/// How recent a model call must be to count as sent now rather than history.
const LIVE: Duration = Duration::from_secs(10);

/// A stable row key for a log line: the same line read by the tailer or by a
/// traffic scan gets the same key. Kept within JavaScript's exact integers.
pub fn line_key(line: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish() & ((1 << 53) - 1)
}

#[derive(Clone)]
pub struct Entry {
    pub seq: u64,
    pub time: Option<DateTime<Local>>,
    pub event: String,
    pub fields: Map<String, Value>,
}

impl Entry {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }
    pub fn is_request_end(&self) -> bool {
        matches!(
            self.event.as_str(),
            "request_finished" | "request_rejected" | "request_failed" | "request_cancelled"
        )
    }
    pub fn status(&self) -> Option<u16> {
        self.get("status")?.parse().ok()
    }
    pub fn is_model_call_end(&self) -> bool {
        matches!(
            self.event.as_str(),
            "model_call_finished"
                | "model_call_incomplete"
                | "model_call_failed"
                | "model_call_cancelled"
                | "model_call_unknown"
        )
    }
    /// Whether a model call has just reached its upstream: an HTTP call the
    /// upstream answered without an error, or a call sent on an open WebSocket.
    pub fn is_model_call_sent(&self) -> bool {
        match self.event.as_str() {
            "upstream_response" => {
                self.get("model_call_id").is_some() && self.status().is_some_and(|s| s < 400)
            }
            "model_call_started" => self.get("model_transport") == Some("websocket"),
            _ => false,
        }
    }
    /// Whether an upstream refused a request with a client error, which
    /// retrying will not fix: anything 4xx but rate limiting (429).
    pub fn is_upstream_refusal(&self) -> bool {
        self.is_upstream_response()
            && self
                .status()
                .is_some_and(|s| (400..500).contains(&s) && s != 429)
    }
    pub fn duration_ms(&self) -> Option<u64> {
        self.get("duration_ms")?.parse().ok()
    }
    pub fn bytes(&self) -> u64 {
        self.get("received_bytes")
            .and_then(|b| b.parse().ok())
            .unwrap_or(0)
    }
    /// Whether the entry belongs to an Activity list filter. The plain
    /// filters list what the proxy returned to its clients; their `upstream_`
    /// forms list what upstreams returned to the proxy instead.
    pub fn matches_filter(&self, filter: &str) -> bool {
        match filter {
            // An upstream status was not necessarily sent to the client.
            "errors" => !self.is_upstream_response() && self.is_error(),
            "models" => self.is_model_call_end(),
            "all" => true,
            "upstream_requests" => self.is_upstream_response(),
            "upstream_models" => self.is_upstream_response() && self.get("model_call_id").is_some(),
            "upstream_errors" => self.is_upstream_response() && self.is_error(),
            _ => self.is_request_end(),
        }
    }
    /// An HTTP response an upstream returned, whether or not the proxy relayed it.
    pub fn is_upstream_response(&self) -> bool {
        self.event == "upstream_response"
    }
    /// For a request end, how long the request took; for an upstream
    /// response, how long the upstream took to send its headers.
    pub fn listed_duration_ms(&self) -> Option<u64> {
        if self.is_upstream_response() {
            return self.get("headers_ms")?.parse().ok();
        }
        self.duration_ms()
    }
    pub fn is_error(&self) -> bool {
        if self.event.starts_with("model_call_") {
            return self.event == "model_call_failed";
        }
        self.event == "device_statistics_failed"
            || self.event == "request_failed"
            || self.event == "request_rejected"
            || self.event == "route_unavailable"
            || self.status().is_some_and(|s| s >= 400)
    }
    /// The request path; for a CONNECT, its destination. Older logs recorded
    /// a CONNECT's path as `/` and its destination separately.
    pub fn path(&self) -> Option<&str> {
        let path = self.get("path")?;
        if path == "/" && self.get("method") == Some("CONNECT") {
            return Some(self.get("destination").unwrap_or(path));
        }
        Some(path)
    }
    /// The app the proxy routed this request to; `None` for CONNECT tunnels,
    /// whose requests are logged on their own.
    pub fn service(&self) -> Option<Service> {
        match self.get("service") {
            // Token refreshes were once logged as `*_auth`.
            Some("grok") => Some(Service::Grok),
            Some("codex" | "codex_auth") => Some(Service::Codex),
            Some("claude" | "claude_auth") => Some(Service::Claude),
            Some("antigravity") => Some(Service::Antigravity),
            // "connect": tunnels, before they stopped naming a service.
            Some(_) => None,
            None if self.get("method") == Some("CONNECT") => None,
            // Records from before the proxy logged the app on each of them.
            None => self.get("path").map(coport::routing::logged_service),
        }
    }
}

#[derive(Default)]
struct Store {
    path: PathBuf,
    entries: VecDeque<Entry>,
    /// Bumped when the file changes identity so the tailer restarts.
    generation: u64,
    /// Model calls seen reaching their upstream as they happened, and the
    /// app of the latest; backfilled history is not counted.
    sent: Sent,
    /// Requests seen refused by their upstream as they happened; see
    /// `Entry::is_upstream_refusal`.
    refused: u64,
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Sent {
    pub count: u64,
    pub latest: Option<Service>,
}

#[derive(Clone)]
pub struct LogFeed {
    store: Arc<Mutex<Store>>,
}

impl LogFeed {
    pub fn new(path: PathBuf, notify: Notify) -> Self {
        let store = Arc::new(Mutex::new(Store {
            path,
            ..Default::default()
        }));
        let feed = Self { store };
        let tail = feed.clone();
        std::thread::Builder::new()
            .name("log-tail".into())
            .spawn(move || tail.run(notify))
            .expect("log tail thread");
        feed
    }

    pub fn set_path(&self, path: PathBuf) {
        let mut s = self.store.lock().unwrap();
        if s.path != path {
            s.path = path;
            s.entries.clear();
            s.generation += 1;
        }
    }

    pub fn path(&self) -> PathBuf {
        self.store.lock().unwrap().path.clone()
    }

    /// Model calls seen reaching their upstream live.
    pub fn sent(&self) -> Sent {
        self.store.lock().unwrap().sent
    }

    /// Requests seen refused by their upstream live.
    pub fn refused(&self) -> u64 {
        self.store.lock().unwrap().refused
    }

    /// Snapshot of entries matching `keep`, newest last.
    pub fn entries(&self, keep: impl Fn(&Entry) -> bool) -> Vec<Entry> {
        let s = self.store.lock().unwrap();
        s.entries.iter().filter(|e| keep(e)).cloned().collect()
    }

    /// Routes and their health since the latest start. Traffic is counted
    /// from the logs themselves; see `crate::traffic`.
    pub fn stats(&self) -> Stats {
        let s = self.store.lock().unwrap();
        let start = s
            .entries
            .iter()
            .rposition(|e| e.event == "server_started")
            .map_or(0, |i| i + 1);
        let mut stats = Stats::default();
        // Older daemons logged failure details only on the preceding probe.
        let mut pending_probes = BTreeMap::<Route, &Entry>::new();
        for e in s.entries.range(start..) {
            match e.event.as_str() {
                "current_route" | "route_unavailable" => stats.routes.push(e.clone()),
                "proxy_probe" => {
                    if let Some(endpoint) = e.get("proxy_endpoint") {
                        let route = (
                            endpoint.to_owned(),
                            e.get("origin").unwrap_or_default().to_owned(),
                            e.get("transport").unwrap_or_default().to_owned(),
                        );
                        if e.get("probe_success") == Some("false") {
                            pending_probes.insert(route, e);
                        } else {
                            pending_probes.remove(&route);
                        }
                    }
                }
                "route_health" => {
                    if let Some(endpoint) = e.get("proxy_endpoint") {
                        let route = (
                            endpoint.to_owned(),
                            e.get("origin").unwrap_or_default().to_owned(),
                            e.get("transport").unwrap_or_default().to_owned(),
                        );
                        let mut entry = e.clone();
                        // A request or recovery also supersedes a pending probe.
                        // A reason without a status (e.g. timeout) is complete.
                        if let Some(probe) = pending_probes.remove(&route)
                            && matches!(e.get("source"), Some("probe") | None)
                            && e.get("available") == Some("false")
                            && !e.fields.contains_key("reason")
                            && !e.fields.contains_key("upstream_status")
                        {
                            for key in ["upstream_status", "reason"] {
                                if let Some(value) = probe.fields.get(key).filter(|v| !v.is_null())
                                {
                                    entry.fields.insert(key.into(), value.clone());
                                }
                            }
                        }
                        stats.route_health.insert(route, entry);
                    }
                }
                _ => {}
            }
        }
        stats
    }

    fn run(&self, notify: Notify) {
        let mut file: Option<(std::fs::File, u64)> = None;
        let mut offset = 0u64;
        let mut partial = Vec::new();
        let mut generation = u64::MAX;
        loop {
            let (path, current_gen) = {
                let s = self.store.lock().unwrap();
                (s.path.clone(), s.generation)
            };
            if current_gen != generation {
                generation = current_gen;
                file = None;
            }
            // Reopen when the file appears, is rotated, or is truncated.
            let meta = std::fs::metadata(&path).ok();
            let identity = meta.as_ref().map(file_identity);
            let len = meta.as_ref().map_or(0, |m| m.len());
            // Lines written just before a rotation are read through the old handle.
            // Windows gives a file created soon after a rename the old one's
            // creation time, so a shorter file is also taken as a new one; a
            // file truncated in place has nothing past the offset to read.
            if let Some((mut f, id)) = file.take() {
                if identity == Some(id) && len >= offset {
                    file = Some((f, id));
                } else {
                    let mut buf = Vec::new();
                    if f.seek(SeekFrom::Start(offset)).is_ok() && f.read_to_end(&mut buf).is_ok() {
                        partial.extend_from_slice(&buf);
                        if self.ingest(&mut partial) {
                            notify();
                        }
                    }
                }
            }
            let reopen = file.is_none() && identity.is_some();
            if reopen && let Ok(f) = std::fs::File::open(&path) {
                // First open backfills history; later reopens mean rotation.
                let fresh = generation_is_empty(&self.store);
                offset = if fresh {
                    len.saturating_sub(BACKFILL)
                } else {
                    0
                };
                partial.clear();
                let skip_partial_line = offset > 0;
                file = Some((f, identity.unwrap_or(0)));
                if skip_partial_line {
                    partial.push(b'\0');
                }
            }
            if let Some((f, _)) = file.as_mut()
                && len > offset
                && f.seek(SeekFrom::Start(offset)).is_ok()
            {
                let mut buf = Vec::new();
                if let Ok(n) = f.take(len - offset).read_to_end(&mut buf) {
                    offset += n as u64;
                    partial.extend_from_slice(&buf);
                    if self.ingest(&mut partial) {
                        notify();
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(350));
        }
    }

    /// Parses complete lines out of `pending`; returns whether any were added.
    fn ingest(&self, pending: &mut Vec<u8>) -> bool {
        let Some(last_newline) = pending.iter().rposition(|&b| b == b'\n') else {
            return false;
        };
        let complete: Vec<u8> = pending.drain(..=last_newline).collect();
        let mut s = self.store.lock().unwrap();
        let mut added = false;
        let now = Local::now();
        let live = chrono::Duration::from_std(LIVE).unwrap_or_default();
        for line in complete.split(|&b| b == b'\n') {
            // A leading NUL marks the truncated first line of a backfill.
            if line.first() == Some(&b'\0') || line.is_empty() {
                continue;
            }
            let Ok(Value::Object(mut fields)) = serde_json::from_slice(line) else {
                continue;
            };
            let event = match fields.remove("event") {
                Some(Value::String(e)) => e,
                _ => continue,
            };
            let time = fields
                .remove("timestamp")
                .and_then(|t| t.as_str().map(str::to_owned))
                .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.with_timezone(&Local));
            let entry = Entry {
                seq: line_key(line),
                time,
                event,
                fields,
            };
            let is_live = entry.time.is_some_and(|t| (now - t).abs() < live);
            if is_live
                && entry.is_model_call_sent()
                && let Some(service) = entry.service()
            {
                s.sent.count += 1;
                s.sent.latest = Some(service);
            }
            if is_live && entry.is_upstream_refusal() {
                s.refused += 1;
            }
            s.entries.push_back(entry);
            if s.entries.len() > CAPACITY {
                s.entries.pop_front();
            }
            added = true;
        }
        added
    }
}

fn generation_is_empty(store: &Mutex<Store>) -> bool {
    store.lock().unwrap().entries.is_empty()
}

#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn file_identity(meta: &std::fs::Metadata) -> u64 {
    // Rotation renames the file away; its creation time identifies a new one.
    meta.created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// A route: proxy endpoint, destination origin and transport.
pub type Route = (String, String, String);

#[derive(Default)]
pub struct Stats {
    pub routes: Vec<Entry>,
    /// The latest health of each route since the server started, by proxy
    /// endpoint, destination origin and transport, as the daemon tracks it.
    pub route_health: BTreeMap<Route, Entry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_rows_show_their_destination_as_path() {
        let entry = |fields: serde_json::Value| Entry {
            seq: 0,
            time: None,
            event: "request_finished".into(),
            fields: fields.as_object().unwrap().clone(),
        };
        // Current logs record the CONNECT target as its path.
        let current = entry(serde_json::json!({"method":"CONNECT","path":"api.anthropic.com:443"}));
        assert_eq!(current.path(), Some("api.anthropic.com:443"));
        // Older logs recorded `/` with a separate destination.
        let older = entry(
            serde_json::json!({"method":"CONNECT","path":"/","destination":"chatgpt.com:443"}),
        );
        assert_eq!(older.path(), Some("chatgpt.com:443"));
        let unknown = entry(serde_json::json!({"method":"CONNECT","path":"/"}));
        assert_eq!(unknown.path(), Some("/"));
        let root = entry(serde_json::json!({"method":"GET","path":"/","destination":"x:1"}));
        assert_eq!(root.path(), Some("/"));
    }

    #[test]
    fn upstream_filters_list_what_upstreams_returned() {
        let entry = |event: &str, fields: serde_json::Value| Entry {
            seq: 0,
            time: None,
            event: event.into(),
            fields: fields.as_object().unwrap().clone(),
        };
        let upstream_ok = entry(
            "upstream_response",
            serde_json::json!({"status":"200","headers_ms":"120","model_call_id":"m"}),
        );
        let upstream_limited = entry(
            "upstream_response",
            serde_json::json!({"status":"429","headers_ms":"30"}),
        );
        // Refused by the proxy itself: the client got a status no upstream sent.
        let rejected = entry(
            "request_rejected",
            serde_json::json!({"status":"403","duration_ms":"5"}),
        );
        let finished = entry(
            "request_finished",
            serde_json::json!({"status":"200","duration_ms":"900","model_call_id":"m"}),
        );
        let model_end = entry("model_call_finished", serde_json::json!({"status":"200"}));
        let listed = |filter: &str| {
            [
                &upstream_ok,
                &upstream_limited,
                &rejected,
                &finished,
                &model_end,
            ]
            .map(|e| e.matches_filter(filter))
        };
        assert_eq!(listed("requests"), [false, false, true, true, false]);
        // The 429 is the upstream's status. Client errors are statuses the
        // proxy itself returned.
        assert_eq!(listed("errors"), [false, false, true, false, false]);
        assert_eq!(listed("models"), [false, false, false, false, true]);
        assert_eq!(
            listed("upstream_requests"),
            [true, true, false, false, false]
        );
        assert_eq!(
            listed("upstream_errors"),
            [false, true, false, false, false]
        );
        assert_eq!(
            listed("upstream_models"),
            [true, false, false, false, false]
        );
        assert_eq!(listed("all"), [true; 5]);
        // Upstream rows show how long the headers took; request ends their whole duration.
        assert_eq!(upstream_ok.listed_duration_ms(), Some(120));
        assert_eq!(finished.listed_duration_ms(), Some(900));
    }

    #[test]
    fn runtime_health_uses_latest_observation_from_current_server() {
        for newline in ["\n", "\r\n"] {
            let feed = LogFeed {
                store: Arc::new(Mutex::new(Store::default())),
            };
            let health = |endpoint: &str, origin: &str, health: &str| {
                serde_json::json!({"event":"route_health", "proxy_endpoint":endpoint,
                    "origin":origin, "transport":"connect", "health":health})
            };
            let events = [
                health("old", "https://a.example", "healthy"),
                serde_json::json!({"event":"server_started"}),
                health("used", "https://a.example", "unavailable"),
                health("used", "https://a.example", "healthy"),
                health("used", "https://b.example", "unavailable"),
            ];
            let mut lines = events
                .iter()
                .map(|e| format!("{e}{newline}"))
                .collect::<String>()
                .into_bytes();
            assert!(feed.ingest(&mut lines));
            let route = |origin: &str| ("used".to_owned(), origin.to_owned(), "connect".to_owned());
            let stats = feed.stats();
            // Each destination keeps its own latest observation.
            assert_eq!(stats.route_health.len(), 2);
            assert_eq!(
                stats.route_health[&route("https://a.example")].get("health"),
                Some("healthy")
            );
            assert_eq!(
                stats.route_health[&route("https://b.example")].get("health"),
                Some("unavailable")
            );
            let mut failure = format!(
                "{}{newline}",
                health("used", "https://a.example", "unavailable")
            )
            .into_bytes();
            feed.ingest(&mut failure);
            assert_eq!(
                feed.stats().route_health[&route("https://a.example")].get("health"),
                Some("unavailable")
            );
        }
    }

    #[test]
    fn route_health_backfills_status_and_reason_from_matching_probe() {
        let feed = LogFeed {
            store: Arc::new(Mutex::new(Store::default())),
        };
        let events = [
            serde_json::json!({"event":"server_started"}),
            serde_json::json!({
                "event": "proxy_probe",
                "proxy_endpoint": "http://127.0.0.1:8080",
                "origin": "https://a.example/",
                "transport": "http",
                "probe_success": "false",
                "upstream_status": 407,
                "reason": "proxy_authentication",
            }),
            serde_json::json!({
                "event": "route_health",
                "proxy_endpoint": "http://127.0.0.1:8080",
                "origin": "https://a.example/",
                "transport": "http",
                "available": "false",
                "health": "unavailable",
            }),
        ];
        let mut lines = events
            .iter()
            .map(|e| format!("{e}\n"))
            .collect::<String>()
            .into_bytes();
        assert!(feed.ingest(&mut lines));
        let key = (
            "http://127.0.0.1:8080".to_owned(),
            "https://a.example/".to_owned(),
            "http".to_owned(),
        );
        let entry = &feed.stats().route_health[&key];
        assert_eq!(
            entry.fields.get("upstream_status"),
            Some(&serde_json::json!(407))
        );
        assert_eq!(entry.get("reason"), Some("proxy_authentication"));
    }

    #[test]
    fn route_health_never_reuses_an_unrelated_probe_status() {
        use serde_json::json;
        let failed = json!({"event":"proxy_probe", "probe_success":"false",
            "upstream_status":407, "reason":"proxy_authentication"});
        let legacy = json!({"event":"route_health", "source":"probe", "available":"false"});
        let recovered = json!({"event":"route_health", "source":"request", "available":"true"});
        let timeout = json!({"event":"route_health", "source":"request",
            "available":"false", "reason":"timeout"});
        for events in [
            vec![&failed, &legacy, &recovered, &timeout],
            vec![&failed, &legacy, &legacy],
            vec![&failed, &recovered, &legacy],
            vec![
                &failed,
                &json!({"event":"route_health", "source":"request", "available":"false"}),
            ],
            vec![
                &failed,
                &json!({"event":"route_health", "source":"probe",
                "available":"false", "reason":"timeout"}),
            ],
        ] {
            let feed = LogFeed {
                store: Arc::new(Mutex::new(Store::default())),
            };
            let mut data = Vec::new();
            for event in &events {
                let mut entry = (*event).clone();
                entry["proxy_endpoint"] = "http://127.0.0.1:8080".into();
                entry["origin"] = "https://a.example/".into();
                entry["transport"] = "http".into();
                data.extend_from_slice(format!("{entry}\n").as_bytes());
            }
            assert!(feed.ingest(&mut data));
            let stats = feed.stats();
            let entry = stats.route_health.values().next().unwrap();
            assert!(!entry.fields.contains_key("upstream_status"), "{events:?}");
            assert_eq!(
                entry.fields.get("reason"),
                events.last().unwrap().get("reason")
            );
        }
    }

    #[test]
    fn tails_appended_and_rotated_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.log");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let feed = LogFeed::new(
            path.clone(),
            Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let line = |event: &str, status: u16| {
            format!(
                "{{\"event\":\"{event}\",\"status\":\"{status}\",\"path\":\"/v1/messages\",\"duration_ms\":\"20\",\"received_bytes\":\"100\",\"timestamp\":\"{}\"}}\n",
                Local::now().to_rfc3339()
            )
        };
        std::fs::write(
            &path,
            format!(
                "{{\"event\":\"server_started\"}}\n{}",
                line("request_finished", 200)
            ),
        )
        .unwrap();
        let ends = || feed.entries(|e| e.is_request_end());
        wait_for(|| ends().len() == 1);
        // Partial line is not parsed until its newline arrives.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let next = line("request_rejected", 403);
        f.write_all(&next.as_bytes()[..10]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(ends().len(), 1);
        f.write_all(&next.as_bytes()[10..]).unwrap();
        f.flush().unwrap();
        wait_for(|| ends().len() == 2);
        assert_eq!(ends().iter().filter(|e| e.is_error()).count(), 1);
        assert_eq!(ends().iter().map(Entry::bytes).sum::<u64>(), 200);
        assert_eq!(ends()[1].duration_ms(), Some(20));
        assert_eq!(ends()[0].service(), Some(Service::Claude));

        // Rotation: the logger renames to `.1` and starts a fresh file. A line
        // written just before is still read from the rotated file.
        f.write_all(line("request_finished", 200).as_bytes())
            .unwrap();
        f.flush().unwrap();
        std::fs::rename(&path, dir.path().join("proxy.log.1")).unwrap();
        std::fs::write(&path, line("request_failed", 502)).unwrap();
        wait_for(|| ends().len() == 4);
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 3);
    }

    #[test]
    fn cancellation_is_visible_without_counting_as_a_gateway_error() {
        let feed = LogFeed {
            store: Arc::new(Mutex::new(Store::default())),
        };
        let mut lines = format!(
            "{}\n",
            serde_json::json!({
                "event":"request_cancelled", "reason":"request_dropped",
                "timestamp":Local::now().to_rfc3339()
            })
        )
        .into_bytes();
        feed.ingest(&mut lines);
        let ends = feed.entries(|e| e.is_request_end());
        assert_eq!(ends.len(), 1);
        assert!(!ends[0].is_error());
        assert_eq!(feed.entries(|_| true)[0].status(), None);
    }

    #[test]
    fn counts_model_calls_sent_upstream_as_they_happen() {
        use serde_json::json;
        for newline in ["\n", "\r\n"] {
            let feed = LogFeed {
                store: Arc::new(Mutex::new(Store::default())),
            };
            let now = Local::now();
            let old = now - chrono::Duration::minutes(5);
            let lines = |events: &[(DateTime<Local>, serde_json::Value)]| {
                events
                    .iter()
                    .map(|(time, e)| {
                        let mut e = e.clone();
                        e["timestamp"] = time.to_rfc3339().into();
                        format!("{e}{newline}")
                    })
                    .collect::<String>()
                    .into_bytes()
            };
            let claude = |event: &str, id: &str, status: &str| {
                json!({"event":event, "service":"claude", "model_call_id":id,
                    "model_transport":"http", "status":status})
            };
            let codex_ws = |id: &str| {
                json!({"event":"model_call_started", "service":"codex", "model_call_id":id,
                    "model_transport":"websocket"})
            };
            let events = [
                // HTTP: the call is sent once the upstream answers without an error.
                (now, claude("model_call_started", "a", "0")),
                (now, claude("upstream_response", "a", "200")),
                (now, claude("upstream_response", "b", "429")),
                (
                    now,
                    json!({"event":"upstream_response", "service":"claude", "status":"200", "path":"/v1/models"}),
                ),
                // WebSocket: the upgrade is not a call; each response.create is.
                (
                    now,
                    json!({"event":"upstream_response", "service":"codex", "status":"101", "model_transport":"websocket"}),
                ),
                (now, codex_ws("c")),
                // History read when the log is first opened.
                (old, claude("upstream_response", "d", "200")),
                (old, codex_ws("e")),
            ];
            assert!(feed.ingest(&mut lines(&events)));
            assert_eq!(feed.entries(|_| true).len(), events.len());
            let sent = |count, latest| Sent {
                count,
                latest: Some(latest),
            };
            assert_eq!(feed.sent(), sent(2, Service::Codex));
            let mut undated =
                format!("{}{newline}", claude("upstream_response", "f", "200")).into_bytes();
            feed.ingest(&mut undated);
            assert_eq!(feed.sent(), sent(2, Service::Codex));
            feed.ingest(&mut lines(&[(
                now,
                claude("upstream_response", "g", "200"),
            )]));
            assert_eq!(feed.sent(), sent(3, Service::Claude));
        }
    }

    #[test]
    fn counts_requests_refused_upstream_as_they_happen() {
        use serde_json::json;
        let feed = LogFeed {
            store: Arc::new(Mutex::new(Store::default())),
        };
        let now = Local::now();
        let old = now - chrono::Duration::minutes(5);
        let call = |time: DateTime<Local>, status: &str| {
            json!({"event":"upstream_response", "service":"claude", "model_call_id":"m",
                "status":status, "timestamp":time.to_rfc3339()})
        };
        let usage = |time: DateTime<Local>, status: &str| {
            json!({"event":"upstream_response", "service":"codex", "status":status,
                "path":"/api/codex/usage", "timestamp":time.to_rfc3339()})
        };
        let lines = [
            call(now, "400"),
            call(now, "401"),
            call(now, "403"),
            // Rate limits and server errors pass on their own.
            call(now, "429"),
            call(now, "500"),
            call(now, "200"),
            // History read when the log is first opened.
            call(old, "401"),
            // Requests besides model calls count too.
            usage(now, "404"),
            usage(now, "429"),
            // What the proxy itself told the client.
            json!({"event":"request_finished", "model_call_id":"m", "status":"401",
                "timestamp":now.to_rfc3339()}),
        ];
        let mut bytes = lines
            .iter()
            .map(|l| format!("{l}\n"))
            .collect::<String>()
            .into_bytes();
        assert!(feed.ingest(&mut bytes));
        assert_eq!(feed.refused(), 4);
    }

    fn wait_for(cond: impl Fn() -> bool) {
        for _ in 0..40 {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("condition not reached");
    }
}
