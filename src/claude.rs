//! Native Anthropic forwarding, isolated from Codex credential discovery.
use crate::{
    Error, Result,
    config::{
        AccountSource, Choice, Config, Routing, expand, normalize_auth, validate_env,
        validate_upstream,
    },
    identity::{environment_key_with_shell, valid_token},
    refresh_routes::RefreshRoutes,
    routing::api_keys::{ApiKeys, Read, Texts},
};
use hyper::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use url::Url;

pub(crate) mod api;
pub(crate) mod refresh_lock;
pub(crate) mod settings;

fn default_base() -> String {
    "https://api.anthropic.com".into()
}
fn file_only() -> bool {
    true
}
#[derive(Clone, Serialize)]
pub struct Claude {
    pub config_dirs: Vec<String>,
    pub account_auth_file_only: bool,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_env: Option<String>,
    pub routing: Routing,
}
impl Default for Claude {
    fn default() -> Self {
        Self {
            config_dirs: crate::config::default_claude_config_dirs(),
            account_auth_file_only: true,
            base_url: default_base(),
            auth_env: None,
            routing: Routing::default(),
        }
    }
}
impl<'de> Deserialize<'de> for Claude {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut value = serde_yaml_ng::Value::deserialize(deserializer)?;
        let map = value
            .as_mapping_mut()
            .ok_or_else(|| D::Error::custom("Claude settings must be a mapping."))?;
        // Routing lives under `routing`; the retired inline layout put it on
        // the section itself and on each account.
        if ["api_key", "account_fallback", "fallback"]
            .iter()
            .any(|key| map.contains_key(*key))
        {
            return Err(D::Error::custom(
                "Claude routing settings belong under claude.routing.",
            ));
        }
        if map.get("base_url").is_some_and(|base| !base.is_string()) {
            return Err(D::Error::custom("Claude base_url must be a single URL."));
        }
        normalize_auth(&mut value).map_err(D::Error::custom)?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Normalized {
            #[serde(default = "crate::config::default_claude_config_dirs")]
            config_dirs: Vec<String>,
            #[serde(default = "file_only")]
            account_auth_file_only: bool,
            #[serde(default = "default_base")]
            base_url: String,
            #[serde(default)]
            auth_env: Option<String>,
            #[serde(default)]
            routing: Routing,
        }
        let n: Normalized = serde_yaml_ng::from_value(value).map_err(D::Error::custom)?;
        Ok(Self {
            config_dirs: n.config_dirs,
            account_auth_file_only: n.account_auth_file_only,
            base_url: n.base_url,
            auth_env: n.auth_env,
            routing: n.routing,
        })
    }
}
/// Claude Code's keychain entry for a config directory: unsuffixed for the
/// default `~/.claude`, otherwise suffixed with a digest of the directory path.
#[cfg(any(target_os = "macos", test))]
fn keychain_services(directory: &std::path::Path) -> Vec<String> {
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        directory.to_string_lossy().as_bytes(),
    );
    let suffix: String = digest.as_ref()[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut services = Vec::new();
    // The default directory is unsuffixed unless CLAUDE_CONFIG_DIR named it.
    if directory == expand("~/.claude") {
        services.push("Claude Code-credentials".into());
    }
    services.push(format!("Claude Code-credentials-{suffix}"));
    services
}
/// Claude Code's keychain account: the login user name.
#[cfg(any(target_os = "macos", test))]
fn keychain_account() -> String {
    std::env::var("USER")
        .ok()
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        .unwrap_or_else(|| "claude-code-user".into())
}
/// The OAuth login Claude Code saved for a config directory. Like Claude Code,
/// the macOS keychain takes precedence over `.credentials.json`.
async fn saved_credentials(directory: &std::path::Path) -> Result<serde_json::Value> {
    Ok(saved_credentials_store(directory).await?.1)
}
pub(crate) async fn saved_credentials_store(
    directory: &std::path::Path,
) -> Result<(crate::saved_login::Store, serde_json::Value)> {
    use crate::saved_login::Store;
    let file = || {
        let store = Store::File(directory.join(".credentials.json"));
        Ok((store.clone(), store.read_file()?))
    };
    #[cfg(any(target_os = "macos", test))]
    {
        let mut failure = None;
        for service in keychain_services(directory) {
            match crate::keychain::read(&service, &keychain_account()).await {
                Ok(Some(raw)) => {
                    return serde_json::from_str(&raw)
                        .map(|value| (Store::Keychain(service, keychain_account()), value))
                        .map_err(|_| {
                            Error::config("Invalid Claude credentials in the OS credential store.")
                        });
                }
                Ok(None) => {}
                Err(error) => failure = Some(error),
            }
        }
        if let Some(error) = failure {
            return file().map_err(|_| error);
        }
    }
    file()
}
impl AccountSource {
    pub(crate) fn claude_identity(&self) -> Option<ClaudeIdentity> {
        // An environment token is not evidence that it belongs to the local
        // CLI metadata. Such configured sources retain label/fallback routing.
        let AccountSource::Directory(directory) = self else {
            return None;
        };
        let metadata = if *directory == expand("~/.claude") {
            expand("~/.claude.json")
        } else {
            directory.join(".claude.json")
        };
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(metadata).ok()?).ok()?;
        ClaudeIdentity::local(&value["oauthAccount"])
    }
    /// The saved OAuth login, absent for an environment token source.
    pub(crate) async fn claude_credentials(&self) -> Option<Result<serde_json::Value>> {
        match self {
            AccountSource::Directory(directory) => Some(saved_credentials(directory).await),
            AccountSource::Env(_) => None,
        }
    }
    pub(crate) async fn claude_token(&self) -> Result<String> {
        self.claude_token_with_shell(true).await
    }
    /// Without `allow_shell`, an environment source is read only from this
    /// process, never by running login-shell startup scripts.
    pub(crate) async fn claude_token_with_shell(&self, allow_shell: bool) -> Result<String> {
        let value = match self {
            AccountSource::Env(name) => {
                return environment_key_with_shell(name, allow_shell).await;
            }
            AccountSource::Directory(directory) => saved_credentials(directory).await?,
        };
        value["claudeAiOauth"]["accessToken"]
            .as_str()
            .filter(|s| valid_token(s))
            .map(String::from)
            .ok_or(Error::config(
                "Claude credentials require claudeAiOauth.accessToken.",
            ))
    }
}

