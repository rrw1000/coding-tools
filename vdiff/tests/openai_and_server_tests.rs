use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;
use vdiff::agent::{AgentConfig, AgentStatus};
use vdiff::cli::AgentKind;
use vdiff::deps::analyze_dependencies;
use vdiff::git::load_diff;
use vdiff::openai::{AskRequest, ChatTurn, OpenAiClient, OpenAiConfig, SummaryStatus};
use vdiff::server::{build_router, AppState};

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
        timeout_secs: 30,
    };

    let state = AppState::new(diff, deps, repo.path().to_path_buf(), openai, agent_cfg);
    let router = build_router(state);

    // 1. Embedded HTML + security headers
    let resp = router
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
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
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);

    // 3. GET /api/diff — verify structure and ensure API key is NEVER leaked
    let diff_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/diff")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diff_resp.status(), StatusCode::OK);
    let diff_body = String::from_utf8(
        axum::body::to_bytes(diff_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!diff_body.contains(secret_key));
    let diff_json: Value = serde_json::from_str(&diff_body).unwrap();
    assert_eq!(diff_json["files"].as_array().unwrap().len(), 3);
    assert_eq!(diff_json["config"]["openai_configured"], true);
    assert_eq!(diff_json["config"]["agent_kind"], "agy");

    // 4. GET /api/dependencies
    let deps_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/dependencies")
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

    // 5. POST /api/summary -> caches on second call, regenerates on force=true
    let sum1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum1.status(), StatusCode::OK);
    let sum1_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(sum1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sum1_json["status"], "ready");
    assert_eq!(openai_calls.load(Ordering::SeqCst), 1);

    // Cached call does not re-hit OpenAI
    let sum2 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"force":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum2.status(), StatusCode::OK);
    assert_eq!(openai_calls.load(Ordering::SeqCst), 1);

    // Forced regeneration hits OpenAI again
    let sum3 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/summary")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"force":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sum3.status(), StatusCode::OK);
    assert_eq!(openai_calls.load(Ordering::SeqCst), 2);

    // 6. POST /api/ask
    let ask_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ask")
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
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"question":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ask_resp.status(), StatusCode::BAD_REQUEST);
}
