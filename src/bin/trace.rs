use alloy::providers::ProviderBuilder;
use tracer::{get_latest_block, trace_block};

// RUST_LOG='info,tracer=debug' cargo run --release --bin trace [<block_number>]

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    dotenv::dotenv()?;

    let url = std::env::var("URL")?;
    let url = url.parse()?;
    let client = ProviderBuilder::new().connect_http(url);

    let arg = std::env::args()
        .nth(1)
        .and_then(|number| number.parse::<u64>().ok());
    let block_number = if let Some(block_number) = arg {
        block_number
    } else {
        get_latest_block(&client).await?
    };

    let traces = trace_block(&client, block_number).await?;

    let path = format!("{block_number}.trace.json");
    let json = serde_json::to_string_pretty(&traces)?;
    std::fs::write(&path, json)?;
    println!("Saved traces to {path}");

    Ok(())
}
