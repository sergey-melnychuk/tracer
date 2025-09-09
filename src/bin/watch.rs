use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use alloy::providers::{Provider, ProviderBuilder};
use futures::StreamExt;
use tokio::sync::Semaphore;
use tracer::run_block;

// RUST_LOG='info,tracer=debug' cargo run --release --bin watch

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    dotenv::dotenv()?;

    let url = std::env::var("URL")?;
    let url = url.parse()?;
    let client = ProviderBuilder::new().connect_http(url);

    let running = Arc::new(AtomicBool::new(true));

    let flag = running.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.expect("ctrl-c handler");
        flag.store(false, Ordering::Relaxed);
        tracing::info!("ctrl-c");
    });

    const CONCURRENT_BLOCKS: u32 = 16;
    let semaphore = Arc::new(Semaphore::new(CONCURRENT_BLOCKS as usize));

    let poller = client.watch_blocks().await?;
    let mut stream = poller.into_stream().flat_map(futures::stream::iter);
    while let Some(block_hash) = stream.next().await {
        tracing::debug!("Received: {block_hash:?}");
        let client = client.clone();
        let semaphore = semaphore.clone();
        tokio::spawn(async move {
            let _permit = semaphore.acquire().await.unwrap();
            run_block(client, block_hash).await
        });
        if !running.load(Ordering::Relaxed) {
            break;
        }
    }

    // Wait for any still running blocks to complete
    // let _permit = semaphore.acquire_many(CONCURRENT_BLOCKS).await?;
    Ok(())
}
