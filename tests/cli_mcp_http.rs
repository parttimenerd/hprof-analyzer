//! Integration tests for `hprof-analyzer mcp --http-port` (Phase 2 of the
//! unified-serving redesign): the MCP server, when given `--dump` and
//! `--http-port`, also exposes the `heap server` HTTP endpoints on a loopback
//! port, sharing the single preloaded `CachedSession`.
//!
//! The process runs MCP on stdio (which blocks on stdin), so we keep stdin
//! piped and open for the lifetime of the test and kill the child at the end.
//! All tests are gated on the philosophers fixture being hydrated (≥1024
//! bytes); otherwise they return immediately, matching `cli_server.rs`.

use std::io::Read as _;
use std::process::{Child, Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

/// Locate the committed philosophers dump, or `None` when it is an unhydrated
/// LFS pointer (so CI without LFS still passes).
fn philosophers() -> Option<String> {
    let p = format!(
        "{}/tests/fixtures/dump_4_philosophers.hprof",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::metadata(&p) {
        Ok(m) if m.len() >= 1024 => Some(p),
        _ => None,
    }
}

/// Spawn `mcp --dump <hprof> --http-port <free>`. Returns the child (with a
/// piped stdin kept open so the stdio MCP loop does not see EOF and exit) and
/// the chosen port. Polls `/status` until the HTTP server is accepting
/// connections (the preload must finish first), up to 120 s.
fn start_mcp_http(hprof: &str) -> (Child, u16) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    // stderr goes to a file (a pipe nobody reads could fill and block the
    // child) so a failure to start can say why.
    let log =
        std::env::temp_dir().join(format!("hprof-mcp-http-{port}-{}.log", std::process::id()));
    let mut child = Command::new(BIN)
        .args(["mcp", "--dump", hprof, "--http-port", &port.to_string()])
        .stdin(Stdio::piped()) // keep open: closing it would EOF the MCP loop
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("create mcp stderr log"))
        .spawn()
        .expect("failed to spawn mcp --http-port");
    let stderr_tail = || {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(30)..].join("\n")
    };

    let url = format!("http://127.0.0.1:{port}/status");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        // Fail at once if the server died, instead of polling for 120 s.
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "mcp --http-port {port} exited ({status}) before serving; stderr:\n{}",
                stderr_tail()
            );
        }
        if std::time::Instant::now() > deadline {
            child.kill().ok();
            panic!(
                "mcp HTTP server on port {port} did not come up within 120 s; stderr:\n{}",
                stderr_tail()
            );
        }
        let ok = Command::new("curl")
            .args(["-s", "--max-time", "1", &url])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    std::fs::remove_file(&log).ok();
    (child, port)
}

fn kill(mut child: Child) {
    // Dropping the piped stdin handle closes it; also kill explicitly.
    child.kill().ok();
    child.wait().ok();
}

fn curl_get(port: u16, path: &str) -> (u32, String) {
    let url = format!("http://127.0.0.1:{port}{path}");
    let out = Command::new("curl")
        .args(["-s", "-w", "\n%{http_code}", &url])
        .output()
        .expect("curl failed");
    parse_curl_output(&String::from_utf8_lossy(&out.stdout))
}

fn curl_post(port: u16, path: &str, body: &str) -> (u32, String) {
    let url = format!("http://127.0.0.1:{port}{path}");
    let out = Command::new("curl")
        .args(["-s", "-w", "\n%{http_code}", "-X", "POST", "-d", body, &url])
        .output()
        .expect("curl failed");
    parse_curl_output(&String::from_utf8_lossy(&out.stdout))
}

fn parse_curl_output(raw: &str) -> (u32, String) {
    let mut lines: Vec<&str> = raw.lines().collect();
    let status: u32 = lines.pop().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
    (status, lines.join("\n"))
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// The HTTP server comes up (preload done) and `/status` reports ready.
#[test]
fn mcp_http_status_ready() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_get(port, "/status");
    kill(child);
    assert_eq!(status, 200, "expected 200 from /status, got {status}");
    assert!(
        body.contains("\"ready\""),
        "heap HTTP /status should report ready (session preloaded), got: {body}"
    );
}

/// `/summary` returns a JSON object — proves the preloaded session is shared
/// with the HTTP adapter.
#[test]
fn mcp_http_summary_json() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_get(port, "/summary");
    kill(child);
    assert_eq!(status, 200, "expected 200 from /summary, got {status}");
    assert!(
        body.trim().starts_with('{'),
        "/summary should be a JSON object, got: {}",
        &body[..body.len().min(200)]
    );
}

/// `/report?section=overview` returns the focused overview section.
#[test]
fn mcp_http_report_overview() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_get(port, "/report?section=overview");
    kill(child);
    assert_eq!(status, 200, "expected 200 from /report, got {status}");
    assert!(
        body.trim().starts_with('{'),
        "/report?section=overview should be a JSON object, got: {}",
        &body[..body.len().min(200)]
    );
}

/// `/report?redact=1` returns a report flagged redacted (data values
/// suppressed). The full report carries `redacted_report: true`.
#[test]
fn mcp_http_report_redacted() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_get(port, "/report?redact=1");
    kill(child);
    assert_eq!(
        status, 200,
        "expected 200 from /report?redact=1, got {status}"
    );
    assert!(
        body.contains("\"redacted_report\": true") || body.contains("\"redacted_report\":true"),
        "/report?redact=1 should set redacted_report:true, got: {}",
        &body[..body.len().min(400)]
    );
}