#[derive(Clone)]
pub struct ClaudeIdentity {
    pub account_id: String,
    pub usernames: Vec<String>,
}
impl ClaudeIdentity {
    fn parse(value: &serde_json::Value, id: &str, fields: &[&str]) -> Option<Self> {
        Some(Self {
            account_id: value[id].as_str().filter(|s| valid_token(s))?.into(),
            usernames: fields
                .iter()
                .filter_map(|key| value[*key].as_str())
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .map(String::from)
                .collect(),
        })
    }
    fn local(value: &serde_json::Value) -> Option<Self> {
        Self::parse(
            value,
            "accountUuid",
            &["emailAddress", "displayName", "fullName"],
        )
    }
    pub(crate) fn profile(value: &serde_json::Value) -> Result<Self> {
        Self::parse(
            &value["account"],
            "uuid",
            &["email", "display_name", "full_name"],
        )
        .ok_or(Error::config("Claude profile is missing account identity."))
    }
    /// The account an OAuth token response names, if any.
    pub(crate) fn token_response(value: &serde_json::Value) -> Option<Self> {
        Self::parse(&value["account"], "uuid", &["email_address"])
    }
}

#[derive(Clone)]
pub enum ClaudeRoute {
    /// By the Claude login a Bearer token is, or is looked up to be.
    Account(AccountRoute),
    /// By an API key, sent in `x-api-key` or as a Bearer token.
    Api(ApiRoute),
}

/// A Claude API key's Route, and the header that carries its key.
pub type ApiRoute = crate::routing::api_keys::ApiRoute<KeyHeader>;

/// Where a Claude API key travels: as the client sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyHeader {
    ApiKey,
    Bearer,
}

/// A Route by a Claude login: always a Bearer token, to the upstream that
/// is Claude's own part, `base_url`.
pub type AccountRoute = crate::routing::accounts::AccountRoute<ClaudeIdentity, String>;

pub const TOKEN_REFRESH_UPSTREAM: &str = "https://platform.claude.com/v1/oauth/token";

/// Whether a target, without its scope, is Claude's Token refresh.
pub fn token_refresh(target: &str) -> bool {
    matches!(
        target,
        "/v1/oauth/token" | "/https://platform.claude.com/v1/oauth/token"
    )
}

impl Claude {
    pub(crate) fn account_sources(&self) -> Vec<AccountSource> {
        crate::config::account_sources(self.auth_env.as_deref(), &self.config_dirs, &self.routing)
    }

    pub(crate) fn validate(&self, config: &Config) -> Result<()> {
        crate::config::validate_directories(&self.config_dirs)?;
        api::check_api_base(&validate_upstream(&self.base_url)?)?;
        if self.routing.mcp_fallback.is_some() {
            return Err(Error::config(
                "mcp_fallback is only supported under codex.routing.",
            ));
        }
        if let Some(name) = &self.auth_env {
            validate_env(name)?;
        }
        if self.account_auth_file_only
            && self.auth_env.is_none()
            && self.config_dirs.is_empty()
            && !self.routing.account.is_empty()
        {
            return Err(Error::config(
                "Claude file-only account routing requires config_dirs or auth_env.",
            ));
        }
        for (label, choice) in &self.routing.account {
            if label.trim().is_empty() {
                return Err(Error::config("Empty Claude routing identifier."));
            }
            config.validate_choice(choice)?;
        }
        self.api_keys().validate(
            config,
            |url| api::validate_api_upstream(url).map(drop),
            settings::validate_name,
        )?;
        for choice in [
            &self.routing.account_fallback,
            &self.routing.account_probe,
            &self.routing.fallback,
        ]
        .into_iter()
        .flatten()
        {
            config.validate_choice(choice)?;
        }
        Ok(())
    }

