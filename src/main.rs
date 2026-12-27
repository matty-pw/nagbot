use anyhow::{Result, bail};
use nagbot::bot::Bot;
use nagbot::clock::SystemClock;
use nagbot::config::{self, Config};
use nagbot::llm::OpenAiModel;
use nagbot::store::Store;
use nagbot::telegram::Telegram;
use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

// One thread is plenty: the program spends its life waiting.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // A broken line in .env could hold the token, so don't print the error.
    if dotenvy::dotenv().is_err_and(|e| !e.not_found()) {
        bail!(".env could not be read; check that every line looks like KEY=value");
    }
    start_logging();

    match std::env::args().nth(1).as_deref() {
        None => run().await,
        Some("chat-id") => {
            println!("Send your bot any message on Telegram. Waiting...");
            let id = Telegram::new(config::token()?, 0)?.wait_for_chat_id().await?;
            println!("Add this to .env:\nTELEGRAM_CHAT_ID={id}");
            Ok(())
        }
        Some(_) => bail!("usage: nagbot [chat-id]"),
    }
}

async fn run() -> Result<()> {
    let config = Config::load()?;
    let telegram = Telegram::new(config::token()?, config::owner()?)?;
    let model = OpenAiModel::new(&config.model_url, &config.model_name, config.model_timeout)?;
    let store = Store::open(&config.database)?;
    let bot = Bot::new(telegram, model, SystemClock, store, config.tz);

    tracing::info!("nagbot is running");
    tokio::select! {
        () = bot.run() => {}
        () = shutdown() => tracing::info!("stopping"),
    }
    Ok(())
}

/// Only this program's own logs are shown. HTTP libraries can log full URLs at
/// debug level, and Telegram's contain the token, so there's no way to turn
/// those on.
fn start_logging() {
    let level = std::env::var("LOG_LEVEL").ok().and_then(|l| l.parse::<Level>().ok()).unwrap_or(Level::INFO);
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(Targets::new().with_target("nagbot", level))
        .init();
}

/// Ctrl-C, or systemd's stop signal.
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        },
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
