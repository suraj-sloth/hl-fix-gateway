//! QuickFIX glue.
//!
//! QuickFIX (C++) owns the FIX session: sockets, Logon, heartbeats, sequence numbers.
//! Its callbacks run on QuickFIX's own threads, so `on_msg_from_app` only hands the
//! order to a tokio worker through a channel. The worker places it on HL and sends
//! the ExecutionReport back with `send_to_target`, which QuickFIX allows from any thread.
//!
//! QuickFIX's `Message` and `SessionId` are not `Send`, so only plain data crosses
//! the channel: our own `codec::Message` and the session's CompIDs as strings.

use std::collections::HashMap;

use anyhow::{Context, anyhow};
use quickfix::{ApplicationCallback, FieldMap, MsgFromAppError, SessionId};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;

use crate::codec::{self, Message};
use crate::hl::{Adapter, PlaceResult};
use crate::order::{self, Echo, NewOrder, Tif};

/// A session ID as plain strings, so it can cross threads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    begin: String,
    sender: String,
    target: String,
}

impl SessionKey {
    fn from_qf(id: &SessionId) -> Self {
        Self {
            begin: id.get_begin_string().unwrap_or_default(),
            sender: id.get_sender_comp_id().unwrap_or_default(),
            target: id.get_target_comp_id().unwrap_or_default(),
        }
    }

    fn to_qf(&self) -> anyhow::Result<SessionId> {
        SessionId::try_new(&self.begin, &self.sender, &self.target, "")
            .map_err(|e| anyhow!("bad session id {self:?}: {e:?}"))
    }
}

pub struct Inbound {
    session: SessionKey,
    msg: Message,
}

/// The QuickFIX application callbacks.
pub struct GatewayApp {
    tx: mpsc::UnboundedSender<Inbound>,
}

impl GatewayApp {
    pub fn new(tx: mpsc::UnboundedSender<Inbound>) -> Self {
        Self { tx }
    }
}

impl ApplicationCallback for GatewayApp {
    fn on_logon(&self, session: &SessionId) {
        info!("logon: {:?}", SessionKey::from_qf(session));
    }

    fn on_logout(&self, session: &SessionId) {
        info!("logout: {:?}", SessionKey::from_qf(session));
    }

    fn on_msg_from_app(
        &self,
        msg: &quickfix::Message,
        session: &SessionId,
    ) -> Result<(), MsgFromAppError> {
        let msg_type = msg.with_header(|h| h.get_field(35));
        if msg_type.as_deref() != Some("D") {
            // QuickFIX answers this with a BusinessMessageReject (35=j).
            return Err(MsgFromAppError::UnsupportedMessageType);
        }
        let ours = match from_qf(msg) {
            Ok(m) => m,
            Err(e) => {
                warn!("could not convert inbound 35=D: {e:#}");
                return Err(MsgFromAppError::IncorrectDataFormat);
            }
        };
        let inbound = Inbound { session: SessionKey::from_qf(session), msg: ours };
        if self.tx.send(inbound).is_err() {
            warn!("order worker is gone; dropping 35=D");
        }
        Ok(())
    }
}

/// QuickFIX message -> our `codec::Message` (all body fields, MsgType first).
fn from_qf(msg: &quickfix::Message) -> anyhow::Result<Message> {
    let text = msg.to_fix_string().map_err(|e| anyhow!("{e:?}"))?;
    let (full, _) = codec::decode(text.as_bytes())?.context("incomplete message from QuickFIX")?;
    // Keep 35 and the body; QuickFIX owns the header (49/56/34/52/...).
    let header_tags = [49, 56, 34, 52, 43, 97, 122, 115, 128, 50, 57, 142, 143];
    let fields = full.fields.into_iter().filter(|(t, _)| !header_tags.contains(t)).collect();
    Ok(Message { fields })
}

/// Our `codec::Message` -> QuickFIX message. QuickFIX fills 49/56/34/52 on send.
fn to_qf(msg: &Message) -> anyhow::Result<quickfix::Message> {
    let mut out = quickfix::Message::new();
    for (tag, value) in &msg.fields {
        let res = if *tag == 35 {
            out.with_header_mut(|h| h.set_field(35, value.as_str()))
        } else {
            out.set_field(*tag as i32, value.as_str())
        };
        res.map_err(|e| anyhow!("set_field {tag}: {e:?}"))?;
    }
    Ok(out)
}

fn send(session: &SessionKey, msg: &Message) -> anyhow::Result<()> {
    info!("-> {msg}");
    let id = session.to_qf()?;
    quickfix::send_to_target(to_qf(msg)?, &id).map_err(|e| anyhow!("send_to_target: {e:?}"))
}

/// One row of the order table (ClOrdID -> cloid -> HL oid).
#[allow(dead_code)] // cloid/oid are kept for cancel and fill handling after the demo
struct OrderEntry {
    cloid: Uuid,
    hl_oid: Option<u64>,
}

/// Processes 35=D one at a time: HL order -> 35=8 (New [+ Trade], or Rejected with 58).
pub async fn order_worker(mut rx: mpsc::UnboundedReceiver<Inbound>, adapter: &Adapter) {
    let mut orders: HashMap<SessionKey, HashMap<String, OrderEntry>> = HashMap::new();

    while let Some(Inbound { session, msg }) = rx.recv().await {
        info!("<- {msg}");
        let reports = handle_new_order(&msg, orders.entry(session.clone()).or_default(), adapter).await;
        for report in &reports {
            if let Err(e) = send(&session, report) {
                warn!("could not send 35=8: {e:#}");
            }
        }
    }
}

async fn handle_new_order(
    msg: &Message,
    orders: &mut HashMap<String, OrderEntry>,
    adapter: &Adapter,
) -> Vec<Message> {
    let o = match NewOrder::from_fix(msg) {
        Ok(o) => o,
        Err(text) => {
            warn!("rejecting 35=D: {text}");
            return vec![order::exec_rejected(&Echo::from_fix(msg), &text)];
        }
    };
    if orders.contains_key(&o.cl_ord_id) {
        let text = format!("duplicate ClOrdID {}", o.cl_ord_id);
        return vec![order::exec_rejected(&Echo::from_order(&o), &text)];
    }

    let cloid = Uuid::new_v4();
    orders.insert(o.cl_ord_id.clone(), OrderEntry { cloid, hl_oid: None });
    info!("placing {} {:?} {} @ {} {:?} (cloid {cloid})", o.symbol, o.side, o.qty_str, o.price, o.tif);

    match adapter.place(&o, cloid).await {
        PlaceResult::Accepted { oid, fill } => {
            if let Some(entry) = orders.get_mut(&o.cl_ord_id) {
                entry.hl_oid = Some(oid);
            }
            let echo = Echo::from_order(&o);
            let mut reports = vec![order::exec_new(&echo, oid)];
            if let Some(f) = fill {
                info!("HL filled {} {} @ {} (oid {oid})", o.cl_ord_id, f.qty, f.avg_px);
                let trade = order::exec_fill(&echo, oid, &f.qty, &f.avg_px);
                let partial = trade.get(39) == Some("1");
                reports.push(trade);
                if partial && o.tif == Tif::Ioc {
                    let text = "IOC remainder canceled";
                    reports.push(order::exec_canceled(&echo, oid, &f.qty, &f.avg_px, text));
                }
            }
            reports
        }
        PlaceResult::Rejected(text) => {
            warn!("HL rejected {}: {text}", o.cl_ord_id);
            vec![order::exec_rejected(&Echo::from_order(&o), &text)]
        }
    }
}
