//! The one request every call of a cell sends, by interface and mode: the shapes of the
//! tester's load tests (`tester/src/pgw_tester/load/requests.py`), with the response cache asked
//! for by name where the cell's workspace has it on.
//!
//! The prompt is the word "word" repeated, as `gw-load` sends it: the mock answers with about as
//! many stream chunks.
//!
//! The tool interfaces call the gateway's own servers, and the mock's latency travels in the
//! request rather than in a provider's URL:
//!
//! | Interface | Through the gateway | Straight to the mock (baseline) |
//! |---|---|---|
//! | `mcp`, modern | `POST /mcp`, `tools/call` of `bench-mcp__wait` with `_meta` and the `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` headers | `POST /mcp`, the same call of `wait` |
//! | `mcp`, legacy | the same call without `_meta`, `MCP-Protocol-Version: 2025-11-25` alone | as modern: the mock's 2025-11-25 server needs a session |
//! | `a2a` | `POST /a2a/bench-a2a`, `A2A-Version: 1.0`, `SendMessage` (`SendStreamingMessage` when streamed) | `POST /a2a`, the same message |
//!
//! `wait` answers after `ms = mock.delay_ms` milliseconds, the agent after
//! `params.metadata["mock/delay_ms"]`; the text is the prompt. MCP and A2A answer most of their
//! errors with 200, so these requests count a JSON-RPC error as a failure
//! ([`Success::JsonRpc`]), which needs an agent with the feature `jsonrpc`.

use std::collections::BTreeMap;

use pacod_gw_load::contract::{AuthHeader, RequestSpec, Success};
use serde_json::{Value, json};

use crate::model::{CacheMode, CellConfig, Family, GwMode, Interface, McpEra};
use crate::scene::{REMOTE_AGENT, TOOL, TOOL_SERVER};

/// The MCP revisions a cell's client speaks.
pub const MCP_MODERN: &str = "2026-07-28";
pub const MCP_LEGACY: &str = "2025-11-25";
/// The A2A version the gateway passes on.
pub const A2A_VERSION: &str = "1.0";

/// Where the SDKs put the key: Anthropic's in x-api-key, Google's in x-goog-api-key.
pub fn auth_header(interface: Interface) -> AuthHeader {
    match interface {
        Interface::Anthropic => AuthHeader::XApiKey,
        Interface::Gemini => AuthHeader::XGoogApiKey,
        _ => AuthHeader::Authorization,
    }
}

/// What the gateway calls the cell's model.
#[derive(Debug, Clone, Default)]
pub struct Names {
    /// Managed mode: the gateway's name for the model (`bench-load-mock/gpt-mock`).
    pub model: String,
    /// Proxy mode: the provider in `/proxy/<provider>/…`.
    pub provider: String,
    /// Proxy mode: the provider's id for the model.
    pub upstream: String,
}

/// The cell's request to a gateway. `paid` is false behind the benchmark's own mock: a call that
/// may reach a paid provider is made once (`x-gw-retries: 1`), because a retry would make two
/// provider calls of one.
pub fn build(cfg: &CellConfig, names: &Names, paid: bool) -> RequestSpec {
    if cfg.request.interface.is_tool() {
        return tool(cfg, Via::Gateway);
    }
    let r = &cfg.request;
    let stream = r.stream && r.interface != Interface::Embeddings;
    let cached = cfg.workspace.cache != CacheMode::Off;
    let name = if r.mode == GwMode::Managed { &names.model } else { &names.upstream };
    let mut headers = base_headers(r.interface);
    if paid {
        headers.insert("x-gw-retries".into(), "1".into());
    }
    if cached {
        // The agent sends `x-gw-cache: off` unless the request asks for the cache by name.
        headers.insert("x-gw-cache".into(), "on".into());
    }
    for (k, v) in &r.headers {
        headers.insert(k.to_ascii_lowercase(), v.clone());
    }
    let body = body(cfg, r.interface, name, stream, cached);
    let below = path_below(r.interface, name, stream);
    let path = if r.mode == GwMode::Managed { below } else { format!("/proxy/{}{below}", names.provider) };
    RequestSpec { method: "POST".into(), path, headers, body: body.to_string(), stream, success: Success::Http }
}

