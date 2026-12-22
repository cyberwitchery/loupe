mod agent;
mod anthropic;
mod bounded;
mod cite;
mod coverage;
mod engagement;
mod log;
mod mcp;
mod message;
mod ollama;
mod provider;
mod reading;
mod resume;
mod sandbox;
mod text;
mod theme;
mod tools;
mod tui;

#[cfg(test)]
mod loop_tests;

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use tokio::sync::mpsc;

/// Examine a codebase with a language model, one engagement at a time.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// The engagement file
    engagement: PathBuf,
    /// Continue the session used last, or the one in LOG
    #[arg(long, value_name = "LOG")]
    resume: Option<Option<PathBuf>>,
    /// Colors for a light or a dark terminal
    #[arg(long, value_enum, default_value_t = theme::Theme::Auto)]
    theme: theme::Theme,
    /// Print what was examined in all sessions so far, in markdown, and end
    #[arg(long)]
    coverage: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let engagement = engagement::Engagement::load(&args.engagement)?;
    let (dir, name) = (&engagement.dir, &engagement.name);
    if args.coverage {
        let reading = reading::Reading::new(dir, name).load()?;
        print!("{}", coverage::Coverage::of(&engagement.target, &log::Log::calls(dir, name)?, &reading).report());
        return Ok(());
    }
    let asked = log::Log::questions(dir, name)?;
    let (log, past) = match args.resume {
        None => (log::Log::create(dir, name)?, Vec::new()),
        Some(path) => log::Log::open(path.map_or_else(|| log::Log::latest(dir, name), Ok)?)?,
    };
    let log_path = log.path.clone();
    let (events_tx, events) = mpsc::unbounded_channel();
    let (turns, turns_rx) = mpsc::unbounded_channel();
    let agent = tokio::spawn(agent::Agent::new(&engagement, log, past, events_tx).await?.serve(turns_rx));
    let result = tui::run(&engagement, asked, args.theme, events, turns).await;
    // The interface dropped its channels, which stops a running turn; wait for its last log lines.
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), agent).await;
    // A branch has its own log.
    let log_path = ended.ok().and_then(Result::ok).unwrap_or(log_path);
    println!("log: {}", log_path.display());
    result
}
