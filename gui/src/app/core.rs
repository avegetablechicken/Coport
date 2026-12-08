//! Application state shared by the tray, the panel and its commands, and the
//! snapshot the web frontend renders.

use crate::{
    describe,
    logs::{Entry, LogFeed},
    platform,
    proxy::{BackgroundController as Controller, Completion, Notify, Phase, Probe},
    settings::Settings,
};
use coport::config::{Choice, Config, Routing, redacted_endpoint};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

pub struct Core {
    pub controller: Controller,
    pub logs: LogFeed,
    pub settings: Settings,
    pub launch_at_login: platform::LoginItem,
    config: ConfigCache,
    account_probe: Option<std::sync::Arc<coport_gui::tasks::Tasks>>,
    /// Outlives `account_probe`, which is rebuilt for each configuration.
    claude_profiles: coport::server::ClaudeProfiles,
    antigravity_profiles: coport::server::AntigravityProfiles,
    /// Last account activation; kept across config changes until replaced.
    account_states: Option<AccountStates>,
    account_states_error: Option<String>,
    account_states_pending: bool,
    credential_reports: Vec<coport::server::CredentialReport>,
    credential_error: Option<String>,
    credential_pending: bool,
    credential_updated: Option<Instant>,
    notify: Notify,
    /// Config file modification time when the proxy last started.
    started_stamp: Option<Option<SystemTime>>,
    attached_pid: Option<u32>,
    /// The Activity list's last read of its time range.
    activity_scan: Option<crate::activity::Scan>,
}

#[derive(Default)]
struct ConfigCache {
    path: PathBuf,
    stamp: Option<SystemTime>,
    checked: Option<Instant>,
    exists: bool,
    parsed: Option<Result<Config, String>>,
    /// Configuration accepted by the attached daemon, retained across edits.
    applied: Option<Config>,
}

impl ConfigCache {
    /// Lifecycle completion bypasses both the polling interval and file stamp:
    /// another reader may have populated the cache while the proxy restarted.
    fn refresh(&mut self, path: PathBuf, force: bool) -> bool {
        let due = self
            .checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if !force && self.path == path && !due {
            return false;
        }
        self.checked = Some(Instant::now());
        let stamp = file_stamp(&path);
        if !force && self.path == path && self.stamp == stamp && self.parsed.is_some() {
            return false;
        }
        self.exists = path.is_file();
        self.parsed = Some(match std::fs::read_to_string(&path) {
            Ok(text) => parse_config(&text),
            Err(_) => Err("Cannot read configuration file.".to_owned()),
        });
        self.path = path;
        self.stamp = stamp;
        true
    }

    fn activate(&mut self, stamp: Option<SystemTime>) {
        // When attaching after an external edit, the file cannot describe the
        // running daemon. Do not present that pending file as applied.
        self.applied = (self.stamp == stamp)
            .then(|| self.parsed.as_ref()?.as_ref().ok().cloned())
            .flatten();
    }

    fn loaded(&self, attached: bool) -> Option<&Config> {
        if attached {
            self.applied.as_ref()
        } else {
            self.parsed.as_ref()?.as_ref().ok()
        }
    }

    fn invalidate(&mut self) {
        *self = Self {
            applied: self.applied.take(),
            ..Self::default()
        };
    }
}

/// Parses configuration text; YAML syntax errors keep their location.
pub fn parse_config(text: &str) -> Result<Config, String> {
    if let Err(e) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text) {
        return Err(match e.location() {
            Some(loc) => format!(
                "YAML syntax error at line {}, column {}",
                loc.line(),
                loc.column()
            ),
            None => "Invalid YAML configuration.".to_owned(),
        });
    }
    Config::parse(text).map_err(|e| e.message.to_owned())
}

/// Copies a YAML file over `target` byte for byte, only if it is a valid configuration.
fn replace_config(source: &Path, target: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(source)
        .map_err(|e| format!("Cannot read the selected file: {e}"))?;
    Config::parse(&text).map_err(|e| e.message.to_string())?;
    // Replace the link target, as editing does, so a linked configuration stays
    // linked. A link to a missing file is reported rather than replaced.
    let target = match target.canonicalize() {
        Ok(resolved) => resolved,
        Err(_)
            if target
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink()) =>
        {
            return Err(format!(
                "Cannot replace the configuration: {} links to a missing file.",
                target.display()
            ));
        }
        Err(_) => target.to_path_buf(),
    };
    crate::settings::write_private(&target, text.as_bytes())
        .map_err(|e| format!("Cannot replace the configuration: {e}"))
}