    /// Claude's API Key Routes: a URL, or a settings file or environment
    /// variable that holds the key. A `.json` name is a settings file.
    fn api_keys(&self) -> ApiKeys<'_> {
        ApiKeys::with_urls(
            &self.routing.api_key,
            settings::is_url,
            Texts {
                ambiguous: "Claude credential matches multiple routes.",
                duplicate: "Multiple Claude routes have the same credential.",
            },
        )
    }

    /// Display classification follows named-settings precedence, not spelling.
    pub fn api_key_kind(&self, selector: &str) -> Result<&'static str> {
        if settings::is_url(selector) {
            return Ok("gateway");
        }
        Ok(if settings::load(&self.config_dirs, selector)?.is_some() {
            "profile"
        } else {
            "api_key"
        })
    }

    /// The same named settings lookup used for forwarding, without exposing credentials.
    pub fn api_key_upstream(&self, selector: &str) -> Result<Option<String>> {
        if settings::is_url(selector) {
            return Ok(None);
        }
        Ok(Some(
            settings::load(&self.config_dirs, selector)?
                .map(|profile| profile.upstream)
                .unwrap_or_else(|| self.base_url.clone()),
        ))
    }

    pub async fn check_credentials(&self) -> Result<()> {
        let mut keys = HashSet::new();
        if self.account_auth_file_only {
            for account in &self.account_sources() {
                let identity = account.claude_identity();
                match self.account_choice(identity.as_ref()) {
                    Ok(_) => {}
                    // As during request routing, a saved credential without a
                    // local route match can use the explicit profile lookup.
                    Err(_) if self.routing.account_probe.is_some() => {}
                    Err(error) => return Err(error),
                }
                if !keys.insert(account.claude_token().await?) {
                    return Err(Error::config(
                        "Multiple Claude routes have the same credential.",
                    ));
                }
            }
        }
        let dirs = &self.config_dirs;
        self.api_keys()
            .check_distinct(&mut keys, |name| async move {
                Ok(vec![match settings::load(dirs, name)? {
                    Some(profile) => profile.token,
                    None => {
                        validate_env(name)?;
                        environment_key_with_shell(name, true).await?
                    }
                }])
            })
            .await
    }

    /// Refresh credentials select the same account route as access tokens.
    /// A refresh token cannot query the profile API; the account an earlier
    /// token response named (`learned`, see `crate::refresh_routes`) is used
    /// first, then a saved login. An unknown one is refreshed through the
    /// profile lookup's transport, and its response names the account.
    /// Returns the route, its account, and whether the configuration holds
    /// or maps it.
    pub async fn resolve_refresh(
        &self,
        token: &str,
        learned: Option<&ClaudeIdentity>,
    ) -> Result<(Choice, Option<String>, bool)> {
        self.resolve_refresh_with_profile(token, learned, None, |_, _| async {
            Err(Error::config("Claude account has no proxy route."))
        })
        .await
    }

    pub(crate) async fn resolve_refresh_with_profile<F, Fut>(
        &self,
        token: &str,
        learned: Option<&ClaudeIdentity>,
        tunnel_probe: Option<&Choice>,
        lookup: F,
    ) -> Result<(Choice, Option<String>, bool)>
    where
        F: FnOnce(String, Choice) -> Fut,
        Fut: std::future::Future<Output = Result<ClaudeIdentity>>,
    {
        // As for a looked-up access token (see `apply_profile`).
        if !self.account_auth_file_only {
            if let Some(identity) = learned {
                let proxy = self.account_choice(Some(identity))?;
                let configured = self.mapped_choice(identity).is_some();
                return Ok((proxy, Some(identity.account_id.clone()), configured));
            }
        }
        let mut matches = Vec::new();
        let mut unavailable = false;
        for account in self.account_sources() {
            let Some(value) = account.claude_credentials().await else {
                continue;
            };
            match value {
                Ok(value)
                    if crate::identity::same_secret(
                        value["claudeAiOauth"]["refreshToken"].as_str(),
                        token,
                    ) =>
                {
                    matches.push((account.claude_identity(), value));
                }
                Ok(_) => {}
                Err(_) => unavailable = true,
            }
        }
        if matches.len() > 1 {
            return Err(Error::new(
                409,
                "Claude refresh credential matches multiple routes.",
            ));
        }
        if let Some((mut identity, saved)) = matches.pop() {
            let proxy = match self.account_choice(identity.as_ref()) {
                Ok(choice) => choice,
                Err(error) => {
                    // Older releases saved the rotated pair without its refresh route.
                    // Only the paired access token may identify this saved refresh token.
                    // The client supplied only the refresh token. It cannot
                    // choose the exit for the paired access token on disk.
                    let probe = self.routing.account_probe.as_ref();
                    let access = saved["claudeAiOauth"]["accessToken"]
                        .as_str()
                        .filter(|v| valid_token(v));
                    match (
                        self.account_auth_file_only,
                        identity.as_ref(),
                        access,
                        probe,
                    ) {
                        (false, None, Some(access), Some(probe)) => {
                            let named = lookup(access.into(), probe.clone()).await?;
                            let choice = self.account_choice(Some(&named))?;
                            identity = Some(named);
                            choice
                        }
                        _ => return Err(error),
                    }
                }
            };
            return Ok((proxy, identity.map(|i| i.account_id), true));
        }
        if !self.account_auth_file_only {
            if let Some(proxy) = tunnel_probe
                .or(self.routing.account_probe.as_ref())
                .or(self.routing.account_default())
            {
                return Ok((proxy.clone(), None, false));
            }
        }
        if unavailable {
            Err(Error::config(
                "No matching Claude refresh route; credential source unavailable.",
            ))
        } else {
            Err(Error::new(
                403,
                "Claude refresh requires a saved refreshToken, or account_probe or account_fallback/fallback with account_auth_file_only: false.",
            ))
        }
    }

    pub async fn resolve(&self, headers: &HeaderMap) -> Result<ClaudeRoute> {
        self.resolve_with(headers, None, |_| None, None).await
    }

    pub(crate) async fn resolve_with(
        &self,
        headers: &HeaderMap,
        learned: Option<&RefreshRoutes<ClaudeIdentity>>,
        known: impl Fn(&str) -> Option<ClaudeIdentity>,
        tunnel_probe: Option<&Choice>,
    ) -> Result<ClaudeRoute> {
        let auth = headers.get("authorization");
        let key = headers.get("x-api-key");
        if auth.is_some() && key.is_some() {
            return Err(Error::new(
                400,
                "Supply only one Claude authentication header.",
            ));
        }
        let bearer = auth.is_some();
        let token = if bearer {
            auth.and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        } else {
            key.and_then(|v| v.to_str().ok())
        }
        .filter(|s| valid_token(s))
        .ok_or(Error::new(
            401,
            "Claude requires x-api-key or Bearer authentication.",
        ))?;
        let mut matches = Vec::new();
        let mut identity = None;
        let mut unavailable = false;
        let mut matched_account = false;
        let mut local_probe = None;
        let account_sources = self.account_sources();
        if bearer {
            let mut sources = Vec::new();
            for account in &account_sources {
                match account.claude_token().await {
                    Ok(value) if crate::identity::same_secret(Some(&value), token) => {
                        sources.push(account)
                    }
                    Ok(_) => {}
                    Err(_) => unavailable = true,
                }
            }
            if sources.len() > 1 {
                return Err(Error::new(
                    409,
                    "Claude credential matches multiple routes.",
                ));
            }
            if let Some(account) = sources.pop() {
                matched_account = true;
                identity = account
                    .claude_identity()
                    .or_else(|| learned.and_then(|routes| routes.access_identity(token)));
                match self.account_choice(identity.as_ref()) {
                    Ok(proxy) => matches.push(proxy),
                    // Missing or stale local metadata can be resolved using the
                    // saved token and an explicitly configured probe route.
                    Err(error) => {
                        let probe = self.routing.account_probe.as_ref().or_else(|| {
                            tunnel_probe
                                .filter(|_| !self.account_auth_file_only && identity.is_none())
                        });
                        local_probe = Some(probe.ok_or(error)?);
                    }
                }
            }
        }
        let (dirs, shell) = (&self.config_dirs, !matched_account);
        // A settings file's key goes to that file's upstream.
        let found = self
            .api_keys()
            .find(|name| async move {
                Ok(match settings::load(dirs, name)? {
                    Some(profile) if crate::identity::same_secret(Some(&profile.token), token) => {
                        Read::Match(Some(profile.upstream))
                    }
                    Some(_) => Read::Other,
                    None => {
                        match Read::compare(environment_key_with_shell(name, shell).await, token) {
                            Read::Match(()) => Read::Match(None),
                            Read::Other => Read::Other,
                            Read::Unavailable => Read::Unavailable,
                        }
                    }
                })
            })
            .await?;
        unavailable |= found.unavailable;
        if found.named.is_some() && matched_account {
            return Err(Error::new(
                409,
                "Claude credential matches multiple routes.",
            ));
        }
        if let Some((selector, proxy, upstream)) = found.named {
            return Ok(ClaudeRoute::Api(ApiRoute {
                selector: selector.clone(),
                proxy: proxy.clone(),
                custom_upstream: upstream.is_some(),
                upstream: upstream.unwrap_or_else(|| self.base_url.clone()),
                key: token.into(),
                configured: true,
                ext: if bearer {
                    KeyHeader::Bearer
                } else {
                    KeyHeader::ApiKey
                },
            }));
        }
        if bearer && !matched_account && self.account_auth_file_only {
            if unavailable {
                return Err(Error::config(
                    "No matching Claude route; credential source unavailable.",
                ));
            }
            return Err(Error::new(
                401,
                "Claude token does not match a saved account credential.",
            ));
        }
        // An access token issued by a relayed refresh of a learned account
        // (or already identified by an earlier profile lookup) routes directly
        // to that account, without a profile lookup.
        if bearer && !matched_account {
            if let Some(identity) = learned
                .and_then(|routes| routes.access_identity(token))
                .or_else(|| known(token))
            {
                let proxy = self.account_choice(Some(&identity))?;
                let configured = self.mapped_choice(&identity).is_some();
                return Ok(ClaudeRoute::Account(AccountRoute {
                    token: token.into(),
                    proxy,
                    account_label: self.account_label(Some(&identity)),
                    identity: Some(identity),
                    matched_login: false,
                    provider: Some("claude-account".into()),
                    configured,
                    needs_profile: false,
                    ext: self.base_url.clone(),
                }));
            }
        }
        let needs_profile = local_probe.is_some() || (bearer && !matched_account);
        // A saved login is configured; a profile lookup decides for an
        // unknown token (see `apply_profile`); fallbacks are not.
        let (provider, proxy, configured) = if let Some(proxy) = matches.pop() {
            ("claude-account".into(), proxy, true)
        } else if needs_profile {
            let proxy = local_probe
                .or(tunnel_probe)
                .or(self.routing.account_probe.as_ref())
                .or(self.routing.account_default())
                .ok_or(Error::config(
                    "Claude profile lookup requires routing.account_probe or routing.account_fallback/fallback.",
                ))?;
            ("claude-profile".into(), proxy.clone(), matched_account)
        } else if let Some(proxy) = self.routing.fallback.as_ref().filter(|_| !bearer) {
            return Ok(ClaudeRoute::Api(ApiRoute {
                selector: "claude-api-key-fallback".into(),
                proxy: proxy.clone(),
                upstream: self.base_url.clone(),
                key: token.into(),
                configured: false,
                custom_upstream: false,
                ext: KeyHeader::ApiKey,
            }));
        } else if unavailable {
            return Err(Error::config(
                "No matching Claude route; credential source unavailable.",
            ));
        } else {
            return Err(Error::new(
                401,
                "Claude credential does not match a configured route.",
            ));
        };
        Ok(ClaudeRoute::Account(AccountRoute {
            token: token.into(),
            proxy,
            account_label: self.account_label(identity.as_ref()),
            identity,
            matched_login: matched_account,
            provider: Some(provider),
            configured,
            needs_profile,
            ext: self.base_url.clone(),
        }))
    }

    /// Whether `explicit_api_route` applies to this target, before headers.
    pub(crate) fn url_route_matches(&self, target: &str) -> Result<bool> {
        let Some(explicit) = api::explicit_target(target) else {
            return Ok(false);
        };
        Ok(self.api_keys().url_route(explicit)?.is_some())
    }

    pub(crate) fn explicit_api_route(
        &self,
        headers: &HeaderMap,
        target: &str,
    ) -> Result<Option<ClaudeRoute>> {
        let Some(explicit) = api::explicit_target(target) else {
            return Ok(None);
        };
        let Some((base, proxy, upstream)) = self.api_keys().url_route(explicit)? else {
            return Ok(None);
        };
        // A root URL selector may serve Messages on the account origin. Its
        // OAuth endpoints still resolve by account credential.
        if self.url(explicit).is_ok_and(|url| api::oauth_path(&url)) {
            return Ok(None);
        }
        let auth = headers.get("authorization");
        let key = headers.get("x-api-key");
        if auth.is_some() && key.is_some() {
            return Err(Error::new(
                400,
                "Supply only one Claude authentication header.",
            ));
        }
        let bearer = auth.is_some();
        let token = if bearer {
            auth.and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        } else {
            key.and_then(|v| v.to_str().ok())
        }
        .filter(|s| valid_token(s))
        .ok_or(Error::new(
            401,
            "Claude API requires x-api-key or Bearer authentication.",
        ))?;
        Ok(Some(ClaudeRoute::Api(ApiRoute {
            selector: base,
            proxy,
            upstream: upstream.into(),
            key: token.into(),
            configured: false,
            custom_upstream: true,
            ext: if bearer {
                KeyHeader::Bearer
            } else {
                KeyHeader::ApiKey
            },
        })))
    }

    fn mapped_choice(&self, identity: &ClaudeIdentity) -> Option<&Choice> {
        self.routing.account.get(&identity.account_id).or_else(|| {
            identity
                .usernames
                .iter()
                .find_map(|u| self.routing.account.get(u))
        })
    }
    fn account_choice(&self, identity: Option<&ClaudeIdentity>) -> Result<Choice> {
        identity
            .and_then(|i| self.mapped_choice(i))
            .or(self.routing.account_default())
            .cloned()
            .ok_or(Error::config("Claude account has no proxy route."))
    }
    pub(crate) fn apply_profile(
        &self,
        route: &mut AccountRoute,
        identity: ClaudeIdentity,
    ) -> Result<()> {
        route.proxy = self.account_choice(Some(&identity))?;
        // A saved login stays configured; another token only if its
        // identity is mapped, not carried by account_fallback.
        route.configured |= self.routing.account.contains_key(&identity.account_id)
            || identity
                .usernames
                .iter()
                .any(|u| self.routing.account.contains_key(u));
        route.provider = Some("claude-account".into());
        route.account_label = self.account_label(Some(&identity));
        route.identity = Some(identity);
        route.needs_profile = false;
        route.matched_login = true;
        Ok(())
    }
    /// The route name records give a login's requests, by its account or fallback.
    fn account_label(&self, identity: Option<&ClaudeIdentity>) -> Option<String> {
        identity.and_then(|identity| {
            crate::identity::routing_account_label(
                &self.routing,
                &identity.account_id,
                &identity.usernames,
            )
        })
    }
    pub fn url(&self, target: &str) -> Result<Url> {
        api_url(&self.base_url, target)
    }
}
fn api_url(base: &str, target: &str) -> Result<Url> {
    if !target.starts_with('/') || target.starts_with("//") {
        return Err(Error::config("Invalid Claude request target."));
    }
    // Reuse origin/path validation without OpenAI's /v1 stripping.
    if target.starts_with("/https://") || target.starts_with("/http://") {
        return crate::routing::upstream_url(base, target, false);
    }
    let explicit = format!("/{}{target}", base.trim_end_matches('/'));
    crate::routing::upstream_url(base, &explicit, false)
}

