//! Whole runs against pacod-gw's own load agent and mock provider, started in process, and a
//! fake of the gateway's management API that records every call.
//!
//! The agent's default target is the mock itself, so a managed cell's calls reach the mock
//! without a gateway in between: what is under test is the controller (the scene's writes and
//! their order, the agents' plans, the collection), not a gateway.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use pacod_bench_engine::agents::{AgentClient, AgentRef};
use pacod_bench_engine::controller::{self, CellResult, CellStatus, RunEvent, RunInput, RunStatus, Target};
use pacod_bench_engine::gw::GwAdmin;
use pacod_bench_engine::model::{Placement, TargetKind};
use pacod_bench_engine::plan::{CellKind, Suite, expand};
use pacod_bench_engine::requests::Names;
use pacod_bench_engine::testing::{AGENT_TOKEN as TOKEN, FakeGw, serve, spawn_agent as agent};
use pacod_gw_testkit::mock::{MockProvider, tools_and_agents};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

struct Run {
    status: RunStatus,
    leftovers: Vec<String>,
    cells: Vec<CellResult>,
    events: Vec<RunEvent>,
}

async fn run(target: Target, kind: TargetKind, suite: &str, agent_url: &str, baseline: Option<String>) -> Run {
    let suite = Suite::parse(suite).unwrap();
    let plan = expand(&suite, kind, 256).unwrap();
    let agents = vec![AgentClient::new(
        AgentRef { name: "local".into(), url: agent_url.into(), placement: Placement::InStack },
        TOKEN,
        reqwest::Client::new(),
    )];
    let input = RunInput {
        id: "test-run".into(),
        short: "test01".into(),
        target,
        agents,
        plan,
        baseline_url: baseline,
        agent_wait: Duration::from_secs(2),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_cancel, cancel_rx) = watch::channel(false);
    let outcome = tokio::time::timeout(Duration::from_secs(120), controller::run(input, tx, cancel_rx)).await.unwrap();
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    let cells = events
        .iter()
        .filter_map(|e| match e {
            RunEvent::CellDone(c) => Some((**c).clone()),
            _ => None,
        })
        .collect();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    Run { status: outcome.status, leftovers: outcome.leftovers, cells, events }
}

/// Nothing is written while a cell's load runs: between a key's creation and its deletion there
/// are only reads.
fn nothing_written_during_a_cell(fake: &FakeGw) {
    let calls = fake.calls.lock().clone();
    for (i, (m, p, _)) in calls.iter().enumerate() {
        if m == "POST" && p.ends_with("/keys") {
            let deleted =
                calls.iter().skip(i + 1).position(|(m, p2, _)| m == "DELETE" && p2.contains("/keys/")).unwrap();
            assert!(calls[i + 1..i + 1 + deleted].iter().all(|(m, _, _)| m == "GET"), "a write during the cell");
        }
    }
}

const SUITE: &str = r#"
name: two workspace variants
base:
  request: { interface: openai, mode: managed, prompt_words: 8, max_tokens: 8, headers: { x-mock: "delay=20" } }
  mock: { family: openai, delay_ms: 20, chunk_delay_ms: 1, chunks: 3 }
  load:
    mode: concurrency
    stages: [{ duration_s: 0, target: 2 }, { duration_s: 2, target: 2 }]
    timeout_s: 10
