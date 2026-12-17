//! `fiscenvo-asp serve` runs every part of the service in one process (development, small installations); the
//! other commands are the operator's tools (`cli`). Scaled deployments run `asp-api`, `asp-ap`, `asp-smp` and
//! `asp-worker` (docs/DEPLOYMENT.md).

#[tokio::main]
async fn main() {
    fiscenvo_asp::init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = fiscenvo_asp::cli::run(&args).await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
