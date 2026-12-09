//! One FIX session per TCP connection (acceptor side).
//!
//! MVP rules: sequence numbers start at 1 on every connection (no persistence),
//! a wrong inbound MsgSeqNum ends the session with a Logout (no resend/gap-fill),
//! and heartbeats are trivial: we send one every HeartBtInt and answer TestRequest.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tracing::{info, warn};

use uuid::Uuid;

use crate::codec::{self, Message};
use crate::hl::{Adapter, PlaceResult};
use crate::order::{self, Echo, NewOrder};

pub struct Config {
    /// Our CompID: clients must send it as TargetCompID (56).
    pub sender_comp_id: String,
}

/// What the session should do after handling one message.
enum Next {
    Continue,
    Disconnect,
}

/// One row of the per-session order table (ClOrdID -> cloid -> HL oid).
#[allow(dead_code)] // cloid/oid are kept for cancel and fill handling after the demo
struct OrderEntry {
    cloid: Uuid,
    hl_oid: Option<u64>,
}

pub struct Session<'a> {
    cfg: &'a Config,
    adapter: &'a Adapter,
    writer: OwnedWriteHalf,
    /// The client's CompID, learned from its Logon.
    target_comp_id: String,
    next_in_seq: u64,
    next_out_seq: u64,
    logged_on: bool,
    heartbeat: Duration,
    orders: HashMap<String, OrderEntry>,
}

