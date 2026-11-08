use binance_protocol::{DepthDelta, DepthSnapshot, Result, Units};
use std::collections::BTreeMap;
#[derive(Debug, Clone)]
pub struct Book {
    pub symbol: String,
    pub units: Units,
    pub epoch: u64,
    pub last: u64,
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
    pub ready: bool,
    bridged: bool,
    halted: bool,
}
impl Book {
    pub fn new(symbol: String, units: Units) -> Result<Self> {
        units.validate()?;
        if symbol.is_empty() {
            return Err("empty symbol".into());
        }
        Ok(Self {
            symbol,
            units,
            epoch: 0,
            last: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            ready: false,
            bridged: false,
            halted: true,
        })
    }
    pub fn snapshot(&mut self, epoch: u64, s: DepthSnapshot) -> Result<()> {
        if epoch <= self.epoch {
            return Err("snapshot requires new epoch".into());
        }
        self.ready = false;
        self.halted = true;
        let bids = self.levels(&s.bids)?;
        let asks = self.levels(&s.asks)?;
        Self::uncrossed(&bids, &asks)?;
        self.bids = bids;
        self.asks = asks;
        self.epoch = epoch;
        self.last = s.last_update_id;
        self.bridged = false;
        self.halted = false;
        Ok(())
    }
    fn levels(&self, rows: &[[String; 2]]) -> Result<BTreeMap<i64, i64>> {
        let mut out = BTreeMap::new();
        for row in rows {
            let (p, q) = self.units.level(row)?;
            if q > 0 {
                out.insert(p, q);
            }
        }
        Ok(out)
    }
    fn uncrossed(b: &BTreeMap<i64, i64>, a: &BTreeMap<i64, i64>) -> Result<()> {
        if let (Some((bid, _)), Some((ask, _))) = (b.last_key_value(), a.first_key_value())
            && bid >= ask
        {
            return Err("crossed book".into());
        }
        Ok(())
    }
    pub fn apply(&mut self, epoch: u64, d: &DepthDelta) -> Result<bool> {
        if epoch != self.epoch {
            return Err("stale epoch".into());
        }
        if self.halted {
            return Err("resnapshot required".into());
        }
        if d.s != self.symbol || d.e != "depthUpdate" || d.first > d.u {
            self.ready = false;
            self.halted = true;
            return Err("invalid depth identity".into());
        }
        if (!self.bridged && d.u < self.last) || (self.bridged && d.u <= self.last) {
            return Ok(false);
        }
        let link = if self.bridged {
            d.pu == self.last
        } else {
            d.first <= self.last && self.last <= d.u
        };
        if !link {
            self.ready = false;
            self.halted = true;
            return Err("depth gap: resnapshot required".into());
        }
        if self.bridged && !self.ready {
            return Err("book invalidated".into());
        }
        let update = || -> Result<_> {
            let mut b = self.bids.clone();
            let mut a = self.asks.clone();
            for (rows, map) in [(&d.b, &mut b), (&d.a, &mut a)] {
                for row in rows {
                    let (p, q) = self.units.level(row)?;
                    if q == 0 {
                        map.remove(&p);
                    } else {
                        map.insert(p, q);
                    }
                }
            }
            Self::uncrossed(&b, &a)?;
            Ok((b, a))
        };
        match update() {
            Ok((b, a)) => {
                self.bids = b;
                self.asks = a;
                self.last = d.u;
                self.bridged = true;
                self.ready = true;
                Ok(true)
            }
            Err(e) => {
                self.ready = false;
                self.halted = true;
                Err(e)
            }
        }
    }
}