/// The cell's request straight to the mock, without any gateway: in the mock's own API, which
/// is the interface proxy mode would relay. Its latency is the floor every gateway's figures are
/// measured against. `upstream` is the mock's model id.
pub fn baseline(cfg: &CellConfig, upstream: &str) -> (RequestSpec, AuthHeader) {
    if cfg.request.interface.is_tool() {
        // The mock's tool server and agent take any key, or none.
        return (tool(cfg, Via::Mock), AuthHeader::Authorization);
    }
    let interface = match (cfg.request.interface, cfg.family()) {
        (Interface::Embeddings, _) => Interface::Embeddings,
        (Interface::Mcp | Interface::A2a, _) => unreachable!("answered above"),
        (_, Family::Openai) => Interface::Openai,
        (_, Family::Anthropic) => Interface::Anthropic,
        (_, Family::Gemini) => Interface::Gemini,
    };
    let stream = cfg.request.stream && interface != Interface::Embeddings;
    let mut headers = base_headers(interface);
    for (k, v) in &cfg.request.headers {
        headers.insert(k.to_ascii_lowercase(), v.clone());
    }
    let body = body(cfg, interface, upstream, stream, false);
    let below = path_below(interface, upstream, stream);
    // The mock serves Gemini's own API below /emulate/gemini, as the load mock provider's URL says.
    let path = if interface == Interface::Gemini { format!("/emulate/gemini{below}") } else { below };
    (
        RequestSpec { method: "POST".into(), path, headers, body: body.to_string(), stream, success: Success::Http },
        auth_header(interface),
    )
}

fn base_headers(interface: Interface) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]);
    if interface == Interface::Anthropic {
        headers.insert("anthropic-version".into(), "2023-06-01".into());
    }
    headers
}

/// Where a tool call goes: the gateway, which names the tool `<server>__<tool>` and the agent
/// by its registered name, or the mock itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    Gateway,
    Mock,
}

fn prompt(cfg: &CellConfig) -> String {
    vec!["word"; cfg.request.prompt_words as usize].join(" ")
}

/// An MCP tool call or an A2A message (the module's table).
fn tool(cfg: &CellConfig, via: Via) -> RequestSpec {
    let r = &cfg.request;
    let mut headers = BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]);
    // The cell's own headers first: the protocol's, which the checks keep out of them, win.
    for (k, v) in &r.headers {
        headers.insert(k.to_ascii_lowercase(), v.clone());
    }
    let mut set = |k: &str, v: &str| headers.insert(k.to_owned(), v.to_owned());
    let (path, body, stream) = if r.interface == Interface::Mcp {
        let name = match via {
            Via::Gateway => format!("{TOOL_SERVER}__{TOOL}"),
            Via::Mock => TOOL.to_owned(),
        };
        let mut params = json!({ "name": name, "arguments": { "ms": cfg.mock.delay_ms, "text": prompt(cfg) } });
        set("accept", "application/json, text/event-stream");
        let era = if via == Via::Mock { McpEra::Modern } else { r.mcp_era.unwrap_or(McpEra::Modern) };
        match era {
            McpEra::Modern => {
                params["_meta"] = json!({
                    "io.modelcontextprotocol/protocolVersion": MCP_MODERN,
                    "io.modelcontextprotocol/clientCapabilities": {},
                });
                set("mcp-protocol-version", MCP_MODERN);
                set("mcp-method", "tools/call");
                set("mcp-name", &name);
            }
            // As a client of 2025-11-25 sends a call once its `initialize` was answered; the
            // gateway keeps no session, so the call needs none.
            McpEra::Legacy => {
                set("mcp-protocol-version", MCP_LEGACY);
            }
        }
        ("/mcp".to_owned(), json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }), false)
    } else {
        let method = if r.stream { "SendStreamingMessage" } else { "SendMessage" };
        set("a2a-version", A2A_VERSION);
        set("accept", if r.stream { "text/event-stream" } else { "application/json" });
        let path = match via {
            Via::Gateway => format!("/a2a/{REMOTE_AGENT}"),
            Via::Mock => "/a2a".to_owned(),
        };
        // Every call of a cell sends the same body, so the message id repeats: neither the
        // gateway nor the mock keeps messages by it.
        let params = json!({
            "message": { "messageId": "bench-message", "role": "ROLE_USER", "parts": [{ "text": prompt(cfg) }] },
            "metadata": { "mock/delay_ms": cfg.mock.delay_ms },
        });
        (path, json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }), r.stream)
    };
    RequestSpec { method: "POST".into(), path, headers, body: body.to_string(), stream, success: Success::JsonRpc }
}

