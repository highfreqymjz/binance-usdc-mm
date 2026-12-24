from pathlib import Path
p=Path('crates/exchange-connectors/src/stream.rs')
s=p.read_text()
a=s.index('                let read_timeout = if backlog')
b=s.index('                if options.restart',a)
s=s[:a]+'''                // A yielded socket can still have frames inside TLS or the
                // websocket decoder. Drain it without a zero-time poll. Every
                // pass still checks rotation, restart, keepalive and pings.
                if !backlog {
                    network::wait_ready(&mut poll, &mut events, Some(wake.saturating_duration_since(now)))?;
                    if let Some(index) = events.iter().filter(|e| e.is_readable())
                        .filter_map(|e| e.token().0.checked_sub(1)).find(|&i| i < links.len())
                    {
                        first_link = index;
                    }
                }
'''+s[b:]
s=s.replace('''                let (left, right) = links.split_at_mut(first_link);
                for link in right.iter_mut().chain(left.iter_mut()) {''','''                for link in reader_order(&mut links, first_link) {''')
i=s.index('/// The production session:')
s=s[:i]+'''fn reader_order<T>(links: &mut [T], first: usize) -> impl Iterator<Item = &mut T> {
    let (left, right) = links.split_at_mut(first);
    right.iter_mut().chain(left.iter_mut())
}

#[test]
fn saturated_reader_rotation_keeps_every_registration_once() {
    let mut links = ["depth", "trades"];
    let mut first = 0;
    for expected in [["depth", "trades"], ["trades", "depth"], ["depth", "trades"]] {
        assert!(reader_order(&mut links, first).copied().eq(expected));
        first = (first + 1) % links.len();
    }
    assert_eq!(links, ["depth", "trades"]);
    assert!(reader_order(&mut ["private"], 0).copied().eq(["private"]));
}

'''+s[i:]
p.write_text(s)
p=Path('crates/mm-core/src/engine.rs')
s=p.read_text()
i=s.index('    fn note_touch(')
j=s.index('    fn distance_before(',i)
s=s[:i]+'''    fn note_touch(&mut self, ms: u64, id: u64, mut top: [Option<i64>; 2]) {
        if let Some(&(old, prior)) = self.touch_history.get(&ms) {
            if old > id { return; }
            if old == id {
                // Same native update on L1 and L2: neither is entitled to
                // override contradictory or ambiguous external liquidity.
                for side in 0..2 {
                    if top[side] != prior[side] { top[side] = None; }
                }
                if top == prior { return; }
            }
        }
        self.touch_history.insert(ms, (id, top));
        if self.touch_history.len() > Self::CAPACITY
            && let Some(&(oldest, _)) = self.touch_history.get_min()
        {
            self.touch_history.remove(&oldest);
        }
    }
'''+s[j:]
s=s.replace('''    p.restart(2);''','''    // The later L2 delivery cannot displace an already known newer
    // ticker. A conflict at the very same id affects only that side.
    assert_eq!(p.distance_before(12, 1, 103), Some(0));
    p.note_touch(11, 3, [Some(99), Some(104)]);
    assert_eq!(p.distance_before(12, 1, 104), None);
    assert_eq!(p.distance_before(12, -1, 99), None);
    p.note_touch(12, 4, [Some(100), Some(102)]);
    assert_eq!(p.distance_before(12, 1, 102), None);
    assert_eq!(p.distance_before(13, 1, 102), Some(0));
    p.restart(2);''')
p.write_text(s)
p=Path('crates/mm-core/src/engine/market_evidence.rs')
s=p.read_text().replace('''        serde_json::json!({
            "cursor_fields"''','''        let depth = cursor(PublicStream::DepthDelta);
        let ticker = cursor(PublicStream::BookTicker);
        let lead = ticker.zip(depth).filter(|(a,b)| a.0 == b.0)
            .and_then(|(a,b)| Some((a.1? > b.1?, i128::from(a.2?) - i128::from(b.2?))));
        serde_json::json!({
            "ticker_ahead": lead.map(|p| p.0),
            "ticker_minus_depth_ms": lead.map(|p| p.1),
            "cursor_fields"''').replace('"ticker": cursor(PublicStream::BookTicker), "depth": cursor(PublicStream::DepthDelta),','"ticker": ticker, "depth": depth,')
p.write_text(s)
