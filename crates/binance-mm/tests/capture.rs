use binance_mm::{
    capture::{self, CaptureConfig},
    journal::Journal,
    recording::Recorder,
};
use binance_protocol::metadata;
use serde_json::{Value, json};
fn metadata() -> Value {
    json!({"symbols":[{"symbol":"TESTUSDC","status":"TRADING","contractType":"PERPETUAL","baseAsset":"TEST","quoteAsset":"USDC","marginAsset":"USDC","underlyingType":"COIN","pricePrecision":8,"quantityPrecision":0,"timeInForce":["GTC","GTX"],"filters":[{"filterType":"PRICE_FILTER","minPrice":"0.5","maxPrice":"100000","tickSize":"0.50"},{"filterType":"LOT_SIZE","minQty":"0.01","maxQty":"100","stepSize":"0.010"},{"filterType":"MIN_NOTIONAL","notional":"5"},{"filterType":"PERCENT_PRICE","multiplierUp":"1.1","multiplierDown":"0.9"}]}]})
}
fn cfg() -> CaptureConfig {
    let mut c: CaptureConfig =
        serde_json::from_str(include_str!("../../../examples/capture.json")).unwrap();
    c.symbol = "TESTUSDC".into();
    c
}
#[test]
fn compile_uses_grids_and_preserves_other_filters() {
    let i = metadata::compile(metadata().to_string().as_bytes(), "TESTUSDC", 5).unwrap();
    assert_eq!(i.rules.units.price_decimals, 1);
    assert_eq!(i.rules.units.quantity_decimals, 2);
    assert_eq!(i.rules.units.tick, 5);
    assert_eq!(i.rules.units.lot, 1);
    assert_eq!(i.rules.min_notional_product_atoms, 5000);
    assert_eq!(i.additional_filters.len(), 1);
    assert!(i.rules.check(1000, 5, false).is_ok());
}
#[test]
fn metadata_rejects_duplicates_and_wrong_settlement() {
    let mut v = metadata();
    v["symbols"][0]["marginAsset"] = json!("USDT");
    assert!(metadata::compile(v.to_string().as_bytes(), "TESTUSDC", 1).is_err());
    let mut v = metadata();
    let duplicate = v["symbols"][0].clone();
    v["symbols"].as_array_mut().unwrap().push(duplicate);
    assert!(metadata::compile(v.to_string().as_bytes(), "TESTUSDC", 1).is_err());
}
fn start(j: &mut Journal) {
    j.append(&json!({"kind":"capture_start","schema":1,"config":cfg()}))
        .unwrap();
}
fn epoch(j: &mut Journal, n: u64) {
    j.append(&json!({"kind":"epoch_start","epoch":n})).unwrap();
    j.append(&json!({"kind":"metadata","epoch":n,"raw":metadata().to_string()}))
        .unwrap();
}
fn frame(j: &mut Journal, epoch: u64, first: u64, u: u64, pu: u64) {
    let raw=json!({"e":"depthUpdate","s":"TESTUSDC","U":first,"u":u,"pu":pu,"E":1,"T":1,"b":[["99.5","1.2"]],"a":[]}).to_string();
    j.append(&json!({"kind":"frame","epoch":epoch,"source":"public","raw":raw}))
        .unwrap();
}
fn snapshot(j: &mut Journal, n: u64, id: u64) {
    j.append(&json!({"kind":"snapshot","epoch":n,"raw":json!({"lastUpdateId":id,"bids":[["99.5","1.0"]],"asks":[["100.5","1.0"]]}).to_string()})).unwrap();
}
#[test]
fn capture_replay_buffers_presnapshot_frames_and_requires_seal() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("capture");
    let mut j = Journal::create(&p, 65536).unwrap();
    start(&mut j);
    epoch(&mut j, 1);
    frame(&mut j, 1, 9, 11, 8);
    snapshot(&mut j, 1, 10);
    assert!(capture::replay(&p, 65536).is_err());
    j.append(&json!({"kind":"capture_end","stats":{"epochs":1,"frames":1,"applied_depth":1,"ready":true}})).unwrap();
    let s = capture::replay(&p, 65536).unwrap();
    assert!(s.ready);
    assert_eq!(s.applied_depth, 1);
}
#[test]
fn gap_is_replayed_then_retired_before_fresh_epoch() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("capture");
    let mut j = Journal::create(&p, 65536).unwrap();
    start(&mut j);
    epoch(&mut j, 1);
    snapshot(&mut j, 1, 10);
    frame(&mut j, 1, 9, 11, 8);
    frame(&mut j, 1, 13, 13, 12);
    j.append(&json!({"kind":"epoch_failure","epoch":1,"reason":"gap"}))
        .unwrap();
    epoch(&mut j, 2);
    frame(&mut j, 2, 19, 21, 18);
    snapshot(&mut j, 2, 20);
    j.append(&json!({"kind":"capture_end","stats":{"epochs":2,"frames":3,"applied_depth":2,"ready":true}})).unwrap();
    let s = capture::replay(&p, 65536).unwrap();
    assert!(s.ready);
    assert_eq!(s.epochs, 2);
}
#[test]
fn async_recorder_flushes_before_finish_returns() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("capture");
    let r = Recorder::create(&p, 16, 65536).unwrap();
    for n in 0..8 {
        r.append(json!({"n":n})).unwrap()
    }
    r.finish().unwrap();
    let records = Journal::read(&p, 65536).unwrap();
    assert_eq!(records.len(), 8);
    for (n, r) in records.iter().enumerate() {
        assert_eq!(r.payload["n"], n)
    }
}
#[test]
fn raw_corruption_cannot_be_hidden_by_end_seal() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("capture");
    let mut j = Journal::create(&p, 65536).unwrap();
    start(&mut j);
    epoch(&mut j, 1);
    j.append(&json!({"kind":"frame","epoch":1,"raw":"invalid JSON"}))
        .unwrap();
    j.append(&json!({"kind":"capture_end","stats":{"epochs":1,"frames":1,"applied_depth":0,"ready":false}})).unwrap();
    assert!(capture::replay(&p, 65536).is_err());
}
