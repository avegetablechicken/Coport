# Connecting clients

## Connect Codex

Top-level Codex settings (before any TOML table):

```toml
openai_base_url = "http://127.0.0.1:7889/v1"
chatgpt_base_url = "https://127.0.0.1:7889/backend-api"
```

The first setting controls model requests; the second independently controls
ChatGPT backend requests. Codex only adds `/backend-api` automatically for
recognized official hostnames, so include it for a loopback URL. Restart Codex
after editing. HTTP/SSE and HTTP/1.1 WebSocket upgrades use the same credential
and upstream routes.

Signed in with ChatGPT, Codex 0.156 and later refuse a plain-HTTP
`chatgpt_base_url` ("workspace backend must use an HTTPS origin without
credentials"); `openai_base_url` may stay HTTP. The listening port therefore
also accepts TLS: a connection that starts with a TLS handshake is decrypted,
anything else is served as plain HTTP. On first start coport creates a private
CA in `tls/` next to the configuration file (`tls/ca.pem`, with an owner-only
`tls/ca-key.pem`) and issues a certificate for `127.0.0.1` and `localhost`
from it on every start. Point Codex at that CA in the environment it starts
from; it is trusted in addition to the system roots. For the Linux service:

```sh
export CODEX_CA_CERTIFICATE="$HOME/.local/share/coport-rust/tls/ca.pem"
```

Use the `tls/ca.pem` beside your own configuration file; the GUI's setup
snippets show the exact path. Deleting `tls/` creates a new CA on the next
start.

A shell export does not reach the Codex desktop app. Both read `~/.codex/.env`,
but Codex ignores `CODEX_*` variables there; set `SSL_CERT_FILE` instead, which
Codex also adds to its system roots. Commands Codex runs do not inherit it under
`shell_environment_policy.inherit = "core"`:

```sh
echo "SSL_CERT_FILE=$HOME/.local/share/coport-rust/tls/ca.pem" >> ~/.codex/.env
```

Codex 0.160 TUIs attach to a shared managed app-server that reads `.env` only
when it starts, so run `codex app-server daemon restart` after changing it.

Alternatively, add the CA to the system trust store; Codex reads it, so neither
variable is needed. The CA carries critical name constraints permitting only
`localhost` and `127.0.0.1`, so it cannot vouch for any other host. On
Debian/Ubuntu:

```sh
sudo cp ~/.local/share/coport-rust/tls/ca.pem /usr/local/share/ca-certificates/coport.crt
sudo update-ca-certificates
```

On macOS, add it to the System keychain as a trusted root (the GUI's default
configuration lives in `~/Library/Application Support/io.github.coport.gui/`, the service's in
`~/Library/Application Support/coport-rust/`):

```sh
sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \
  "$HOME/Library/Application Support/io.github.coport.gui/tls/ca.pem"
security verify-cert -c "$HOME/Library/Application Support/io.github.coport.gui/tls/ca.pem"
```

The serving certificate is valid for one year from each start, within Apple's
825-day limit. Recreating `tls/` requires trusting the new CA again.

Each serving certificate carries a single name, chosen by SNI: `localhost`, or
`127.0.0.1` when the client sends none. BoringSSL clients, including Claude Code,
reject an IP name under the CA's IP constraint, so give them `localhost`, e.g.
`ANTHROPIC_BASE_URL=https://localhost:7889/anthropic`. Plain HTTP needs no CA.
Running Claude Code sessions apply `settings.json` changes immediately but keep the
CA list they loaded at startup, so restart sessions started before the CA was
trusted before switching them to HTTPS.

For matched ChatGPT credentials, `/responses`, `/v1/responses` and
`/backend-api/codex/responses` map to the same model endpoint. Official
`/backend-api/...` paths retain their full path, including plugin listing at
`/backend-api/ps/plugins/installed` and analytics events. The account endpoints
`/backend-api/wham/usage`, `/backend-api/wham/profiles/me` and
`/backend-api/wham/rate-limit-reset-credits` require GET, and
`/backend-api/wham/rate-limit-reset-credits/consume` requires POST; all need a
matched ChatGPT login. API Keys cannot read subscription limits or account
profiles, or consume reset credits.

For a matched ChatGPT login, the compatibility paths `/wham/usage` and
`/api/codex/usage` also take the account's route to `GET /backend-api/wham/usage`.

ChatGPT login refreshes can also use the saved account's proxy. Codex reads the
refresh URL from the environment rather than `config.toml`:

```sh
export CODEX_REFRESH_TOKEN_URL_OVERRIDE="http://127.0.0.1:7889/oauth/token"
```

`POST /oauth/token` (or `/https://auth.openai.com/oauth/token`) is forwarded to
`https://auth.openai.com/oauth/token`. The request has no Bearer token, so the
`refresh_token` in the JSON or form body selects the route, in order:

1. the Codex `auth.json` login whose `refresh_token` matches, by that account's
   proxy;
2. the account learned for its refresh token, routed as an unmatched access
   token is: by `codex.routing.account`, else `account_fallback`;
3. `account_fallback`.

A refresh token cannot be looked up upstream, so the proxy learns from each
successful token response it relays which account the new refresh token
belongs to: the ChatGPT account of its access or ID token, else the account of
the refresh token it replaced. A login renewed elsewhere, such as by an account
manager keeping logins outside `auth.json`, thus keeps its own route once one
renewal has passed through the proxy. Learned routes and `account_fallback`
apply only with `codex.account_auth_file_only: false`; otherwise unmatched
refresh tokens are rejected with 403 before any connection. Learned routes keep
only SHA-256 digests of refresh tokens, with the account ID and usernames, in
`codex-refresh-routes.json` beside the configuration (the desktop app's data
directory for `coportd`), and survive restarts. To read the response, the proxy
asks the token endpoint for an uncompressed body. The body is otherwise sent
unchanged and no credential is added; the refresh token is never logged.

The explicit upstream URL form also works, for example:
`http://127.0.0.1:7889/https://chatgpt.com/backend-api/codex/responses` or
`http://127.0.0.1:7889/https://provider.example.com/v1/responses`.
The HTTPS origin and API path must match the credential's configured upstream.
There is no arbitrary unauthenticated URL forwarding or `?base_url=` parameter.

### Codex API URL routes

`codex.routing.api_key` accepts upstream URLs as well as provider IDs and
environment variables:

```yaml
codex:
  routing:
    api_key:
      "provider.example.com/v1": [jp, us]
      "https://182.92.106.196:6060": none
```

Set the Codex client base URL to
`http://127.0.0.1:8787/codex/https://provider.example.com/v1`.
URL routes require a Bearer token, which the upstream validates; they do not
require a local provider credential source or a fallback. They preserve request
paths, queries, bodies and streaming responses. `--check` recognizes
URL selectors without looking them up as environment variables.

In routing keys, both `https://` and the API path may be omitted. A key such as
`api.example.com` defaults to HTTPS and matches every path on that origin;
`api.example.com/v1` is more specific and wins for `/v1` and `/v1/...`, but not
`/v1-other`. The longest matching path wins and the request path is not rewritten.
Ports still match exactly (omitted means 443). `//api.example.com/v1` is also
accepted. Equivalent spellings cannot be configured twice. Keys containing a
dot, colon or slash are interpreted as URL selectors; plain provider IDs and
environment-variable names remain credential selectors. Client base URLs still
use the explicit `http://127.0.0.1:8787/.../https://...` form.

Codex and Claude share the same origin/path matcher, public-IP validation, ordered
proxy selection and verified TLS transport for explicit URL routes. If both apps
configure matching URL routes, an unprefixed `/https://...` request returns 409;
use `/codex/https://...` or `/anthropic/https://...` to select the application.
A URL declared for only one app also works with the unprefixed form.

### OpenAI documentation MCP

```toml
[mcp_servers.openaiDeveloperDocs]
url = "http://127.0.0.1:7889/mcp/openaiDeveloperDocs"
enabled = true
```

No helper or per-session configuration is required. The destination is fixed to
`https://developers.openai.com/mcp`. A matching optional Bearer credential selects
the same route as model requests. Otherwise `codex.routing.mcp_fallback` applies;
with the URL-only configuration above, requests normally use that fallback.
Model tokens, account IDs, cookies and other private headers are not sent to the
public MCP upstream. MCP session/protocol headers, JSON and SSE are preserved.

## HTTP CONNECT and WebSocket

WebSocket clients use the same local paths, credentials and upstream routing as
HTTP requests, with `ws://` in place of the local `http://` URL. The proxy forwards
the handshake over HTTPS and, after a valid `101` response, relays frames in both
directions, including binary data, ping/pong, close frames, negotiated subprotocols
and extensions. Upstream handshake errors keep their HTTP status and body.

The listener answers CONNECT only for the API hosts it decrypts with proxy port
credential routing (below), and routes each request inside by credential. It never
tunnels a destination without reading its requests: every other CONNECT returns
403, and a top-level `connect` section is rejected as configuration.

### Credential routing on the proxy port

To route proxy-port clients by credential, as for base URL clients, enable
**Settings → Network → Proxy port credential routing** or set:

```yaml
connect_credential_routing: true # Default false; restart to apply.
```

CONNECT requests to the API hosts that the `codex`, `claude`, `antigravity` and `grok`
sections route by credential are then answered locally instead of tunnelled: the
client's TLS is terminated with a certificate from a second private CA,
`tls/proxy-ca.pem` (with an owner-only `tls/proxy-ca-key.pem`), and each request
inside is handled exactly like the explicit URL form `/anthropic/https://<host>/...` or
`/codex/https://<host>/...`. Account, API Key and URL routes, fallbacks, OAuth
refresh and WebSocket upgrades therefore select the outbound proxy as they do for
base URL clients, and unmatched credentials are rejected before any outbound
connection. These hosts are decrypted:

| Service | Hosts |
| --- | --- |
| Claude, with any account or non-URL API Key route or fallback | `claude.base_url` and `platform.claude.com` |
| Codex, with account routes, `account_fallback` or `fallback` | `codex.base_url.account` and `auth.openai.com` |
| Codex, with non-URL API Key routes or `fallback` | `codex.base_url.api_key` |
| Codex, for each named provider or its `env_key` selector | provider upstream hosts and ports from the configured Codex homes |
| Claude, for each named settings selector | the selected settings file's upstream host and port |
| Any, for each URL route | that route's host and port, including public IPv4 addresses |
| Antigravity, with account routes, `account_fallback` or `fallback` | `antigravity.base_url.account`, `daily-cloudcode-pa.googleapis.com`, `cloudcode-pa.googleapis.com`, `aicode.googleapis.com`, `oauth2.googleapis.com` and `www.googleapis.com` (account lookup and scope check), as `/antigravity/https://<host>/...` |
| Antigravity, with named API Key routes or `fallback` | `antigravity.base_url.api_key`, as `/antigravity/https://<host>/...` |
| Grok, with account routes, `account_fallback` or `fallback` | `grok.base_url.account`, `cli-chat-proxy.grok.com` and `auth.x.ai`, as `/grok/https://<host>/...` |
| Grok, with named API Key routes or `fallback` | `grok.base_url.api_key`, as `/grok/https://<host>/...` |

A host routed by more than one service uses the unprefixed `/https://` form and
its usual conflict rules. Destination discovery reads local provider/settings definitions
at startup without resolving credentials or contacting upstreams. Restart after changing those
upstream addresses. Unavailable definitions contribute no destinations; valid
definitions in other configured homes still apply. All other destinations are
denied. Requests inside a decrypted tunnel must target
its destination (origin-form, or absolute-form naming that host), and the client
must not name another host in SNI (IP clients normally omit SNI).

The proxy CA is separate from the loopback CA and carries critical name
constraints permitting only the decrypted hostnames and exact IP addresses, so
trusting it does not cover loopback or any other site. Constraints bind only the
name types they list, so without a decrypted IP address every IP address is
excluded, and without a decrypted hostname only the reserved `invalid` domain is
permitted. A stored CA is never replaced automatically, since clients trust it.
Hosts a later configuration adds outside its constraints are not decrypted:
their CONNECT is refused with that reason, while base URLs and the hosts the CA
covers keep working. The GUI warns on the Proxy card and offers **Replace &
Trust**, which adds a new CA covering every host to your trust store (macOS asks
for your login password, Windows shows a security warning; on Linux trust it
yourself) before installing it, then restarts the proxy. On macOS the new CA is
installed only once macOS verifies a certificate it issued, offline, as clients
do; otherwise the current CA stays in use and the error is shown; **Keep Current CA**
reduces the warning to a note until the uncovered hosts change. The CLI prints
the same warning, and `coport --config <path> --replace-proxy-ca` replaces the
CA. A CA created before IP constraints is kept the same way and reported as not
limited to its hosts. A replaced certificate and its key are moved to
`tls/backup/` (for example `proxy-ca.<millis>-<id>.pem` with
`proxy-ca-key.<millis>-<id>.pem`), never overwritten; the loopback CA is kept
the same way. BoringSSL clients such
as Claude Code reject IP certificates under IP constraints, so they cannot use
the proxy port for an IP upstream; use its base URL instead. Point clients at
the CA rather than replacing their CA bundles:

```sh
export HTTPS_PROXY=http://127.0.0.1:8787
export NODE_EXTRA_CA_CERTS="$HOME/.local/share/coport-rust/tls/proxy-ca.pem" # Claude Code
export CODEX_CA_CERTIFICATE="$HOME/.local/share/coport-rust/tls/proxy-ca.pem" # Codex
```

Clients keep their original HTTPS API URLs. The GUI's setup snippets show the
exact path while the setting is on. Apps started from Finder
see no shell variables; for those, add the proxy CA to the trust store as for the
loopback CA above (its name constraints limit it to the decrypted hosts), then
restart the app. A client that does not trust it, or still trusts a replaced
proxy CA, refuses the handshake; the CONNECT is then logged with reason
`client_rejected_proxy_ca` and nothing is forwarded. A decrypted tunnel that
closes or times out without a valid request is logged as `request_rejected`
with its `client_connect` host. Like base URL connections, a decrypted
connection serves further requests after a forwarded response, so a client
reuses its tunnel instead of opening a CONNECT per request; it closes after 30
seconds without a new request, after a locally generated error response, or when
a response stream fails midway, so a truncated body is never taken as complete.
Request logs include `client_connect` with the decrypted host.

#### Per-tunnel probe proxy via proxy URL userinfo

When `account_auth_file_only: false` is set and a client sends an unknown
credential (such as a newly imported refresh token or an opaque Claude /
Antigravity access token) through the proxy port without configuring a global
`account_probe`, `account_fallback`, or `fallback`, the client may supply a
per-tunnel probe exit using standard HTTP proxy Basic authentication in its
proxy URL:

```text
http://probe=<proxy>@127.0.0.1:8787
```

`<proxy>` must name a configured entry in `proxies` (or `none`), with an empty
password (clients encode `probe=<proxy>:` in `CONNECT` `Proxy-Authorization:
Basic`). Coport enforces these boundaries:

- **Known accounts keep their routes.** A tunnel cannot replace the configured
  route of a saved login or an account identified by a JWT, a learned token,
  or a cached profile. For an unidentified saved login, the tunnel can help
  look up an access token the client presents only when no configured probe
  or fallback applies. A saved refresh token never lets the client choose
  the exit for the paired access token on disk or for the refresh itself.
- **Bootstrap and profile lookup only**: the tunnel probe exit is used only for
  unknown token refreshes (Codex, Claude, Antigravity, Grok) and unknown
  account lookups (Claude `/api/oauth/profile`, Antigravity
  `/oauth2/v2/userinfo`). Once the upstream response identifies the account,
  the actual API request and future renewals route strictly through
  `routing.account` (unmapped accounts are still rejected).
- **Respects `account_auth_file_only: true`**: when file-only mode is enabled,
  unmatched credentials remain rejected even with a valid `probe=<proxy>`.
- **Fails closed and strips headers**: invalid `Proxy-Authorization` values or
  non-empty passwords return `400`, unknown proxy names return `403`, raw
  header values are never logged, and `Proxy-Authorization` is never forwarded
  upstream.

Outbound HTTP and HTTPS proxies support Basic proxy authentication; SOCKS5
supports optional username/password authentication and resolves destination
hostnames remotely. HTTPS proxy certificates are verified using native system
trust.

CONNECT and upgraded WebSocket connections count toward the 128-connection
limit, close on service shutdown, and expire after `request_timeout_seconds`
without data progress in either direction. Active tunnels have no total lifetime
limit. Failure logs retain transferred byte counts and sanitized error side,
operation, and kind (without payloads or credentials). They preserve buffered
early data and TCP half-closes. This listener supports CONNECT authority-form and
API origin-form requests. While proxy port credential routing (below) is on,
absolute-form requests that name this listener on a loopback address are also
served, as proxy clients send for loopback base URLs (for example
`GET http://127.0.0.1:8787/backend-api/wham/usage`). The listener never forwards
plain HTTP to other hosts, and with that setting off every absolute-form target
returns 400.

## Connect Claude Code / Anthropic

Configure `claude.config_dirs` and `claude.routing` as shown in [Configuration](configuration.md), then set this
persistent environment entry in Claude Code's `~/.claude/settings.json` (merge
with existing settings):

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8787/anthropic"
  }
}
```

Use your configured `listen_port`. Start `claude` normally. Outbound proxies
belong in this service's YAML; no proxy environment variables are needed in the
Claude configuration. For a one-time invocation:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:8787/anthropic claude
```

