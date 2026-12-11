use super::*;

// Synthetic upstream.invalid stays on loopback; the client trusts only the
// generated proxy CA, which must vouch for the decrypted destination.
#[tokio::test]
async fn proxy_port_requests_are_routed_by_credential() {
    let mut fixture = fixture("http", "oauth_json").await;
    let port = fixture.addr.port();
    let dirs = tempfile::tempdir().unwrap();
    for label in ["a", "b"] {
        let home = dirs.path().join(label);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(".credentials.json"),
            json!({"claudeAiOauth":{"accessToken":format!("token-{label}")}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(".claude.json"),
            json!({"oauthAccount":{"accountUuid":label,"emailAddress":format!("{label}@example.invalid")}})
                .to_string(),
        )
        .unwrap();
    }
    let dir = |label: &str| serde_json::to_string(&dirs.path().join(label)).unwrap();
    let opaque = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let opaque_port = opaque.local_addr().unwrap().port();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  pa: http://a:x@127.0.0.1:{port}\n  pb: http://b:y@127.0.0.1:{port}\nclaude:\n  config_dirs: [{}, {}]\n  base_url: https://upstream.invalid\n  routing:\n    account:\n      a@example.invalid: pa\n      b@example.invalid: pb\n",
        dir("a"),
        dir("b")
    ))
    .await;
    for endpoint in ["a:x", "b:y"] {
        trust(
            &running,
            &fixture,
            &format!("http://{endpoint}@127.0.0.1:{port}"),
        );
    }
    let client = proxy_port_client(&running);
    for (token, authorization) in [("token-a", "YTp4"), ("token-b", "Yjp5")] {
        let response = client
            .get("https://upstream.invalid/api/oauth/usage?scope=all")
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: serde_json::Value =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(value["five_hour"]["utilization"], 42);
        let connect = fixture.requests.recv().await.unwrap();
        assert!(
            connect.starts_with("CONNECT upstream.invalid:443"),
            "{connect}"
        );
        assert!(
            connect.contains(&format!("Proxy-Authorization: Basic {authorization}")),
            "{connect}"
        );
        let request = fixture.requests.recv().await.unwrap();
        assert!(
            request.starts_with("GET /api/oauth/usage?scope=all "),
            "{request}"
        );
        assert!(request.contains(&format!("authorization: Bearer {token}")));
    }
    // An unmatched login is rejected locally, before any outbound connection.
    let response = client
        .get("https://upstream.invalid/v1/messages")
        .bearer_auth("token-unknown")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());
    // Other destinations are denied without being contacted.
    let opaque_destination = format!("127.0.0.1:{opaque_port}");
    for destination in ["other.invalid:443", opaque_destination.as_str()] {
        let mut socket = tokio::net::TcpStream::connect(running.url.trim_start_matches("http://"))
            .await
            .unwrap();
        socket
            .write_all(
                format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let head = read_response_head(&mut socket).await;
        assert!(head.starts_with("HTTP/1.1 403"), "{destination}: {head}");
    }
    assert!(fixture.requests.try_recv().is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), opaque.accept())
            .await
            .is_err()
    );
    // A denied destination is logged with the host the client asked for.
    let denied = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            if let Some(row) = raw
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|row| row["event"] == "request_rejected" && row["method"] == "CONNECT")
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(denied["destination"], "other.invalid:443");
    // Activity shows a CONNECT's target, not `/`.
    assert_eq!(denied["path"], "other.invalid:443");
}

// A client keeps its tunnel for the next request, as with any HTTP proxy.
#[tokio::test]
async fn a_decrypted_tunnel_serves_requests_one_after_another() {
    let mut fixture = fixture("http", "oauth_json").await;
    let endpoint = format!("http://127.0.0.1:{}", fixture.addr.port());
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[model_providers.ShareCoder]\nbase_url = 'https://upstream.invalid/v1'\nexperimental_bearer_token = 'fake-provider-secret'\n",
    )
    .unwrap();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  selected: {endpoint}\ncodex:\n  homes: [{}]\n  routing:\n    api_key: {{ShareCoder: selected}}\n",
        serde_json::to_string(home.path()).unwrap()
    ))
    .await;
    trust(&running, &fixture, &endpoint);
    let proxy = proxy_port_client(&running);
    for _ in 0..2 {
        let response = proxy
            .get("https://upstream.invalid/v1/models")
            .bearer_auth("fake-provider-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.text().await.unwrap();
        // Outbound, each request still takes its own route.
        assert!(
            fixture
                .requests
                .recv()
                .await
                .unwrap()
                .starts_with("CONNECT upstream.invalid:443")
        );
        assert!(
            fixture
                .requests
                .recv()
                .await
                .unwrap()
                .contains(" /v1/models ")
        );
    }
    let rows = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            let rows: Vec<serde_json::Value> = raw
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            if rows
                .iter()
                .filter(|row| row["event"] == "request_finished" && row["method"] == "GET")
                .count()
                == 2
            {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row["event"] == "request_received" && row["method"] == "CONNECT")
            .count(),
        1,
        "Both requests share one tunnel"
    );
    let connect = rows
        .iter()
        .find(|row| row["event"] == "request_finished" && row["method"] == "CONNECT")
        .unwrap();
    assert_eq!(connect["service"], "codex", "{connect}");
    assert_eq!(connect["provider"], "ShareCoder", "{connect}");
    assert_eq!(connect["proxy"], "selected", "{connect}");
    assert!(rows.iter().any(|row| row["event"] == "request_finished"
        && row["method"] == "GET"
        && row["credential_match"] == "configured"));
}

