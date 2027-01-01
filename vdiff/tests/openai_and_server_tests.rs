use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use clap::Parser;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;
use vdiff::agent::{AgentConfig, AgentStatus};
use vdiff::cli::{AgentKind, Cli};
use vdiff::deps::analyze_dependencies;
use vdiff::git::load_diff;
use vdiff::openai::{
    extract_referenced_files, parse_hierarchical_summary, validate_openai_base_url, AskRequest,
    ChatTurn, OpenAiClient, OpenAiConfig, SummaryStatus,
};
use vdiff::server::{build_router, format_server_url, AppState};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git spawn");
    assert!(out.status.success(), "git {:?} failed", args);
}

fn create_test_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    git(p, &["init", "-b", "main"]);
    fs::create_dir_all(p.join("src")).unwrap();
    fs::write(p.join("src/lib.rs"), "pub fn ping() -> &'static str { \"pong\" }\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "initial commit"]);

    fs::write(
        p.join("src/calc.rs"),
        "pub fn multiply_values(a: i64, b: i64) -> i64 {\n    a * b\n}\n",
    )
    .unwrap();
    fs::write(
        p.join("src/lib.rs"),
        "pub mod calc;\nuse crate::calc::multiply_values;\npub fn ping() -> i64 { multiply_values(6, 7) }\n",
    )
    .unwrap();
    fs::write(p.join("README.md"), "# Calc Crate\n").unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "Add calc module and README"]);
    dir
}

async fn spawn_mock_openai_server() -> (String, Arc<AtomicUsize>) {
    let call_count = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&call_count);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let counter = Arc::clone(&counter_clone);
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let prompt_text = body.to_string();
                let content = if prompt_text.contains("implementation_strategy") {
                    json!({
                        "overview": format!("Summary run #{n}: introduces calc multiplication and wires it into lib."),
                        "functionality": [
                            {
                                "title": "Multiplication Support",
                                "summary": "Adds multiply_values and updates ping() to compute 6 * 7.",
                                "links": [{"path": "src/calc.rs", "line": 1, "label": "multiply_values"}],
                                "items": [
                                    {
                                        "title": "Public API update",
                                        "detail": "ping() now returns i64 via calc::multiply_values.",
                                        "links": [{"path": "src/lib.rs", "line": 3, "label": "ping"}],
                                        "children": []
                                    }
                                ]
                            }
                        ],
                        "implementation_strategy": [
                            {
                                "title": "Modular Decomposition",
                                "summary": "Isolates arithmetic in src/calc.rs imported by src/lib.rs.",
                                "links": [
                                    {"path": "src/calc.rs", "line": 1},
                                    {"path": "src/nonexistent.rs", "line": 99}
                                ],
                                "items": [
                                    {
                                        "title": "Module export",
                                        "detail": "Declares pub mod calc in src/lib.rs.",
                                        "links": [{"path": "src/lib.rs", "line": 1}],
                                        "children": []
                                    }
                                ]
                            }
                        ]
                    })
                    .to_string()
                } else {
                    "The multiplication happens in `src/calc.rs:1` (`multiply_values`) and is called from `src/lib.rs:3`.".to_string()
                };

                Json(json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": content
                        },
                        "finish_reason": "stop"
                    }]
                }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{}/v1", addr), call_count)
}

#[test]
fn openai_config_redacts_api_key_and_allows_local_custom_base_url() {
    let secret = "sk-super-secret-token-999";
    let cfg = OpenAiConfig {
        api_key: Some(secret.to_string()),
        base_url: "https://api.openai.com/v1".to_string(),
        model: "gpt-4o-mini".to_string(),
    };
    assert!(cfg.is_configured());
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(secret), "Debug output must never leak API key");
    assert!(dbg.contains("<redacted>"));

    // Custom local base URL works without API key
    let local_cfg = OpenAiConfig {
        api_key: None,
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "local-coder".to_string(),
    };
    assert!(local_cfg.is_configured());
    assert!(local_cfg.is_custom_base_url());

    // Default base URL without API key is not configured
    let empty_cfg = OpenAiConfig {
        api_key: None,
        base_url: "https://api.openai.com/v1".to_string(),
        model: "gpt-4o-mini".to_string(),
    };
    assert!(!empty_cfg.is_configured());
}

