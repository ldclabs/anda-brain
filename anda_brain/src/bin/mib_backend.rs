//! Standalone `mib-memory-backend/0.2` Track A executable driving `anda-brain`
//! and `anda_cognitive_nexus` inside isolated in-memory `Experiment` Spaces.
//!
//! Security & isolation guarantees:
//! - Never connects to or touches the persistent `127.0.0.1:8042` daemon or its DB.
//! - Loads `--env-file` silently without printing credentials.
//! - Refuses non-loopback HTTP listen addresses.
//! - Supports `--stdio` JSONL mode (diagnostic logs written exclusively to `stderr`).

use anda_brain::{
    agents::SELF_USER_ID,
    experiments::ExperimentIdentity,
    mib_backend::{MibBackendConfig, MibMemoryBackendHost, build_http_router, serve_stdio},
    recall_budget::{self, RecallBudget},
    space::AppState,
};
use anda_core::{BoxError, ModelEffort};
use anda_db::{database::DBConfig, storage::StorageConfig};
use anda_engine::{
    management::{BaseManagement, Visibility},
    model::{ModelConfig, Models, Proxy, request_client_builder},
};
use clap::Parser;
use mimalloc::MiMalloc;
use object_store::memory::InMemory;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use structured_logger::{Builder, async_json::new_writer, get_env_level};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "anda_brain_mib_backend",
    version,
    about = "KIP 2.0 / Anda Brain mib-memory-backend/0.2 Track A adapter"
)]
struct Cli {
    /// Optional path to a `.env` file loaded before reading model configuration.
    #[arg(long)]
    env_file: Option<PathBuf>,

    /// Serve `mib-memory-backend/0.2` over newline-delimited JSON on stdin/stdout.
    #[arg(long, default_value_t = false)]
    stdio: bool,

    /// Loopback HTTP listen address when `--stdio` is false.
    #[arg(long, env = "MIB_BACKEND_ADDR", default_value = "127.0.0.1:8092")]
    addr: SocketAddr,

    #[arg(long, env = "MODEL_FAMILY")]
    model_family: Option<String>,

    #[arg(long, env = "MODEL_NAME")]
    model_name: Option<String>,

    #[arg(long, env = "MODEL_API_KEY")]
    model_api_key: Option<String>,

    #[arg(long, env = "MODEL_API_BASE")]
    model_api_base: Option<String>,

    #[arg(long, env = "MODEL_CONTEXT_WINDOW", default_value_t = 128_000)]
    model_context_window: usize,

    #[arg(long, env = "MODEL_MAX_OUTPUT", default_value_t = 16_384)]
    model_max_output: usize,

    #[arg(long, env = "HTTPS_PROXY")]
    https_proxy: Option<String>,

    /// Consecutive non-commitment observations grouped into one Formation pass.
    #[arg(long, default_value_t = 8)]
    batch_size: usize,

    #[arg(long, default_value_t = 64)]
    max_active_runs: usize,

    #[arg(long, default_value_t = 180)]
    timeout_seconds: u64,

    #[arg(long, default_value_t = 32)]
    llm_max_concurrency: usize,

    #[arg(long, requires = "recall_context_tokens")]
    recall_max_tokens: Option<u32>,

    #[arg(long, requires = "recall_max_tokens")]
    recall_context_tokens: Option<u32>,
}