fn file_stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl Core {
    pub fn new(settings: Settings, notify: Notify) -> Self {
        let controller = Controller::new(notify.clone());
        let attached = controller.daemon_status();
        // A daemon started from another file by an older version keeps running
        // until restarted; it is reported as out of date, not adopted.
        let same_file = |path: &Path| {
            let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            canonical(path) == canonical(&crate::settings::config_path())
        };
        let started_stamp = attached.as_ref().map(|status| {
            if same_file(&status.config_path) {
                status.config_modified
            } else {
                Some(SystemTime::UNIX_EPOCH)
            }
        });
        let log_path = attached.as_ref().map(|status| status.log_path.clone());
        #[cfg(target_os = "macos")]
        platform::migrate_launch_at_login();
        Self {
            logs: LogFeed::new(
                log_path.unwrap_or_else(crate::settings::log_path),
                notify.clone(),
            ),
            controller,
            launch_at_login: platform::launch_at_login(),
            settings,
            config: ConfigCache::default(),
            account_probe: None,
            claude_profiles: Default::default(),
            antigravity_profiles: Default::default(),
            account_states: None,
            account_states_error: None,
            account_states_pending: false,
            credential_reports: Vec::new(),
            credential_error: None,
            credential_pending: false,
            credential_updated: None,
            notify,
            started_stamp,
            // The first read must adopt the daemon's configuration as well.
            attached_pid: None,
            activity_scan: None,
        }
    }

    pub fn config_path(&self) -> PathBuf {
        crate::settings::config_path()
    }

    pub fn config_exists(&mut self) -> bool {
        self.refresh_config();
        self.config.exists
    }

    /// Re-reads the config file when it changes on disk (checked at most 1/s).
    pub(crate) fn refresh_config(&mut self) {
        self.sync_daemon();
        if self.config.refresh(self.config_path(), false) {
            // A failed start described the previous file. Once the replacement
            // validates, clear that stale failure immediately even though the
            // user still has to start the proxy.
            if self
                .config
                .parsed
                .as_ref()
                .is_some_and(|config| config.is_ok())
            {
                self.controller.clear_config_failure();
            }
            if self.attached_pid.is_none() {
                self.reset_account_probe();
            }
            // A file change updates the restart notice, not the applied view.
            (self.notify)();
        }
    }

    /// Publish the configuration and daemon identity before Restart completes.
    pub(crate) fn refresh_after_restart(&mut self) {
        self.config.refresh(self.config_path(), true);
        self.sync_daemon();
        (self.notify)();
    }

    pub fn invalidate_config(&mut self) {
        self.config.invalidate();
        if self.attached_pid.is_none() {
            self.reset_account_probe();
        }
    }

    fn reset_account_probe(&mut self) {
        self.account_probe = None;
        self.account_states_pending = false;
        self.credential_reports.clear();
        self.credential_error = None;
        self.credential_pending = false;
        self.credential_updated = None;
    }

    pub(crate) fn begin_credential_check(
        &mut self,
    ) -> Option<std::sync::Arc<coport_gui::tasks::Tasks>> {
        self.refresh_config();
        self.sync_daemon();
        if self.credential_pending
            || self
                .credential_updated
                .is_some_and(|at| at.elapsed() < Duration::from_secs(15))
        {
            return None;
        }
        let task = self.account_tasks()?;
        self.credential_pending = true;
        Some(task)
    }

    pub(crate) fn finish_credential_check(
        &mut self,
        task: &std::sync::Arc<coport_gui::tasks::Tasks>,
        result: Result<Vec<coport::server::CredentialReport>, String>,
    ) {
        if !self
            .account_probe
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, task))
        {
            return;
        }
        self.credential_pending = false;
        self.credential_updated = Some(Instant::now());
        let (reports, error) = match result {
            Ok(reports) => (reports, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        if self.credential_reports != reports || self.credential_error != error {
            self.credential_reports = reports;
            self.credential_error = error;
            (self.notify)();
        }
    }

    pub(crate) fn account_states(&self) -> Option<AccountStates> {
        self.account_states.clone()
    }

    /// Starts an account activation refresh unless one is already running.
    /// Credential reads can take a moment, so snapshots never wait for them.
    pub(crate) fn begin_account_states(
        &mut self,
    ) -> Option<std::sync::Arc<coport_gui::tasks::Tasks>> {
        if self.account_states_pending {
            return None;
        }
        let probe = self.account_tasks()?;
        self.account_states_pending = true;
        Some(probe)
    }

    /// Stores the result of `begin_account_states`, notifying on change.
    /// Results for a configuration that has since been replaced are dropped.
    pub(crate) fn finish_account_states(
        &mut self,
        probe: &std::sync::Arc<coport_gui::tasks::Tasks>,
        states: Result<AccountStates, String>,
    ) {
        if !self
            .account_probe
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, probe))
        {
            return;
        }
        self.account_states_pending = false;
        let (states, error) = match states {
            Ok(states) => (Some(states), None),
            Err(error) => (None, Some(error)),
        };
        if self.account_states != states || self.account_states_error != error {
            self.account_states = states;
            self.account_states_error = error;
            (self.notify)();
        }
    }

    pub(crate) fn account_tasks(&mut self) -> Option<std::sync::Arc<coport_gui::tasks::Tasks>> {
        if self.account_probe.is_none() {
            self.account_probe = Some(std::sync::Arc::new(
                coport_gui::tasks::Tasks::new(
                    crate::settings::app_dir(),
                    self.config_path(),
                    self.loaded_config()?.clone(),
                )
                .with_claude_profiles(self.claude_profiles.clone())
                .with_antigravity_profiles(self.antigravity_profiles.clone()),
            ));
        }
        self.account_probe.clone()
    }

    pub(crate) fn loaded_config(&self) -> Option<&Config> {
        self.config.loaded(self.attached_pid.is_some())
    }

    /// Port clients should use: the live listener, else the configured one.
    pub fn port(&self) -> u16 {
        match self.controller.phase() {
            Phase::Running { port, .. } => port,
            _ => self.loaded_config().map_or(8787, |c| c.listen_port),
        }
    }

    pub fn start(&mut self) -> Result<Completion, String> {
        let result = self
            .controller
            .start(&self.config_path(), crate::settings::log_path());
        self.invalidate_config();
        result
    }

    pub fn is_running(&self) -> bool {
        self.controller.is_running()
    }

    pub fn start_if_stopped(&self) -> Result<Completion, String> {
        self.controller
            .start_if_stopped(&self.config_path(), crate::settings::log_path())
    }

    pub fn stop(&mut self) -> Result<Completion, String> {
        self.controller.stop()
    }

    fn sync_daemon(&mut self) {
        let status = self.controller.daemon_status();
        let pid = status.as_ref().map(|s| s.pid);
        if pid != self.attached_pid {
            if let Some(status) = status {
                let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                self.config.refresh(self.config_path(), true);
                self.started_stamp = Some(
                    if canonical(&status.config_path) == canonical(&self.config_path()) {
                        status.config_modified
                    } else {
                        Some(SystemTime::UNIX_EPOCH)
                    },
                );
                self.config.activate(self.started_stamp.flatten());
                self.logs.set_path(status.log_path);
            } else {
                self.config.applied = None;
            }
            self.attached_pid = pid;
            self.reset_account_probe();
            self.account_states = None;
            self.account_states_error = None;
        }
    }

    /// Replaces the configuration with a validated YAML file; a running proxy
    /// picks it up on restart.
    pub fn import_config(&mut self, source: &Path) -> Result<(), String> {
        let result = replace_config(source, &self.config_path());
        self.invalidate_config();
        result
    }

    /// Probes proxies whose last result is missing or older than `max_age`.
    pub fn probe_stale(&self, max_age: Duration) {
        if let Some(config) = self.loaded_config() {
            self.controller.probe_stale(&config.proxies, max_age);
        }
    }

    pub fn probe(&self, name: Option<&str>) {
        let Some(config) = self.loaded_config() else {
            return;
        };
        for (proxy, endpoint) in &config.proxies {
            if name.is_none_or(|n| n == proxy) {
                self.controller.probe(proxy, endpoint);
            }
        }
    }

    pub fn snapshot(&mut self) -> Snapshot {
        self.refresh_config();
        self.sync_daemon();
        let phase = self.controller.phase();
        let port = self.port();
        let stats = self.logs.stats();
        let base = format!("http://127.0.0.1:{port}");
        let changed_since_start = self.controller.is_running()
            && self
                .started_stamp
                .is_some_and(|started| started != file_stamp(&self.config_path()));
        Snapshot {
            forwarding: None,
            forwarding_restore: false,
            forwarding_restore_supported: false,
            forwarding_restore_error: None,
            account_states_error: self.account_states_error.clone(),
            version: env!("CARGO_PKG_VERSION"),
            phase: match &phase {
                Phase::Running { port, since } => PhaseDto {
                    busy: self.controller.busy(),
                    state: "running",
                    port: *port,
                    uptime_secs: since.elapsed().as_secs(),
                    error: self.controller.error(),
                },
                Phase::Stopped => PhaseDto {
                    busy: self.controller.busy(),
                    state: "stopped",
                    port,
                    uptime_secs: 0,
                    error: self.controller.error(),
                },
                Phase::Failed(message) => PhaseDto {
                    busy: self.controller.busy(),
                    state: "failed",
                    port,
                    uptime_secs: 0,
                    error: Some(message.clone()),
                },
            },
            routes: self.credential_reports.clone(),
            credential_error: self.credential_error.clone(),
            urls: Urls {
                claude: format!("{base}/anthropic"),
                codex: format!("{base}/v1"),
                antigravity: format!("{base}/antigravity"),
                grok: format!("{base}/grok/v1"),
                chatgpt: format!("https://127.0.0.1:{port}/backend-api"),
                ca_certificate: coport::local_tls::dir_for(&self.config_path())
                    .join(coport::local_tls::CA_FILE)
                    .display()
                    .to_string(),
                proxy_ca_certificate: coport::local_tls::dir_for(&self.config_path())
                    .join(coport::local_tls::PROXY_CA_FILE)
                    .display()
                    .to_string(),
                base,
            },
            config: ConfigDto {
                exists: self.config.exists,
                error: match &self.config.parsed {
                    Some(Err(e)) if self.config.exists => Some(e.clone()),
                    _ => None,
                },
                changed_since_start,
                details: self.loaded_config().map(|c| {
                    let mut result = details(c, &self.controller.probes_for(&c.proxies));
                    if matches!(phase, Phase::Running { .. }) {
                        sync_route_health(&mut result, &stats.route_health, SystemTime::now());
                    }
                    result
                }),
            },
            settings: SettingsDto {
                device_count: self.settings.managed_devices.len(),
                appearance: self.settings.appearance,
                start_proxy_on_launch: self.settings.start_proxy_on_launch,
                keep_proxy_running_on_quit: self.settings.keep_proxy_running_on_quit,
                mask_account_names: self.settings.mask_account_names,
                launch_at_login: self.launch_at_login,
                log_bytes: std::fs::metadata(self.logs.path()).ok().map(|m| m.len()),
                traffic_compatibility: TrafficCompatibilityDto::read(),
            },
            proxy_ca: self.proxy_ca().map(|ca| ProxyCaDto {
                kept: self.settings.kept_proxy_ca == proxy_ca_notice(&ca),
                decrypted: ca.decrypted,
                uncovered: ca.uncovered,
                unrestricted: ca.unrestricted,
            }),
        }
    }

    /// The running proxy's CA, while it leaves hosts undecrypted or a name
    /// type unconstrained.
    fn proxy_ca(&self) -> Option<coport_gui::daemon::ProxyCa> {
        if !self.controller.is_running() {
            return None;
        }
        let ca = self.controller.daemon_status()?.proxy_ca.clone()?;
        (!ca.uncovered.is_empty() || ca.unrestricted).then_some(ca)
    }

    /// Keeps the current proxy CA for its present notice; a different notice warns again.
    pub fn keep_proxy_ca(&mut self) {
        if let Some(notice) = self.proxy_ca().as_ref().map(proxy_ca_notice) {
            self.settings.kept_proxy_ca = notice;
            self.settings.save();
        }
    }

    pub fn activity(
        &self,
        filter: &str,
        search: &str,
        search_mode: &str,
        limit: usize,
    ) -> Vec<Entry> {
        let needle = search.trim().to_lowercase();
        let mut rows = self
            .logs
            .entries(|e| e.matches_filter(filter) && matches_search(e, search_mode, &needle));
        rows.reverse();
        rows.truncate(limit);
        rows
    }
}