// Any local program may open a tunnel; one whose first request only a
// fallback carries is not taken as a configured client's.
#[tokio::test]
async fn a_tunnel_opened_for_a_fallback_request_has_no_app() {
    let mut fixture = fixture("direct", "oauth_json").await;
    let running = running(
        "connect_credential_routing: true\ncodex:\n  homes: []\n  routing:\n    fallback: none\n  base_url:\n    api_key: https://upstream.invalid/v1\n",
    )
    .await;
    trust(&running, &fixture, "none");
    let response = proxy_port_client(&running)
        .get("https://upstream.invalid/v1/models")
        .bearer_auth("unknown-client-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.text().await.unwrap();
    assert!(
        fixture
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /v1/models ")
    );
    let rows = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            let rows: Vec<serde_json::Value> = raw
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            if rows
                .iter()
                .any(|row| row["event"] == "request_finished" && row["method"] == "CONNECT")
            {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let request = rows
        .iter()
        .find(|row| row["event"] == "request_finished" && row["method"] == "GET")
        .unwrap();
    assert_eq!(request["service"], "codex", "{request}");
    assert_eq!(request["credential_match"], "unmatched", "{request}");
    let connect = rows
        .iter()
        .find(|row| row["event"] == "request_finished" && row["method"] == "CONNECT")
        .unwrap();
    assert!(connect.get("service").is_none(), "{connect}");
    assert!(connect.get("provider").is_none(), "{connect}");
}

#[tokio::test]
async fn decrypted_tunnels_only_serve_their_destination() {
    let running = running(
        "connect_credential_routing: true\nclaude:\n  base_url: https://upstream.invalid\n  routing:\n    account_fallback: none\n",
    )
    .await;
    use rustls::pki_types::pem::PemObject;
    let ca = running
        ._temp
        .path()
        .join("tls")
        .join(crate::local_tls::PROXY_CA_FILE);
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_file(ca).unwrap())
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ));
    for (request, status) in [
        (
            "CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n",
            "400",
        ),
        (
            "GET https://other.invalid/v1/models HTTP/1.1\r\nHost: other.invalid\r\n\r\n",
            "400",
        ),
        // Absolute-form naming the tunnel's own destination is routed as usual.
        (
            "GET https://upstream.invalid/v1/models HTTP/1.1\r\nHost: upstream.invalid\r\n\r\n",
            "401",
        ),
        // Local endpoints stay on the listener itself, not inside tunnels.
        (
            "GET /health HTTP/1.1\r\nHost: upstream.invalid\r\n\r\n",
            "401",
        ),
    ] {
        let mut socket = tokio::net::TcpStream::connect(running.url.trim_start_matches("http://"))
            .await
            .unwrap();
        socket
            .write_all(
                b"CONNECT upstream.invalid:443 HTTP/1.1\r\nHost: upstream.invalid:443\r\n\r\n",
            )
            .await
            .unwrap();
        assert!(
            read_response_head(&mut socket)
                .await
                .starts_with("HTTP/1.1 200")
        );
        let name = rustls::pki_types::ServerName::try_from("upstream.invalid").unwrap();
        let mut tls = connector.connect(name, socket).await.unwrap();
        tls.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ = tls.read_to_end(&mut response).await;
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{request}: {response}"
        );
    }
}

