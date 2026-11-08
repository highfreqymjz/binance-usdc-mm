use clap::Parser;
use std::io::{Read, Write};
#[derive(Parser)]
#[command(
    about = "Offline joint model fitting, inference and control; never sends exchange orders"
)]
struct Args {
    #[arg(long)]
    input: std::path::PathBuf,
    #[arg(long)]
    output: Option<std::path::PathBuf>,
    #[arg(long)]
    maximum_input_bytes: u64,
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let limit = args
        .maximum_input_bytes
        .checked_add(1)
        .ok_or("input bound overflow")?;
    let mut bytes = Vec::new();
    std::fs::File::open(args.input)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > args.maximum_input_bytes {
        return Err("model job exceeds input byte capacity".into());
    }
    let job: binance_mm::joint::job::Job = serde_json::from_slice(&bytes)?;
    let output = job.run().map_err(std::io::Error::other)?;
    let bytes = serde_json::to_vec_pretty(&output)?;
    if let Some(path) = args.output {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&bytes)?;
        stdout.write_all(b"\n")?;
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
