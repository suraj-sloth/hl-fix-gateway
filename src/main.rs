mod codec;
mod fix_app;
mod hl;
mod order;

use anyhow::{anyhow, bail, Context};
use quickfix::{
    dictionary_item::*, Acceptor, Application, ConnectionHandler, Dictionary, FixSocketServerKind,
    LogFactory, MemoryMessageStoreFactory, SessionId, SessionSettings, StdLogger,
};
use tokio::sync::mpsc;
use tracing::info;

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

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// QuickFIX acceptor settings, built in code (no .cfg file).
fn build_settings(port: u16, our_id: &str, client_id: &str) -> anyhow::Result<SessionSettings> {
    let qf = |e| anyhow!("QuickFIX settings: {e:?}");
    let mut settings = SessionSettings::new();
    settings
        .set(
            None,
            Dictionary::try_from_items(&[
                &ConnectionType::Acceptor,
                &SocketAcceptPort(port),
                // Always in session.
                &StartTime("00:00:00"),
                &EndTime("00:00:00"),
                // No FIX44.xml shipped: our own code validates 35=D (order.rs).
                &UseDataDictionary(false),
                // Sequence numbers start at 1 on every logon (in-memory store, MVP).
                &ResetOnLogon(true),
                &ResetOnLogout(true),
                &ResetOnDisconnect(true),
            ])
            .map_err(qf)?,
        )
        .map_err(qf)?;
    settings
        .set(
            Some(&SessionId::try_new("FIX.4.4", our_id, client_id, "").map_err(qf)?),
            Dictionary::try_from_items(&[]).map_err(qf)?,
        )
        .map_err(qf)?;
    Ok(settings)
}

/// FIX acceptor (QuickFIX) + one tokio worker that sends orders to HL.
async fn serve() -> anyhow::Result<()> {
    let port: u16 = env_or("FIX_PORT", "9878").parse().context("FIX_PORT")?;
    let our_id = env_or("FIX_COMP_ID", "HLGW");
    let client_id = env_or("FIX_CLIENT_COMP_ID", "CLIENT");

    let adapter = hl::Adapter::from_env().await?;
    let (tx, rx) = mpsc::unbounded_channel();

    let settings = build_settings(port, &our_id, &client_id)?;
    let store = MemoryMessageStoreFactory::new();
    let log = LogFactory::try_new(&StdLogger::Stdout).map_err(|e| anyhow!("{e:?}"))?;
    let callbacks = fix_app::GatewayApp::new(tx);
    let app = Application::try_new(&callbacks).map_err(|e| anyhow!("{e:?}"))?;
    let mut acceptor =
        Acceptor::try_new(&settings, &app, &store, &log, FixSocketServerKind::SingleThreaded)
            .map_err(|e| anyhow!("{e:?}"))?;

    acceptor.start().map_err(|e| anyhow!("acceptor start: {e:?}"))?;
    info!("hl-fix-gateway (QuickFIX) listening on port {port}: FIX.4.4 {our_id} <- {client_id}");

    tokio::select! {
        _ = fix_app::order_worker(rx, &adapter) => {}
        _ = tokio::signal::ctrl_c() => info!("Ctrl-C, shutting down"),
    }
    acceptor.stop().map_err(|e| anyhow!("acceptor stop: {e:?}"))?;
    Ok(())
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
