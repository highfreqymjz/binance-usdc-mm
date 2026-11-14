//! Run offline model diagnostic jobs without loading a venue adapter.
use std::io::{Read, Write};
fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 5 {
        return Err(
            "usage: core-model <compile-diagnostic|job> <input.json> <new-output.json> <maximum-bytes>"
                .into(),
        );
    }
    let limit: u64 = args[4].parse().map_err(|_| "invalid input byte limit")?;
    if limit == 0 || limit == u64::MAX {
        return Err("invalid input byte limit".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&args[2])
        .map_err(|e| e.to_string())?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("model program exceeds byte budget".into());
    }
    let compiled = match args[1].as_str() {
        "compile-diagnostic" => {
            let program: mm_core::joint::compile::Program =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            serde_json::json!({
                "purpose": "diagnostic_only",
                "publishable": false,
                "compiled": program.compile().map_err(|e| e.to_string())?,
            })
        }
        "job" => {
            let job: mm_core::joint::job::Job =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            job.run()?
        }
        _ => return Err("unknown core-model operation".into()),
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&args[3]).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file, &compiled).map_err(|e| e.to_string())?;
    file.write_all(b"\n").map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
