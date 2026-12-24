//! Read-only prospective measurement, with all rows frozen before connection.
use crate::Result;
use mm_core::joint::service_moments::{Atom, Kernel, Settlement};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

pub(super) struct Probe {
    kernel: Kernel,
    share: [f64; 2],
    writer: BufWriter<File>,
    last: Option<[i64; 2]>,
}

fn values(x: &Settlement) -> [f64; 9] {
    [
        x.fill[0],
        x.fill[1],
        x.squared[0],
        x.squared[1],
        x.fill_price[0],
        x.fill_price[1],
        x.cross,
        x.price,
        x.price_squared,
    ]
}
impl Probe {
    pub fn open(output: &Path) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("MM_PUBLIC_PACKET_ROWS") else {
            return Ok(None);
        };
        let (size, records): (u64, Vec<(usize, u64, u64, i64, bool, u64)>) =
            serde_json::from_reader(File::open(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if size == 0 {
            return Err("empty service size".into());
        }
        let mut rows: [Vec<Atom>; 4] = Default::default();
        let mut share = [0.; 2];
        for (mask, b, a, j, stop, w) in records {
            if !stop && (b > 0) != (a > 0) {
                share[usize::from(a > 0)] += w as f64;
            }
            rows.get_mut(mask).ok_or("invalid mask")?.push(Atom {
                weight: w as f64,
                service: [b, a],
                price: j as f64 / 2.,
                stop,
            });
        }
        if share.contains(&0.) {
            return Err("missing side".into());
        }
        share = share.map(|x| x / (share[0] + share[1]));
        let all = rows.iter().flatten().copied().collect::<Vec<_>>();
        let kernel = Kernel::build(&rows.each_ref().map(|x| x.as_slice()), [size; 2])?;
        let independent = Kernel::build(&[&all], [size; 2])?.settle([0; 2], [1.; 2])?;
        let conditional = kernel.settle([0; 2], [1.; 2])?;
        let mut writer = BufWriter::new(
            File::create_new(output.join("conditional.jsonl")).map_err(|e| e.to_string())?,
        );
        writeln!(
            writer,
            "{}",
            serde_json::json!([size, values(&independent), values(&conditional), share])
        )
        .map_err(|e| e.to_string())?;
        Ok(Some(Self {
            kernel,
            share,
            writer,
            last: None,
        }))
    }
    pub fn record(
        &mut self,
        engine: &mm_core::engine::Engine,
        px: [i64; 2],
        tx: u64,
        clock: &impl Fn() -> Result<u64>,
    ) -> Result<()> {
        if self.last.replace(px) == Some(px) {
            return Ok(());
        }
        let start = clock()?;
        let rates = engine.state().public_service_dynamics();
        let result = rates.and_then(|law| {
            let r = law.rates(&law.initial);
            let tilt = [0, 1].map(|s| r[s] / (r[0] + r[1]) / self.share[s]);
            let frozen = self.kernel.settle([0; 2], tilt)?;
            self.kernel
                .evolving([0; 2], &law, self.share)
                .map(|x| (r, values(&frozen), values(&x)))
        });
        let done = clock()?;
        writeln!(
            self.writer,
            "{}",
            serde_json::json!([tx, px, start, done, result])
        )
        .map_err(|e| e.to_string())
    }
    pub fn finish(&mut self) -> Result<()> {
        self.writer.flush().map_err(|e| e.to_string())
    }
}
