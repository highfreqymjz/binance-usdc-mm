// Isolated duplicate detection, excluding price parsing and actual map edits.
use std::{collections::BTreeSet, hint::black_box, io::{self,BufRead}, time::Instant};

fn main() {
    for (i,line) in io::stdin().lock().lines().enumerate() {
        let prices: Vec<i64> = line.unwrap().split_whitespace().map(|s| s.parse().unwrap()).collect();
        let mut ns = [0;2];
        for k in [i%2,1-i%2] {
            let slice = black_box(&prices);
            let begin = Instant::now();
            let ordered = k==1 && (slice.windows(2).all(|p| p[0]<p[1]) ||
                                  slice.windows(2).all(|p| p[0]>p[1]));
            let mut seen = BTreeSet::new();
            let ok = ordered || slice.iter().all(|x|seen.insert(*x));
            drop(seen);
            ns[k]=begin.elapsed().as_nanos();
            assert!(black_box(ok));
        }
        println!("{} {} {}",prices.len(),ns[0],ns[1]);
    }
}