// Proxy clients with chatgpt_base_url on this listener send loopback
// base URLs through the proxy as absolute-form requests naming the listener.
// They are served only while the listener is used as a proxy port.
#[tokio::test]
async fn absolute_form_requests_are_served_only_for_this_proxy_port() {
    let routes = "claude:\n  routing:\n    account_fallback: none\n";
    for enabled in [true, false] {
        let running = running(&format!("connect_credential_routing: {enabled}\n{routes}")).await;
        let address = running.url.trim_start_matches("http://").to_owned();
        let port = address.rsplit(':').next().unwrap().to_owned();
        let served = |status: &'static str| if enabled { status } else { "400" };
        for (target, status) in [
            (format!("http://{address}/health"), served("200")),
            (format!("http://localhost:{port}/health"), served("200")),
            (
                format!("HTTP://127.0.0.1:{port}/backend-api/wham/usage"),
                served("401"),
            ),
            (
                format!("http://127.0.0.1:{port}/backend-api/wham/usage?x=1"),
                served("401"),
            ),
            ("http://example.invalid/health".to_owned(), "400"),
            ("http://127.0.0.1:9/health".to_owned(), "400"),
            (format!("http://user@127.0.0.1:{port}/health"), "400"),
        ] {
            let mut socket = tokio::net::TcpStream::connect(&address).await.unwrap();
            socket
                .write_all(format!("GET {target} HTTP/1.1\r\nHost: ignored\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let head = read_response_head(&mut socket).await;
            assert!(
                head.starts_with(&format!("HTTP/1.1 {status}")),
                "{enabled} {target}: {head}"
            );
        }
        // Origin-form base URL requests are unaffected by the setting.
        let response = http()
            .get(format!("{}/health", running.url))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
}

// Usage refresh: a reqwest client using this listener as its proxy
// (without a loopback exemption) and a loopback chatgpt_base_url sends an
// absolute-form request naming the listener; it reaches the account's exit.
#[tokio::test]
async fn proxy_clients_reach_the_account_exit_with_a_loopback_base_url() {
    let mut fixture = fixture("http", "oauth_json").await;
    let port = fixture.addr.port();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        r#"{"tokens":{"account_id":"acct-1","access_token":"access-secret","refresh_token":"refresh-secret"}}"#,
    )
    .unwrap();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  selected: http://a:x@127.0.0.1:{port}\ncodex:\n  homes: [{}]\n  base_url:\n    account: https://upstream.invalid/backend-api\n  routing:\n    account:\n      acct-1: selected\n",
        serde_json::to_string(&home.path()).unwrap()
    ))
    .await;
    trust(&running, &fixture, &format!("http://a:x@127.0.0.1:{port}"));
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&running.url).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let local = running.url.trim_start_matches("http://");
    let response = client
        .get(format!("http://{local}/backend-api/wham/usage"))
        .bearer_auth("access-secret")
        .header("ChatGPT-Account-Id", "acct-1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let value: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(value["five_hour"]["utilization"], 42);
    let connect = fixture.requests.recv().await.unwrap();
    assert!(
        connect.starts_with("CONNECT upstream.invalid:443"),
        "{connect}"
    );
    assert!(
        connect.contains("Proxy-Authorization: Basic YTp4"),
        "{connect}"
    );
    let request = fixture.requests.recv().await.unwrap();
    assert!(
        request.starts_with("GET /backend-api/wham/usage "),
        "{request}"
    );
    assert!(request.contains("authorization: Bearer access-secret"));
    assert!(request.contains("chatgpt-account-id: acct-1"));
    // The request log names the matched account and the exit it used.
    let finished = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            if let Some(row) = raw
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|row| {
                    row["event"] == "request_finished" && row["path"] == "/backend-api/wham/usage"
                })
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(finished["status"], "200");
    assert_eq!(finished["account_id"], "acct-1");
    assert_eq!(finished["proxy"], "selected");
    // Clients may try these paths when the primary account usage request fails.
    for fallback in ["/api/codex/usage", "/wham/usage"] {
        let url = format!("http://{local}{fallback}?x=a%2Fb");
        let response = client
            .get(&url)
            .bearer_auth("access-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            fixture
                .requests
                .recv()
                .await
                .unwrap()
                .starts_with("CONNECT upstream.invalid:443")
        );
        let request = fixture.requests.recv().await.unwrap();
        assert!(request.starts_with("GET /backend-api/wham/usage?x=a%2Fb "));
        assert!(request.contains("chatgpt-account-id: acct-1"));
        let denied = client
            .post(&url)
            .bearer_auth("access-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 405);
        assert!(fixture.requests.try_recv().is_err());
    }
}