The `/anthropic` prefix is removed before forwarding (`/claude` remains an alias).
Messages, token counting, model listing and other native API paths retain `/v1`
and query strings. Unprefixed `/v1/messages`, `/v1/messages/...`, and `/api/oauth/...`
also select Claude. Use `/anthropic/v1/models` for the ambiguous models path.
Explicit URLs must match either a declared API URL route or the default
`claude.base_url` origin and base path. See third-party routing below.

API credentials preserve the incoming `x-api-key` or `Authorization: Bearer ...`
header; subscription credentials use Bearer authentication. Requests containing both are rejected. Client
`anthropic-version`, beta flags, user agent, JSON and SSE are preserved.
Missing `anthropic-version` defaults to `2023-06-01`; OAuth account requests merge
`oauth-2025-04-20` into existing beta flags. Cookies, proxy credentials and
ChatGPT account headers are removed. Upstream errors and rate-limit headers pass
through unchanged. `GET /anthropic/api/oauth/usage` requires a matched local OAuth account or an
account identified by the profile API in `false` mode. API Keys cannot use it.

The OAuth client remains responsible for initiating refreshes and saving
new credentials. The proxy forwards refresh requests without changing credential
files or keychain entries; it does not implement login or
OpenAI-to-Anthropic conversion.
OAuth clients must still satisfy Anthropic's upstream client requirements.