impl Core {
    /// A page of the Activity range from the last read, if that read covers
    /// it; see `activity::Scan::page`.
    pub fn activity_page(
        &self,
        query: &crate::activity::Query,
        after: Option<crate::activity::Cursor>,
        limit: usize,
    ) -> Option<(Vec<Entry>, Option<crate::activity::Cursor>)> {
        let scan = self
            .activity_scan
            .as_ref()
            .filter(|scan| scan.covers(&self.logs.path(), query, after))?;
        Some(scan.page(after, limit, |e| activity_matches(query, e)))
    }

    pub fn store_activity_scan(&mut self, scan: crate::activity::Scan) {
        self.activity_scan = Some(scan);
    }
}

/// Whether `e` is listed for the Activity `query`.
pub fn activity_matches(query: &crate::activity::Query, e: &Entry) -> bool {
    e.matches_filter(&query.filter) && matches_search(e, &query.search_mode, &query.needle)
}

fn matches_search(e: &Entry, mode: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    match mode {
        "proxy" => e.get("proxy").is_some_and(|proxy| {
            proxy.to_lowercase() == needle || (proxy == "none" && needle == "direct")
        }),
        "status" => {
            needle.len() == 3
                && needle.bytes().all(|b| b.is_ascii_digit())
                && needle.parse::<u16>().ok().is_some_and(|status| {
                    (100..=599).contains(&status) && e.status() == Some(status)
                })
        }
        "path" => e
            .path()
            .is_some_and(|path| path.to_lowercase().contains(needle)),
        // Configuration names: the matched account route, or the API Key
        // variable, provider ID, Claude settings name or URL route.
        "credential" => ["account_label", "provider"].iter().any(|key| {
            e.get(key)
                .is_some_and(|name| name.to_lowercase().contains(needle))
        }),
        _ => {
            e.event.contains(needle)
                || e.fields.values().any(|v| {
                    v.as_str()
                        .is_some_and(|s| s.to_lowercase().contains(needle))
                })
        }
    }
}