axes:
  workspace.audit: [on_request, "off"]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_managed_run_sets_up_measures_and_takes_down() {
    let mock = MockProvider::spawn().await;
    let agent_url = agent(&mock.base_url()).await;
    let (fake, admin) = FakeGw::start().await;
    let gw = Arc::new(GwAdmin::new(&admin, "pidt_test", reqwest::Client::new()));
    let target = Target::Managed { gw, mock_url: "http://gw-load-mock:9000".into(), data_plane: None };
    let r = run(target, TargetKind::Managed, SUITE, &agent_url, Some(mock.base_url())).await;

    assert_eq!(r.status, RunStatus::Finished);
    assert!(r.leftovers.is_empty(), "{:?}", r.leftovers);
    let kinds: Vec<CellKind> = r.cells.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [CellKind::Baseline, CellKind::Target, CellKind::Target]);
    for c in &r.cells {
        assert_eq!(c.status, CellStatus::Done, "cell {}: {}", c.index, c.error);
        let s = c.steady.as_ref().unwrap();
        assert!(s.ok > 10 && s.failed == 0, "cell {}: {s:?}", c.index);
        assert!(s.gw_delay.is_none(), "no gateway answered: its figure is absent, not 0");
        assert_eq!(c.noise.quiet_before, Some(true));
        assert!(c.flags.iter().any(|f| f.code == "in_stack_agent"));
        assert!(!c.flags.iter().any(|f| f.code == "other_traffic"), "{:?}", c.flags);
        assert!(!c.points.is_empty() && !c.gateway.is_empty());
        assert_eq!(c.agents[0].state, "done");
    }
    assert!(r.cells[1].key_hint.starts_with("id"), "the key's id, never its secret");
    assert!(
        r.events.iter().any(|e| matches!(e, RunEvent::Observed(v) if v["status"]["software_version"] == "0.1.0-test"))
    );

    let writes = fake.writes();
    let made: Vec<String> =
        writes.iter().filter(|(m, p, _)| m == "POST" && p.starts_with("/orgs")).map(|(_, p, _)| p.clone()).collect();
    assert_eq!(made.iter().filter(|p| *p == "/orgs").count(), 1);
    assert_eq!(made.iter().filter(|p| p.ends_with("/workspaces")).count(), 2, "one per workspace variant");
    assert_eq!(made.iter().filter(|p| p.ends_with("/keys")).count(), 2, "one per target cell");
    let bindings: Vec<&Value> =
        writes.iter().filter(|(_, p, _)| p.ends_with("/plugin-bindings")).map(|(_, _, b)| b).collect();
    assert_eq!(bindings.len(), 2);
    assert!(bindings.iter().all(|b| b["plugin"] == "response_cache" && b["mode"] == "off"), "explicit, even off");
    let key_body = &writes.iter().find(|(_, p, _)| p.ends_with("/keys")).unwrap().2;
    assert_eq!(key_body["allowed_modes"], json!(["managed"]));
    assert!(key_body["expires_at"].is_string());

    nothing_written_during_a_cell(&fake);
    // Everything made in the scratch organisation is deleted, the organisation last.
    let deleted: Vec<&String> = writes.iter().filter(|(m, _, _)| m == "DELETE").map(|(_, p, _)| p).collect();
    assert_eq!(deleted.len(), 2 + 1 + 2 + 2 + 1, "keys, organisation, workspaces, bindings, grant");
    assert!(deleted.last().unwrap().split('/').count() == 3, "the organisation goes last: {deleted:?}");
    let unique: BTreeSet<&String> = deleted.iter().copied().collect();
    assert_eq!(unique.len(), deleted.len());
    // The mocks' providers carry the cell's profile, below the mock as the gateway reaches it.
    let provider = fake.providers.lock()[0].clone();
    assert_eq!(provider["base_url"], "http://gw-load-mock:9000/x-mock/delay=20,chunk_delay=1,chunks=3/v1");
    assert_eq!(provider["name"], "bench-load-mock-openai");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_external_run_sets_nothing_up_and_keeps_a_hint_of_the_key() {
    let mock = MockProvider::spawn().await;
    let agent_url = agent("http://127.0.0.1:9").await;
    let suite = SUITE.replace("axes:\n  workspace.audit: [on_request, \"off\"]\n", "");
    let target = Target::External {
        base_url: mock.base_url(),
        key: "pgw_ext_secretpart".into(),
        names: Names { model: "gpt-x".into(), ..Names::default() },
        paid: true,
    };
    let r = run(target, TargetKind::External, &suite, &agent_url, None).await;
    assert_eq!(r.status, RunStatus::Finished);
    let kinds: Vec<(CellKind, CellStatus)> = r.cells.iter().map(|c| (c.kind, c.status)).collect();
    assert_eq!(kinds, [(CellKind::Baseline, CellStatus::Skipped), (CellKind::Target, CellStatus::Done)]);
    let cell = &r.cells[1];
    assert_eq!(cell.key_hint, "pgw_ext_…");
    assert!(cell.noise.quiet_before.is_none(), "an external target has no figures of its own");
    assert!(cell.steady.as_ref().unwrap().ok > 10);
    assert!(r.events.iter().any(|e| matches!(e, RunEvent::Warning(w) if w.contains("BENCH_BASELINE_MOCK_URL"))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_agent_stops_the_run_before_anything_starts() {
    let mock = MockProvider::spawn().await;
    let agent_url = agent(&mock.base_url()).await;
    // Another controller (the tester) holds the agent: a prepared run it never starts.
    let other = AgentClient::new(
        AgentRef { name: "local".into(), url: agent_url.clone(), placement: Placement::Unknown },
        TOKEN,
        reqwest::Client::new(),
    );
    let suite = Suite::parse(&SUITE.replace("axes:\n  workspace.audit: [on_request, \"off\"]\n", "")).unwrap();
    let plan = expand(&suite, TargetKind::External, 256).unwrap();
    let names = Names { model: "gpt-x".into(), ..Names::default() };
    let spec = pacod_bench_engine::requests::build(&plan.cells[1].config, &names, false);
    let hold: pacod_gw_load::contract::Prepare = serde_json::from_value(json!({
        "contract": 1, "run_id": "tester-run", "part": 0, "parts": 1, "key": "k",
        "auth_header": "authorization", "base_url": mock.base_url(), "request": spec,
        "profile": { "mode": "concurrency", "stages": [{ "duration_s": 5, "target": 1 }], "timeout_s": 5, "drain_s": 1 },
        "lease_s": 60
    }))
    .unwrap();
    other.prepare(&hold, Duration::from_secs(10)).await.unwrap();

    let target = Target::External { base_url: mock.base_url(), key: "k".into(), names, paid: false };
    let suite_text = SUITE.replace("axes:\n  workspace.audit: [on_request, \"off\"]\n", "");
    let suite = Suite::parse(&suite_text).unwrap();
    let plan = expand(&suite, TargetKind::External, 256).unwrap();
    let agents = vec![other.clone()];
    let input = RunInput {
        id: "busy".into(),
        short: "busy01".into(),
        target,
        agents,
        plan,
        baseline_url: Some(mock.base_url()),
        agent_wait: Duration::from_secs(1),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_c, cancel) = watch::channel(false);
    let outcome = controller::run(input, tx, cancel).await;
    // The run's own check finds the agent busy before anything starts.
    assert_eq!(outcome.status, RunStatus::Error);
    assert!(outcome.error.unwrap().contains("busy with tester-run"));
    while rx.try_recv().is_ok() {}
    other.cancel("tester-run").await.unwrap();
}

/// The gateway's MCP server and A2A proxy as far as a cell sees them, in front of the mock's tool
/// server and agent: the tool's gateway name (`bench-mcp__wait`) becomes the server's own, every
/// call reaches the server in 2026-07-28 whatever the client spoke, and `/a2a/bench-a2a` is the
/// agent. After `hold_after` tool calls it answers as the gateway does for a tool held until it
/// is approved again: HTTP 200 with the error -32602.
struct DataPlane {
    mock: String,
    http: reqwest::Client,
    hold_after: AtomicU64,
    calls: AtomicU64,
    seen: parking_lot::Mutex<Vec<(String, HeaderMap, Value)>>,
}

impl DataPlane {
    async fn start(mock: &str, hold_after: u64) -> (Arc<DataPlane>, String) {
        let dp = Arc::new(DataPlane {
            mock: mock.to_owned(),
            http: reqwest::Client::new(),
            hold_after: AtomicU64::new(hold_after),
            calls: AtomicU64::new(0),
            seen: Default::default(),
        });
        let app = Router::new()
            .route("/healthz", get(|| async { "ok" }))
            .route("/mcp", post(dp_mcp))
            .route("/a2a/bench-a2a", post(dp_a2a))
            .with_state(dp.clone());
        let addr = serve(app).await;
        (dp, format!("http://{addr}"))
    }
}

async fn relay(r: reqwest::Response) -> Response {
    let status = r.status().as_u16();
    let kind = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    let body = r.bytes().await.unwrap_or_default();
    (axum::http::StatusCode::from_u16(status).unwrap(), [("content-type", kind)], body).into_response()
}

async fn dp_mcp(State(dp): State<Arc<DataPlane>>, headers: HeaderMap, body: Bytes) -> Response {
    let mut req: Value = serde_json::from_slice(&body).unwrap();
    dp.seen.lock().push(("/mcp".into(), headers, req.clone()));
    if dp.calls.fetch_add(1, Ordering::SeqCst) >= dp.hold_after.load(Ordering::SeqCst) {
        let held = json!({ "jsonrpc": "2.0", "id": req["id"],
                           "error": { "code": -32602, "message": "unknown tool: bench-mcp__wait" } });
        return axum::Json(held).into_response();
    }
    let name = req["params"]["name"].as_str().unwrap_or("").strip_prefix("bench-mcp__").unwrap_or("").to_owned();
    req["params"]["name"] = json!(name);
    req["params"]["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28" });
    let method = req["method"].as_str().unwrap_or("").to_owned();
    let r = dp
        .http
        .post(format!("{}/mcp", dp.mock))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method)
        .header("mcp-name", name)
        .json(&req)
        .send()
        .await
        .unwrap();
    relay(r).await
}

async fn dp_a2a(State(dp): State<Arc<DataPlane>>, headers: HeaderMap, body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap();
    dp.seen.lock().push(("/a2a/bench-a2a".into(), headers, req.clone()));
    let r = dp.http.post(format!("{}/a2a", dp.mock)).header("a2a-version", "1.0").json(&req).send().await.unwrap();
    relay(r).await
}

const TOOLS: &str = r#"
name: tools
base:
  request: { interface: mcp, prompt_words: 3 }
  mock: { delay_ms: 20 }
  load:
    mode: concurrency
    stages: [{ duration_s: 0, target: 2 }, { duration_s: 2, target: 2 }]
    timeout_s: 10
axes:
  request.interface: [mcp, a2a]
  request.mcp_era: [modern, legacy]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_run_registers_the_server_and_the_agent_and_takes_them_down() {
    let mock = MockProvider::bind_with("127.0.0.1:0", tools_and_agents(0).0).await.unwrap();
    let (dp, data_plane) = DataPlane::start(&mock.base_url(), u64::MAX).await;
    let agent_url = agent(&data_plane).await;
    let (fake, admin) = FakeGw::start().await;
    let gw = Arc::new(GwAdmin::new(&admin, "pidt_test", reqwest::Client::new()));
    let target = Target::Managed { gw, mock_url: "http://gw-load-mock:9000".into(), data_plane: None };
    let r = run(target, TargetKind::Managed, TOOLS, &agent_url, Some(mock.base_url())).await;

    assert_eq!(r.status, RunStatus::Finished);
    assert!(r.leftovers.is_empty(), "{:?}", r.leftovers);
    // Baselines straight to the mock's tool server and agent (not below /x-mock/…), then MCP in
    // both revisions and A2A once: its revision axis makes the same cell twice.
    let kinds: Vec<(CellKind, String)> = r
        .cells
        .iter()
        .map(|c| (c.kind, format!("{:?}/{:?}", c.config.request.interface, c.config.request.mcp_era)))
        .collect();
    assert_eq!(kinds.iter().filter(|(k, _)| *k == CellKind::Baseline).count(), 2, "{kinds:?}");
    assert_eq!(kinds.iter().filter(|(k, _)| *k == CellKind::Target).count(), 3, "{kinds:?}");
    for c in &r.cells {
        assert_eq!(c.status, CellStatus::Done, "cell {}: {}", c.index, c.error);
        let s = c.steady.as_ref().unwrap();
        assert!(s.ok > 10 && s.failed == 0 && s.errors.rpc == 0, "cell {}: {s:?}", c.index);
        // The mock waits 20 ms in the tool and the agent.
        assert!(s.total.p50 >= 20.0, "cell {}: {:?}", c.index, s.total);
    }

    // The gateway saw both revisions, as each client sends them.
    let seen = dp.seen.lock().clone();
    let modern = seen.iter().find(|(p, h, _)| p == "/mcp" && h.get("mcp-name").is_some()).unwrap();
    assert_eq!(modern.1["mcp-protocol-version"], "2026-07-28");
    assert_eq!(modern.2["params"]["name"], "bench-mcp__wait");
    let legacy = seen.iter().find(|(p, _, b)| p == "/mcp" && b["params"].get("_meta").is_none()).unwrap();
    assert_eq!(legacy.1["mcp-protocol-version"], "2025-11-25");
    let a2a = seen.iter().find(|(p, _, _)| p == "/a2a/bench-a2a").unwrap();
    assert_eq!(a2a.1["a2a-version"], "1.0");
    assert_eq!(a2a.2["params"]["metadata"]["mock/delay_ms"], 20);

    let writes = fake.writes();
    let body_of = |suffix: &str| writes.iter().find(|(m, p, _)| m == "POST" && p.ends_with(suffix)).map(|w| &w.2);
    let server = body_of("/tool-servers").expect("the tool server");
    assert_eq!(server["name"], "bench-mcp");
    assert_eq!(server["url"], "http://gw-load-mock:9000/mcp", "the mock as the gateway reaches it");
    assert_eq!(server["timeout_ms"], 120_000);
    assert_eq!(body_of("/tools/wait/approve").unwrap()["hash"], "hash-wait", "the hash the probe saw");
    let agent = body_of("/remote-agents").expect("the remote agent");
    assert_eq!(agent["card_url"], "http://gw-load-mock:9000/.well-known/agent-card.json");
    assert_eq!(body_of("/card/approve").unwrap()["hash"], "hash-card");
    let bundle = body_of("/tool-bundles").expect("the bundle");
    assert_eq!(bundle["name"], "bench-tools");
    assert_eq!(bundle["allow"], json!(["mcp:bench-mcp/wait", "a2a:bench-a2a"]));
    let keys: Vec<&Value> = writes.iter().filter(|(_, p, _)| p.ends_with("/keys")).map(|w| &w.2).collect();
    assert_eq!(keys.len(), 3);
    for k in keys {
        assert_eq!(k["tool_bundles"], json!(["bench-tools"]));
        assert!(k.get("allowed_models").is_none(), "a tool cell has no model");
    }
    assert!(!writes.iter().any(|(_, p, _)| p.starts_with("/providers") || p.starts_with("/models")), "no LLM mock");
    assert!(!writes.iter().any(|(_, p, _)| p.ends_with("/grants")));
    nothing_written_during_a_cell(&fake);

    // Keys first, then newest first: the bundle before the agent and the server, the
    // organisation last.
    let deleted: Vec<&String> = writes.iter().filter(|(m, _, _)| m == "DELETE").map(|(_, p, _)| p).collect();
    let at = |what: &str| deleted.iter().position(|p| p.contains(what)).unwrap();
    assert!(deleted[..3].iter().all(|p| p.contains("/keys/")), "{deleted:?}");
    assert!(at("/tool-bundles/") < at("/remote-agents/") && at("/remote-agents/") < at("/tool-servers/"));
    let workspace = deleted.iter().position(|p| p.split('/').count() == 5 && p.contains("/workspaces/")).unwrap();
    assert!(at("/tool-servers/") < workspace, "{deleted:?}");
    assert_eq!(deleted.last().unwrap().split('/').count(), 3, "the organisation goes last: {deleted:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_rpc_errors_answered_with_200_count_as_failures() {
    let mock = MockProvider::bind_with("127.0.0.1:0", tools_and_agents(0).0).await.unwrap();
    // The probe and a few calls pass; then the tool is held, as when an operator un-approves it.
    let (_dp, data_plane) = DataPlane::start(&mock.base_url(), 5).await;
    let agent_url = agent(&data_plane).await;
    let (_fake, admin) = FakeGw::start().await;
    let gw = Arc::new(GwAdmin::new(&admin, "pidt_test", reqwest::Client::new()));
    let target = Target::Managed { gw, mock_url: "http://gw-load-mock:9000".into(), data_plane: None };
    let suite = TOOLS.replace("axes:\n  request.interface: [mcp, a2a]\n  request.mcp_era: [modern, legacy]\n", "");
    let suite = suite.replace("name: tools\n", "name: held\nbaseline: false\n");
    let r = run(target, TargetKind::Managed, &suite, &agent_url, None).await;
    assert_eq!(r.cells.len(), 1);
    let c = &r.cells[0];
    assert_eq!(c.status, CellStatus::Done, "{}", c.error);
    let s = c.summary.as_ref().unwrap();
    assert!(s.ok >= 1 && s.errors.rpc > 10, "{s:?}");
    assert_eq!(s.failed, s.errors.rpc, "every failure is a JSON-RPC error: {s:?}");
    assert_eq!(s.status.get("200").copied(), Some(s.calls), "all answered 200: {s:?}");
    assert!(c.flags.iter().any(|f| f.code == "rpc_errors"), "{:?}", c.flags);

    // Held from the start: the call before the load says why, and the cell does not run.
    let (_dp, data_plane) = DataPlane::start(&mock.base_url(), 0).await;
    let agent_url = agent(&data_plane).await;
    let (_fake, admin) = FakeGw::start().await;
    let gw = Arc::new(GwAdmin::new(&admin, "pidt_test", reqwest::Client::new()));
    let target = Target::Managed { gw, mock_url: "http://gw-load-mock:9000".into(), data_plane: None };
    let r = run(target, TargetKind::Managed, &suite, &agent_url, None).await;
    let c = &r.cells[0];
    assert_eq!(c.status, CellStatus::Error);
    assert!(c.error.contains("JSON-RPC error -32602: unknown tool: bench-mcp__wait"), "{}", c.error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_does_not_count_json_rpc_errors_is_refused_for_tool_cells() {
    // An agent of before the feature: it would count a held tool's answers as successes.
    let info = json!({
        "contract": 1, "name": "old", "version": "0.1.0", "target": "http://gw:8080",
        "caps": { "max_concurrency": 100, "max_rate": 100.0, "max_duration_s": 60, "max_body_bytes": 1048576 },
        "cpus": 2, "busy": null
    });
    let app = Router::new().route("/v1/info", get(move || async move { axum::Json(info.clone()) }));
    let old = format!("http://{}", serve(app).await);
    let (fake, admin) = FakeGw::start().await;
    let gw = Arc::new(GwAdmin::new(&admin, "pidt_test", reqwest::Client::new()));
    let plan = expand(&Suite::parse(TOOLS).unwrap(), TargetKind::Managed, 256).unwrap();
    let input = RunInput {
        id: "old".into(),
        short: "old001".into(),
        target: Target::Managed { gw, mock_url: "http://gw-load-mock:9000".into(), data_plane: None },
        agents: vec![AgentClient::new(
            AgentRef { name: "old".into(), url: old, placement: Placement::Remote },
            TOKEN,
            reqwest::Client::new(),
        )],
        plan,
        baseline_url: None,
        agent_wait: Duration::from_secs(1),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_c, cancel) = watch::channel(false);
    let outcome = controller::run(input, tx, cancel).await;
    assert_eq!(outcome.status, RunStatus::Error);
    let e = outcome.error.unwrap();
    assert!(e.contains("agent old") && e.contains("jsonrpc"), "{e}");
    assert!(fake.writes().is_empty(), "refused before anything was set up");
}
