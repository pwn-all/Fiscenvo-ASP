//! `fiscenvo-asp serve` runs every part of the service in one process (development, small installations); the
//! other commands are the operator's tools (`cli`). Scaled deployments run `asp-api`, `asp-ap`, `asp-smp` and
//! `asp-worker` (docs/DEPLOYMENT.md).

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    fiscenvo_asp::init_logging(args.first().is_some_and(|command| command == "serve"));
    if let Err(e) = fiscenvo_asp::cli::run(&args).await {
        // (`eprintln!` panics when nobody reads on, as before `2>&1 | head`.)
        let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("{e}\n").as_bytes());
        std::process::exit(1);
    }
}
