mod codec;

use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let addr = std::env::var("FIX_LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:9878".into());
    let listener = TcpListener::bind(&addr).await?;
    info!("hl-fix-gateway listening on {addr}");

    loop {
        let (_sock, peer) = listener.accept().await?;
        info!("accepted connection from {peer}");
        // Day 1: hand the socket to the FIX session task.
    }
}
