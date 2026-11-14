use clap::{Parser, Subcommand};
use exchange_connectors::{
    execution::Binding, observation_bridge::ModelRelease, training_export::Hashed,
};
use mm_core::{engine::Config, joint::adverse_selection::GateTable};
use mm_sim::{production_replay, recording::Spec};
use serde::Serialize;
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Parser)]
#[command(about = "Offline production-kernel replay with a virtual venue")]
struct Cli {
    #[arg(long, global = true, default_value_t = 64 << 20)]
    maximum_bytes: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Replay recorded Binance public frames through the production Session and Engine.
    SimReplay {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        release: PathBuf,
        #[arg(long)]
        gate: Option<PathBuf>,
        #[arg(long)]
        options: PathBuf,
        #[arg(long)]
        l2: PathBuf,
        #[arg(long)]
        market: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        symbol: String,
    },
    /// Generate Binance frames and feed them through the same production replay path.
    SimGenerate {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        release: PathBuf,
        #[arg(long)]
        gate: Option<PathBuf>,
        #[arg(long)]
        options: PathBuf,
        #[arg(long)]
        generator: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        symbol: String,
    },
}

fn read_bounded(path: &Path, maximum: usize) -> Result<Vec<u8>, String> {
    let mut file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let limit = u64::try_from(maximum)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or("--maximum-bytes is too large")?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() > maximum {
        return Err(format!("{} exceeds --maximum-bytes", path.display()));
    }
    Ok(bytes)
}

fn json<T: serde::de::DeserializeOwned>(path: &Path, maximum: usize) -> Result<T, String> {
    serde_json::from_slice(&read_bounded(path, maximum)?)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn service(path: &Path, maximum: usize, symbol: &str) -> Result<(Binding, Config), String> {
    let value: serde_json::Value = json(path, maximum)?;
    let binding: Binding =
        serde_json::from_value(value["binding"].clone()).map_err(|e| e.to_string())?;
    if binding.contract.identity.instrument != symbol {
        return Err("CLI symbol does not match service binding".into());
    }
    let config: Config =
        serde_json::from_value(value["core"].clone()).map_err(|e| e.to_string())?;
    Ok((binding, config))
}

fn release(path: &Path, maximum: usize) -> Result<(ModelRelease, String), String> {
    let bytes = read_bounded(path, maximum)?;
    let sha = exchange_connectors::hash(&bytes);
    let value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok((value, sha))
}

fn gate(path: Option<&Path>, maximum: usize) -> Result<Option<GateTable>, String> {
    path.map(|p| json(p, maximum)).transpose()
}

fn write_report(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let mut file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::SimReplay {
            service: service_path,
            release: release_path,
            gate: gate_path,
            options,
            l2,
            market,
            output,
            scratch,
            symbol,
        } => {
            let (binding, config) = service(&service_path, cli.maximum_bytes, &symbol)?;
            let options = json(&options, cli.maximum_bytes)?;
            let (release, release_sha256) = release(&release_path, cli.maximum_bytes)?;
            let gate = gate(gate_path.as_deref(), cli.maximum_bytes)?;
            let mut public =
                Hashed::new(File::open(&l2).map_err(|e| format!("{}: {e}", l2.display()))?);
            let mut market_input =
                Hashed::new(File::open(&market).map_err(|e| format!("{}: {e}", market.display()))?);
            let started = Instant::now();
            let report = production_replay::run(
                binding,
                config,
                Some(release),
                gate,
                options,
                BufReader::with_capacity(1 << 20, &mut public),
                BufReader::with_capacity(1 << 20, &mut market_input),
                &symbol,
                &scratch,
            )
            .map_err(|e| e.to_string())?;
            let inputs = [
                public.finish(&l2.display().to_string()),
                market_input.finish(&market.display().to_string()),
            ];
            write_report(
                &output,
                &serde_json::json!({
                    "inputs": inputs, "release_sha256": release_sha256,
                    "elapsed_seconds": started.elapsed().as_secs_f64(), "report": report,
                }),
            )
        }
        Command::SimGenerate {
            service: service_path,
            release: release_path,
            gate: gate_path,
            options,
            generator,
            output,
            scratch,
            symbol,
        } => {
            let (binding, config) = service(&service_path, cli.maximum_bytes, &symbol)?;
            let options = json(&options, cli.maximum_bytes)?;
            let generator_bytes = read_bounded(&generator, cli.maximum_bytes)?;
            let generated: Spec =
                serde_json::from_slice(&generator_bytes).map_err(|e| e.to_string())?;
            let generator_sha256 = exchange_connectors::hash(&generator_bytes);
            let (release, release_sha256) = release(&release_path, cli.maximum_bytes)?;
            let gate = gate(gate_path.as_deref(), cli.maximum_bytes)?;
            let started = Instant::now();
            let report = production_replay::run_generated(
                binding,
                config,
                Some(release),
                gate,
                options,
                &generated,
                &symbol,
                &scratch,
            )
            .map_err(|e| e.to_string())?;
            write_report(
                &output,
                &serde_json::json!({
                    "generator_spec_sha256": generator_sha256, "release_sha256": release_sha256,
                    "elapsed_seconds": started.elapsed().as_secs_f64(), "report": report,
                }),
            )
        }
    }
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("{error}");
        std::process::exit(2);
    }
}
