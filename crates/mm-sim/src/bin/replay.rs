use clap::{Parser, Subcommand};
use exchange_connectors::execution::Binding;
use mm_core::engine::Config;
use mm_sim::{
    release_calibration,
    training_export::{self, Dataset, Hashed},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(about = "Recorded-data calibration/export and no-send Decision Shadow")]
struct Cli {
    #[arg(long, global = true, default_value_t = 64 << 20)]
    maximum_bytes: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the production no-send Decision Shadow on recorded Binance public data.
    ShadowRecorded {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        public: PathBuf,
        #[arg(long)]
        market: PathBuf,
        #[arg(long, default_value_t = false)]
        resume: bool,
        #[arg(long)]
        duration_ms: Option<u64>,
    },
    /// Fit declared release parameters from a compatible exported dataset.
    CalibrateRelease {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        report: PathBuf,
    },
    /// Rebuild a calibration from frozen inputs and compare both outputs.
    VerifyCalibration {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        release_build: PathBuf,
        #[arg(long)]
        report: PathBuf,
    },
    /// Replay recorded evidence through production Session and export observed feature sequences.
    ExportTraining {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long, conflicts_with = "l2", required_unless_present = "l2")]
        evidence_wal: Option<PathBuf>,
        #[arg(long)]
        l2: Option<PathBuf>,
        #[arg(long, requires = "l2")]
        market: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        maximum_records: Option<u64>,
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