pub async fn run(stream: TcpStream, cfg: &Config, adapter: &Adapter) -> anyhow::Result<()> {
    let (mut reader, writer) = stream.into_split();
    let mut session = Session {
        cfg,
        adapter,
        writer,
        target_comp_id: String::new(),
        next_in_seq: 1,
        next_out_seq: 1,
        logged_on: false,
        heartbeat: Duration::from_secs(30),
        orders: HashMap::new(),
    };

    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 4096];
    let mut hb_timer = tokio::time::interval(session.heartbeat);

    loop {
        // Handle every complete message already buffered.
        loop {
            let (msg, used) = match codec::decode(&buf) {
                Ok(Some(found)) => found,
                Ok(None) => break,
                Err(e) => bail!("closing connection: {e}"),
            };
            buf.drain(..used);
            info!("<- {msg}");
            let was_logged_on = session.logged_on;
            if let Next::Disconnect = session.handle(msg).await? {
                return Ok(());
            }
            if !was_logged_on && session.logged_on {
                hb_timer = tokio::time::interval(session.heartbeat);
                hb_timer.tick().await; // first tick fires immediately; skip it
            }
        }

        tokio::select! {
            read = reader.read(&mut chunk) => {
                let n = read.context("socket read")?;
                if n == 0 {
                    info!("client closed the connection");
                    return Ok(());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            _ = hb_timer.tick(), if session.logged_on => {
                session.send(Message::new("0")).await?;
            }
        }
    }
}

impl Session<'_> {
    async fn handle(&mut self, msg: Message) -> anyhow::Result<Next> {
        let msg_type = msg.msg_type().unwrap_or_default().to_string();

        // Sequence check: exactly the next expected number, nothing else.
        let seq: u64 = msg.get(34).and_then(|s| s.parse().ok()).unwrap_or(0);
        if seq != self.next_in_seq {
            let text = format!("MsgSeqNum {seq}, expected {}", self.next_in_seq);
            warn!("{text}");
            if !self.logged_on {
                // Use their CompID so the Logout is addressed correctly.
                self.target_comp_id = msg.get(49).unwrap_or_default().to_string();
            }
            self.send(Message::new("5").with(58, text)).await?;
            return Ok(Next::Disconnect);
        }
        self.next_in_seq += 1;

        if !self.logged_on {
            return self.on_logon(msg).await;
        }

        match msg_type.as_str() {
            "0" => {} // Heartbeat: nothing to do
            "1" => {
                // TestRequest -> Heartbeat echoing TestReqID (112).
                let mut hb = Message::new("0");
                if let Some(id) = msg.get(112) {
                    hb = hb.with(112, id);
                }
                self.send(hb).await?;
            }
            "5" => {
                self.send(Message::new("5")).await?;
                info!("logout from {}", self.target_comp_id);
                return Ok(Next::Disconnect);
            }
            "D" => self.on_new_order(&msg).await?,
            other => warn!("ignoring unsupported MsgType {other}"),
        }
        Ok(Next::Continue)
    }

    /// 35=D -> HL order -> 35=8 (New, or Rejected with the reason in 58).
    ///
    /// The HL call is awaited inline, so this session reads nothing else meanwhile
    /// (about a second). Fine for one client in the MVP.
    async fn on_new_order(&mut self, msg: &Message) -> anyhow::Result<()> {
        let o = match NewOrder::from_fix(msg) {
            Ok(o) => o,
            Err(text) => {
                warn!("rejecting 35=D: {text}");
                return self.send(order::exec_rejected(&Echo::from_fix(msg), &text)).await;
            }
        };
        if self.orders.contains_key(&o.cl_ord_id) {
            let text = format!("duplicate ClOrdID {}", o.cl_ord_id);
            return self.send(order::exec_rejected(&Echo::from_order(&o), &text)).await;
        }

        let cloid = Uuid::new_v4();
        self.orders.insert(o.cl_ord_id.clone(), OrderEntry { cloid, hl_oid: None });
        info!("placing {} {:?} {} @ {} {:?} (cloid {cloid})", o.symbol, o.side, o.qty_str, o.price, o.tif);

        let report = match self.adapter.place(&o, cloid).await {
            PlaceResult::Accepted { oid, filled_immediately } => {
                if filled_immediately {
                    // MVP reports New only; fill reports come after the demo.
                    warn!("HL filled {} immediately (oid {oid}); reporting New only", o.cl_ord_id);
                }
                if let Some(entry) = self.orders.get_mut(&o.cl_ord_id) {
                    entry.hl_oid = Some(oid);
                }
                order::exec_new(&Echo::from_order(&o), oid)
            }
            PlaceResult::Rejected(text) => {
                warn!("HL rejected {}: {text}", o.cl_ord_id);
                order::exec_rejected(&Echo::from_order(&o), &text)
            }
        };
        self.send(report).await
    }

    async fn on_logon(&mut self, msg: Message) -> anyhow::Result<Next> {
        self.target_comp_id = msg.get(49).unwrap_or_default().to_string();

        if msg.msg_type() != Some("A") {
            warn!("first message was not a Logon");
            return Ok(Next::Disconnect);
        }
        if msg.get(56) != Some(self.cfg.sender_comp_id.as_str()) {
            let text = format!("TargetCompID must be {}", self.cfg.sender_comp_id);
            self.send(Message::new("5").with(58, text)).await?;
            return Ok(Next::Disconnect);
        }

        let hb_secs: u64 = msg.get(108).and_then(|s| s.parse().ok()).unwrap_or(30);
        self.heartbeat = Duration::from_secs(hb_secs.max(1));
        self.logged_on = true;
        info!("logon from {} (HeartBtInt={hb_secs})", self.target_comp_id);

        self.send(Message::new("A").with(98, 0).with(108, hb_secs)).await?;
        Ok(Next::Continue)
    }

    /// Add the standard header (49, 56, 34, 52) after 35 and write to the socket.
    async fn send(&mut self, msg: Message) -> anyhow::Result<()> {
        let mut fields = msg.fields.into_iter();
        let msg_type = fields.next().expect("Message always starts with 35");
        let sending_time = chrono::Utc::now().format("%Y%m%d-%H:%M:%S%.3f").to_string();

        let mut out = Message { fields: vec![msg_type] }
            .with(49, &self.cfg.sender_comp_id)
            .with(56, &self.target_comp_id)
            .with(34, self.next_out_seq)
            .with(52, sending_time);
        out.fields.extend(fields);
        self.next_out_seq += 1;

        info!("-> {out}");
        self.writer.write_all(&codec::encode(&out)).await.context("socket write")?;
        Ok(())
    }
}
