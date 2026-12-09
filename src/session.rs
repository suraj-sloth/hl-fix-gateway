//! One FIX session per TCP connection (acceptor side).
//!
//! MVP rules: sequence numbers start at 1 on every connection (no persistence),
//! a wrong inbound MsgSeqNum ends the session with a Logout (no resend/gap-fill),
//! and heartbeats are trivial: we send one every HeartBtInt and answer TestRequest.

use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tracing::{info, warn};

use crate::codec::{self, Message};

pub struct Config {
    /// Our CompID: clients must send it as TargetCompID (56).
    pub sender_comp_id: String,
}

/// What the session should do after handling one message.
enum Next {
    Continue,
    Disconnect,
}

pub struct Session<'a> {
    cfg: &'a Config,
    writer: OwnedWriteHalf,
    /// The client's CompID, learned from its Logon.
    target_comp_id: String,
    next_in_seq: u64,
    next_out_seq: u64,
    logged_on: bool,
    heartbeat: Duration,
}

pub async fn run(stream: TcpStream, cfg: &Config, _adapter: &crate::hl::Adapter) -> anyhow::Result<()> {
    let (mut reader, writer) = stream.into_split();
    let mut session = Session {
        cfg,
        writer,
        target_comp_id: String::new(),
        next_in_seq: 1,
        next_out_seq: 1,
        logged_on: false,
        heartbeat: Duration::from_secs(30),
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
            other => warn!("ignoring unsupported MsgType {other}"),
        }
        Ok(Next::Continue)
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