fn sha256_str(value: &str) -> String {
    format!(
        "sha256:{}",
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    // Load `--env-file` first if passed on argv before clap reads env defaults.
    let raw_args: Vec<String> = std::env::args().collect();
    for pair in raw_args.windows(2) {
        if pair[0] == "--env-file" {
            dotenv::from_path(&pair[1]).map_err(|e| format!("failed to load --env-file: {e}"))?;
        }
    }
    let cli = Cli::parse();
    if let Some(ref path) = cli.env_file {
        dotenv::from_path(path).ok();
    } else {
        dotenv::dotenv().ok();
    }

    // Always route logs to stderr so `--stdio` stdout stays strictly JSONL.
    Builder::with_level(&get_env_level().to_string())
        .with_target_writer("*", new_writer(tokio::io::stderr()))
        .init();

    if !cli.stdio && !cli.addr.ip().is_loopback() {
        return Err("anda_brain_mib_backend HTTP mode may only bind to a loopback address".into());
    }

    let family = cli
        .model_family
        .or_else(|| std::env::var("MODEL_FAMILY").ok())
        .unwrap_or_else(|| "openai".into());
    let model_name = cli
        .model_name
        .or_else(|| std::env::var("MODEL_NAME").ok())
        .unwrap_or_else(|| "deepseek-flash".into());
    let api_key = cli
        .model_api_key
        .or_else(|| std::env::var("MODEL_API_KEY").ok())
        .unwrap_or_default();
    let api_base = cli
        .model_api_base
        .or_else(|| std::env::var("MODEL_API_BASE").ok())
        .unwrap_or_else(|| "https://api.deepseek.com/v1".into());

    if api_key.trim().is_empty() {
        return Err(
            "MODEL_API_KEY is empty; provide --env-file or MODEL_API_KEY in environment".into(),
        );
    }

    let mut client_builder = request_client_builder()
        .https_only(false)
        .timeout(Duration::from_secs(300));
    if let Some(ref proxy) = cli.https_proxy {
        client_builder = client_builder.proxy(Proxy::all(proxy)?);
    }
    let http_client = client_builder.build()?;

    let model_cfg = ModelConfig {
        family: family.clone(),
        model: model_name.clone(),
        api_key,
        api_base: api_base.clone(),
        context_window: cli.model_context_window,
        max_output: cli.model_max_output,
        disabled: false,
        labels: vec![],
        bearer_auth: false,
        stream: false,
        effort: Some(ModelEffort::Low),
    };
    let models = Models::default();
    models.set_model(model_cfg.model(http_client.clone())?);

    let recall_budget = match (cli.recall_max_tokens, cli.recall_context_tokens) {
        (Some(max_tokens), Some(context_tokens)) => {
            let b = RecallBudget {
                max_tokens,
                context_tokens,
                ..Default::default()
            };
            b.validate()?;
            Some(b)
        }
        _ => None,
    };

    let identity = ExperimentIdentity {
        model_digest: sha256_str(&format!("{family}:{model_name}:{api_base}")),
        tools_digest: sha256_str("anda_cognitive_nexus:kip-2.0-memory-interface"),
        budget_digest: sha256_str(&format!(
            "tokenizer={};batch={};recall_budget={:?}",
            recall_budget::TOKENIZER,
            cli.batch_size,
            recall_budget
        )),
    };

    let app = AppState::new(
        Arc::new(InMemory::new()),
        Arc::new(DBConfig {
            name: "mib_template".into(),
            description: "Isolated MIB v0.2 template".into(),
            storage: StorageConfig::default(),
            lock: None,
        }),
        Arc::new(BaseManagement {
            controller: SELF_USER_ID,
            managers: Default::default(),
            visibility: Visibility::Protected,
        }),
        http_client,
        Arc::new(models),
        Arc::new(vec![]),
        "anda_brain".into(),
        env!("CARGO_PKG_VERSION").into(),
        0,
    )
    .with_llm_concurrency(cli.llm_max_concurrency);

    let host = MibMemoryBackendHost::new(
        app,
        MibBackendConfig {
            identity,
            timeout: Duration::from_secs(cli.timeout_seconds),
            idle: Duration::from_secs(1800),
            max_active_runs: cli.max_active_runs,
            max_runs: 4096,
            batch_size: cli.batch_size,
            space_tier: 3,
            recall_budget,
        },
    );

    if cli.stdio {
        serve_stdio(host).await
    } else {
        let listener = tokio::net::TcpListener::bind(cli.addr).await?;
        eprintln!(
            "anda_brain_mib_backend listening on http://{}{} (model={}:{}, batch_size={})",
            cli.addr,
            anda_brain::mib_backend::HTTP_PREFIX_V2,
            family,
            model_name,
            cli.batch_size
        );
        axum::serve(listener, build_http_router(host)).await?;
        Ok(())
    }
}