impl ClaudeRoute {
    pub fn proxy(&self) -> &Choice {
        match self {
            Self::Account(route) => &route.proxy,
            Self::Api(route) => &route.proxy,
        }
    }
    /// The upstream URL of a target. OAuth endpoints are an account's.
    pub fn url(&self, target: &str) -> Result<Url> {
        let (upstream, oauth) = match self {
            Self::Account(route) => (&route.ext, true),
            Self::Api(route) => (&route.upstream, false),
        };
        let url = api_url(upstream, target)?;
        if !oauth && api::oauth_path(&url) {
            return Err(Error::new(
                403,
                "Claude OAuth endpoints require an account credential.",
            ));
        }
        Ok(url)
    }
    pub fn headers(&self, headers: &mut HeaderMap) -> Result<()> {
        let oauth = matches!(self, Self::Account(_));
        let (name, value) = match self {
            Self::Account(route) => ("authorization", format!("Bearer {}", route.token)),
            Self::Api(route) if route.ext == KeyHeader::Bearer => {
                ("authorization", format!("Bearer {}", route.key))
            }
            Self::Api(route) => ("x-api-key", route.key.clone()),
        };
        headers.insert(
            name,
            value
                .parse()
                .map_err(|_| Error::new(401, "Invalid Claude credential."))?,
        );
        if !headers.contains_key("anthropic-version") {
            headers.insert("anthropic-version", "2023-06-01".parse().unwrap());
        }
        if oauth {
            let existing = headers
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !existing.split(',').any(|v| v.trim() == "oauth-2025-04-20") {
                let beta = if existing.is_empty() {
                    "oauth-2025-04-20".into()
                } else {
                    format!("{existing},oauth-2025-04-20")
                };
                headers.insert(
                    "anthropic-beta",
                    beta.parse()
                        .map_err(|_| Error::new(400, "Invalid Claude beta header."))?,
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl ClaudeRoute {
    /// The account Route a test expects.
    pub(crate) fn account(self) -> AccountRoute {
        match self {
            Self::Account(route) => route,
            Self::Api(route) => panic!("API Key Route {}", route.selector),
        }
    }
    /// The API Key Route a test expects.
    pub(crate) fn api(self) -> ApiRoute {
        match self {
            Self::Api(route) => route,
            Self::Account(route) => panic!("account Route {:?}", route.provider),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rotated_claude_login_keeps_keychain_precedence_and_other_fields() {
        let dir = tempfile::tempdir().unwrap();
        let original = serde_json::json!({"claudeAiOauth":{"accessToken":"old", "refreshToken":"refresh"}, "other":42});
        let file = dir.path().join(".credentials.json");
        std::fs::write(&file, "stale file stays untouched").unwrap();
        crate::keychain::set_test_entry(
            &keychain_services(dir.path())[0],
            &keychain_account(),
            Some(&original.to_string()),
        );
        let (store, read) = saved_credentials_store(dir.path()).await.unwrap();
        assert_eq!(read, original);
        let mut updated = original.clone();
        updated["claudeAiOauth"]["accessToken"] = "new".into();
        store.replace(&read, &updated).await.unwrap();
        assert_eq!(saved_credentials(dir.path()).await.unwrap(), updated);
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "stale file stays untouched"
        );
        assert!(store.replace(&read, &original).await.is_err());
    }

    #[tokio::test]
    async fn refresh_routing_reloads_credentials_and_requires_an_explicit_route() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".credentials.json");
        let mut claude = Claude {
            config_dirs: vec![dir.path().to_string_lossy().into_owned()],
            routing: Routing {
                account_fallback: Some(Choice::direct()),
                ..Default::default()
            },
            ..Default::default()
        };
        for token in ["old-refresh", "new-refresh"] {
            std::fs::write(
                &file,
                serde_json::json!({"claudeAiOauth": {
                    "accessToken": "access", "refreshToken": token
                }})
                .to_string(),
            )
            .unwrap();
            assert_eq!(
                claude.resolve_refresh(token, None).await.unwrap().0.label(),
                "none"
            );
        }
        assert_eq!(
            claude
                .resolve_refresh("old-refresh", None)
                .await
                .err()
                .unwrap()
                .status,
            403
        );
        claude.account_auth_file_only = false;
        assert!(
            claude
                .resolve_refresh("external-refresh", None)
                .await
                .is_ok()
        );
        claude.routing.account_fallback = None;
        claude.routing.account_probe = Some(Choice::One("probe".into()));
        let (proxy, account, configured) = claude
            .resolve_refresh("external-refresh", None)
            .await
            .unwrap();
        assert_eq!(
            (proxy.label().as_str(), account, configured),
            ("probe", None, false)
        );
        claude.routing.account_probe = None;
        assert_eq!(
            claude
                .resolve_refresh("external-refresh", None)
                .await
                .err()
                .unwrap()
                .status,
            403
        );
        claude.routing.account_fallback = Some(Choice::direct());
        let other = tempfile::tempdir().unwrap();
        std::fs::copy(&file, other.path().join(".credentials.json")).unwrap();
        claude
            .config_dirs
            .push(other.path().to_string_lossy().into_owned());
        assert_eq!(
            claude
                .resolve_refresh("new-refresh", None)
                .await
                .err()
                .unwrap()
                .status,
            409
        );
    }

    #[tokio::test]
    async fn a_learned_refresh_login_comes_before_saved_logins_and_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"access","refreshToken":"refresh"}}"#,
        )
        .unwrap();
        let mut claude = Claude {
            config_dirs: vec![dir.path().to_string_lossy().into_owned()],
            account_auth_file_only: false,
            routing: Routing {
                account: [("one@example.invalid".to_owned(), Choice::One("one".into()))]
                    .into_iter()
                    .collect(),
                account_fallback: Some(Choice::One("fallback".into())),
                account_probe: Some(Choice::One("probe".into())),
                ..Default::default()
            },
            ..Default::default()
        };
        let learned = |id: &str, email: &str| ClaudeIdentity {
            account_id: id.into(),
            usernames: vec![email.into()],
        };
        let mapped = learned("acct-1", "one@example.invalid");
        let unmapped = learned("acct-2", "two@example.invalid");
        let (proxy, account, configured) = claude
            .resolve_refresh("refresh", Some(&mapped))
            .await
            .unwrap();
        assert_eq!(
            (proxy.label().as_str(), account.as_deref(), configured),
            ("one", Some("acct-1"), true)
        );
        let (proxy, account, configured) = claude
            .resolve_refresh("refresh", Some(&unmapped))
            .await
            .unwrap();
        assert_eq!(
            (proxy.label().as_str(), account.as_deref(), configured),
            ("fallback", Some("acct-2"), false)
        );
        // Without a learned account, the saved login, then the probe.
        let (proxy, _, configured) = claude.resolve_refresh("refresh", None).await.unwrap();
        assert_eq!((proxy.label().as_str(), configured), ("fallback", true));
        let (proxy, account, configured) = claude.resolve_refresh("unknown", None).await.unwrap();
        assert_eq!(
            (proxy.label().as_str(), account, configured),
            ("probe", None, false)
        );
        // A file-only configuration routes saved logins alone.
        claude.account_auth_file_only = true;
        let (proxy, _, _) = claude
            .resolve_refresh("refresh", Some(&mapped))
            .await
            .unwrap();
        assert_eq!(proxy.label(), "fallback");
        let rejected = claude.resolve_refresh("unknown", Some(&mapped)).await;
        assert_eq!(rejected.err().unwrap().status, 403);
        // Unmapped without a fallback, a learned account has no route, as
        // for usage.
        claude.account_auth_file_only = false;
        claude.routing.account_fallback = None;
        let rejected = claude.resolve_refresh("refresh", Some(&unmapped)).await;
        assert_eq!(rejected.err().unwrap().status, 502);
    }

