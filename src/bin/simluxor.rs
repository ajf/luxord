//! A simulated Luxor controller, served over real HTTP.
//!
//! Point `controller.address` at this and run the actual daemon against a
//! controller that isn't there:
//!
//! ```text
//! just sim
//! LUXORD_CONFIG=./config.example.toml cargo run --bin luxord
//! ```
//!
//! The behaviour, the JSON and the header block are all the real firmware's —
//! see `luxord::sim` for what is reproduced and why.

use std::sync::{Arc, Mutex};

use luxord::sim::{Faults, Simulator, server};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LUXORD_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let mut sim = if args.zd {
        Simulator::zd()
    } else {
        Simulator::new()
    };
    if let Some(name) = &args.name {
        sim = sim.with_name(name.clone());
    }
    sim = sim.with_restricted(args.restricted).with_faults(Faults {
        drop_every_nth: args.drop_every_nth,
        ..Faults::default()
    });

    let listener = TcpListener::bind(&args.listen).await?;
    tracing::info!(
        listen = %args.listen,
        model = if args.zd { "Luxor ZD" } else { "Luxor 2" },
        restricted = args.restricted,
        "simulated controller up"
    );
    server::serve(listener, Arc::new(Mutex::new(sim))).await;
    Ok(())
}

struct Args {
    listen: String,
    zd: bool,
    restricted: bool,
    name: Option<String>,
    drop_every_nth: Option<u32>,
}

impl Args {
    fn parse() -> Self {
        let mut args = Args {
            listen: "127.0.0.1:8080".to_string(),
            zd: false,
            restricted: false,
            name: None,
            drop_every_nth: None,
        };
        let mut argv = std::env::args().skip(1);
        while let Some(arg) = argv.next() {
            match arg.as_str() {
                "--listen" => {
                    if let Some(value) = argv.next() {
                        args.listen = value;
                    }
                }
                "--zd" => args.zd = true,
                "--restricted" => args.restricted = true,
                "--name" => args.name = argv.next(),
                "--drop-every-nth" => {
                    args.drop_every_nth = argv.next().and_then(|value| value.parse().ok());
                }
                "--help" | "-h" => {
                    println!(
                        "simluxor — a simulated FX Luminaire Luxor controller\n\n\
                         --listen <addr>           default 127.0.0.1:8080\n\
                         --zd                      simulate a Luxor ZD (no colour, 26 themes)\n\
                         --restricted              theme editing locked in the setup menu\n\
                         --name <controller>       e.g. lxtwo-123456789\n\
                         --drop-every-nth <n>      drop every nth request, like Wi-Fi power-save\n"
                    );
                    std::process::exit(0);
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    std::process::exit(2);
                }
            }
        }
        args
    }
}
