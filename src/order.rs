//! FIX NewOrderSingle (35=D) -> exchange-neutral order, and ExecutionReport (35=8) builders.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::Message;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    fn fix(self) -> &'static str {
        match self {
            Side::Buy => "1",
            Side::Sell => "2",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tif {
    Gtc,
    Ioc,
    /// Post-only (ExecInst 18 contains '6').
    Alo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewOrder {
    pub cl_ord_id: String,
    pub symbol: String,
    pub side: Side,
    /// Kept as the client sent them, so the 35=8 echoes them exactly.
    pub qty_str: String,
    pub qty: f64,
    pub price: f64,
    pub tif: Tif,
}

impl NewOrder {
    /// Parse a 35=D. On failure returns the text for a Rejected 35=8 (tag 58).
    pub fn from_fix(msg: &Message) -> Result<Self, String> {
        let req = |tag: u32, name: &str| -> Result<&str, String> {
            msg.get(tag)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("missing {name} ({tag})"))
        };

        let cl_ord_id = req(11, "ClOrdID")?.to_string();
        let symbol = req(55, "Symbol")?.to_string();
        let side = match req(54, "Side")? {
            "1" => Side::Buy,
            "2" => Side::Sell,
            other => return Err(format!("unsupported Side (54) {other}")),
        };
        let qty_str = req(38, "OrderQty")?.to_string();
        let qty: f64 = qty_str.parse().map_err(|_| format!("bad OrderQty (38) {qty_str}"))?;
        if qty <= 0.0 || !qty.is_finite() {
            return Err(format!("OrderQty (38) must be > 0, got {qty_str}"));
        }
        match req(40, "OrdType")? {
            "2" => {}
            other => return Err(format!("unsupported OrdType (40) {other}: only 2=Limit")),
        }
        let px_str = req(44, "Price")?;
        let price: f64 = px_str.parse().map_err(|_| format!("bad Price (44) {px_str}"))?;
        if price <= 0.0 || !price.is_finite() {
            return Err(format!("Price (44) must be > 0, got {px_str}"));
        }
        let post_only = msg.get(18).is_some_and(|v| v.split(' ').any(|i| i == "6"));
        let tif = match (msg.get(59).unwrap_or("1"), post_only) {
            ("1", true) => Tif::Alo,
            ("1", false) => Tif::Gtc,
            ("3", false) => Tif::Ioc,
            ("3", true) => return Err("post-only (18=6) cannot be IOC".into()),
            (other, _) => return Err(format!("unsupported TimeInForce (59) {other}")),
        };

        Ok(Self { cl_ord_id, symbol, side, qty_str, qty, price, tif })
    }
}

static EXEC_ID: AtomicU64 = AtomicU64::new(1);

/// Unique per gateway run: start time in ms + counter.
fn next_exec_id() -> String {
    static START: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let start = START.get_or_init(|| chrono::Utc::now().timestamp_millis());
    format!("{start}-{}", EXEC_ID.fetch_add(1, Ordering::Relaxed))
}

/// Echo fields from the client's 35=D so a reject still carries them even if parsing failed.
pub struct Echo<'a> {
    pub cl_ord_id: &'a str,
    pub symbol: &'a str,
    pub side: &'a str,
    pub qty: &'a str,
}

impl<'a> Echo<'a> {
    pub fn from_order(o: &'a NewOrder) -> Self {
        Self { cl_ord_id: &o.cl_ord_id, symbol: &o.symbol, side: o.side.fix(), qty: &o.qty_str }
    }

    pub fn from_fix(msg: &'a Message) -> Self {
        Self {
            cl_ord_id: msg.get(11).unwrap_or("NONE"),
            symbol: msg.get(55).unwrap_or(""),
            side: msg.get(54).unwrap_or("1"),
            qty: msg.get(38).unwrap_or("0"),
        }
    }
}

fn exec_report(e: &Echo, order_id: &str, exec_type: &str, cum_qty: &str, leaves: &str) -> Message {
    Message::new("8")
        .with(37, order_id)
        .with(11, e.cl_ord_id)
        .with(17, next_exec_id())
        .with(150, exec_type)
        .with(39, exec_type) // MVP: New->New, Rejected->Rejected share the code
        .with(55, e.symbol)
        .with(54, e.side)
        .with(38, e.qty)
        .with(151, leaves)
        .with(14, cum_qty)
        .with(6, 0)
}

/// 150=0 / 39=0: HL accepted the order. 37 = HL oid.
pub fn exec_new(e: &Echo, hl_oid: u64) -> Message {
    exec_report(e, &hl_oid.to_string(), "0", "0", e.qty)
}

/// 150=8 / 39=8 with the reason in 58. 37=NONE (no HL oid exists).
pub fn exec_rejected(e: &Echo, text: &str) -> Message {
    exec_report(e, "NONE", "8", "0", "0").with(58, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nos() -> Message {
        Message::new("D")
            .with(11, "c1")
            .with(55, "BTC")
            .with(54, "1")
            .with(38, "0.001")
            .with(40, "2")
            .with(44, "45000")
            .with(59, "1")
    }

    #[test]
    fn parses_limit_gtc() {
        let o = NewOrder::from_fix(&nos()).unwrap();
        assert_eq!(o.symbol, "BTC");
        assert_eq!(o.side, Side::Buy);
        assert_eq!(o.qty, 0.001);
        assert_eq!(o.price, 45000.0);
        assert_eq!(o.tif, Tif::Gtc);
    }

    #[test]
    fn post_only_maps_to_alo() {
        let o = NewOrder::from_fix(&nos().with(18, "6")).unwrap();
        assert_eq!(o.tif, Tif::Alo);
    }

    #[test]
    fn rejects_market_orders_and_missing_price() {
        let mut m = nos();
        m.fields.retain(|(t, _)| *t != 40);
        assert!(NewOrder::from_fix(&m.clone().with(40, "1")).unwrap_err().contains("OrdType"));
        let mut m = nos();
        m.fields.retain(|(t, _)| *t != 44);
        assert!(NewOrder::from_fix(&m).unwrap_err().contains("Price"));
    }

    #[test]
    fn reject_report_carries_text_and_echo() {
        let msg = nos();
        let r = exec_rejected(&Echo::from_fix(&msg), "boom");
        assert_eq!(r.msg_type(), Some("8"));
        assert_eq!(r.get(150), Some("8"));
        assert_eq!(r.get(39), Some("8"));
        assert_eq!(r.get(58), Some("boom"));
        assert_eq!(r.get(11), Some("c1"));
    }

    #[test]
    fn new_report_has_oid_and_leaves() {
        let o = NewOrder::from_fix(&nos()).unwrap();
        let r = exec_new(&Echo::from_order(&o), 42);
        assert_eq!(r.get(37), Some("42"));
        assert_eq!(r.get(150), Some("0"));
        assert_eq!(r.get(151), Some("0.001"));
        assert_ne!(r.get(17), exec_new(&Echo::from_order(&o), 42).get(17)); // unique ExecID
    }
}