// Claude usage through the proxy port before the proxy CA is
// trusted, or while it still trusts a replaced proxy CA of the same name: the
// client refuses the certificate and nothing is forwarded. Clients trust only
// the given root, never this machine's trust store.
#[tokio::test]
async fn clients_that_do_not_trust_the_proxy_ca_are_logged_as_such() {
    let unrelated = rcgen::generate_simple_self_signed(vec!["unrelated.invalid".into()])
        .unwrap()
        .cert
        .pem();
    let replaced = tempfile::tempdir().unwrap();
    crate::local_tls::proxy_acceptors(
        replaced.path(),
        &std::collections::BTreeSet::from(["upstream.invalid".to_owned()]),
    )
    .unwrap();
    let replaced =
        std::fs::read_to_string(replaced.path().join(crate::local_tls::PROXY_CA_FILE)).unwrap();
    for root in [unrelated, replaced] {
        let running = running(
            "connect_credential_routing: true\nclaude:\n  base_url: https://upstream.invalid\n  routing:\n    account_fallback: none\n",
        )
        .await;
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_pem(root.as_bytes()).unwrap())
            .proxy(reqwest::Proxy::https(&running.url).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let error = client
            .get("https://upstream.invalid/api/oauth/usage")
            .bearer_auth("token")
            .send()
            .await
            .unwrap_err();
        assert!(error.is_connect(), "{error:?}");
        let reason = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                running.server.logger.flush().unwrap();
                let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
                if let Some(row) = raw
                    .lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .find(|row| row["event"] == "request_failed" && row["method"] == "CONNECT")
                {
                    return row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(reason["reason"], "client_rejected_proxy_ca");
        // No request reached the tunnel, so nothing shows whose it was.
        assert!(reason.get("service").is_none(), "{reason}");
    }
}

// Hosts added after the proxy CA was trusted are not decrypted with a new CA;
// their CONNECT is refused with the reason, and nothing is forwarded.
#[tokio::test]
async fn connect_to_a_host_outside_the_stored_proxy_ca_explains_the_refusal() {
    let running = running_with_tls(
        "connect_credential_routing: true\nclaude:\n  base_url: https://upstream.invalid\n  routing:\n    account_fallback: none\n    api_key:\n      'https://182.92.106.196:6060': none\n",
        |tls| {
            crate::local_tls::proxy_acceptors(
                tls,
                &std::collections::BTreeSet::from([
                    "upstream.invalid".to_owned(),
                    "platform.claude.com".to_owned(),
                ]),
            )
            .unwrap();
        },
    )
    .await;
    for (authority, expected) in [
        ("182.92.106.196:6060", "HTTP/1.1 403"),
        ("upstream.invalid:443", "HTTP/1.1 200"),
    ] {
        let mut socket = tokio::net::TcpStream::connect(running.url.trim_start_matches("http://"))
            .await
            .unwrap();
        socket
            .write_all(
                format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let head = read_response_head(&mut socket).await;
        assert!(head.starts_with(expected), "{authority}: {head}");
    }
    let row = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            if let Some(row) = raw
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|row| row["event"] == "request_rejected" && row["method"] == "CONNECT")
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row["destination"], "182.92.106.196:6060");
    assert_eq!(
        row["reason"],
        "The proxy CA does not cover this destination; use its base URL or replace the CA."
    );
}

#[tokio::test]
async fn a_decrypted_tunnel_closed_without_a_request_is_logged() {
    use rustls::pki_types::pem::PemObject;
    let running = running(
        "connect_credential_routing: true\nclaude:\n  base_url: https://upstream.invalid\n  routing:\n    account_fallback: none\n",
    )
    .await;
    let ca = running
        ._temp
        .path()
        .join("tls")
        .join(crate::local_tls::PROXY_CA_FILE);
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_file(ca).unwrap())
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ));
    let mut socket = tokio::net::TcpStream::connect(running.url.trim_start_matches("http://"))
        .await
        .unwrap();
    socket
        .write_all(b"CONNECT upstream.invalid:443 HTTP/1.1\r\nHost: upstream.invalid:443\r\n\r\n")
        .await
        .unwrap();
    assert!(
        read_response_head(&mut socket)
            .await
            .starts_with("HTTP/1.1 200")
    );
    let name = rustls::pki_types::ServerName::try_from("upstream.invalid").unwrap();
    let mut tls = connector.connect(name, socket).await.unwrap();
    tls.shutdown().await.unwrap();
    let row = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            running.server.logger.flush().unwrap();
            let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
            if let Some(row) = raw
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|row| row["event"] == "request_rejected")
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row["client_connect"], "upstream.invalid");
    assert_eq!(row["status"], "400");
    assert_eq!(row["reason"], "Incomplete request headers.");
    // Without a routed request, nothing shows whose the tunnel was.
    let raw = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
    let connect = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|row| row["event"] == "request_finished" && row["method"] == "CONNECT")
        .unwrap();
    assert!(connect.get("service").is_none(), "{connect}");
    assert!(connect.get("account_id").is_none(), "{connect}");
    assert!(connect.get("provider").is_none(), "{connect}");
}

