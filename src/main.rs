mod codec;
mod hl;
mod order;
mod session;

use std::sync::Arc;

use anyhow::{Context, bail};
use tokio::net::TcpListener;
use tracing::{info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    // Optional .env (gitignored) for HL_PRIVATE_KEY. Its contents are never logged.
    let _ = dotenvy::dotenv();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("place") => place(&args[1..]).await,
        Some(other) => bail!("unknown command {other:?}; use `serve` or `place SYMBOL buy|sell QTY PRICE`"),
    }
}

/// FIX acceptor: one session task per TCP connection, all sharing one HL adapter.
async fn serve() -> anyhow::Result<()> {
    let addr = std::env::var("FIX_LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:9878".into());
    let cfg = Arc::new(session::Config {
        sender_comp_id: std::env::var("FIX_COMP_ID").unwrap_or_else(|_| "HLGW".into()),
    });
    let adapter = Arc::new(hl::Adapter::from_env().await?);

    let listener = TcpListener::bind(&addr).await?;
    info!("hl-fix-gateway listening on {addr} as {}", cfg.sender_comp_id);

    loop {
        let (sock, peer) = listener.accept().await?;
        info!("accepted connection from {peer}");
        let cfg = Arc::clone(&cfg);
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            if let Err(e) = session::run(sock, &cfg, &adapter).await {
                warn!("session {peer} ended: {e:#}");
            }
            info!("session {peer} closed");
        });
    }
}

/// Step-4 smoke test, no FIX: `place BTC buy 0.001 45000` sends one GTC limit order.
async fn place(args: &[String]) -> anyhow::Result<()> {
    let [symbol, side, qty, px] = args else {
        bail!("usage: place SYMBOL buy|sell QTY PRICE");
    };
    let side = match side.as_str() {
        "buy" => order::Side::Buy,
        "sell" => order::Side::Sell,
        _ => bail!("side must be buy or sell"),
    };
    let o = order::NewOrder {
        cl_ord_id: "cli".into(),
        symbol: symbol.clone(),
        side,
        qty_str: qty.clone(),
        qty: qty.parse().context("QTY")?,
        price: px.parse().context("PRICE")?,
        tif: order::Tif::Gtc,
    };
    let adapter = hl::Adapter::from_env().await?;
    let result = adapter.place(&o, uuid::Uuid::new_v4()).await;
    println!("{result:?}");
    Ok(())
}
