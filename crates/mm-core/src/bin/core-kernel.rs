//! Offline non-network reactor executable. Input contains normalized facts only.
use mm_core::{
    engine::{Config, Engine},
    input::Frame,
};
use std::{
    io::{BufRead, Read, Write},
    path::Path,
};
fn run() -> Result<(), String> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 6 {
        return Err("usage: core-kernel <create|resume> <config.json> <frames.ndjson> <journal.wal> <maximum-bytes>".into());
    }
    let limit: usize = args[5].parse().map_err(|_| "invalid byte budget")?;
    if limit == 0 {
        return Err("zero input byte budget".into());
    }
    let mut engine = match args[1].as_str() {
        "create" => {
            let mut bytes = Vec::new();
            std::fs::File::open(&args[2])
                .map_err(|e| e.to_string())?
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > limit {
                return Err("config exceeds byte budget".into());
            }
            let config: Config = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            Engine::create(Path::new(&args[4]), config, limit)?
        }
        "resume" => Engine::resume(Path::new(&args[4]), limit)?,
        _ => return Err("unknown core-kernel mode".into()),
    };
    let file = std::fs::File::open(&args[3]).map_err(|e| e.to_string())?;
    let mut input = std::io::BufReader::new(file);
    let mut output = std::io::stdout().lock();
    loop {
        let mut bytes = Vec::new();
        let read = (&mut input)
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        if bytes.len() > limit {
            return Err("normalized frame exceeds byte budget".into());
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if let Some(event) = value.get("event") {
            let event: mm_core::engine::Event =
                serde_json::from_value(event.clone()).map_err(|e| e.to_string())?;
            let sequence = engine.apply(event)?;
            serde_json::to_writer(&mut output, &serde_json::json!({"wal_sequence":sequence}))
                .map_err(|e| e.to_string())?;
            output.write_all(b"\n").map_err(|e| e.to_string())?;
            continue;
        }
        let frame: Frame = serde_json::from_value(value).map_err(|e| e.to_string())?;
        let next_id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command identity overflow")?;
        let result = engine.process(frame, next_id)?;
        serde_json::to_writer(&mut output, &result).map_err(|e| e.to_string())?;
        output.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    output.flush().map_err(|e| e.to_string())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