fn proxy_port_client_via(running: &Running, proxy_url: &str) -> reqwest::Client {
    let ca = std::fs::read(
        running
            ._temp
            .path()
            .join("tls")
            .join(crate::local_tls::PROXY_CA_FILE),
    )
    .unwrap();
    reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
        .proxy(reqwest::Proxy::https(proxy_url).unwrap())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn proxy_url_with_userinfo(running: &Running, userinfo: &str) -> String {
    let addr = running.url.trim_start_matches("http://");
    format!("http://{userinfo}@{addr}")
}

#[tokio::test]
async fn connect_probe_bootstraps_claude_refresh_and_never_overrides_known_routes() {
    let mut mapped = fixture("http", "oauth_json").await;
    let mut probe = fixture("http", "oauth_account").await;
    let mut other = fixture("http", "oauth_json").await;
    let mapped_url = format!("http://127.0.0.1:{}", mapped.addr.port());
    let probe_url = format!("http://127.0.0.1:{}", probe.addr.port());
    let other_url = format!("http://127.0.0.1:{}", other.addr.port());
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  pa: {mapped_url}\n  probe_it: {probe_url}\n  other: {other_url}\nclaude:\n  config_dirs: []\n  account_auth_file_only: false\n  routing:\n    account:\n      one@example.invalid: pa\n"
    ))
    .await;
    trust(&running, &mapped, &mapped_url);
    trust(&running, &probe, &probe_url);
    trust(&running, &other, &other_url);

    let plain = proxy_port_client(&running);
    let body = r#"{"grant_type":"refresh_token","refresh_token":"brand-new-refresh","client_id":"client"}"#;
    // Without probe userinfo, unknown refresh tokens stay rejected.
    let denied = plain
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    assert!(probe.requests.try_recv().is_err());

    // With standard proxy userinfo `probe=<name>` (no password), the unknown
    // refresh bootstraps through `probe_it` and learns both tokens' account.
    let probe_client = proxy_port_client_via(
        &running,
        &proxy_url_with_userinfo(&running, "probe=probe_it"),
    );
    let refreshed = probe_client
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), 200);
    let text = refreshed.text().await.unwrap();
    assert!(text.contains("learned-refresh"), "{text}");
    let connect = probe.requests.recv().await.unwrap();
    assert!(connect.starts_with("CONNECT platform.claude.com:443"));
    let request = probe.requests.recv().await.unwrap();
    assert!(request.starts_with("POST /v1/oauth/token "));
    assert!(!request.to_ascii_lowercase().contains("proxy-authorization"));

    // Subsequent usage and refresh on a plain tunnel (without probe) route via `pa`.
    let usage = plain
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth("new-access")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .unwrap();
    assert_eq!(usage.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT api.anthropic.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /api/oauth/usage ")
    );

    // Even if a client sends a different `probe=other:` for a known credential,
    // the configured account route `pa` wins and `other` is never contacted.
    let wrong_probe =
        proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=other:"));
    let next_refresh = wrong_probe
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"learned-refresh","client_id":"client"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(next_refresh.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT platform.claude.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /v1/oauth/token ")
    );
    assert!(other.requests.try_recv().is_err());
    assert!(probe.requests.try_recv().is_err());

    running.server.logger.flush().unwrap();
    let log = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
    assert!(log.contains("\"probe_proxy\":\"probe_it\""), "{log}");
    assert!(
        !log.contains("cHJvYmU9"),
        "raw basic auth must not be logged"
    );
}

#[tokio::test]
async fn connect_probe_resolves_unknown_claude_access_token_then_routes_to_mapped_account() {
    let mut mapped = fixture("http", "oauth_json").await;
    let mut probe = fixture("http", "oauth_json").await;
    let mapped_url = format!("http://127.0.0.1:{}", mapped.addr.port());
    let probe_url = format!("http://127.0.0.1:{}", probe.addr.port());
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  pa: {mapped_url}\n  probe_it: {probe_url}\nclaude:\n  config_dirs: []\n  account_auth_file_only: false\n  routing:\n    account:\n      remote@example.invalid: pa\n"
    ))
    .await;
    trust(&running, &mapped, &mapped_url);
    trust(&running, &probe, &probe_url);

    let probe_client = proxy_port_client_via(
        &running,
        &proxy_url_with_userinfo(&running, "probe=probe_it:"),
    );
    let response = probe_client
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth("unknown-claude-access")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // Profile lookup went through `probe_it`, actual usage went through `pa`.
    assert!(
        probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT api.anthropic.com:443")
    );
    assert!(
        probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /api/oauth/profile ")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT api.anthropic.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /api/oauth/usage ")
    );
    assert!(probe.requests.try_recv().is_err());

    // Subsequent request with the same token on a plain tunnel reuses the cached
    // identity and routes directly through `pa` without probing again.
    let plain = proxy_port_client(&running);
    let second = plain
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth("unknown-claude-access")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT api.anthropic.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /api/oauth/usage ")
    );
    assert!(probe.requests.try_recv().is_err());

    // An unknown access token whose profile resolves to an unmapped account
    // must NOT be routed through the tunnel probe proxy.
    let mut unmapped_probe = fixture("http", "oauth_json").await;
    let unmapped_probe_url = format!("http://127.0.0.1:{}", unmapped_probe.addr.port());
    let unmapped_running = super::running(&format!(
        "connect_credential_routing: true\nproxies:\n  probe_it: {unmapped_probe_url}\nclaude:\n  config_dirs: []\n  account_auth_file_only: false\n  routing:\n    account:\n      someone-else@example.invalid: probe_it\n"
    ))
    .await;
    trust(&unmapped_running, &unmapped_probe, &unmapped_probe_url);
    let unmapped_client = proxy_port_client_via(
        &unmapped_running,
        &proxy_url_with_userinfo(&unmapped_running, "probe=probe_it"),
    );
    let rejected = unmapped_client
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth("unmapped-claude-access")
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 502);
    // Only the profile lookup ran through `probe_it`; the usage call never left.
    assert!(
        unmapped_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT api.anthropic.com:443")
    );
    assert!(
        unmapped_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /api/oauth/profile ")
    );
    assert!(unmapped_probe.requests.try_recv().is_err());
}

