use binance_mm::book::Book;
use binance_protocol::{DepthDelta, DepthSnapshot, Units};
use clap::{Parser, Subcommand};
use std::io::BufRead;
#[derive(Parser)]
#[command(about = "Binance deterministic research tools; live trading is not implemented")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    ArchiveCapture {
        #[arg(long)]
        source: std::path::PathBuf,
        #[arg(long)]
        archive: std::path::PathBuf,
        #[arg(long)]
        manifest: std::path::PathBuf,
        #[arg(long)]
        zstd: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    VerifyArchive {
        #[arg(long)]
        archive: std::path::PathBuf,
        #[arg(long)]
        manifest: std::path::PathBuf,
        #[arg(long)]
        zstd: std::path::PathBuf,
    },
    ReplayPrivate {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(long)]
        frames: std::path::PathBuf,
        #[arg(long)]
        journal: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    Capture {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(long)]
        output: std::path::PathBuf,
    },
    ReplayCapture {
        #[arg(long)]
        journal: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    Scenario {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(long)]
        events: std::path::PathBuf,
        #[arg(long)]
        journal: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    Resume {
        #[arg(long)]
        journal: std::path::PathBuf,
        #[arg(long)]
        events: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    Recover {
        #[arg(long)]
        journal: std::path::PathBuf,
        #[arg(long)]
        max_record_bytes: usize,
    },
    Replay {
        #[arg(long)]
        symbol: String,
        #[arg(long)]
        snapshot: std::path::PathBuf,
        #[arg(long)]
        deltas: std::path::PathBuf,
        #[arg(long)]
        units: std::path::PathBuf,
    },
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let fail = |e: String| std::io::Error::other(e);
    let (symbol, snapshot, deltas, units) = match Cli::parse().command {
        Command::ArchiveCapture {
            source,
            archive,
            manifest,
            zstd,
            max_record_bytes,
        } => {
            let result =
                binance_mm::archive::seal(&source, &archive, &manifest, &zstd, max_record_bytes)
                    .map_err(fail)?;
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        Command::VerifyArchive {
            archive,
            manifest,
            zstd,
        } => {
            let result = binance_mm::archive::verify(&archive, &manifest, &zstd).map_err(fail)?;
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        Command::ReplayPrivate {
            config,
            frames,
            journal,
            max_record_bytes,
        } => {
            let cfg: binance_mm::runtime::Config = serde_json::from_slice(&std::fs::read(config)?)?;
            if cfg.accounting.is_none() {
                return Err(fail("private replay requires accounting schema".into()).into());
            }
            let mut engine =
                binance_mm::runtime::DurableEngine::create(&journal, cfg, max_record_bytes)
                    .map_err(fail)?;
            let mut reader = std::io::BufReader::new(std::fs::File::open(frames)?);
            loop {
                let mut bytes = Vec::new();
                let mut bounded = std::io::Read::take(&mut reader, max_record_bytes as u64 + 1);
                let n = bounded.read_until(b'\n', &mut bytes)?;
                if n == 0 {
                    break;
                }
                if n > max_record_bytes {
                    return Err(fail("private frame capacity exceeded".into()).into());
                }
                let raw = String::from_utf8(bytes)?;
                engine
                    .apply(binance_mm::runtime::Event::PrivateFrame { raw })
                    .map_err(fail)?;
            }
            println!(
                "{}",
                serde_json::json!({"scope":"offline private replay; no network sends", "state":engine.state()})
            );
            return Ok(());
        }
        Command::Capture { config, output } => {
            let cfg = serde_json::from_slice(&std::fs::read(config)?)?;
            let stats = binance_mm::capture::run(cfg, &output).map_err(fail)?;
            println!("{}", serde_json::to_string(&stats)?);
            return Ok(());
        }
        Command::ReplayCapture {
            journal,
            max_record_bytes,
        } => {
            let stats = binance_mm::capture::replay(&journal, max_record_bytes).map_err(fail)?;
            println!("{}", serde_json::to_string(&stats)?);
            return Ok(());
        }
        Command::Scenario {
            config,
            events,
            journal,
            max_record_bytes,
        } => {
            let cfg: binance_mm::runtime::Config = serde_json::from_slice(&std::fs::read(config)?)?;
            let mut engine =
                binance_mm::runtime::DurableEngine::create(&journal, cfg, max_record_bytes)
                    .map_err(fail)?;
            for line in std::io::BufReader::new(std::fs::File::open(events)?).lines() {
                let event: binance_mm::runtime::Event = serde_json::from_str(&line?)?;
                engine.apply(event).map_err(fail)?;
            }
            println!(
                "{}",
                serde_json::json!({"scope":"offline lifecycle scenario; no network sends","state":engine.state()})
            );
            return Ok(());
        }
        Command::Resume {
            journal,
            events,
            max_record_bytes,
        } => {
            let mut engine = binance_mm::runtime::DurableEngine::resume(&journal, max_record_bytes)
                .map_err(fail)?;
            let mut reader = std::io::BufReader::new(std::fs::File::open(events)?);
            loop {
                let mut bytes = Vec::new();
                let mut bounded = std::io::Read::take(&mut reader, max_record_bytes as u64 + 1);
                let n = bounded.read_until(b'\n', &mut bytes)?;
                if n == 0 {
                    break;
                }
                if n > max_record_bytes {
                    return Err(fail("recovery event capacity exceeded".into()).into());
                }
                engine
                    .apply(serde_json::from_slice(&bytes)?)
                    .map_err(fail)?;
            }
            println!(
                "{}",
                serde_json::json!({"scope":"durable offline recovery; new risk remains blocked", "state":engine.state()})
            );
            return Ok(());
        }
        Command::Recover {
            journal,
            max_record_bytes,
        } => {
            let state = binance_mm::runtime::DurableEngine::recover(&journal, max_record_bytes)
                .map_err(fail)?;
            println!(
                "{}",
                serde_json::json!({"scope":"reconstructed state only; does not authorize trading","state":state})
            );
            return Ok(());
        }
        Command::Replay {
            symbol,
            snapshot,
            deltas,
            units,
        } => (symbol, snapshot, deltas, units),
    };
    let units: Units = serde_json::from_slice(&std::fs::read(units)?)?;
    let snapshot: DepthSnapshot = serde_json::from_slice(&std::fs::read(snapshot)?)?;
    let fail = |e: String| std::io::Error::other(e);
    let mut book = Book::new(symbol, units).map_err(fail)?;
    book.snapshot(1, snapshot).map_err(fail)?;
    let mut applied = 0;
    let mut ignored = 0;
    for line in std::io::BufReader::new(std::fs::File::open(deltas)?).lines() {
        let d = DepthDelta::parse(line?.as_bytes()).map_err(fail)?;
        if book.apply(1, &d).map_err(fail)? {
            applied += 1
        } else {
            ignored += 1
        }
    }
    println!(
        "{}",
        serde_json::json!({"ready":book.ready,"tradable":book.tradable(),"last_update_id":book.last,"applied":applied,"ignored":ignored,"best_bid":book.bids.last_key_value(),"best_ask":book.asks.first_key_value(),"scope":"L2 replay only; no trading"})
    );
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1)
    }
}
