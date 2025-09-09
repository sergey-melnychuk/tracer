use alloy::{
    eips::BlockNumberOrTag,
    providers::{Provider, ProviderBuilder},
};
use tracer::{get_latest_block, run_block};

// RUST_LOG='info,tracer=debug' cargo run --release --bin block [<block_number>]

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

    let block = client
        .get_block_by_number(BlockNumberOrTag::Number(block_number))
        .await?
        .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
    let block_hash = block.header.hash;

    run_block(&client, block_hash).await?;

    Ok(())
}
