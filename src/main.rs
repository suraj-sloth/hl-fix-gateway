mod codec;
mod session;

use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::{info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let addr = std::env::var("FIX_LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:9878".into());
    let cfg = Arc::new(session::Config {
        sender_comp_id: std::env::var("FIX_COMP_ID").unwrap_or_else(|_| "HLGW".into()),
    });

    let listener = TcpListener::bind(&addr).await?;
    info!("hl-fix-gateway listening on {addr} as {}", cfg.sender_comp_id);

    loop {
        let (sock, peer) = listener.accept().await?;
        info!("accepted connection from {peer}");
        let cfg = Arc::clone(&cfg);
        tokio::spawn(async move {
            if let Err(e) = session::run(sock, &cfg).await {
                warn!("session {peer} ended: {e:#}");
            }
            info!("session {peer} closed");
        });
    }
}