fn entry_u16(entry: &Entry, key: &str) -> Option<u16> {
    match entry.fields.get(key)? {
        serde_json::Value::Number(n) => n.as_u64().and_then(|v| u16::try_from(v).ok()),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Business destinations are independent of the standalone proxy test.
/// Refreshing the test must not erase route warnings or let traffic rewrite
/// its pending state, measured latency, exit address, or failure.
fn sync_route_health(
    details: &mut ConfigDetails,
    health: &BTreeMap<(String, String, String), Entry>,
    now: SystemTime,
) {
    for proxy in &mut details.proxies {
        let mut destinations = BTreeMap::<String, (bool, Option<RouteFailureDto>)>::new();
        for ((_, origin, _), entry) in health
            .range((proxy.endpoint.clone(), String::new(), String::new())..)
            .take_while(|((endpoint, _, _), _)| *endpoint == proxy.endpoint)
            .filter(|(_, entry)| {
                entry
                    .time
                    .map(SystemTime::from)
                    .is_some_and(|time| time <= now)
            })
        {
            let available = match entry.get("available") {
                Some("true") => true,
                Some("false") => false,
                _ => continue,
            };
            // As with route selection, any working transport for a destination
            // keeps that destination available.
            let state = destinations.entry(origin.clone()).or_insert((false, None));
            state.0 |= available;
            if !available {
                let status = entry_u16(entry, "upstream_status");
                let reason = entry.get("reason").map(str::to_owned);
                if status.is_some() || reason.is_some() || state.1.is_none() {
                    state.1 = Some(RouteFailureDto {
                        origin: origin.clone(),
                        status,
                        reason,
                    });
                }
            }
        }
        proxy.route_failures.clear();
        proxy.route_failure_details.clear();
        for (origin, (available, detail)) in destinations {
            if !available {
                proxy.route_failures.push(origin);
                if let Some(detail) = detail {
                    proxy.route_failure_details.push(detail);
                }
            }
        }
    }
}

fn details(config: &Config, probes: &BTreeMap<String, (Probe, SystemTime)>) -> ConfigDetails {
    ConfigDetails {
        listen_port: config.listen_port,
        timeout_secs: config.request_timeout_seconds,
        editable: crate::config_edit::values(config),
        proxies: config
            .proxies
            .iter()
            .map(|(name, endpoint)| ProxyDto {
                name: name.clone(),
                endpoint: redacted_endpoint(endpoint),
                local: crate::proxy::is_local_network(endpoint),
                route_failures: Vec::new(),
                route_failure_details: Vec::new(),
                probe: probes.get(name).map(|(p, _)| match p {
                    Probe::Pending => ProbeDto {
                        state: "pending",
                        ..Default::default()
                    },
                    Probe::Reachable { latency, exit } => ProbeDto {
                        state: "ok",
                        ms: Some(latency.as_millis() as u64),
                        exit_ip: exit.as_ref().map(|e| e.ip.clone()),
                        country: exit.as_ref().and_then(|e| e.country.clone()),
                        ..Default::default()
                    },
                    Probe::Unavailable(e) => ProbeDto {
                        state: "unavailable",
                        error: Some(e.clone()),
                        ..Default::default()
                    },
                    Probe::Unreachable(e) => ProbeDto {
                        state: "error",
                        error: Some(e.clone()),
                        ..Default::default()
                    },
                }),
            })
            .collect(),
        codex: service(
            vec![
                ("accountUpstream", config.codex.base_url.account.clone()),
                ("apiKeyUpstream", config.codex.base_url.api_key.clone()),
            ],
            config.codex.account_auth_file_only,
            config.codex.auth_env.is_some(),
            &config.codex.routing,
            true,
            |selector| describe::codex_api_key(config, selector),
            |selector| config.codex.api_key_kind(selector).unwrap_or("unknown"),
        ),
        claude: service(
            vec![("upstream", config.claude.base_url.clone())],
            config.claude.account_auth_file_only,
            config.claude.auth_env.is_some(),
            &config.claude.routing,
            false,
            |selector| describe::claude_api_key(config, selector),
            |selector| config.claude.api_key_kind(selector).unwrap_or("unknown"),
        ),
        // Antigravity's API keys are environment variables or upstream URLs.
        antigravity: service(
            vec![
                ("upstream", config.antigravity.base_url.account.clone()),
                (
                    "apiKeyUpstream",
                    config.antigravity.base_url.api_key.clone(),
                ),
            ],
            config.antigravity.account_auth_file_only,
            false,
            &config.antigravity.routing,
            false,
            |selector| describe::antigravity_api_key(config, selector),
            |selector| config.antigravity.api_key_kind(selector),
        ),
        // As Antigravity's; its logins name their account, so it has no probe.
        grok: {
            let mut grok = service(
                vec![
                    ("upstream", config.grok.base_url.account.clone()),
                    ("apiKeyUpstream", config.grok.base_url.api_key.clone()),
                ],
                config.grok.file_only(),
                false,
                &config.grok.routing,
                false,
                |selector| describe::grok_api_key(config, selector),
                |selector| config.grok.api_key_kind(selector),
            );
            grok.fallbacks.retain(|f| f.key != "accountProbe");
            grok
        },
    }
}

fn service(
    upstreams: Vec<(&'static str, String)>,
    file_only: bool,
    auth_env: bool,
    routing: &Routing,
    codex: bool,
    api_key_detail: impl Fn(&str) -> Option<String>,
    api_key_kind: impl Fn(&str) -> &'static str,
) -> ServiceDto {
    let rows = |routes: &BTreeMap<String, Choice>,
                detail: &dyn Fn(&str) -> Option<String>,
                kind: &dyn Fn(&str) -> &'static str| {
        routes
            .iter()
            .map(|(selector, choice)| RouteRow {
                selector: selector.clone(),
                kind: kind(selector),
                proxies: choice.names().to_vec(),
                detail: detail(selector),
                activation: None,
            })
            .collect()
    };
    let fallback = |key: &'static str, choice: &Option<Choice>| Fallback {
        key,
        proxies: choice.as_ref().map(|c| c.names().to_vec()),
    };
    let mut fallbacks = vec![
        fallback("accountFallback", &routing.account_fallback),
        fallback("fallback", &routing.fallback),
    ];
    fallbacks.push(if codex {
        fallback("mcpFallback", &routing.mcp_fallback)
    } else {
        fallback("accountProbe", &routing.account_probe)
    });
    ServiceDto {
        configured: auth_env
            || !routing.account.is_empty()
            || !routing.api_key.is_empty()
            || routing.account_default().is_some(),
        upstreams: upstreams
            .into_iter()
            .map(|(key, value)| KeyValue {
                key: key.to_owned(),
                value,
            })
            .collect(),
        file_only,
        account_routes: rows(&routing.account, &|_| None, &|_| "account"),
        api_key_routes: rows(&routing.api_key, &api_key_detail, &api_key_kind),
        fallbacks,
    }
}

// ---------------------------------------------------------------------------
// Data sent to the frontend

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub forwarding: Option<coport_gui::remote_forward::Status>,
    pub forwarding_restore: bool,
    pub forwarding_restore_supported: bool,
    pub forwarding_restore_error: Option<String>,
    account_states_error: Option<String>,
    version: &'static str,
    phase: PhaseDto,
    routes: Vec<coport::server::CredentialReport>,
    credential_error: Option<String>,
    urls: Urls,
    config: ConfigDto,
    settings: SettingsDto,
    /// Set while the running proxy's CA leaves credential-routed hosts
    /// undecrypted or a name type unconstrained.
    proxy_ca: Option<ProxyCaDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyCaDto {
    decrypted: Vec<String>,
    uncovered: Vec<String>,
    unrestricted: bool,
    /// The user chose to keep the current CA for this notice.
    kept: bool,
}

/// Identifies a proxy CA notice, so keeping the current CA silences only it.
fn proxy_ca_notice(ca: &coport_gui::daemon::ProxyCa) -> Vec<String> {
    let mut notice = ca.uncovered.clone();
    if ca.unrestricted {
        notice.push("unrestricted".into());
    }
    notice
}

pub(crate) type AccountStates = coport_gui::tasks::AccountStates;

impl Snapshot {
    pub fn set_account_route_states(&mut self, states: AccountStates) {
        if let Some(details) = &mut self.config.details {
            for (service, states) in [
                &mut details.codex,
                &mut details.claude,
                &mut details.antigravity,
                &mut details.grok,
            ]
            .into_iter()
            .zip(states)
            {
                for route in &mut service.account_routes {
                    route.activation = states.get(&route.selector).cloned();
                }
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PhaseDto {
    busy: bool,
    state: &'static str,
    port: u16,
    uptime_secs: u64,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Urls {
    base: String,
    claude: String,
    codex: String,
    /// Antigravity's `CLOUD_CODE_URL`.
    antigravity: String,
    /// Grok Build's `cli_chat_proxy_base_url` and `xai_api_base_url`.
    grok: String,
    /// Codex 0.156+ only accepts an HTTPS ChatGPT backend; the port also serves TLS.
    chatgpt: String,
    ca_certificate: String,
    /// Trusted by proxy-port clients when credential routing decrypts CONNECT.
    proxy_ca_certificate: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigDto {
    exists: bool,
    error: Option<String>,
    changed_since_start: bool,
    details: Option<ConfigDetails>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigDetails {
    listen_port: u16,
    timeout_secs: f64,
    /// Values the Settings page edits, by dotted YAML key.
    editable: BTreeMap<&'static str, serde_json::Value>,
    proxies: Vec<ProxyDto>,
    codex: ServiceDto,
    claude: ServiceDto,
    antigravity: ServiceDto,
    grok: ServiceDto,
}

#[derive(Serialize)]
struct ProxyDto {
    name: String,
    endpoint: String,
    /// Loopback or local-network proxy; its exit address is looked up when probed.
    local: bool,
    probe: Option<ProbeDto>,
    /// Failed business destinations; never used as standalone test results.
    #[serde(rename = "routeFailures")]
    route_failures: Vec<String>,
    /// Upstream status code and reason for each failing destination.
    #[serde(rename = "routeFailureDetails", skip_serializing_if = "Vec::is_empty")]
    route_failure_details: Vec<RouteFailureDto>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct RouteFailureDto {
    origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ProbeDto {
    state: &'static str,
    ms: Option<u64>,
    error: Option<String>,
    exit_ip: Option<String>,
    country: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceDto {
    configured: bool,
    upstreams: Vec<KeyValue>,
    file_only: bool,
    account_routes: Vec<RouteRow>,
    api_key_routes: Vec<RouteRow>,
    fallbacks: Vec<Fallback>,
}

#[derive(Serialize)]
struct KeyValue {
    key: String,
    value: String,
}

#[derive(Serialize)]
struct RouteRow {
    activation: Option<String>,
    selector: String,
    kind: &'static str,
    proxies: Vec<String>,
    /// Hover text: the base URL an API key selector resolves to.
    detail: Option<String>,
}

#[derive(Serialize)]
struct Fallback {
    key: &'static str,
    proxies: Option<Vec<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsDto {
    device_count: usize,
    appearance: crate::settings::Appearance,
    start_proxy_on_launch: bool,
    keep_proxy_running_on_quit: bool,
    mask_account_names: bool,
    launch_at_login: platform::LoginItem,
    /// Size of the request log in use, if it exists yet.
    log_bytes: Option<u64>,
    traffic_compatibility: TrafficCompatibilityDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrafficCompatibilityDto {
    exists: bool,
    choices: usize,
    error: Option<String>,
}

impl TrafficCompatibilityDto {
    fn read() -> Self {
        let path = crate::settings::traffic_compatibility_path();
        let loaded = crate::traffic::identity::Compatibility::load(&path);
        Self {
            exists: path.is_file(),
            choices: loaded.as_ref().map_or(0, |file| file.assignments.len()),
            error: loaded.err(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityDto {
    rows: Vec<EntryDto>,
    /// Where the next page starts, when there is one.
    next: Option<crate::activity::Cursor>,
}

impl ActivityDto {
    pub fn new(rows: Vec<Entry>, next: Option<crate::activity::Cursor>) -> Self {
        Self {
            rows: rows.into_iter().map(EntryDto::from).collect(),
            next,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryDto {
    seq: u64,
    /// Milliseconds since the Unix epoch.
    time: Option<i64>,
    event: String,
    status: Option<u16>,
    method: Option<String>,
    path: Option<String>,
    service: Option<&'static str>,
    proxy: Option<String>,
    duration_ms: Option<u64>,
    bytes: Option<u64>,
    error: bool,
    reason: Option<String>,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl From<Entry> for EntryDto {
    fn from(e: Entry) -> Self {
        Self {
            seq: e.seq,
            time: e.time.map(|t| t.timestamp_millis()),
            status: e.status(),
            method: e.get("method").map(str::to_owned),
            path: e.path().map(str::to_owned),
            service: e
                .get("path")
                .and(e.service())
                .map(coport::routing::Service::label),
            proxy: e.get("proxy").map(str::to_owned),
            duration_ms: e.listed_duration_ms(),
            bytes: (e.is_request_end() || e.is_model_call_end()).then(|| e.bytes()),
            error: e.is_error(),
            reason: e.get("reason").map(str::to_owned),
            event: e.event,
            fields: e.fields,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Urls, matches_search, parse_config, proxy_ca_notice, replace_config};
    use crate::logs::Entry;

    #[test]
    fn restart_refresh_bypasses_recent_reads_and_unchanged_timestamps() {
        for newline in ["\n", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            let config = |name| {
                [
                    "listen_port: 8787".to_owned(),
                    "request_timeout_seconds: 30".to_owned(),
                    "proxies:".to_owned(),
                    "  original: http://127.0.0.1:12345".to_owned(),
                    format!("  {name}: http://127.0.0.1:12346"),
                    String::new(),
                ]
                .join(newline)
            };
            std::fs::write(
                &path,
                [
                    "listen_port: 8787",
                    "request_timeout_seconds: 30",
                    "proxies:",
                    "  original: http://127.0.0.1:12345",
                    "",
                ]
                .join(newline),
            )
            .unwrap();
            let mut cache = super::ConfigCache::default();
            assert!(cache.refresh(path.clone(), false));
            let stamp = cache.stamp.unwrap();
            cache.activate(Some(stamp));
            // Repeat in one process, including same-size edits with a preserved
            // timestamp. No sleep, user config, daemon or upstream is involved.
            for name in ["added1", "added2"] {
                let applied_names = cache.loaded(true).unwrap().proxies.clone();
                std::fs::write(&path, config(name)).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(stamp))
                    .unwrap();
                cache.checked = Some(std::time::Instant::now());
                assert!(!cache.refresh(path.clone(), false));
                assert!(cache.refresh(path.clone(), true));
                assert_eq!(cache.loaded(true).unwrap().proxies, applied_names);
                let parsed = cache.parsed.as_ref().unwrap().as_ref().unwrap();
                let details = super::details(parsed, &Default::default());
                assert_eq!(details.proxies.len(), 2);
                assert!(details.proxies.iter().any(|p| p.name == name));
                assert_eq!(parsed.proxies[name], "http://127.0.0.1:12346");
                assert!(!cache.refresh(path.clone(), false));
                // Settings edits/imports and a restart in progress invalidate
                // the draft only, never the currently running configuration.
                cache.invalidate();
                assert_eq!(cache.loaded(true).unwrap().proxies, applied_names);
                assert!(cache.refresh(path.clone(), false));
                assert_eq!(cache.loaded(true).unwrap().proxies, applied_names);
                // Only adopting the successfully started daemon applies it.
                cache.activate(Some(stamp));
                assert!(cache.loaded(true).unwrap().proxies.contains_key(name));
            }
            let applied_names = cache.loaded(true).unwrap().proxies.clone();
            std::fs::write(&path, "proxies: [invalid").unwrap();
            assert!(cache.refresh(path.clone(), true));
            assert!(cache.parsed.as_ref().unwrap().is_err());
            assert_eq!(cache.loaded(true).unwrap().proxies, applied_names);
            std::fs::remove_file(&path).unwrap();
            assert!(cache.refresh(path, true));
            assert!(!cache.exists);
            assert!(cache.parsed.as_ref().unwrap().is_err());
            assert_eq!(cache.loaded(true).unwrap().proxies, applied_names);
        }
    }

    #[test]
    fn automatic_draft_refresh_never_applies_edits_to_a_running_proxy() {
        for newline in ["\n", "\r\n"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            let mut cache = super::ConfigCache::default();
            let mut started = None;
            let mut applied_details = None;
            for revision in 0..4 {
                let text = format!(
                    "listen_port: {}\nrequest_timeout_seconds: {}\nconnect_credential_routing: {}\nproxies:\n  exit{revision}: http://127.0.0.1:12345\ncodex:\n  base_url:\n    api_key: https://upstream{revision}.example/v1\n  routing:\n    fallback: exit{revision}\n",
                    8787 + revision,
                    30 + revision,
                    revision % 2 == 1,
                )
                .replace('\n', newline);
                std::fs::write(&path, text).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(
                        std::time::SystemTime::UNIX_EPOCH
                            + std::time::Duration::from_secs(1_700_000_000 + revision),
                    ))
                    .unwrap();
                cache.checked = None;
                assert!(cache.refresh(path.clone(), false));
                if revision == 0 {
                    started = cache.stamp;
                    cache.activate(started);
                    applied_details = Some(
                        serde_json::to_value(super::details(
                            cache.loaded(true).unwrap(),
                            &Default::default(),
                        ))
                        .unwrap(),
                    );
                }
                // Every displayed configuration field remains applied: proxy
                // names, routes, upstreams, HTTPS instructions and Settings.
                for _ in 0..3 {
                    cache.checked = None;
                    assert!(!cache.refresh(path.clone(), false));
                    assert!(cache.loaded(true).unwrap().proxies.contains_key("exit0"));
                    assert_eq!(
                        serde_json::to_value(super::details(
                            cache.loaded(true).unwrap(),
                            &Default::default(),
                        ))
                        .unwrap(),
                        *applied_details.as_ref().unwrap(),
                    );
                    assert!(
                        cache
                            .loaded(false)
                            .unwrap()
                            .proxies
                            .contains_key(&format!("exit{revision}"))
                    );
                }
            }
            assert_ne!(cache.stamp, started);
            // A fresh GUI cannot infer the running config from a pending file.
            cache.activate(started);
            assert!(cache.loaded(true).is_none());
            // A successful restart supplies the matching new stamp.
            cache.activate(cache.stamp);
            assert!(cache.loaded(true).unwrap().proxies.contains_key("exit3"));
            let applied = super::details(cache.loaded(true).unwrap(), &Default::default());
            assert_eq!(applied.listen_port, 8790);
            assert_eq!(applied.timeout_secs, 33.0);
            assert_eq!(applied.editable["connect_credential_routing"], true);
            assert_ne!(
                serde_json::to_value(applied).unwrap(),
                applied_details.unwrap()
            );
        }
    }

    #[test]
    fn keeping_the_proxy_ca_silences_only_the_same_notice() {
        let ca = |uncovered: &[&str], unrestricted| coport_gui::daemon::ProxyCa {
            decrypted: vec!["chatgpt.com:443".into()],
            uncovered: uncovered.iter().map(|s| s.to_string()).collect(),
            unrestricted,
        };
        let kept = proxy_ca_notice(&ca(&["sharecoder.cc:443"], false));
        assert_eq!(proxy_ca_notice(&ca(&["sharecoder.cc:443"], false)), kept);
        assert_ne!(
            proxy_ca_notice(&ca(&["sharecoder.cc:443", "182.92.106.196:6060"], false)),
            kept
        );
        assert_ne!(proxy_ca_notice(&ca(&["sharecoder.cc:443"], true)), kept);
    }

    #[test]
    fn lan_proxy_details_include_exit_address() {
        use crate::proxy::{Exit, Probe};
        use std::{collections::BTreeMap, time::SystemTime};

        let config = parse_config("listen_port: 8787\nrequest_timeout_seconds: 30\nproxies:\n  jp_lab: http://10.156.232.107:10810\n").unwrap();
        let probes = BTreeMap::from([(
            "jp_lab".into(),
            (
                Probe::Reachable {
                    latency: std::time::Duration::from_millis(42),
                    exit: Some(Exit {
                        ip: "203.0.113.5".into(),
                        country: Some("JP".into()),
                    }),
                },
                SystemTime::now(),
            ),
        )]);
        let dto = serde_json::to_value(super::details(&config, &probes)).unwrap();
        assert_eq!(dto["proxies"][0]["local"], true);
        assert_eq!(dto["proxies"][0]["probe"]["exitIp"], "203.0.113.5");
        assert_eq!(dto["proxies"][0]["probe"]["country"], "JP");
    }

    #[test]
    fn route_observations_never_replace_standalone_test_results() {
        use crate::proxy::{Exit, Probe};
        use std::{
            collections::BTreeMap,
            time::{Duration, SystemTime},
        };
        let config = parse_config("listen_port: 8787\nrequest_timeout_seconds: 30\nproxies:\n  jp_lab: http://10.156.232.107:10810\n").unwrap();
        let now = SystemTime::now();
        let endpoint = "http://10.156.232.107:10810";
        let origin = "https://chatgpt.com/";
        for probe in [
            None,
            Some(Probe::Pending),
            Some(Probe::Unreachable("cannot connect".into())),
            Some(Probe::Reachable {
                latency: Duration::from_millis(42),
                exit: Some(Exit {
                    ip: "203.0.113.5".into(),
                    country: Some("JP".into()),
                }),
            }),
        ] {
            // Both older and newer traffic must leave all test fields intact.
            for checked in [now - Duration::from_secs(10), now + Duration::from_secs(10)] {
                let probes = probe
                    .clone()
                    .map(|p| BTreeMap::from([("jp_lab".into(), (p, checked))]))
                    .unwrap_or_default();
                let mut result = super::details(&config, &probes);
                let expected = serde_json::to_value(&result.proxies[0].probe).unwrap();
                for available in ["false", "true", "false"] {
                    let health = BTreeMap::from([(
                        (endpoint.into(), origin.into(), "connect".into()),
                        Entry {
                            seq: 1,
                            time: Some(now.into()),
                            event: "route_health".into(),
                            fields: serde_json::from_value(
                                serde_json::json!({"available": available}),
                            )
                            .unwrap(),
                        },
                    )]);
                    super::sync_route_health(&mut result, &health, now);
                    assert_eq!(
                        serde_json::to_value(&result.proxies[0].probe).unwrap(),
                        expected
                    );
                    let failures = &result.proxies[0].route_failures;
                    if available == "false" {
                        assert_eq!(failures, &[origin]);
                    } else {
                        assert!(failures.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn route_warnings_track_destinations_and_ignore_invalid_observations() {
        use std::{
            collections::BTreeMap,
            time::{Duration, SystemTime},
        };
        let config = parse_config("listen_port: 8787\nrequest_timeout_seconds: 30\nproxies:\n  used: http://127.0.0.1:12345\n  other: http://127.0.0.1:12346\n").unwrap();
        let now = SystemTime::now();
        let mut health = BTreeMap::new();
        for (origin, phase, available, time) in [
            ("https://a.example", "connect", "false", Some(now)),
            ("https://a.example", "request", "true", Some(now)),
            ("https://b.example", "connect", "false", Some(now)),
            (
                "https://future.example",
                "connect",
                "false",
                Some(now + Duration::from_secs(1)),
            ),
            ("https://undated.example", "connect", "false", None),
            ("https://unknown.example", "connect", "unknown", Some(now)),
        ] {
            health.insert(
                ("http://127.0.0.1:12345".into(), origin.into(), phase.into()),
                Entry {
                    seq: 1,
                    time: time.map(Into::into),
                    event: "route_health".into(),
                    fields: serde_json::from_value(serde_json::json!({"available": available}))
                        .unwrap(),
                },
            );
        }
        let mut result = super::details(&config, &BTreeMap::new());
        super::sync_route_health(&mut result, &health, now);
        let used = result.proxies.iter().find(|p| p.name == "used").unwrap();
        assert_eq!(used.route_failures, ["https://b.example"]);
        assert!(used.probe.is_none());
        assert!(
            result
                .proxies
                .iter()
                .find(|p| p.name == "other")
                .unwrap()
                .route_failures
                .is_empty()
        );
        health.clear();
        super::sync_route_health(&mut result, &health, now);
        assert!(result.proxies.iter().all(|p| p.route_failures.is_empty()));
        assert!(
            result
                .proxies
                .iter()
                .all(|p| p.route_failure_details.is_empty())
        );
    }

    #[test]
    fn route_failure_details_carry_upstream_status_and_reason() {
        use std::{collections::BTreeMap, time::SystemTime};
        let config = parse_config("listen_port: 8787\nrequest_timeout_seconds: 30\nproxies:\n  used: http://127.0.0.1:12345\n").unwrap();
        let now = SystemTime::now();
        let health = BTreeMap::from([
            (
                (
                    "http://127.0.0.1:12345".into(),
                    "https://a.example/".into(),
                    "http".into(),
                ),
                Entry {
                    seq: 1,
                    time: Some(now.into()),
                    event: "route_health".into(),
                    fields: serde_json::from_value(serde_json::json!({
                        "available": "false",
                        "upstream_status": 407,
                        "reason": "proxy_authentication",
                    }))
                    .unwrap(),
                },
            ),
            (
                (
                    "http://127.0.0.1:12345".into(),
                    "https://b.example/".into(),
                    "http".into(),
                ),
                Entry {
                    seq: 2,
                    time: Some(now.into()),
                    event: "route_health".into(),
                    fields: serde_json::from_value(serde_json::json!({
                        "available": "false",
                        "upstream_status": "403",
                        "reason": "connect_rejected",
                    }))
                    .unwrap(),
                },
            ),
        ]);
        let mut result = super::details(&config, &BTreeMap::new());
        super::sync_route_health(&mut result, &health, now);
        let used = &result.proxies[0];
        assert_eq!(
            used.route_failures,
            ["https://a.example/", "https://b.example/"]
        );
        assert_eq!(
            used.route_failure_details,
            vec![
                super::RouteFailureDto {
                    origin: "https://a.example/".into(),
                    status: Some(407),
                    reason: Some("proxy_authentication".into()),
                },
                super::RouteFailureDto {
                    origin: "https://b.example/".into(),
                    status: Some(403),
                    reason: Some("connect_rejected".into()),
                },
            ]
        );
    }

    #[test]
    fn activity_search_modes_target_only_the_selected_field() {
        let mut entry = Entry {
            seq: 1,
            time: None,
            event: "request_finished".into(),
            fields: serde_json::from_value(serde_json::json!({
                "status": "200", "duration_ms": "1500", "proxy": "Office",
                "path": "/v1/responses", "request_id": "other-proxy-500"
            }))
            .unwrap(),
        };
        assert!(matches_search(&entry, "keyword", "500"));
        assert!(!matches_search(&entry, "status", "500"));
        assert!(matches_search(&entry, "status", "200"));
        for invalid in ["20", "2xx", "0200", "200 500", "abc"] {
            assert!(!matches_search(&entry, "status", invalid));
        }
        assert!(matches_search(&entry, "proxy", "office"));
        assert!(!matches_search(&entry, "proxy", "off"));
        assert!(!matches_search(&entry, "proxy", "other-proxy"));
        assert!(matches_search(&entry, "path", "responses"));
        assert!(!matches_search(&entry, "path", "office"));
        assert!(!matches_search(&entry, "credential", "office"));
        for (key, name) in [
            ("account_label", "Work@Example.com"),
            ("provider", "OPENAI_API_KEY"),
        ] {
            entry.fields.insert(key.into(), serde_json::json!(name));
            assert!(matches_search(&entry, "credential", &name.to_lowercase()));
            assert!(matches_search(&entry, "credential", "work") == (key == "account_label"));
            assert!(matches_search(&entry, "credential", "openai") == (key == "provider"));
            entry.fields.remove(key);
        }
        // Other fields, such as the account ID, are not configuration names.
        entry
            .fields
            .insert("account_id".into(), serde_json::json!("acct-openai"));
        assert!(!matches_search(&entry, "credential", "openai"));
        entry.fields.remove("account_id");
        entry
            .fields
            .insert("proxy".into(), serde_json::json!("none"));
        assert!(matches_search(&entry, "proxy", "direct"));
        assert!(matches_search(&entry, "proxy", "none"));
        entry.fields.remove("proxy");
        entry.fields.remove("status");
        assert!(!matches_search(&entry, "proxy", "direct"));
        assert!(!matches_search(&entry, "status", "200"));
        for mode in ["keyword", "path", "proxy", "status", "credential"] {
            assert!(matches_search(&entry, mode, ""));
        }
    }

    const EXAMPLE: &str = include_str!("../../../config.example.yaml");

    #[test]
    fn connect_urls_use_the_field_names_the_panel_reads() {
        let urls = serde_json::to_value(Urls {
            base: "http://127.0.0.1:8787".into(),
            claude: "claude".into(),
            codex: "codex".into(),
            antigravity: "antigravity".into(),
            grok: "grok".into(),
            chatgpt: "chatgpt".into(),
            ca_certificate: "/tls/ca.pem".into(),
            proxy_ca_certificate: "/tls/proxy-ca.pem".into(),
        })
        .unwrap();
        // The panel's setup snippets read `urls.caCertificate` and `urls.proxyCaCertificate`.
        assert_eq!(urls["caCertificate"], "/tls/ca.pem");
        assert_eq!(urls["proxyCaCertificate"], "/tls/proxy-ca.pem");
        for key in ["base", "claude", "codex", "antigravity", "grok", "chatgpt"] {
            assert!(urls[key].is_string());
        }
    }

    #[test]
    fn example_config_is_valid() {
        assert!(parse_config(EXAMPLE).is_ok());
        assert!(parse_config("listen_port: [").is_err_and(|e| e.contains("line")));
    }

    #[test]
    fn yaml_and_yml_files_support_the_same_proxy_configuration() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["config.yaml", "config.yml"] {
            let path = dir.path().join(name);
            std::fs::write(&path, EXAMPLE).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(parse_config(&text).is_ok());
            assert!(coport::config::Config::read(&path).is_ok());
        }
    }

    #[test]
    fn import_replaces_only_with_a_valid_configuration_and_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cache/config.yaml");
        let source = dir.path().join("picked.yml");
        std::fs::write(&source, "listen_port: [").unwrap();
        assert!(replace_config(&source, &target).is_err());
        assert!(!target.exists());
        // Line endings and comments are copied as they are, on every platform.
        for newline in ["\n", "\r\n"] {
            let text = format!(
                "# imported{newline}listen_port: 9797{newline}request_timeout_seconds: 30{newline}"
            );
            std::fs::write(&source, &text).unwrap();
            replace_config(&source, &target).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
            assert_eq!(
                coport::config::Config::read(&target).unwrap().listen_port,
                9797
            );
        }
        std::fs::write(&source, "listen_port: 0\nrequest_timeout_seconds: 30\n").unwrap();
        assert!(replace_config(&source, &target).is_err());
        assert!(std::fs::read_to_string(&target).unwrap().contains("9797"));
        assert!(replace_config(&dir.path().join("missing.yaml"), &target).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn import_writes_through_a_linked_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("dotfiles.yaml");
        let target = dir.path().join("config.yaml");
        let source = dir.path().join("picked.yml");
        std::fs::write(&linked, "listen_port: 8787\nrequest_timeout_seconds: 30\n").unwrap();
        std::os::unix::fs::symlink(&linked, &target).unwrap();
        std::fs::write(&source, "listen_port: 9797\nrequest_timeout_seconds: 30\n").unwrap();
        replace_config(&source, &target).unwrap();
        assert!(target.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            coport::config::Config::read(&linked).unwrap().listen_port,
            9797
        );
        // A link whose file is missing is kept, not replaced by a copy.
        std::fs::remove_file(&linked).unwrap();
        assert!(replace_config(&source, &target).is_err());
        assert!(target.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!linked.exists());
    }
}