#[tokio::test]
async fn openai_client_generates_summary_and_answers_questions_against_mock_server() {
    let repo = create_test_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);

    let (base_url, calls) = spawn_mock_openai_server().await;
    let client = OpenAiClient::new(OpenAiConfig {
        api_key: None, // Local custom endpoint without key
        base_url,
        model: "mock-model".to_string(),
    })
    .unwrap();

    // 1. Hierarchical Summary
    let summary = client.generate_summary(&diff, &deps).await.unwrap();
    assert_eq!(summary.functionality.len(), 1);
    assert_eq!(summary.implementation_strategy.len(), 1);
    assert_eq!(summary.functionality[0].title, "Multiplication Support");
    // Non-existent file links must be filtered out while valid links remain
    let strat_links: Vec<&str> = summary.implementation_strategy[0]
        .links
        .iter()
        .map(|l| l.path.as_str())
        .collect();
    assert_eq!(strat_links, vec!["src/calc.rs"]);

    // 2. Ask a Question
    let ask_resp = client
        .ask_question(
            &diff,
            &deps,
            &AskRequest {
                question: "Where is multiplication implemented?".to_string(),
                history: vec![ChatTurn {
                    role: "user".to_string(),
                    content: "Hi".to_string(),
                }],
                focus_file: Some("src/calc.rs".to_string()),
            },
        )
        .await
        .unwrap();
    assert!(ask_resp.answer.contains("multiply_values"));
    assert!(ask_resp
        .references
        .iter()
        .any(|r| r.path == "src/calc.rs" && r.line == Some(1)));
    assert!(ask_resp
        .references
        .iter()
        .any(|r| r.path == "src/lib.rs" && r.line == Some(3)));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn http_server_serves_assets_api_endpoints_summary_cache_ask_and_agent() {
    let repo = create_test_repo();
    git(repo.path(), &["tag", "v0.1.0", "HEAD~1"]);
    git(repo.path(), &["tag", "-a", "v0.2.0", "-m", "v0.2.0 release", "HEAD"]);
    git(repo.path(), &["tag", "latest", "HEAD"]);
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);
    let (base_url, openai_calls) = spawn_mock_openai_server().await;

    let script_dir = TempDir::new().unwrap();
    let mock_agy = script_dir.path().join("mock-agy");
    fs::write(
        &mock_agy,
        r#"#!/bin/sh
echo '{"overview":"Agent checked calc","insights":[{"title":"Overflow note","category":"risk","severity":"medium","explanation":"a * b can overflow i64 in debug mode","file":"src/calc.rs","line":2}]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755)).unwrap();

    let secret_key = "sk-never-expose-this-key";
    let openai = OpenAiClient::new(OpenAiConfig {
        api_key: Some(secret_key.to_string()),
        base_url,
        model: "test-model".to_string(),
    })
    .unwrap();

    let agent_cfg = AgentConfig {
        kind: Some(AgentKind::Agy),
        bin_override: Some(mock_agy),
        model: None,
        base_url: None,
        api_key: None,
        timeout_secs: 30,
    };

    let state = AppState::new(diff, deps, repo.path().to_path_buf(), openai, agent_cfg);
    let router = build_router(state);

    // 1. Embedded HTML + security headers
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    let csp = resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("form-action 'self'"));
    let html_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let html = String::from_utf8(html_bytes.to_vec()).unwrap();
    assert!(html.contains("Raw Diff"));
    assert!(html.contains("Dependencies"));
    assert!(html.contains("Summary"));
    assert!(html.contains("Agent Insights"));
    assert!(html.contains("Ask a Question"));

    // 2. Embedded CSS & JS
    let css_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/styles.css")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(css_resp.status(), StatusCode::OK);

    let js_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/app.js")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);

    // 3. GET /api/diff — verify structure, Cache-Control: no-store, and ensure API key & repo_root are NEVER leaked
    let diff_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diff_resp.status(), StatusCode::OK);
    assert_eq!(
        diff_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let diff_body = String::from_utf8(
        axum::body::to_bytes(diff_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!diff_body.contains(secret_key));
    let diff_json: Value = serde_json::from_str(&diff_body).unwrap();
    assert!(
        diff_json["metadata"].get("repo_root").is_none(),
        "repo_root must not be exposed in GET /api/diff JSON"
    );
    assert_eq!(diff_json["metadata"]["base_tags"], json!(["v0.1.0"]));
    assert_eq!(
        diff_json["metadata"]["head_tags"],
        json!(["latest", "v0.2.0"])
    );
    assert_eq!(diff_json["metadata"]["base_refs"], json!(["v0.1.0"]));
    assert_eq!(
        diff_json["metadata"]["head_refs"],
        json!(["main", "latest", "v0.2.0"])
    );
    assert_eq!(diff_json["files"].as_array().unwrap().len(), 3);
    assert_eq!(diff_json["config"]["openai_configured"], true);
    assert_eq!(diff_json["config"]["agent_kind"], "agy");

    // 4. GET /api/dependencies
    let deps_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/dependencies")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deps_resp.status(), StatusCode::OK);
    let deps_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(deps_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(deps_json["total_sections"], 2); // (src/lib.rs + src/calc.rs) and README.md
    assert_eq!(deps_json["coupled_sections"], 1);
    assert_eq!(deps_json["standalone_sections"], 1);

    // 5. POST /api/summary -> spawns background job (202), polls to ready, caches on second call, regenerates on force=true
    let sum1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-vdiff-request", "1")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum1.status(), StatusCode::ACCEPTED);

    let mut sum_ready = false;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let poll = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/summary")
                    .header(header::HOST, "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let sum_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(poll.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        if sum_json["status"] == "ready" {
            sum_ready = true;
            break;
        }
    }
    assert!(sum_ready, "background summary job should transition to ready");
    assert_eq!(openai_calls.load(Ordering::SeqCst), 1);

    // Cached call returns 200 OK immediately and does not re-hit OpenAI
    let sum2 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"force":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum2.status(), StatusCode::OK);
    assert_eq!(openai_calls.load(Ordering::SeqCst), 1);

    // Forced regeneration triggers a second background job (202) and hits OpenAI again
    let sum3 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"force":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum3.status(), StatusCode::ACCEPTED);
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        if openai_calls.load(Ordering::SeqCst) == 2 {
            let poll = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/summary")
                        .header(header::HOST, "127.0.0.1:8080")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let sum_json: Value = serde_json::from_slice(
                &axum::body::to_bytes(poll.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            if sum_json["status"] == "ready" {
                break;
            }
        }
    }
    assert_eq!(openai_calls.load(Ordering::SeqCst), 2);

    // 6. POST /api/ask
    let ask_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"question":"Explain multiply_values","focus_file":"src/calc.rs"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ask_resp.status(), StatusCode::OK);
    let ask_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(ask_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(ask_json["answer"].as_str().unwrap().contains("src/calc.rs:1"));
    assert!(!ask_json["references"].as_array().unwrap().is_empty());

    // 7. POST /api/agent-insights/run + poll GET /api/agent-insights
    let run_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent-insights/run")
                .header(header::HOST, "127.0.0.1:8080")
                .header("x-vdiff-request", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run_resp.status(), StatusCode::ACCEPTED);

    let mut completed = false;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let poll = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/agent-insights")
                    .header(header::HOST, "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: vdiff::agent::AgentState = serde_json::from_slice(
            &axum::body::to_bytes(poll.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        if body.status == AgentStatus::Completed {
            let report = body.report.unwrap();
            assert_eq!(report.insights.len(), 1);
            assert_eq!(report.insights[0].file.as_deref(), Some("src/calc.rs"));
            completed = true;
            break;
        }
    }
    assert!(completed, "mock coding agent should complete quickly");
}

#[tokio::test]
async fn unconfigured_openai_returns_actionable_400() {
    let repo = create_test_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);

    let openai = OpenAiClient::new(OpenAiConfig {
        api_key: None,
        base_url: "https://api.openai.com/v1".to_string(),
        model: "gpt-4o-mini".to_string(),
    })
    .unwrap();
    let agent_cfg = AgentConfig {
        kind: None,
        bin_override: None,
        model: None,
        base_url: None,
        api_key: None,
        timeout_secs: 30,
    };

    let state = AppState::new(diff, deps, repo.path().to_path_buf(), openai, agent_cfg);
    let router = build_router(state);

    let sum_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::HOST, "127.0.0.1:8080")
                .header("x-vdiff-request", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum_resp.status(), StatusCode::BAD_REQUEST);
    let sum_state: vdiff::openai::SummaryState = serde_json::from_slice(
        &axum::body::to_bytes(sum_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sum_state.status, SummaryStatus::NotConfigured);

    let ask_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ask_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn enforces_host_origin_csrf_body_limit_and_ask_input_bounds() {
    let repo = create_test_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);
    let (base_url, _calls) = spawn_mock_openai_server().await;

    let openai = OpenAiClient::new(OpenAiConfig {
        api_key: None,
        base_url,
        model: "mock-model".to_string(),
    })
    .unwrap();
    let agent_cfg = AgentConfig {
        kind: None,
        bin_override: None,
        model: None,
        base_url: None,
        api_key: None,
        timeout_secs: 30,
    };

    let state = AppState::new_with_host(
        diff,
        deps,
        repo.path().to_path_buf(),
        openai,
        agent_cfg,
        Some("192.168.1.50"),
    );
    let router = build_router(state);

    // 1. DNS rebinding: evil Host rejected with 403
    let evil_host = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "evil.example:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(evil_host.status(), StatusCode::FORBIDDEN);

    // Missing Host rejected with 403
    let no_host = router
        .clone()
        .oneshot(Request::builder().uri("/api/diff").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(no_host.status(), StatusCode::FORBIDDEN);

    // Allowed loopback IPv6 and configured non-loopback host succeed
    for ok_host in ["[::1]:8080", "localhost:3000", "192.168.1.50:9000"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .header(header::HOST, ok_host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "expected host {ok_host} to pass");
    }

    // 2. Cross-site Sec-Fetch-Site and cross-origin Origin rejected with 403
    let sfs_cross = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "127.0.0.1:8080")
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sfs_cross.status(), StatusCode::FORBIDDEN);

    let bad_origin = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::ORIGIN, "https://attacker.invalid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let null_origin = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::ORIGIN, "null")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(null_origin.status(), StatusCode::FORBIDDEN);

    // 3. Simple cross-origin form/text POST without application/json or X-Vdiff-Request rejected
    let text_post_summary = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(text_post_summary.status(), StatusCode::FORBIDDEN);

    let bare_post_agent = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent-insights/run")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bare_post_agent.status(), StatusCode::FORBIDDEN);

    // 4. Body limit (64 KiB) rejects oversized payload with 413
    let huge_body = format!(r#"{{"question":"{}"}}"#, "a".repeat(70 * 1024));
    let too_big = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(huge_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 5. Question length cap (> 4000 chars) and invalid focus_file rejected with 400
    let long_q = format!(r#"{{"question":"{}"}}"#, "q".repeat(4100));
    let long_q_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(long_q))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(long_q_resp.status(), StatusCode::BAD_REQUEST);

    let bad_focus_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
                .header(header::HOST, "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"question":"hi","focus_file":"../../etc/passwd"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_focus_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_summary_is_atomic_against_concurrent_calls_and_never_wedges_loading() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&call_count);

    // Slow mock OpenAI endpoint (250ms) so concurrent requests overlap in flight
    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let counter = Arc::clone(&counter_clone);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                Json(json!({
                    "id": "chatcmpl-slow",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": json!({
                                "overview": "Completed after background task",
                                "functionality": [{"title": "Calc", "summary": "Adds calc", "links": [], "items": []}],
                                "implementation_strategy": [{"title": "Module", "summary": "Modular", "links": [], "items": []}]
                            }).to_string()
                        }
                    }]
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let repo = create_test_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);
    let openai = OpenAiClient::new(OpenAiConfig {
        api_key: None,
        base_url: format!("http://{mock_addr}/v1"),
        model: "slow-mock".to_string(),
    })
    .unwrap();
    let state = AppState::new(
        diff,
        deps,
        repo.path().to_path_buf(),
        openai,
        AgentConfig {
            kind: None,
            bin_override: None,
            model: None,
            base_url: None,
            api_key: None,
            timeout_secs: 30,
        },
    );
    let router = build_router(state);

    // Fire 5 concurrent POST /api/summary requests simultaneously
    let mut handles = Vec::new();
    for _ in 0..5 {
        let r = router.clone();
        handles.push(tokio::spawn(async move {
            r.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/summary")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header("x-vdiff-request", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap(), StatusCode::ACCEPTED);
    }

    // Even after all 5 HTTP requests returned/disconnected immediately, the background job completes
    let mut became_ready = false;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let poll = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/summary")
                    .header(header::HOST, "127.0.0.1:8080")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let state_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(poll.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        if state_json["status"] == "ready" {
            became_ready = true;
            break;
        }
    }
    assert!(became_ready, "summary must transition out of loading to ready");
    // Atomic write-lock check must ensure ONLY ONE upstream OpenAI call was spawned
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn validates_openai_url_scrubs_secrets_splits_markdown_and_formats_ipv6() {
    // 1. OpenAI base URL validation
    assert!(validate_openai_base_url("https://api.openai.com/v1").is_ok());
    assert!(validate_openai_base_url("http://[::1]:8080/v1").is_ok());
    assert!(validate_openai_base_url("ftp://example.com/v1").is_err());
    assert!(validate_openai_base_url("file:///etc/passwd").is_err());
    assert!(validate_openai_base_url("https://user:pass@api.openai.com/v1").is_err());
    assert!(validate_openai_base_url("https://api.openai.com/v1?secret=1").is_err());
    assert!(validate_openai_base_url("https://api.openai.com/v1#frag").is_err());

    // 2. Cli manual Debug redacts openai_api_key
    let secret = "sk-cli-secret-token-xyz";
    let cli = Cli::try_parse_from(["vdiff", "HEAD", "--openai-api-key", secret]).unwrap();
    let cli_dbg = format!("{cli:?}");
    assert!(!cli_dbg.contains(secret));
    assert!(cli_dbg.contains("<redacted>"));

    // 3. Error scrubbing when upstream echoes API key in error body
    let echoed_secret = "sk-echoed-upstream-secret-42";
    let secret_for_route = echoed_secret.to_string();
    let err_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let s = secret_for_route.clone();
            async move {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": { "message": format!("Invalid API key provided: {s}") }
                    })),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, err_app).await.unwrap();
    });

    let repo = create_test_repo();
    let diff = load_diff(repo.path(), "HEAD", None).unwrap();
    let deps = analyze_dependencies(&diff.files);
    let client = OpenAiClient::new(OpenAiConfig {
        api_key: Some(echoed_secret.to_string()),
        base_url: format!("http://{err_addr}/v1"),
        model: "test".to_string(),
    })
    .unwrap();
    let err = client.generate_summary(&diff, &deps).await.unwrap_err().to_string();
    assert!(!err.contains(echoed_secret), "API key leaked in error: {err}");
    assert!(err.contains("<redacted>"));

    // 4. Markdown fallback splits Functionality and Implementation Strategy headings + boundary checks
    let valid = HashSet::from(["src/calc.rs", "src/lib.rs", ""]);
    let md = "Executive overview line.\n\n## Functionality\n- Adds multiply helper in src/calc.rs:1\n\n## Implementation Strategy\n- Re-exports module in src/lib.rs:1 (not other/src/lib.rs)\n";
    let summary = parse_hierarchical_summary(md, "m", &valid);
    assert_eq!(summary.overview, "Executive overview line.");
    assert!(summary.functionality[0]
        .links
        .iter()
        .any(|l| l.path == "src/calc.rs" && l.line == Some(1)));
    assert!(summary.implementation_strategy[0]
        .links
        .iter()
        .any(|l| l.path == "src/lib.rs" && l.line == Some(1)));
    // Empty path in valid_files does not loop or emit empty refs, and non-boundary path is ignored
    let refs = extract_referenced_files("see other/src/calc.rs and src/calc.rs.bak", &valid, None);
    assert!(refs.is_empty(), "expected no false boundary matches, got {refs:?}");

    // 5. IPv4 & IPv6 URL formatting
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
    let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080);
    assert_eq!(format_server_url(v4), "http://127.0.0.1:8080");
    assert_eq!(format_server_url(v6), "http://[::1]:8080");
}

