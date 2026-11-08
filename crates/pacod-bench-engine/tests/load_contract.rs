//! pacod-gw's load contract fixtures (vendor/pacod-gw/crates/pacod-gw-load/tests/contract),
//! which the agent's and the tester's tests read too: every client of the contract tests against
//! them (pacod-gw's CLAUDE.md). Each reads into its type and writes back the same JSON, and the
//! histogram vectors hold. A partial or broken vendored copy fails here first.

use std::path::PathBuf;

use pacod_bench_engine::model::TargetKind;
use pacod_bench_engine::plan::Suite;
use pacod_bench_engine::requests::{Names, build};
use pacod_gw_load::contract::{CONTRACT, ErrorBody, FEATURE_JSONRPC, Info, Prepare, Prepared, Report, Success};
use pacod_gw_load::histogram::{Histogram, bounds, index};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor/pacod-gw/crates/pacod-gw-load/tests/contract")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

fn round_trip<T: Serialize + DeserializeOwned>(name: &str) -> T {
    let original = fixture(name);
    let typed: T = serde_json::from_value(original.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(serde_json::to_value(&typed).unwrap(), original, "{name} does not write back the same");
    typed
}

#[test]
fn every_fixture_reads_and_writes_back_unchanged() {
    let info: Info = round_trip("info.json");
    assert_eq!(info.contract, CONTRACT, "the vendored agent speaks the contract this benchmark was built for");
    let p: Prepare = round_trip("prepare.json");
    assert!(!format!("{p:?}").contains(&p.key), "the key stays out of Debug");
    round_trip::<Prepare>("prepare-external.json");
    round_trip::<Prepared>("prepared.json");
    round_trip::<Report>("report.json");
    round_trip::<ErrorBody>("error.json");
    // What the tool cells rely on: an agent says it counts JSON-RPC errors, a plan asks for it,
    // and a report counts them apart.
    assert!(info.features.iter().any(|f| f == FEATURE_JSONRPC), "{:?}", info.features);
    let p: Prepare = round_trip("prepare-jsonrpc.json");
    assert_eq!(p.request.success, Success::JsonRpc);
    let r: Report = round_trip("report-jsonrpc.json");
    let rpc: u64 = r.intervals.iter().map(|i| i.errors.rpc).sum();
    assert!(rpc > 0 && r.intervals.iter().all(|i| i.errors.failed() >= i.errors.rpc));
    // An older side's report, without the field, reads as none.
    let old: Report = round_trip("report.json");
    assert!(old.intervals.iter().all(|i| i.errors.rpc == 0));
}

/// The fixture's MCP call is the benchmark's: the same path, headers and success, and the same
/// body but for the text.
#[test]
fn the_mcp_request_is_the_one_the_contract_fixture_shows() {
    let fixture: Prepare = serde_json::from_value(fixture("prepare-jsonrpc.json")).unwrap();
    let suite = Suite::parse(
        "name: x\nbase:\n  request: { interface: mcp }\n  mock: { delay_ms: 200 }\n  load: { stages: [{ duration_s: 1, target: 1 }] }\n",
    )
    .unwrap();
    let mut cfg = suite.base.clone();
    cfg.check(TargetKind::Managed).unwrap();
    let ours = build(&cfg, &Names::default(), false);
    let want = &fixture.request;
    assert_eq!(
        (&ours.method, &ours.path, ours.stream, ours.success),
        (&want.method, &want.path, want.stream, want.success)
    );
    assert_eq!(ours.headers, want.headers);
    let mut a: Value = serde_json::from_str(&ours.body).unwrap();
    let mut b: Value = serde_json::from_str(&want.body).unwrap();
    a["params"]["arguments"]["text"] = Value::Null;
    b["params"]["arguments"]["text"] = Value::Null;
    assert_eq!(a, b);
}

#[test]
fn the_histogram_vectors_hold() {
    let v = fixture("histogram.json");
    for pair in v["index"].as_array().unwrap() {
        assert_eq!(u64::from(index(pair[0].as_u64().unwrap())), pair[1].as_u64().unwrap(), "{pair}");
    }
    for row in v["bounds"].as_array().unwrap() {
        let b = bounds(row[0].as_u64().unwrap() as u32);
        assert_eq!(b, (row[1].as_u64().unwrap(), row[2].as_u64().unwrap()), "{row}");
    }
    let h: Histogram = serde_json::from_value(v["histogram"].clone()).unwrap();
    for pair in v["percentiles"].as_array().unwrap() {
        assert_eq!(h.percentile(pair[0].as_f64().unwrap()), pair[1].as_f64().unwrap(), "{pair}");
    }
}
