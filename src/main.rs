use clap::{Parser, Subcommand};
use prjctnatalie::{Config, cli, server};

#[derive(Parser, Debug)]
#[command(
    name = "natalie",
    version,
    about = "Natalie — an AI agent, named after her maintainer."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    Chat,
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    Hardware,
    DeployLocalAi {
        #[arg(long)]
        model: Option<String>,
    },
    /// Spawn a sub-agent to handle a task (delegated LLM call).
    Spawn {
        #[arg(long)]
        task: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        api_key: Option<String>,
    },
    Version,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let config = Config::from_env();

    match cli.command.unwrap_or(Commands::Chat) {
        Commands::Chat => cli::run_chat(config).await,
        Commands::Serve { host, port } => server::run(config, host, port).await,
        Commands::Hardware => cli::run_hardware().await,
        Commands::DeployLocalAi { model } => cli::run_deploy_local_ai(model).await,
        Commands::Spawn {
            task,
            model,
            base_url,
            api_key,
        } => cli::run_spawn(config, task, model, base_url, api_key).await,
        Commands::Version => {
            println!("natalie {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