#[tokio::test]
async fn falls_back_to_local_llama_server_with_default_model_when_no_api_key() {
    use std::time::Duration;
    use vdiff::cli::{DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL};
    use vdiff::openai::{
        probe_local_llama_server, resolve_openai_config, DEFAULT_LOCAL_LLAMA_MODEL,
        DEFAULT_LOCAL_LLAMA_PORT,
    };

    assert_eq!(DEFAULT_LOCAL_LLAMA_PORT, 9931);
    assert_eq!(DEFAULT_LOCAL_LLAMA_MODEL, "default");

    // 1. Live probe detects a listening server on loopback and returns None when closed
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let found = probe_local_llama_server(port, Duration::from_millis(500)).await;
    assert_eq!(found, Some(format!("http://127.0.0.1:{port}/v1")));
    drop(listener);
    // Use port 1 (tcpmux) rather than the just-released ephemeral port to avoid races with
    // parallel tests binding `127.0.0.1:0`.
    let missing = probe_local_llama_server(1, Duration::from_millis(200)).await;
    assert!(missing.is_none(), "expected None for closed port 1, got {missing:?}");

    // 2. When no API key and default base URL, fallback uses local llama URL and "default" model
    let fallback = resolve_openai_config(
        None,
        DEFAULT_OPENAI_BASE_URL.to_string(),
        DEFAULT_OPENAI_MODEL.to_string(),
        Some("http://127.0.0.1:9931/v1".to_string()),
    );
    assert!(fallback.is_configured());
    assert!(fallback.is_custom_base_url());
    assert_eq!(fallback.base_url, "http://127.0.0.1:9931/v1");
    assert_eq!(fallback.model, "default");

    // 3. Explicit custom model is preserved even when falling back to local llama server
    let custom_model = resolve_openai_config(
        None,
        DEFAULT_OPENAI_BASE_URL.to_string(),
        "my-local-model".to_string(),
        Some("http://127.0.0.1:9931/v1".to_string()),
    );
    assert_eq!(custom_model.base_url, "http://127.0.0.1:9931/v1");
    assert_eq!(custom_model.model, "my-local-model");

    // 4. Present API key prevents fallback
    let with_key = resolve_openai_config(
        Some("sk-test".to_string()),
        DEFAULT_OPENAI_BASE_URL.to_string(),
        DEFAULT_OPENAI_MODEL.to_string(),
        Some("http://127.0.0.1:9931/v1".to_string()),
    );
    assert_eq!(with_key.base_url, DEFAULT_OPENAI_BASE_URL);
    assert_eq!(with_key.model, DEFAULT_OPENAI_MODEL);

    // 5. Explicit custom base URL prevents fallback
    let with_custom_url = resolve_openai_config(
        None,
        "http://127.0.0.1:11434/v1".to_string(),
        DEFAULT_OPENAI_MODEL.to_string(),
        Some("http://127.0.0.1:9931/v1".to_string()),
    );
    assert_eq!(with_custom_url.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(with_custom_url.model, DEFAULT_OPENAI_MODEL);
}

#[tokio::test]
async fn http_api_diff_serves_now_working_tree_metadata_and_files() {
    let repo = create_test_repo();
    let p = repo.path();

    // Uncommitted tracked edit + untracked file
    fs::write(p.join("README.md"), "# Calc Crate\n\nWork in progress.\n").unwrap();
    fs::write(p.join("src/wip.rs"), "pub fn wip() -> bool { true }\n").unwrap();

    let diff = load_diff(p, "NOW", None).expect("load_diff NOW");
    let sources = vdiff::git::load_head_sources(p, &diff.metadata.head_sha, &diff.files, 64 * 1024);
    let deps = vdiff::deps::analyze_dependencies_with_sources(&diff.files, Some(&sources));

    let openai = OpenAiClient::new(OpenAiConfig {
        api_key: None,
        base_url: "https://api.openai.com/v1".to_string(),
        model: "gpt-4o-mini".to_string(),
    })
    .unwrap();
    let agent_cfg = AgentConfig {
        kind: None,
        bin_override: None,
        model: None,
        base_url: None,
        api_key: None,
        timeout_secs: 30,
    };

    let state = AppState::new(diff, deps, p.to_path_buf(), openai, agent_cfg);
    let router = build_router(state);

    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .header(header::HOST, "127.0.0.1:8080")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(json["metadata"]["target_input"], "NOW");
    assert_eq!(json["metadata"]["target_kind"], "working_tree");
    assert_eq!(json["metadata"]["base_ref_label"], "HEAD");
    assert_eq!(json["metadata"]["head_sha"], "NOW");
    assert_eq!(json["metadata"]["head_short_sha"], "NOW");
    assert_eq!(json["metadata"]["base_refs"], json!(["main"]));
    assert_eq!(json["metadata"]["head_refs"], json!([]));
    assert_eq!(json["files"].as_array().unwrap().len(), 2);
}