#[tokio::test]
async fn connect_probe_bootstraps_codex_antigravity_and_grok_refreshes() {
    let mut mapped = fixture("http", "oauth_json").await;
    let mut codex_probe = fixture("http", "codex_oauth_account").await;
    let mut agy_probe = fixture("http", "google_token").await;
    let mut grok_probe = fixture("http", "grok").await;
    let mapped_url = format!("http://127.0.0.1:{}", mapped.addr.port());
    let codex_probe_url = format!("http://127.0.0.1:{}", codex_probe.addr.port());
    let agy_probe_url = format!("http://127.0.0.1:{}", agy_probe.addr.port());
    let grok_probe_url = format!("http://127.0.0.1:{}", grok_probe.addr.port());
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  pa: {mapped_url}\n  p_codex: {codex_probe_url}\n  p_agy: {agy_probe_url}\n  p_grok: {grok_probe_url}\ncodex:\n  homes: []\n  account_auth_file_only: false\n  routing:\n    account:\n      one@example.invalid: pa\nantigravity:\n  saved_login: false\n  account_auth_file_only: false\n  routing:\n    account:\n      remote@example.invalid: pa\ngrok:\n  homes: []\n  account_auth_file_only: false\n  routing:\n    account:\n      alice/team: pa\n"
    ))
    .await;
    trust(&running, &mapped, &mapped_url);
    trust(&running, &codex_probe, &codex_probe_url);
    trust(&running, &agy_probe, &agy_probe_url);
    trust(&running, &grok_probe, &grok_probe_url);

    let plain = proxy_port_client(&running);

    // 1. Codex unknown refresh bootstraps via `p_codex`, then learned token uses `pa`.
    let codex_client = proxy_port_client_via(
        &running,
        &proxy_url_with_userinfo(&running, "probe=p_codex:"),
    );
    let resp = codex_client
        .post("https://auth.openai.com/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"codex-new"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap();
    assert!(
        codex_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT auth.openai.com:443")
    );
    assert!(
        codex_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /oauth/token ")
    );
    let resp = plain
        .post("https://auth.openai.com/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"learned-refresh"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT auth.openai.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /oauth/token ")
    );

    // 2. Antigravity unknown refresh bootstraps via `p_agy`, then learned refresh uses `pa`.
    let agy_client =
        proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=p_agy:"));
    let agy_form = format!(
        "client_id={}&grant_type=refresh_token&refresh_token=agy-new",
        crate::antigravity::TEST_CLIENT_ID
    );
    let resp = agy_client
        .post("https://oauth2.googleapis.com/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(agy_form.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap();
    assert!(
        agy_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT oauth2.googleapis.com:443")
    );
    assert!(
        agy_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /token ")
    );
    let resp = plain
        .post("https://oauth2.googleapis.com/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(agy_form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT oauth2.googleapis.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /token ")
    );

    // Antigravity unknown access token: userinfo lookup goes through `p_agy`,
    // actual Cloud Code request goes through `pa`, and a second plain request
    // reuses the cached identity without probing again.
    let resp = agy_client
        .post("https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist")
        .bearer_auth("unknown-agy-access")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        agy_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT www.googleapis.com:443")
    );
    assert!(
        agy_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /oauth2/v2/userinfo ")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT daily-cloudcode-pa.googleapis.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /v1internal:loadCodeAssist ")
    );
    assert!(agy_probe.requests.try_recv().is_err());
    let second = plain
        .post("https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist")
        .bearer_auth("unknown-agy-access")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT daily-cloudcode-pa.googleapis.com:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /v1internal:loadCodeAssist ")
    );
    assert!(agy_probe.requests.try_recv().is_err());

    // 3. Grok unknown refresh bootstraps via `p_grok`, then learned token uses `pa`;
    //    unknown Grok usage access tokens stay rejected even with `probe=p_grok`.
    let grok_client = proxy_port_client_via(
        &running,
        &proxy_url_with_userinfo(&running, "probe=p_grok:"),
    );
    let denied_usage = grok_client
        .get("https://cli-chat-proxy.grok.com/v1/billing?format=credits")
        .bearer_auth("unknown-grok-access")
        .send()
        .await
        .unwrap();
    assert_eq!(denied_usage.status(), 403);
    assert!(grok_probe.requests.try_recv().is_err());

    let grok_form = format!(
        "client_id={}&grant_type=refresh_token&refresh_token=grok-new",
        crate::grok::CLIENT_ID
    );
    let resp = grok_client
        .post("https://auth.x.ai/oauth2/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(grok_form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.text().await.unwrap();
    assert!(
        grok_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT auth.x.ai:443")
    );
    assert!(
        grok_probe
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /oauth2/token ")
    );
    let resp = plain
        .post("https://auth.x.ai/oauth2/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "client_id={}&grant_type=refresh_token&refresh_token=issued-refresh",
            crate::grok::CLIENT_ID
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("CONNECT auth.x.ai:443")
    );
    assert!(
        mapped
            .requests
            .recv()
            .await
            .unwrap()
            .starts_with("POST /oauth2/token ")
    );
}