    #[tokio::test]
    async fn configured_directories_resolve_saved_credentials_and_local_identity() {
        let dir = tempfile::tempdir().unwrap();
        for label in ["a", "b"] {
            let home = dir.path().join(label);
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(
                home.join(".credentials.json"),
                serde_json::json!({
                    "claudeAiOauth":{"accessToken":format!("token-{label}")}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(home.join(".claude.json"), serde_json::json!({
                "oauthAccount":{"accountUuid":label,"emailAddress":format!("{label}@example.com")}
            }).to_string()).unwrap();
        }
        let config = Config::parse(&format!(
            "listen_port: 8787\nrequest_timeout_seconds: 3\nclaude:\n  config_dirs: [{}, {}]\n  routing:\n    account: {{a: none, b: none}}\n",
            serde_json::to_string(&dir.path().join("a")).unwrap(),
            serde_json::to_string(&dir.path().join("b")).unwrap()
        )).unwrap();
        let mut c = config.claude;
        c.check_credentials().await.unwrap();
        for label in ["a", "b"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                format!("Bearer token-{label}").parse().unwrap(),
            );
            let route = c.resolve(&headers).await.unwrap().account();
            assert_eq!(route.provider.as_deref(), Some("claude-account"));
            assert_eq!(route.identity.unwrap().account_id, label);
        }
        c.config_dirs.pop();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer token-b".parse().unwrap());
        assert!(c.resolve(&headers).await.is_err());
    }

    fn config(extra: &str) -> Config {
        Config::parse(&format!(
            "listen_port: 7889\nrequest_timeout_seconds: 3\n{extra}"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn account_probe_is_separate_from_model_fallback() {
        let config = config(
            r#"
proxies:
  lookup: http://127.0.0.1:8101
  payload: http://127.0.0.1:8102
claude:
  account_auth_file_only: false
  routing:
    account_probe: [lookup, none]
    account:
      person@example.invalid: payload
    account_fallback: payload
"#,
        );
        let mut c = config.claude;
        // A readable local login that differs from the request token, so the
        // result does not depend on the machine's own ~/.claude.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "local-secret"}}"#,
        )
        .unwrap();
        c.config_dirs = vec![dir.path().to_string_lossy().into_owned()];
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer remote-secret".parse().unwrap());
        let mut route = c.resolve(&headers).await.unwrap().account();
        assert!(route.needs_profile);
        assert_eq!(
            route.proxy.label(),
            c.routing.account_probe.as_ref().unwrap().label()
        );
        let known = || {
            ClaudeIdentity::profile(&serde_json::json!({
                "account": {"uuid": "id", "email": "person@example.invalid"}
            }))
            .unwrap()
        };
        let unknown = || {
            ClaudeIdentity::profile(&serde_json::json!({
                "account": {"uuid": "other", "email": "other@example.invalid"}
            }))
            .unwrap()
        };
        c.apply_profile(&mut route, unknown()).unwrap();
        assert_eq!(route.proxy.label(), "payload");
        c.routing.account_fallback = None;
        let mut route = c.resolve(&headers).await.unwrap().account();
        assert!(c.apply_profile(&mut route, unknown()).is_err());
        c.apply_profile(&mut route, known()).unwrap();
        assert_eq!(route.proxy.label(), "payload");
        assert!(!route.needs_profile);
        c.routing.account_probe = Some(Choice::One("none".into()));
        assert_eq!(c.resolve(&headers).await.unwrap().proxy().label(), "none");
        c.routing.account_probe = None;
        assert!(c.resolve(&headers).await.is_err());
        c.routing.account_fallback = Some(Choice::One("payload".into()));
        assert_eq!(
            c.resolve(&headers).await.unwrap().proxy().label(),
            "payload"
        );
        c.account_auth_file_only = true;
        assert_eq!(c.resolve(&headers).await.err().unwrap().status, 401);
    }

    #[test]
    fn account_probe_validates_choices_and_service() {
        for yaml in [
            "claude:\n  routing:\n    account_probe: absent\n",
            "claude:\n  routing:\n    account_probe: []\n",
            "codex:\n  routing:\n    account_probe: none\n",
        ] {
            assert!(
                Config::parse(&format!(
                    "listen_port: 7889\nrequest_timeout_seconds: 3\n{yaml}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn paths_keep_version_queries_and_origin_boundaries() {
        let c = Claude::default();
        for path in [
            "/v1/messages?beta=true",
            "/v1/messages/count_tokens",
            "/api/oauth/usage",
            "/v1/models",
        ] {
            for prefix in ["/anthropic", "/claude"] {
                let prefixed = format!("{prefix}{path}");
                let target = crate::routing::target::Target::new("POST", &prefixed);
                assert_eq!(
                    crate::routing::target::logged_service(&prefixed),
                    crate::routing::Service::Claude
                );
                assert_eq!(target.rest(), path);
                assert_eq!(
                    c.url(target.rest()).unwrap().as_str(),
                    format!("https://api.anthropic.com{path}")
                );
            }
        }
        // Unscoped, only Messages and OAuth paths are Claude's.
        for path in [
            "/v1/responses",
            "/v1/models",
            "/claude-evil/v1/messages",
            "/anthropic-evil/v1/messages",
        ] {
            assert_eq!(
                crate::routing::target::logged_service(path),
                crate::routing::Service::Codex,
                "{path}"
            );
        }
        assert_eq!(
            crate::routing::target::logged_service("/v1/messages?beta=true"),
            crate::routing::Service::Claude
        );
        for path in [
            "//evil.invalid/v1/messages",
            "/https://evil.invalid/v1/messages",
            "/https://api.anthropic.com.evil.invalid/v1/messages",
            "/%2e%2e/secret",
            "/x%5cy",
            "/v1/messages#fragment",
        ] {
            assert!(c.url(path).is_err(), "{path}");
        }
        assert_eq!(
            c.url("/https://api.anthropic.com/v1/messages?beta=true")
                .unwrap()
                .as_str(),
            "https://api.anthropic.com/v1/messages?beta=true"
        );
    }

    #[tokio::test]
    async fn accounts_reload_and_reject_duplicates_and_wrong_header_types() {
        let temp = tempfile::tempdir().unwrap();
        let write = |dir: &str, token: &str| {
            let dir = temp.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".credentials.json"), serde_json::json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"never-forward"}}).to_string()).unwrap()
        };
        write("personal", "first-secret");
        let mut c = config("").claude;
        c.config_dirs = vec![temp.path().join("personal").to_string_lossy().into()];
        c.routing.account_fallback = Some(Choice::One("selected".into()));
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer first-secret".parse().unwrap());
        let r = c.resolve(&h).await.unwrap().account();
        assert!(r.matched_login);
        assert_eq!(r.proxy.label(), "selected");
        assert_eq!(r.provider.as_deref(), Some("claude-account"));
        write("personal", "second-secret");
        assert_eq!(c.resolve(&h).await.err().unwrap().status, 401);
        h.insert("authorization", "Bearer second-secret".parse().unwrap());
        assert!(c.resolve(&h).await.is_ok());
        write("duplicate", "second-secret");
        c.config_dirs
            .push(temp.path().join("duplicate").to_string_lossy().into());
        assert_eq!(c.resolve(&h).await.err().unwrap().status, 409);
        assert!(c.check_credentials().await.is_err());
        h.insert("x-api-key", "second-secret".parse().unwrap());
        assert_eq!(c.resolve(&h).await.err().unwrap().status, 400);
        h.remove("authorization");
        assert_eq!(c.resolve(&h).await.err().unwrap().status, 401);
    }

    #[tokio::test]
    async fn keychain_login_precedes_the_credentials_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("work");
        std::fs::create_dir(&dir).unwrap();
        let login = |token: &str| {
            serde_json::json!({"claudeAiOauth":{"accessToken":token,"refreshToken":format!("{token}-refresh")}})
                .to_string()
        };
        std::fs::write(dir.join(".credentials.json"), login("file-secret")).unwrap();
        let mut c = config("").claude;
        c.config_dirs = vec![dir.to_string_lossy().into()];
        c.routing.account_fallback = Some(Choice::One("selected".into()));
        let services = keychain_services(&dir);
        // A non-default directory has only the digest-suffixed entry.
        assert_eq!(services.len(), 1);
        assert!(services[0].starts_with("Claude Code-credentials-"));
        assert_eq!(services[0].len(), "Claude Code-credentials-".len() + 8);
        assert_eq!(
            keychain_services(&expand("~/.claude"))[0],
            "Claude Code-credentials"
        );
        let source = AccountSource::Directory(dir.clone());
        assert_eq!(source.claude_token().await.unwrap(), "file-secret");
        crate::keychain::set_test_entry(
            &services[0],
            &keychain_account(),
            Some(&login("keychain-secret")),
        );
        assert_eq!(source.claude_token().await.unwrap(), "keychain-secret");
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer keychain-secret".parse().unwrap());
        assert!(c.resolve(&h).await.unwrap().account().matched_login);
        h.insert("authorization", "Bearer file-secret".parse().unwrap());
        assert_eq!(c.resolve(&h).await.err().unwrap().status, 401);
        assert!(
            c.resolve_refresh("keychain-secret-refresh", None)
                .await
                .is_ok()
        );
        assert!(
            c.resolve_refresh("file-secret-refresh", None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unreadable_keychain_falls_back_to_the_credentials_file() {
        let temp = tempfile::tempdir().unwrap();
        let source = AccountSource::Directory(temp.path().to_path_buf());
        crate::keychain::set_test_entry(
            &keychain_services(temp.path())[0],
            &keychain_account(),
            None,
        );
        assert!(source.claude_token().await.is_err());
        std::fs::write(
            temp.path().join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"file-secret"}}"#,
        )
        .unwrap();
        assert_eq!(source.claude_token().await.unwrap(), "file-secret");
    }

    #[tokio::test]
    async fn fallbacks_require_valid_auth_and_preserve_header_type_and_betas() {
        let c = config("claude:\n  account_auth_file_only: false\n  routing:\n    account_fallback: none\n    fallback: none\n").claude;
        for bearer in [false, true] {
            let mut h = HeaderMap::new();
            let name = if bearer { "authorization" } else { "x-api-key" };
            h.insert(
                name,
                if bearer {
                    "Bearer model-secret"
                } else {
                    "model-secret"
                }
                .parse()
                .unwrap(),
            );
            let r = c.resolve(&h).await.unwrap();
            // A Bearer token takes the account fallback, a key the key's.
            assert!(match &r {
                ClaudeRoute::Account(route) => bearer && !route.matched_login,
                ClaudeRoute::Api(_) => !bearer,
            });
            let mut forwarded = crate::server::filtered_headers(&h);
            forwarded.insert("anthropic-beta", "custom-beta".parse().unwrap());
            r.headers(&mut forwarded).unwrap();
            assert_eq!(forwarded[name], h[name]);
            assert_eq!(forwarded["anthropic-version"], "2023-06-01");
            assert_eq!(
                forwarded["anthropic-beta"],
                if bearer {
                    "custom-beta,oauth-2025-04-20"
                } else {
                    "custom-beta"
                }
            );
            r.headers(&mut forwarded).unwrap();
            assert_eq!(
                forwarded["anthropic-beta"]
                    .to_str()
                    .unwrap()
                    .matches("oauth-2025-04-20")
                    .count(),
                usize::from(bearer)
            );
        }
        for value in ["", "Basic abc", "Bearer ", "Bearer two tokens"] {
            let mut h = HeaderMap::new();
            h.insert("authorization", value.parse().unwrap());
            assert_eq!(c.resolve(&h).await.err().unwrap().status, 401);
        }
        assert_eq!(
            c.resolve(&HeaderMap::new()).await.err().unwrap().status,
            401
        );
    }

    #[tokio::test]
    async fn named_settings_route_uses_file_credentials_and_upstream_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api.json");
        for selector in ["api", "api.json"] {
            let c = config(&format!(
                "claude:\n  config_dirs: [{}]\n  routing:\n    api_key:\n      {selector}: none\n",
                serde_json::to_string(dir.path()).unwrap()
            ))
            .claude;
            for (field, key) in [
                ("ANTHROPIC_API_KEY", "first-key"),
                ("ANTHROPIC_AUTH_TOKEN", "rotated-key"),
            ] {
                std::fs::write(&path, format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"https://provider.invalid/api","{field}":"{key}"}}}}"#)).unwrap();
                c.check_credentials().await.unwrap();
                for header in ["x-api-key", "authorization"] {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        header,
                        (if header == "authorization" {
                            format!("Bearer {key}")
                        } else {
                            key.into()
                        })
                        .parse()
                        .unwrap(),
                    );
                    let route = c.resolve(&headers).await.unwrap();
                    let api = route.clone().api();
                    assert_eq!(api.selector, selector);
                    assert_eq!(api.proxy.label(), "none");
                    assert_eq!(api.upstream, "https://provider.invalid/api");
                    assert!(api.custom_upstream);
                    assert_eq!(
                        route.url("/v1/messages").unwrap().as_str(),
                        "https://provider.invalid/api/v1/messages"
                    );
                }
            }
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", "first-key".parse().unwrap());
            assert!(c.resolve(&headers).await.is_err());
            std::fs::write(&path, "broken").unwrap();
            assert!(c.check_credentials().await.is_err());
            assert!(c.resolve(&headers).await.is_err());
        }
    }

    #[test]
    fn configuration_validates_sources() {
        for extra in [
            "codex:\n  routing:\n      api_key:\n        BAD-NAME: none",
            "codex:\n  routing:\n      account_fallback: []",
            "codex:\n  routing:\n      fallback: absent",
            "codex:\n  base_url: http://api.anthropic.com",
            "auth_env: 'not a name'\n  routing:\n    account: {default: none}",
            "accounts: {a: {auth_env: TOKEN}}\n  routing:\n    account: {a: none}",
            "config_dirs: []\n  routing:\n    account: {default: none}",
        ] {
            assert!(
                Config::parse(&format!(
                    "listen_port: 7889\nrequest_timeout_seconds: 3\nclaude:\n  {extra}\n"
                ))
                .is_err(),
                "{extra}"
            );
        }
    }

    #[test]
    fn claude_has_one_base_and_rejects_split_bases() {
        let c = config("claude:\n  base_url: https://gateway.invalid/api\n  routing:\n    account_fallback: none\n    fallback: none\n").claude;
        assert_eq!(
            c.url("/v1/messages?beta=true").unwrap().as_str(),
            "https://gateway.invalid/api/v1/messages?beta=true"
        );
        assert!(Config::parse("listen_port: 8787\nrequest_timeout_seconds: 3\nclaude:\n  base_url:\n    account: https://account.invalid\n    api_key: https://keys.invalid\n").is_err());
    }

    #[test]
    fn explicit_api_upstreams_use_the_declared_route_and_keep_api_auth_separate_from_oauth() {
        let c = config("proxies:\n  selected: http://127.0.0.1:7893\nclaude:\n  routing:\n    api_key:\n      'https://182.92.106.196:6060': none\n      'https://gateway.invalid/api': selected\n      'https://gateway.invalid/api/specific': none\n").claude;
        for bearer in [false, true] {
            let mut headers = HeaderMap::new();
            headers.insert(
                if bearer { "authorization" } else { "x-api-key" },
                if bearer {
                    "Bearer api-secret"
                } else {
                    "api-secret"
                }
                .parse()
                .unwrap(),
            );
            for path in [
                "/https://182.92.106.196:6060/v1/models",
                "/anthropic/https://182.92.106.196:6060/v1/messages",
            ] {
                let target = crate::routing::target::Target::new("POST", path);
                let route = c
                    .explicit_api_route(&headers, target.rest())
                    .unwrap()
                    .unwrap();
                assert_eq!(route.proxy().label(), "none");
                assert!(matches!(route, ClaudeRoute::Api(_)));
                let mut forwarded = crate::server::filtered_headers(&headers);
                route.headers(&mut forwarded).unwrap();
                assert!(!forwarded.contains_key("anthropic-beta"));
                assert_eq!(
                    forwarded[if bearer { "authorization" } else { "x-api-key" }],
                    headers[if bearer { "authorization" } else { "x-api-key" }]
                );
            }
            assert_eq!(
                c.explicit_api_route(
                    &headers,
                    "/https://gateway.invalid/api/specific/v1/messages"
                )
                .unwrap()
                .unwrap()
                .proxy()
                .label(),
                "none"
            );
            assert_eq!(
                c.explicit_api_route(&headers, "/https://gateway.invalid/api/v1/messages")
                    .unwrap()
                    .unwrap()
                    .proxy()
                    .label(),
                "selected"
            );
            for path in [
                "/https://182.92.106.196:6061/v1/messages",
                "/https://evil.invalid/v1/messages",
                "/https://gateway.invalid/api-evil/v1/messages",
            ] {
                assert!(c.explicit_api_route(&headers, path).unwrap().is_none());
            }
            assert!(
                c.explicit_api_route(&headers, "/https://182.92.106.196:6060/%2e%2e/secret")
                    .is_err()
            );
        }
        assert_eq!(
            c.explicit_api_route(
                &HeaderMap::new(),
                "/https://182.92.106.196:6060/v1/messages"
            )
            .err()
            .unwrap()
            .status,
            401
        );
    }

    #[tokio::test]
    async fn credential_check_accepts_saved_account_requiring_profile_probe() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join(".credentials.json");
        std::fs::write(
            &credentials,
            r#"{"claudeAiOauth":{"accessToken":"saved-secret"}}"#,
        )
        .unwrap();
        let mut c = config(&format!("claude:\n  config_dirs: [{}]\n  routing:\n    account:\n      remote@example.invalid: none\n    account_probe: none\n", serde_json::to_string(dir.path()).unwrap())).claude;
        c.check_credentials().await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer saved-secret".parse().unwrap());
        assert!(c.resolve(&headers).await.unwrap().account().needs_profile);
        c.routing.account_probe = None;
        assert!(c.check_credentials().await.is_err());
        c.routing.account_probe = Some(Choice::direct());
        std::fs::write(
            dir.path().join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"other-id","emailAddress":"other@example.invalid"}}"#,
        )
        .unwrap();
        c.check_credentials().await.unwrap();
        assert!(c.resolve(&headers).await.unwrap().account().needs_profile);
        std::fs::remove_file(dir.path().join(".claude.json")).unwrap();
        std::fs::write(&credentials, "{}").unwrap();
        assert!(c.check_credentials().await.is_err());
    }

    #[tokio::test]
    async fn file_only_identity_uses_local_metadata_and_reloads_without_leaking_to_other_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join(".credentials.json");
        let metadata = dir.path().join(".claude.json");
        std::fs::write(
            &credentials,
            r#"{"claudeAiOauth":{"accessToken":"saved-secret"}}"#,
        )
        .unwrap();
        std::fs::write(&metadata, r#"{"oauthAccount":{"accountUuid":"local-id","emailAddress":"local@example.invalid","displayName":"Local"}}"#).unwrap();
        let mut c = config(&format!("claude:\n  config_dirs: [{}]\n  auth_file: .credentials.json\n  routing:\n    account:\n      local-id: none\n      local@example.invalid: none\n    account_fallback: none\n", serde_json::to_string(&dir.path()).unwrap())).claude;
        c.routing
            .account
            .insert("local-id".into(), Choice::One("uuid-route".into()));
        c.routing.account.insert(
            "local@example.invalid".into(),
            Choice::One("email-route".into()),
        );
        c.routing.account_fallback = Some(Choice::One("bootstrap".into()));
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer saved-secret".parse().unwrap());
        let route = c.resolve(&headers).await.unwrap().account();
        assert_eq!(route.proxy.label(), "uuid-route");
        assert_eq!(route.identity.unwrap().account_id, "local-id");
        assert!(!route.needs_profile);
        c.routing.account.remove("local-id");
        assert_eq!(
            c.resolve(&headers).await.unwrap().proxy().label(),
            "email-route"
        );
        std::fs::write(
            &metadata,
            r#"{"oauthAccount":{"accountUuid":"new-id","emailAddress":"new@example.invalid"}}"#,
        )
        .unwrap();
        assert_eq!(
            c.resolve(&headers)
                .await
                .unwrap()
                .account()
                .identity
                .unwrap()
                .account_id,
            "new-id"
        );
        headers.insert("authorization", "Bearer other-secret".parse().unwrap());
        assert_eq!(c.resolve(&headers).await.err().unwrap().status, 401);
        c.account_auth_file_only = false;
        let route = c.resolve(&headers).await.unwrap().account();
        assert!(route.identity.is_none());
        assert!(route.needs_profile);
        assert_eq!(route.proxy.label(), "bootstrap");
        c.routing.account_fallback = None;
        assert_eq!(c.resolve(&headers).await.err().unwrap().status, 502);
        std::fs::remove_file(&credentials).unwrap();
        c.check_credentials().await.unwrap();
        c.account_auth_file_only = true;
        assert!(c.check_credentials().await.is_err());
    }
}