### Claude OAuth usage and refresh

Clients can send `GET /anthropic/api/oauth/usage` with an OAuth Bearer token
and `anthropic-beta: oauth-2025-04-20`, and
`POST /anthropic/v1/oauth/token` with a JSON or form refresh payload containing
`refresh_token`. Usage goes to `claude.base_url` (default
`https://api.anthropic.com`); refresh always goes to
`https://platform.claude.com/v1/oauth/token`. JSON, status codes and `Retry-After`
are passed through. The refresh `client_id`, `scope` and token are unchanged;
no access token is injected.

A refresh token cannot query the profile API. Instead, the proxy learns from
each successful token response it relays which account the new refresh token
belongs to (the response's `account`, else the account of the refresh token it
replaced). A refresh is routed by, in order:

1. the account learned for its refresh token, routed as a looked-up access token
   is: by `claude.routing.account`, else `account_fallback`;
2. the saved Claude login of the configured directories whose
   `claudeAiOauth.refreshToken` matches, by that account's identity, label or
   fallback route (duplicate matches fail);
3. for a token known to neither, the profile lookup's route, `account_probe`
   (or `account_fallback` without one); its response teaches the account.

Learned routes and the probe apply only with
`claude.account_auth_file_only: false`. Learned routes keep only SHA-256 digests of
refresh and access tokens, with the account ID and email, in `claude-refresh-routes.json`
beside the configuration (the desktop app's data directory for `coportd`), and
survive restarts. To read the response, the proxy asks the token endpoint for
an uncompressed body. Access tokens learned from a relayed refresh route model
and usage requests directly to that account without a profile probe; unknown
access tokens still identify via the profile API before routing.

The unprefixed `/v1/oauth/token` and explicit
`/https://platform.claude.com/v1/oauth/token` paths are also supported, including
`/anthropic` and `/claude` prefixes. Give the local URL to clients whose token
URL can be set, such as account managers, or enable proxy port credential
routing before using the listener as an HTTP proxy.

Implementation references: Sub2api's [Anthropic forwarding](https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/service/gateway_anthropic_passthrough.go)
and [Claude header definitions](https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/pkg/claude/constants.go).

### Claude Code sign-in and renewal

Claude Code (checked with 2.1.326) has no setting for its token or profile URL,
and `ANTHROPIC_BASE_URL` does not cover them. It renews an expired login at
`https://platform.claude.com/v1/oauth/token` and reads the account from
`https://api.anthropic.com/api/oauth/profile` at start and after each renewal,
directly or through `HTTPS_PROXY`. Proxy variables set in `settings.json` also
reach the commands Claude Code runs, and the proxy port refuses hosts other than
routed APIs, so `git`, package managers and other network commands would fail.
Official plugin marketplace updates (`downloads.claude.ai`, then `github.com`)
carry no login and stay direct.

`CLAUDE_CODE_CUSTOM_OAUTH_URL` cannot point at Coport, because Claude Code
accepts only Anthropic's own endpoints there. With any other value in the
environment, Claude Code stops at start with `CLAUDE_CODE_CUSTOM_OAUTH_URL is
not an approved endpoint.`. With it in `settings.json`, sign-in, renewal and the
profile lookup fail without a connection. An expired login is then refused with
401 ("Please run /login") until another program renews the saved login; the
next request uses the renewed one.

### Third-party Claude APIs

A custom shell command or `claude --settings <file>` may load settings from any
path. This service does not assume a `profiles` directory and does not infer a
settings filename from an opaque token. Declare the third-party upstream directly:

```yaml
claude:
  base_url: "https://api.anthropic.com"
  config_dirs: ["~/.claude"] # Default when omitted.
  account_auth_file_only: true
  routing:
    account:
      "you@example.com": claude_official
    api_key:
      "https://182.92.106.196:6060": none
```

Point the third-party client's `ANTHROPIC_BASE_URL` to:

```text
http://127.0.0.1:8787/https://182.92.106.196:6060
```

`/anthropic/https://...` is also supported. The local listener uses **HTTP**;
the embedded upstream uses **HTTPS**. The URL route applies to Messages, token
counting, model discovery, and other paths under that configured base. The
longest matching base path wins; scheme, host, port and path boundaries must
match. Undeclared destinations cannot use another route. A configured public
IPv4 upstream is supported; private, loopback and link-local IPs are rejected.

These routes require one nonempty `Authorization: Bearer ...` or `x-api-key`
header. They select the proxy by the declared upstream; the upstream validates
the forwarded API credential. They are independent of `account_auth_file_only`
and require no account/API fallback. `none` explicitly selects direct access.
Requests and SSE pass through unchanged, with no OAuth conversion or model
rewriting. Environment-variable API selectors continue to match credentials
locally. Explicit URL routes need no token in this service's configuration.

A custom CA supplied to the Claude client does not automatically become trusted
by the proxy. Explicit API routes use native TLS for compatibility with Node/OpenSSL;
Codex providers with their own `base_url` count as explicit API routes; account routes, API Keys for
the default API base and default Claude routes retain rustls. Both verify certificates and
hostname/IP identity. On Linux, supply a self-signed API certificate through the
service's `SSL_CERT_FILE` CA bundle (include the system CAs), and restart. Other
platforms use their native certificate stores. Linux builds vendor OpenSSL and
require a C toolchain, make and Perl; no system libssl runtime is needed. No settings-directory discovery or disabled TLS verification is needed.

## Connect Antigravity

Antigravity (Google AI Pro) sends its model and agent requests to Google's
Cloud Code API (`daily-cloudcode-pa.googleapis.com`, falling back to
`cloudcode-pa.googleapis.com`) with the Google login's access token. Configure
an `antigravity` section as shown in [Configuration](configuration.md#antigravity),
then point the Antigravity CLI (`agy`) at the local listener:

```sh
CLOUD_CODE_URL=http://127.0.0.1:8787/antigravity \
USER_INFO_OVERRIDE_URL=http://127.0.0.1:8787/antigravity/https://www.googleapis.com/oauth2/v2/userinfo \
AICODE_ENDPOINT_URL=http://127.0.0.1:8787/antigravity/https://aicode.googleapis.com \
agy
```

or export the three variables from your shell profile; `agy` reads them only
from its environment.
Use your configured `listen_port`. The `/antigravity` prefix is removed before
forwarding to `antigravity.base_url.account`, so `/antigravity/v1internal:loadCodeAssist`
reaches `https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist` by
default. Explicit targets such as
`/antigravity/https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist`
may name only `base_url`, one of the two Cloud Code hosts, AI Code
(`aicode.googleapis.com`) or one of the two account endpoints below; any other
target is rejected before any outbound connection. Requests are plain HTTP/1.1 JSON and
server-sent events, forwarded unchanged except for hop-by-hop headers and
cookies. `agy` ignores `CLOUD_CODE_URL` while an enterprise gateway is
configured.

`POST` requests to `:generateContent` and `:streamGenerateContent` are model
calls: the request's model, the response's `modelVersion` and `responseId`, the
finish reason (`MAX_TOKENS` is recorded as incomplete) and the Gemini usage
appear in the request log and in Activity. As for OpenAI, input tokens are the
whole prompt (`promptTokenCount`, cached content included), cached input is
`cachedContentTokenCount`, and output adds `thoughtsTokenCount` to
`candidatesTokenCount`.

As it starts, `agy` also waits on two other Google endpoints with its login:
the account lookup of its eligibility check
(`https://www.googleapis.com/oauth2/v2/userinfo`, full URL in
`USER_INFO_OVERRIDE_URL`) and AI Code's feature flags
(`https://aicode.googleapis.com/v1alpha:fetchConfig`, base in
`AICODE_ENDPOINT_URL`). Where Google is unreachable directly, each stalls
until its connection times out, about 30 seconds, and a refused lookup ends
the session, so name both through Coport as above: they take the login's route
as its Cloud Code requests do. `AICODE_ENDPOINT_URL` also carries AI Code's
license and quota checks and its fallback model route, all served on that
host. On `www.googleapis.com` only the account lookup and `agy`'s scope check
(`/oauth2/v3/tokeninfo`, whose token is the `access_token` query parameter
rather than a header; a Bearer header naming another token is refused with
400) are served; any other path is rejected before any outbound connection.
The query is never logged.

`agy` has no setting for its token endpoint, which it must reach before any
request once its access token expires, even one to Coport. Its Cloud Code
client, which also renews the login, takes its proxy from `agy`'s own
`AGY_LLM_GATEWAY_PROXY_URL` (used without an enterprise gateway too) before
`HTTPS_PROXY`, and trusts the extra CA in `AGY_CA_CERT` (or
`AGY_LLM_GATEWAY_CA_CERT`). With [proxy port credential
routing](#credential-routing-on-the-proxy-port), point both at Coport so the
refresh takes the login's route, without `HTTPS_PROXY` reaching the commands
`agy` runs:

```sh
export AGY_LLM_GATEWAY_PROXY_URL=http://127.0.0.1:8787
export AGY_CA_CERT="<config dir>/tls/proxy-ca.pem"
```

The GUI's setup snippets show the exact path. Loopback URLs such as
`CLOUD_CODE_URL` stay direct. Neither variable is documented by Google, and
the names come from `agy` 1.5's enterprise gateway; check a token refresh in
Activity after upgrading `agy`. The proxy variable reaches every HTTP client
`agy` builds on its default transport, so its telemetry
(`play.googleapis.com/log`, about two uploads every five seconds), profile
picture (`lh3.googleusercontent.com`) and plugin marketplace
(`www.gstatic.com`) also arrive at the proxy port. They carry no login, so
Coport refuses them with 403, as any other host; Activity lists them, and
`agy` logs `Forbidden`, serves its cached marketplace and carries on. Voice
transcription dials `aicode.googleapis.com` over gRPC, which stays direct.

As for Codex and Claude, Antigravity's token refresh is routed by Coport when
it arrives through [the proxy port](#credential-routing-on-the-proxy-port) or at
the explicit URL `/antigravity/https://oauth2.googleapis.com/token`:

- Only `POST` with Antigravity's `client_id` and a `refresh_token` is served.
  The endpoint serves every Google client, so another client's token request
  (such as a `gcloud` started from an Antigravity terminal that inherited
  `HTTPS_PROXY`) is refused with 403 before any connection; run those clients
  without this proxy. A sign-in's code exchange has no `refresh_token` and is
  refused with 400, as for Codex and Claude, so sign in without the proxy port.
  Other paths on the host return 404.
- The saved login's refresh token takes its account's route (`default` until
  its email is known). With `antigravity.account_auth_file_only: false`, a
  refresh token learned earlier takes its account's route, else
  `account_fallback`, then `fallback`; otherwise any other refresh token is
  refused with 403.
- The response is relayed unchanged. Its ID token names the account, which is
  learned for the refresh token the request renewed, as Codex's learned refresh
  routes are, so later requests of that login need no account lookup. The new
  access token counts as that login until it expires, even if the client keeps
  it without saving it in Antigravity's credential store item.

Coport never refreshes or writes the Antigravity login itself.

With [proxy port credential routing](#credential-routing-on-the-proxy-port),
a client using the proxy port can also reach the account lookup and scope
check on `www.googleapis.com` and AI Code alongside Cloud Code and token
refresh. If the current proxy CA does not cover `www.googleapis.com` or
`aicode.googleapis.com`, choose **Replace & Trust** on the Proxy card, or keep
`USER_INFO_OVERRIDE_URL` and `AICODE_ENDPOINT_URL` above with the current CA.

### Gemini API keys

With `"modelProvider": "gemini"` in `~/.gemini/antigravity-cli/settings.json`
(or `agy --settings '{"modelProvider":"gemini"}'` for one session), `agy` skips
the Google login and sends Gemini API requests,
`POST <base>/v1beta/models/<model>:streamGenerateContent?alt=sse`, with
`GEMINI_API_KEY` in `x-goog-api-key` to `GOOGLE_GEMINI_BASE_URL`. `agy` reads
both from its environment only; `--settings` and `settings.json` accept neither.
As for Claude, a key is routed by name or by upstream URL.

**By name.** Name the variable that holds the key; the key it holds selects the
route. A relay is named in `GOOGLE_GEMINI_BASE_URL` itself, after Coport's
address, as Claude's `ANTHROPIC_BASE_URL` names one
(`http://127.0.0.1:8787/https://relay.example.com`); a request naming no
upstream goes to `base_url.api_key`, Google's Gemini API unless set, as Codex's
and Claude's base URLs name their official APIs:

```yaml
antigravity:
  routing:
    api_key:
      RELAY_GEMINI_KEY: jp
    # fallback: us # Any other key; omitted: rejected with 401.
```

```sh
# Through Coport to a Sub2api relay:
GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/antigravity/https://relay.example.com/antigravity \
GEMINI_API_KEY="$RELAY_GEMINI_KEY" agy
# Through Coport to Google's Gemini API:
GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/antigravity GEMINI_API_KEY="$RELAY_GEMINI_KEY" agy
```

Any variable name works, and several names may each select their own route.
As for Claude's environment selectors, each value is read from Coport's own
environment, else from your login shell (cached for 30 seconds), so a key
exported in your shell profile is found even by the desktop app. A key two
names hold is refused with 409. The upstream a request names is checked as a
URL route's is (public HTTPS, never a Cloud Code or Google token host) and
reached with the platform's TLS. A key only `fallback` carries, which any
client may send, reaches `base_url.api_key` alone; another upstream is rejected
before any connection. `agy` collapses the `//` of `GOOGLE_GEMINI_BASE_URL`
when it joins each request's path, so `/antigravity/https:/relay.example.com/…`
arrives; Coport puts the slash back, under `/antigravity/` only.

**By URL.** Declare the upstream itself:

```yaml
antigravity:
  routing:
    api_key:
      "relay.example.com/antigravity": jp
```

```sh
GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787/antigravity/https://relay.example.com/antigravity \
GEMINI_API_KEY=<key> agy
```

URL routes match as [Codex API URL routes](#codex-api-url-routes) do (scheme
and path optional, longest path wins, the path is not rewritten), take any key,
and take precedence over names; a target on any other host is rejected before
any outbound connection.

A Gemini API key is the request's `x-goog-api-key` or `key` query parameter, as
`agy` sends it; a URL route also takes `Authorization: Bearer`, which elsewhere
stays a Google login routed as above. More than one key is refused with 400. The
key is forwarded where it came, for the upstream to validate; Coport makes no
account lookup and stores nothing. Records name the route by its variable or
URL (`fallback` as `antigravity-api-key-fallback`), never the key (the query is
not logged), and model calls record Gemini usage as above. Neither form needs
`CLOUD_CODE_URL`, a saved login or an account route. With
[proxy port credential routing](#credential-routing-on-the-proxy-port),
`base_url.api_key` (with a name or `fallback`) and each URL route's host are
decrypted too, as `/antigravity/https://<host>/...`.

## Connect Grok Build

Grok Build (`grok`) sends a login's requests to its session API,
`cli-chat-proxy.grok.com`, and an API key's (`XAI_API_KEY`) to the xAI API. Add a
`grok` section as shown in [Configuration](configuration.md#grok), then point both
endpoints of `~/.grok/config.toml` (`$GROK_HOME/config.toml`) at the local
listener:

```toml
[endpoints]
cli_chat_proxy_base_url = "http://127.0.0.1:8787/grok/v1"
xai_api_base_url = "http://127.0.0.1:8787/grok/v1"
```

`GROK_CLI_CHAT_PROXY_BASE_URL` and `GROK_XAI_API_BASE_URL` set the same for one
session. Use your configured `listen_port`. The `/grok` prefix is removed and the
credential decides the upstream: a saved login's requests go to
`grok.base_url.account` (`/grok/v1/responses` reaches
`https://cli-chat-proxy.grok.com/v1/responses`), a named or `fallback` key's to
`grok.base_url.api_key`. Model, settings, billing and telemetry requests take the
same route; Responses and Chat Completions calls record their model and usage. An
explicit `/grok/https://<host>/...` target names the upstream: an xAI API host for
a login, also a named key's gateway, or a URL route's. Grok Build's WebSocket
connections, if any, are refused with 400.

A custom model in Grok Build's configuration may name a gateway through Coport in
the same way, with its own key:

```toml
[model."gateway-model"]
model = "grok-4.7"
base_url = "http://127.0.0.1:8787/grok/https://gateway.example.com/v1"
env_key = "GATEWAY_KEY"
```

with `GATEWAY_KEY: jp` (a named key) or `gateway.example.com/v1: jp` (a URL route)
under `grok.routing.api_key`. Records name the route by its variable or URL
(`fallback` as `grok-api-key-fallback`), and a login's by its account and route.
With [proxy port credential routing](#credential-routing-on-the-proxy-port), the
session API, `base_url.api_key` (with a name or `fallback`) and each URL route's
host are decrypted as `/grok/https://<host>/...`. Account routes also cover
`auth.x.ai` for client-initiated token renewal. The client saves the renewed login.

### Grok Build sign-in and renewal

Grok Build has no setting for its token endpoint, which it reaches directly
before a request once its access token expires, even one to Coport. It reads
the endpoint from its issuer's discovery document, and the issuer can be set.
With account routes, `account_fallback` or `fallback`, point it at Coport in
the same file:

```toml
[auth.oauth2]
issuer = "http://127.0.0.1:8787/grok/https://auth.x.ai"
```

`GROK_OAUTH2_ISSUER` sets the same for one session. Coport fetches
`/.well-known/openid-configuration` from xAI and returns it with its
`token_endpoint` and `device_authorization_endpoint` under this issuer; the
issuer and other endpoints stay xAI's. Renewals then arrive as
`POST /grok/https://auth.x.ai/oauth2/token` and take the login's route as on the
proxy port.

Grok Build files its login by issuer, so a login saved before the change is
not found under the new one: run `grok login --device-auth` once. A browser
sign-in fails with `InvalidIssuer`, because xAI's ID token names
`https://auth.x.ai`; a device sign-in does not check it. Coport forwards the
device code request (`/oauth2/device/code`) and its token polls (only Grok
Build's client ID, as a URL-encoded form). With no credential to route by, the
discovery document and device sign-in take the first saved login's account
route, else `default`, `account_fallback` or `fallback`, and are refused with
403 when none applies. A successful device sign-in's tokens are learned for
their account as a renewal's are. Coport finds the login under either issuer, so
`account_auth_file_only: true` keeps working. The browser still opens the
verification page directly.

Neither the issuer path nor the device flow is documented as a proxy interface
by xAI; check a renewal in Activity after upgrading Grok Build. Inside a
decrypted CONNECT to `auth.x.ai`, the document is returned unchanged.

## Grok subscription usage

Set `connect_credential_routing: true` in Coport and add a Grok route to the
same YAML file. This example sends subscription requests through an existing
outbound proxy named `us`. Use `none` for a direct outbound connection.
For clients whose logins are not in Grok Build's `auth.json`, turn off the
saved-login policy, which is on by default for every Grok endpoint:

```yaml
grok:
  account_auth_file_only: false
  routing:
    account_fallback: us
```

Apply the configuration and check the Proxy card. If the stored proxy CA
does not cover `auth.x.ai` and `cli-chat-proxy.grok.com`, use **Replace &
Trust**, then restart the client so it loads the updated trust. Configure the
client to use Coport's HTTP listening address (e.g. `http://127.0.0.1:8787`) as its proxy.

Clients can send Grok Build's form-encoded refresh grant to `POST /oauth2/token`
on `auth.x.ai`, and query usage and plan details with `GET /v1/billing?format=credits`
and `GET /v1/settings` on `cli-chat-proxy.grok.com`. Base URL clients may also
reach these paths under `/grok`. The client owns token renewal and saves the response.

A Grok Build login can take its own exit from the first request. For example,
with `ny2` declared under `proxies`:

```yaml
grok:
  base_url:
    account: "https://cli-chat-proxy.grok.com/v1"
    api_key: "https://api.x.ai/v1"
  account_auth_file_only: false
  routing:
    account:
      "subscriber@example.com": ny2
```

Coport looks for Grok Build's login in `grok.homes`, else at
`$GROK_HOME/auth.json`, or `~/.grok/auth.json` when `GROK_HOME` is unset, as
for its model requests. Set `auth_file` to override that path. A file that
cannot be read does not hide another's login, but a token no route can take is
then refused with 502. With `true`, the default, every token must match the
current saved login even when a fallback exists. With `false`, learned accounts
and configured fallbacks can also route requests. Renewals are learned either
way, so turning the policy off later finds the accounts renewed meanwhile.

`base_url.account` selects the upstream for billing and settings. Renewals
always go to `auth.x.ai/oauth2/token`. Named keys under `routing.api_key` use
`base_url.api_key` by default.

To select different exits per login, add `grok.routing.account` entries.
Selectors match the exact `user_id/team_id`, then `user_id`, then email.
Optionally set `grok.auth_file` to the Grok Build login file (usually
`~/.grok/auth.json`) to identify its access or refresh token on first use.
With `account_auth_file_only: false`, the first request of an unknown
login uses `account_fallback` or `fallback`. With neither configured, or with
the policy on, Coport rejects unknown accounts locally.
A successful renewal associates the returned token digests with the account
identified by xAI or by the matched login. Coport keeps these mappings in
`grok-token-routes.json` across restarts. For these subscription endpoints, identity comes from a saved login or a successful renewal.