#[tokio::test]
async fn connect_probe_fails_closed_on_invalid_headers_and_respects_file_only() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut probe = fixture("http", "oauth_account").await;
    let probe_url = format!("http://127.0.0.1:{}", probe.addr.port());
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"saved-access","refreshToken":"saved-refresh"}}"#,
    )
    .unwrap();
    std::fs::write(
        home.path().join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"acct-1","emailAddress":"one@example.invalid"}}"#,
    )
    .unwrap();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  it: {probe_url}\nclaude:\n  config_dirs: [{}]\n  account_auth_file_only: true\n  routing:\n    account:\n      one@example.invalid: it\n",
        serde_json::to_string(home.path()).unwrap()
    ))
    .await;
    trust(&running, &probe, &probe_url);

    let send_connect = |extra_headers: &str| {
        let addr = running.url.trim_start_matches("http://").to_owned();
        let request = format!(
            "CONNECT platform.claude.com:443 HTTP/1.1\r\nHost: platform.claude.com:443\r\n{extra_headers}\r\n"
        );
        async move {
            let mut socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            read_response_head(&mut socket).await
        }
    };

    let cases = [
        (
            "Proxy-Authorization: Bearer secret-bearer\r\n".to_owned(),
            "HTTP/1.1 400",
        ),
        (
            "Proxy-Authorization: Basic !!!not-base64!!!\r\n".to_owned(),
            "HTTP/1.1 400",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("nocolon")
            ),
            "HTTP/1.1 400",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("probe=it:secret-password")
            ),
            "HTTP/1.1 400",
        ),
        (
            format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode("it:")),
            "HTTP/1.1 400",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("probe=:")
            ),
            "HTTP/1.1 400",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\nProxy-Authorization: Basic {}\r\n",
                STANDARD.encode("probe=it:"),
                STANDARD.encode("probe=it:")
            ),
            "HTTP/1.1 400",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("probe=nonexistent-secret:")
            ),
            "HTTP/1.1 403",
        ),
        (
            format!(
                "Proxy-Authorization: Basic {}\r\n",
                STANDARD.encode("probe=none:")
            ),
            "HTTP/1.1 200",
        ),
        (
            format!(
                "Proxy-Authorization: basic {}\r\n",
                STANDARD.encode("probe=it:")
            ),
            "HTTP/1.1 200",
        ),
    ];
    for (header, expected) in cases {
        let head = send_connect(&header).await;
        assert!(head.starts_with(expected), "{header:?} -> {head}");
        assert!(!head.contains("secret-password"));
        assert!(!head.contains("nonexistent-secret"));
    }

    // With `account_auth_file_only: true`, a valid `probe=it:` still cannot
    // bootstrap unknown refresh tokens or access tokens.
    let probe_client =
        proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=it:"));
    let refresh = probe_client
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"unknown-refresh","client_id":"c"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(refresh.status(), 403);
    let access = probe_client
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth("unknown-access")
        .send()
        .await
        .unwrap();
    assert_eq!(access.status(), 401);
    assert!(probe.requests.try_recv().is_err());

    running.server.logger.flush().unwrap();
    let log = std::fs::read_to_string(running._temp.path().join("proxy.log")).unwrap();
    for secret in ["secret-bearer", "secret-password", "nonexistent-secret"] {
        assert!(!log.contains(secret), "secret {secret} leaked to log");
    }
}