/// An OQL query over the shared session works via the HTTP transport.
#[test]
fn mcp_http_oql_query() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_post(port, "/query", "SELECT COUNT(*) FROM java.lang.String");
    kill(child);
    assert_eq!(status, 200, "expected 200 from POST /query, got {status}");
    assert!(
        body.contains("\"rows\"") || body.contains("\"columns\""),
        "OQL response should contain rows/columns, got: {}",
        &body[..body.len().min(300)]
    );
}

/// `POST /plan` returns the optimized query plan without executing it.
#[test]
fn mcp_http_oql_plan() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_post(
        port,
        "/plan",
        "SELECT @objectId FROM java.lang.String WHERE @retainedHeapSize > 100",
    );
    kill(child);
    assert_eq!(status, 200, "expected 200 from POST /plan, got {status}");
    assert!(
        body.contains("\"plan\"") && body.contains("\"ok\""),
        "POST /plan should return {{ok, plan}}, got: {}",
        &body[..body.len().min(300)]
    );
}

/// `GET /compare` of a dump against itself returns a zero net retained delta.
#[test]
fn mcp_http_compare_same_dump() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    // URL-encode the path's slashes are fine as-is for loopback curl; pass raw.
    let path = format!(
        "/compare?baseline={}&current={}&limit=3",
        hprof.replace('/', "%2F"),
        hprof.replace('/', "%2F")
    );
    let (status, body) = curl_get(port, &path);
    kill(child);
    assert_eq!(status, 200, "expected 200 from GET /compare, got {status}");
    assert!(
        body.contains("\"net_delta_retained\": 0") || body.contains("\"net_delta_retained\":0"),
        "comparing a dump to itself should give net_delta_retained 0, got: {}",
        &body[..body.len().min(400)]
    );
    assert!(
        body.contains("\"growth_leaders\"") && body.contains("\"new_classes\""),
        "/compare should return growth_leaders + new_classes, got: {}",
        &body[..body.len().min(400)]
    );
}

/// `--http-port` without `--dump` is rejected with a clear error and non-zero
/// exit (the HTTP server needs a preloaded session).
#[test]
fn mcp_http_port_requires_dump() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut child = Command::new(BIN)
        .args(["mcp", "--http-port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn mcp");
    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        s.read_to_string(&mut stderr).ok();
    }
    let status = child.wait().expect("wait failed");
    assert!(
        !status.success(),
        "mcp --http-port without --dump should exit non-zero"
    );
    assert!(
        stderr.contains("--http-port") && stderr.contains("--dump"),
        "error should explain that --http-port requires --dump, got: {stderr}"
    );
}

/// BUG: invalid OQL came back as HTTP 500 `"internal error: OQL: ..."` with a
/// rendered ariadne snippet (box-drawing characters). It is a client error: 400
/// with a structured body (message, line, column).
#[test]
fn mcp_http_invalid_oql_is_a_clean_400() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (status, body) = curl_post(port, "/query", "SELECT\n  FROM WHERE");
    let (pstatus, pbody) = curl_post(port, "/query", "SELECT FROM java.lang.String GROUP BY");
    let (plan_status, _) = curl_post(
        port,
        "/query",
        "SELECT COUNT(*) AS n, @displayName AS c FROM java.lang.Thread GROUP BY n",
    );
    kill(child);
    assert_eq!(status, 400, "expected 400, got {status}: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).expect("JSON error body");
    assert_eq!(v["ok"], false, "{body}");
    let err = &v["error"];
    assert_eq!(err["kind"], "parse", "{body}");
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(!msg.is_empty(), "{body}");
    assert!(
        !body.contains("internal error")
            && !body.contains('\u{2500}')
            && !body.contains('\u{256d}')
            && !body.contains("\u{1b}"),
        "no terminal rendering in the JSON: {body}"
    );
    assert!(
        err["line"].as_u64().is_some() && err["column"].as_u64().is_some(),
        "parse errors carry line/column: {body}"
    );
    assert_eq!(pstatus, 400, "{pbody}");
    // A plan-time error (GROUP BY on an aggregate alias) is also a 4xx.
    assert_eq!(plan_status, 400);
}

/// BUG: `LIMIT 0` reported `truncated: true`.
#[test]
fn mcp_http_limit_zero_is_not_truncated() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (s1, b1) = curl_post(
        port,
        "/query",
        "SELECT @objectId FROM java.lang.String LIMIT 0",
    );
    kill(child);
    assert_eq!(s1, 200, "{b1}");
    let v1: serde_json::Value = serde_json::from_str(&b1).unwrap();
    assert_eq!(v1[0]["truncated"], false, "{b1}");
}

/// BUG: `INSTANCEOF <interface>` was a silent empty result.
#[test]
fn mcp_http_interface_instanceof_has_note() {
    let Some(hprof) = philosophers() else { return };
    let (child, port) = start_mcp_http(&hprof);
    let (s2, b2) = curl_post(
        port,
        "/query",
        "SELECT @objectId FROM INSTANCEOF java.lang.CharSequence",
    );
    kill(child);
    assert_eq!(s2, 200, "{b2}");
    let v2: serde_json::Value = serde_json::from_str(&b2).unwrap();
    assert!(
        v2[0]["note"]
            .as_str()
            .unwrap_or_default()
            .contains("interface"),
        "{b2}"
    );
}