fn body(cfg: &CellConfig, interface: Interface, name: &str, stream: bool, deterministic: bool) -> Value {
    let prompt = prompt(cfg);
    let n = cfg.request.max_tokens;
    let mut body = match interface {
        Interface::Gemini => {
            let mut generation = json!({ "maxOutputTokens": n });
            if deterministic {
                generation["temperature"] = json!(0);
            }
            return json!({
                "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
                "generationConfig": generation,
            });
        }
        Interface::Embeddings => return json!({ "model": name, "input": [prompt] }),
        Interface::Anthropic => json!({
            "model": name,
            "max_tokens": n,
            "messages": [{ "role": "user", "content": prompt }],
        }),
        Interface::Native => json!({
            "model": name,
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": prompt }] }],
            "max_output_tokens": n,
        }),
        Interface::Openai => json!({
            "model": name,
            "messages": [{ "role": "user", "content": prompt }],
            "max_tokens": n,
        }),
        Interface::Mcp | Interface::A2a => unreachable!("a tool call is built by tool()"),
    };
    // The response cache answers only calls that ask for temperature 0: a caller that does
    // expects the same answer to the same request.
    if deterministic {
        body["temperature"] = json!(0);
    }
    if stream {
        body["stream"] = json!(true);
        if interface == Interface::Openai {
            body["stream_options"] = json!({ "include_usage": true });
        }
    }
    body
}

fn path_below(interface: Interface, name: &str, stream: bool) -> String {
    match interface {
        Interface::Openai => "/v1/chat/completions".into(),
        Interface::Anthropic => "/v1/messages".into(),
        Interface::Gemini => {
            let call = if stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
            format!("/v1beta/models/{name}:{call}")
        }
        Interface::Native => "/gw/v1/chat".into(),
        Interface::Embeddings => "/v1/embeddings".into(),
        Interface::Mcp | Interface::A2a => unreachable!("a tool call is built by tool()"),
    }
}

#[cfg(test)]
mod tests {
    use pacod_gw_load::contract::{Mode, Stage};

    use super::*;
    use crate::model::{KeyVariant, LoadShape, MockProfile, RequestShape, WorkspaceVariant};

    fn cfg(interface: Interface, mode: GwMode, family: Family) -> CellConfig {
        CellConfig {
            request: RequestShape { interface, mode, ..RequestShape::default() },
            mock: MockProfile { family, ..MockProfile::default() },
            workspace: WorkspaceVariant::default(),
            key: KeyVariant::default(),
            load: LoadShape {
                mode: Mode::Concurrency,
                stages: vec![Stage { duration_s: 1, target: 1.0 }],
                max_in_flight: None,
                timeout_s: 10,
                max_calls: None,
                warmup_s: 0,
            },
        }
    }

    fn names() -> Names {
        Names {
            model: "bench-load-mock/gpt-mock".into(),
            provider: "bench-load-mock-openai".into(),
            upstream: "gpt-mock".into(),
        }
    }

    #[test]
    fn managed_and_proxy_calls_differ_in_path_and_model_name() {
        let m = build(&cfg(Interface::Openai, GwMode::Managed, Family::Openai), &names(), false);
        assert_eq!(m.path, "/v1/chat/completions");
        let body: Value = serde_json::from_str(&m.body).unwrap();
        assert_eq!(body["model"], "bench-load-mock/gpt-mock");
        assert_eq!(body["stream_options"]["include_usage"], true);
        let p = build(&cfg(Interface::Openai, GwMode::Proxy, Family::Openai), &names(), false);
        assert_eq!(p.path, "/proxy/bench-load-mock-openai/v1/chat/completions");
        assert_eq!(serde_json::from_str::<Value>(&p.body).unwrap()["model"], "gpt-mock");
        assert!(!p.headers.contains_key("x-gw-retries"), "the benchmark's mock costs nothing");
    }

    #[test]
    fn a_cached_cell_asks_for_the_cache_and_for_temperature_0() {
        let mut c = cfg(Interface::Gemini, GwMode::Managed, Family::Gemini);
        c.workspace.cache = CacheMode::Enforce;
        let s = build(&c, &names(), true);
        assert_eq!(s.headers["x-gw-cache"], "on");
        assert_eq!(s.headers["x-gw-retries"], "1");
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(body["generationConfig"]["temperature"], 0);
        assert!(s.path.ends_with(":streamGenerateContent?alt=sse"));
    }