#[tokio::test]
async fn connect_probe_cannot_redirect_a_saved_antigravity_refresh_after_a_401() {
    let _login = crate::antigravity::TEST_LOGIN.lock().await;
    crate::antigravity::set_test_login(crate::antigravity::TEST_SAVED_TOKEN, "saved-refresh");
    let mut fixed = fixture("http", "status_401").await;
    let mut other = fixture("http", "status_401").await;
    let fixed_url = format!("http://{}", fixed.addr);
    let other_url = format!("http://{}", other.addr);
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  fixed: {fixed_url}\n  other: {other_url}\nantigravity:\n  account_auth_file_only: false\n  routing:\n    account_probe: fixed\n    account:\n      remote@example.invalid: fixed\n"
    )).await;
    trust(&running, &fixed, &fixed_url);
    trust(&running, &other, &other_url);
    let client = proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=other"));
    let response = client
        .post("https://oauth2.googleapis.com/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "client_id={}&grant_type=refresh_token&refresh_token=saved-refresh",
            crate::antigravity::TEST_CLIENT_ID
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    // Both the lookup and the refresh must use the configured probe.
    assert!(other.requests.try_recv().is_err());
    let requests = take_requests(&mut fixed);
    assert!(
        requests
            .iter()
            .any(|s| s.starts_with("GET /oauth2/v2/userinfo "))
    );
    assert!(requests.iter().any(|s| s.starts_with("POST /token ")));
}

#[tokio::test]
async fn connect_probe_cannot_redirect_the_lookup_for_a_saved_claude_refresh() {
    let mut fixed = fixture("http", "oauth_json").await;
    let mut other = fixture("http", "oauth_json").await;
    let fixed_url = format!("http://{}", fixed.addr);
    let other_url = format!("http://{}", other.addr);
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"saved-access","refreshToken":"saved-refresh"}}"#,
    )
    .unwrap();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  fixed: {fixed_url}\n  other: {other_url}\nclaude:\n  config_dirs: [{}]\n  account_auth_file_only: false\n  routing:\n    account_probe: fixed\n    account:\n      remote@example.invalid: fixed\n",
        serde_json::to_string(home.path()).unwrap()
    )).await;
    trust(&running, &fixed, &fixed_url);
    trust(&running, &other, &other_url);
    let client = proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=other"));
    let response = client
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"saved-refresh","client_id":"client"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(other.requests.try_recv().is_err());
    let requests = take_requests(&mut fixed);
    assert!(
        requests
            .iter()
            .any(|s| s.starts_with("GET /api/oauth/profile "))
    );
    assert!(
        requests
            .iter()
            .any(|s| s.starts_with("POST /v1/oauth/token "))
    );
}

#[tokio::test]
async fn connect_probe_remembers_a_saved_claude_login_on_plain_tunnels() {
    let mut mapped = fixture("http", "oauth_json").await;
    let mut probe = fixture("http", "oauth_json").await;
    let mapped_url = format!("http://{}", mapped.addr);
    let probe_url = format!("http://{}", probe.addr);
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"saved-access","refreshToken":"saved-refresh"}}"#,
    )
    .unwrap();
    let running = running(&format!(
        "connect_credential_routing: true\nproxies:\n  mapped: {mapped_url}\n  lookup: {probe_url}\nclaude:\n  config_dirs: [{}]\n  account_auth_file_only: false\n  routing:\n    account:\n      remote@example.invalid: mapped\n",
        serde_json::to_string(home.path()).unwrap()
    )).await;
    trust(&running, &mapped, &mapped_url);
    trust(&running, &probe, &probe_url);
    let first = proxy_port_client_via(&running, &proxy_url_with_userinfo(&running, "probe=lookup"));
    for (step, client) in [("first", first), ("plain", proxy_port_client(&running))] {
        let response = client
            .get("https://api.anthropic.com/api/oauth/usage")
            .bearer_auth("saved-access")
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{step} tunnel");
    }
    let refresh = proxy_port_client(&running)
        .post("https://platform.claude.com/v1/oauth/token")
        .header("content-type", "application/json")
        .body(r#"{"grant_type":"refresh_token","refresh_token":"saved-refresh","client_id":"client"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(refresh.status(), 200);
    let lookups = take_requests(&mut probe);
    assert_eq!(lookups.len(), 1);
    assert!(lookups[0].starts_with("GET /api/oauth/profile "));
    let requests = take_requests(&mut mapped);
    assert_eq!(requests.len(), 3);
    assert!(
        requests[..2]
            .iter()
            .all(|s| s.starts_with("GET /api/oauth/usage "))
    );
    assert!(requests[2].starts_with("POST /v1/oauth/token "));
}
