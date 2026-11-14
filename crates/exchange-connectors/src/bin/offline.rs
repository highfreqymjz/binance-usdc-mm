#[path = "../main.rs"]
#[allow(dead_code)]
mod cli;

fn main() {
    if let Err(error) = cli::run_offline() {
        eprintln!("{error}");
        std::process::exit(2);
    }
}