fn create(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn write_new_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let mut file = create(path)?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

/// A production calibration must be tied to the source bytes exported from a
/// public Binance recording. Dataset metadata alone is caller-controlled and
/// cannot establish this link.
fn verify_recorded_dataset(bytes: &[u8]) -> Result<(), String> {
    let dataset: Dataset = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if !matches!(
        dataset.source_kind.as_str(),
        "evidence_wal" | "binance_l2_recording"
    ) {
        return Err(format!(
            "calibrate-release accepts only Binance evidence WAL or L2 recording exports; got {:?}",
            dataset.source_kind
        ));
    }
    if dataset.inputs.is_empty() {
        return Err("recorded dataset has no source files; refusing calibration".into());
    }
    let received = dataset
        .sequences
        .iter()
        .map(|sequence| sequence.received.len())
        .sum::<usize>();
    if dataset.symbol.is_empty() || dataset.replayed == 0 || received == 0 {
        return Err("recorded dataset has no replayed public observations".into());
    }
    let mut source_paths = std::collections::BTreeSet::new();
    for input in &dataset.inputs {
        if input.bytes == 0
            || !Path::new(&input.path).is_absolute()
            || !source_paths.insert(&input.path)
            || input.sha256.len() != 64
            || !input.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "dataset source identity is incomplete or not reproducible: {:?}",
                input.path
            ));
        }
        let mut file =
            File::open(&input.path).map_err(|e| format!("recorded source {}: {e}", input.path))?;
        let mut hasher = Sha256::new();
        let mut length = 0u64;
        let mut buffer = [0u8; 1 << 20];
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|e| format!("read recorded source {}: {e}", input.path))?;
            if count == 0 {
                break;
            }
            length = length
                .checked_add(count as u64)
                .ok_or_else(|| format!("recorded source length overflow: {}", input.path))?;
            hasher.update(&buffer[..count]);
        }
        let digest = format!("{:x}", hasher.finalize());
        if length != input.bytes || digest != input.sha256.to_ascii_lowercase() {
            return Err(format!(
                "recorded source changed since export: {}",
                input.path
            ));
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::ShadowRecorded {
            service,
            public,
            market,
            resume,
            duration_ms,
        } => {
            let config: exchange_connectors::daemon::ConfigFile =
                json(&service, cli.maximum_bytes)?;
            let duration = duration_ms.map(std::time::Duration::from_millis);
            let report =
                mm_sim::run_recorded_decision_shadow(config, public, market, resume, duration)
                    .map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string(&report).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        Command::CalibrateRelease {
            plan,
            dataset,
            output,
            report,
        } => {
            let plan: release_calibration::Plan = json(&plan, cli.maximum_bytes)?;
            let dataset = read_bounded(&dataset, cli.maximum_bytes)?;
            verify_recorded_dataset(&dataset)?;
            let (build, fitted) =
                release_calibration::calibrate(&plan, &dataset).map_err(|e| e.to_string())?;
            write_new_json(&output, &build)?;
            write_new_json(&report, &fitted)?;
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "calibration_version": fitted.calibration_version,
                    "dataset_sha256": fitted.dataset_sha256,
                    "no_data": fitted.no_data,
                }))
                .map_err(|e| e.to_string())?
            );
            Ok(())
        }
        Command::VerifyCalibration {
            plan,
            dataset,
            release_build,
            report,
        } => {
            let plan: release_calibration::Plan = json(&plan, cli.maximum_bytes)?;
            let dataset = read_bounded(&dataset, cli.maximum_bytes)?;
            verify_recorded_dataset(&dataset)?;
            let expected_build: mm_core::contracts::ReleaseBuild =
                json(&release_build, cli.maximum_bytes)?;
            let expected_report: release_calibration::Report = json(&report, cli.maximum_bytes)?;
            release_calibration::verify_calibration(
                &plan,
                &dataset,
                &expected_build,
                &expected_report,
            )
            .map_err(|error| error.to_string())?;
            println!("{{\"verified\":true}}");
            Ok(())
        }
        Command::ExportTraining {
            service: service_path,
            spec,
            evidence_wal,
            l2,
            market,
            output,
            scratch,
            maximum_records,
        } => {
            let value: serde_json::Value = json(&service_path, cli.maximum_bytes)?;
            let binding: Binding =
                serde_json::from_value(value["binding"].clone()).map_err(|e| e.to_string())?;
            let symbol = binding.contract.identity.instrument.clone();
            let core: Config =
                serde_json::from_value(value["core"].clone()).map_err(|e| e.to_string())?;
            let spec: training_export::Spec = json(&spec, cli.maximum_bytes)?;
            let mut exporter = training_export::Exporter::new(binding, core, spec, &scratch)
                .map_err(|e| e.to_string())?;
            let (kind, inputs) = if let Some(wal) = evidence_wal {
                let inputs = training_export::replay_evidence_wal(
                    &mut exporter,
                    &wal,
                    cli.maximum_bytes,
                    maximum_records,
                )
                .map_err(|e| e.to_string())?;
                ("evidence_wal", inputs)
            } else {
                let l2 = l2.as_ref().ok_or("--l2 or --evidence-wal required")?;
                let market = market
                    .as_ref()
                    .ok_or("a Binance recording needs --market")?;
                let l2_identity = if l2.as_os_str() == "-" {
                    "-".to_owned()
                } else {
                    std::fs::canonicalize(l2)
                        .map_err(|e| format!("{}: {e}", l2.display()))?
                        .display()
                        .to_string()
                };
                let market_identity = std::fs::canonicalize(market)
                    .map_err(|e| format!("{}: {e}", market.display()))?
                    .display()
                    .to_string();
                let public_input: Box<dyn Read> = if l2.as_os_str() == "-" {
                    Box::new(std::io::stdin())
                } else {
                    Box::new(File::open(l2).map_err(|e| format!("{}: {e}", l2.display()))?)
                };
                let mut public = Hashed::new(public_input);
                let mut other = Hashed::new(
                    File::open(market).map_err(|e| format!("{}: {e}", market.display()))?,
                );
                let replay = training_export::replay_binance(
                    &mut exporter,
                    BufReader::with_capacity(1 << 20, &mut public),
                    BufReader::with_capacity(1 << 20, &mut other),
                    &symbol,
                    maximum_records,
                )
                .map_err(|e| e.to_string())?;
                eprintln!(
                    "{}",
                    serde_json::to_string(&replay).map_err(|e| e.to_string())?
                );
                (
                    "binance_l2_recording",
                    vec![public.finish(&l2_identity), other.finish(&market_identity)],
                )
            };
            let dataset = exporter
                .finish(kind, &symbol, inputs)
                .map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(&dataset).map_err(|e| e.to_string())?;
            let mut file = create(&output)?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "dataset_sha256": exchange_connectors::hash(&bytes),
                    "bytes": bytes.len(),
                    "sequences": dataset.sequences.len(),
                    "records": dataset.sequences.iter().map(|s| s.received.len()).sum::<usize>(),
                    "signatures": dataset.signatures,
                    "breaks": dataset.breaks,
                    "refused": dataset.refused,
                }))
                .map_err(|e| e.to_string())?
            );
            Ok(())
        }
    }
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("{error}");
        std::process::exit(2);
    }
}