    #[test]
    fn the_baseline_speaks_the_mocks_own_api() {
        let (s, auth) = baseline(&cfg(Interface::Openai, GwMode::Managed, Family::Anthropic), "claude-mock");
        assert_eq!(s.path, "/v1/messages");
        assert_eq!(auth, AuthHeader::XApiKey);
        assert_eq!(s.headers["anthropic-version"], "2023-06-01");
        let (g, _) = baseline(&cfg(Interface::Gemini, GwMode::Proxy, Family::Gemini), "gemini-mock");
        assert_eq!(g.path, "/emulate/gemini/v1beta/models/gemini-mock:streamGenerateContent?alt=sse");
    }

    fn tool_cfg(interface: Interface) -> CellConfig {
        let mut c = cfg(interface, GwMode::Managed, Family::Openai);
        c.request.prompt_words = 3;
        c.mock.delay_ms = 150;
        c.check(crate::model::TargetKind::Managed).unwrap();
        c
    }

    #[test]
    fn a_modern_mcp_call_carries_its_meta_and_the_three_headers() {
        let s = build(&tool_cfg(Interface::Mcp), &Names::default(), false);
        assert_eq!((s.method.as_str(), s.path.as_str(), s.stream), ("POST", "/mcp", false));
        assert_eq!(s.success, Success::JsonRpc);
        assert_eq!(s.headers["mcp-protocol-version"], "2026-07-28");
        assert_eq!(s.headers["mcp-method"], "tools/call");
        assert_eq!(s.headers["mcp-name"], "bench-mcp__wait");
        assert_eq!(s.headers["accept"], "application/json, text/event-stream");
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(body["method"], "tools/call");
        assert_eq!(body["params"]["name"], "bench-mcp__wait");
        assert_eq!(body["params"]["arguments"], json!({ "ms": 150, "text": "word word word" }));
        assert_eq!(body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"], "2026-07-28");
    }

    #[test]
    fn a_legacy_mcp_call_has_no_meta_and_names_its_revision_only() {
        let mut c = tool_cfg(Interface::Mcp);
        c.request.mcp_era = Some(McpEra::Legacy);
        let s = build(&c, &Names::default(), false);
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert!(body["params"].get("_meta").is_none());
        assert_eq!(body["params"]["name"], "bench-mcp__wait");
        assert_eq!(s.headers["mcp-protocol-version"], "2025-11-25");
        assert!(!s.headers.contains_key("mcp-method") && !s.headers.contains_key("mcp-name"));
        // The baseline speaks the mock's modern server whatever the client's revision.
        let (b, auth) = baseline(&c, "unused");
        assert_eq!(auth, AuthHeader::Authorization);
        assert_eq!(b.path, "/mcp");
        assert_eq!(b.headers["mcp-name"], "wait");
        assert_eq!(serde_json::from_str::<Value>(&b.body).unwrap()["params"]["name"], "wait");
        assert_eq!(b.success, Success::JsonRpc);
    }

    #[test]
    fn an_a2a_message_names_its_version_and_the_mocks_delay() {
        let mut c = tool_cfg(Interface::A2a);
        let s = build(&c, &Names::default(), false);
        assert_eq!((s.path.as_str(), s.stream), ("/a2a/bench-a2a", true));
        assert_eq!(s.headers["a2a-version"], "1.0");
        assert_eq!(s.headers["accept"], "text/event-stream");
        let body: Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(body["method"], "SendStreamingMessage");
        assert_eq!(body["params"]["metadata"]["mock/delay_ms"], 150);
        assert_eq!(body["params"]["message"]["parts"][0]["text"], "word word word");
        c.request.stream = false;
        let s = build(&c, &Names::default(), false);
        assert_eq!(serde_json::from_str::<Value>(&s.body).unwrap()["method"], "SendMessage");
        assert_eq!((s.stream, s.headers["accept"].as_str()), (false, "application/json"));
        let (b, _) = baseline(&c, "unused");
        assert_eq!(b.path, "/a2a");
        assert_eq!(b.body, s.body, "the agent sees the same message");
    }

    #[test]
    fn model_calls_keep_the_plain_success_and_their_json() {
        let s = build(&cfg(Interface::Openai, GwMode::Managed, Family::Openai), &names(), false);
        assert_eq!(s.success, Success::Http);
        assert!(!serde_json::to_string(&s).unwrap().contains("success"), "left out of the plan, as before");
    }
}
