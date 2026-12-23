use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

use clinical_os::cli;
use clinical_os::config::{AppConfig, CliCommand};

#[tokio::main]
async fn main() -> ExitCode {
    let (args, config, port_explicit) = match AppConfig::load_cli_startup() {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("配置错误: {err}");
            return ExitCode::from(cli::EXIT_CONFIG_OR_USAGE);
        }
    };

    let is_serve = matches!(args.command, Some(CliCommand::Serve))
        || (args.command.is_none() && args.prompt.is_none() && port_explicit);
    init_tracing(is_serve);

    cli::dispatch(args, config, port_explicit).await
}

fn init_tracing(is_serve: bool) {
    let default_level = if is_serve {
        "clinical_os=info,tower_http=info,warn"
    } else {
        "clinical_os=error"
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    // Always write logs to stderr so CLI stdout remains clean for text/JSON/NDJSON output.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
