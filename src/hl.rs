//! Hyperliquid **testnet** adapter: place a limit order and map the reply.
//!
//! The signing key comes only from the `HL_PRIVATE_KEY` env var (optionally via a
//! gitignored `.env`). It is never logged. Use an API (agent) wallet key: it can
//! trade for the master account but cannot withdraw.

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, anyhow};
use ethers::signers::{LocalWallet, Signer};
use hyperliquid_rust_sdk::{
    BaseUrl, ClientLimit, ClientOrder, ClientOrderRequest, ExchangeClient, ExchangeDataStatus,
    ExchangeResponseStatus,
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::order::{NewOrder, Side, Tif};

#[derive(Debug, Clone, PartialEq)]
pub enum PlaceResult {
    /// HL accepted it: resting on the book, or filled immediately.
    Accepted { oid: u64, filled_immediately: bool },
    /// HL (or the network / signing) refused it. Goes into tag 58.
    Rejected(String),
}

pub enum Adapter {
    Hl(ExchangeClient),
    /// `HL_MODE=mock`: accept everything with a fake oid. For FIX-side testing without a key.
    Mock(AtomicU64),
}

impl Adapter {
    pub async fn from_env() -> anyhow::Result<Self> {
        if std::env::var("HL_MODE").as_deref() == Ok("mock") {
            warn!("HL_MODE=mock: orders are NOT sent to Hyperliquid");
            return Ok(Adapter::Mock(AtomicU64::new(1_000_000)));
        }

        let key = std::env::var("HL_PRIVATE_KEY")
            .context("HL_PRIVATE_KEY is not set (put it in .env, or run with HL_MODE=mock)")?;
        // Don't let the parse error echo the key back.
        let wallet: LocalWallet = key
            .trim()
            .trim_start_matches("0x")
            .parse()
            .map_err(|_| anyhow!("HL_PRIVATE_KEY is not a valid hex private key"))?;
        drop(key);
        info!("HL signer address {:?} (testnet)", wallet.address());

        // Testnet only, by design: there is no switch for mainnet.
        let client = ExchangeClient::new(None, wallet, Some(BaseUrl::Testnet), None, None)
            .await
            .map_err(|e| anyhow!("connecting to HL testnet: {e}"))?;
        Ok(Adapter::Hl(client))
    }

    pub async fn place(&self, o: &NewOrder, cloid: Uuid) -> PlaceResult {
        match self {
            Adapter::Mock(next) => PlaceResult::Accepted {
                oid: next.fetch_add(1, Ordering::Relaxed),
                filled_immediately: false,
            },
            Adapter::Hl(client) => place_hl(client, o, cloid).await,
        }
    }
}

async fn place_hl(client: &ExchangeClient, o: &NewOrder, cloid: Uuid) -> PlaceResult {
    let tif = match o.tif {
        Tif::Gtc => "Gtc",
        Tif::Ioc => "Ioc",
        Tif::Alo => "Alo",
    };
    let req = ClientOrderRequest {
        asset: o.symbol.clone(),
        is_buy: o.side == Side::Buy,
        reduce_only: false,
        limit_px: o.price,
        sz: o.qty,
        cloid: Some(cloid),
        order_type: ClientOrder::Limit(ClientLimit { tif: tif.to_string() }),
    };

    let resp = match client.order(req, None).await {
        Ok(r) => r,
        Err(e) => return PlaceResult::Rejected(format!("HL request failed: {e}")),
    };
    info!("HL response: {resp:?}");
    map_response(resp)
}

fn map_response(resp: ExchangeResponseStatus) -> PlaceResult {
    let ok = match resp {
        ExchangeResponseStatus::Ok(ok) => ok,
        ExchangeResponseStatus::Err(e) => return PlaceResult::Rejected(e),
    };
    let status = ok.data.and_then(|d| d.statuses.into_iter().next());
    match status {
        Some(ExchangeDataStatus::Resting(r)) => {
            PlaceResult::Accepted { oid: r.oid, filled_immediately: false }
        }
        Some(ExchangeDataStatus::Filled(f)) => {
            PlaceResult::Accepted { oid: f.oid, filled_immediately: true }
        }
        Some(ExchangeDataStatus::Error(e)) => PlaceResult::Rejected(e),
        other => PlaceResult::Rejected(format!("unexpected HL status: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(json: &str) -> PlaceResult {
        map_response(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn resting_is_accepted() {
        let r = map(r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77738308}}]}}}"#);
        assert_eq!(r, PlaceResult::Accepted { oid: 77738308, filled_immediately: false });
    }

    #[test]
    fn filled_is_accepted_and_flagged() {
        let r = map(r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.02","avgPx":"1891.4","oid":77747314}}]}}}"#);
        assert_eq!(r, PlaceResult::Accepted { oid: 77747314, filled_immediately: true });
    }

    #[test]
    fn per_order_error_is_rejected_with_text() {
        let r = map(r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order must have minimum value of $10."}]}}}"#);
        assert_eq!(r, PlaceResult::Rejected("Order must have minimum value of $10.".into()));
    }

    #[test]
    fn top_level_err_is_rejected_with_text() {
        let r = map(r#"{"status":"err","response":"User or API Wallet 0xabc does not exist."}"#);
        assert_eq!(r, PlaceResult::Rejected("User or API Wallet 0xabc does not exist.".into()));
    }
}
