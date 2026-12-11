# Hyperliquid FIX Gateway for Institutional Trading

FIX 4.4 order-entry gateway for [Hyperliquid](https://hyperliquid.xyz), in Rust.
A FIX client sends `35=D`, the gateway places the order on Hyperliquid **testnet**, and replies with `35=8` ExecutionReports: New, then Trade/Filled if it fills on arrival, or Rejected with the exchange error in tag 58.

```
FIX client --FIX 4.4--> [QuickFIX acceptor -> tokio worker] --signed REST--> Hyperliquid testnet
           <--35=8-----
```

```
brew install cmake                         # QuickFIX build dependency
echo 'HL_PRIVATE_KEY=0x<api wallet key>' > .env
cargo run --release                        # gateway on :9878, HLGW <- CLIENT
python3 scripts/fix_client.py              # Logon + BTC limit buy (rests on the book)
python3 scripts/fix_client.py --fill       # marketable IOC: New, then Filled
```

MVP scope: limit orders only (GTC / IOC / post-only); fills are reported when they happen on arrival. No cancels yet. Testnet only.

**Future scope:** cancel / replace (`35=F` / `35=G`), fill reports for resting orders from the HL websocket, FIX market data (`35=V` → `35=W` / `35=X` from HL `l2Book` / `trades`), resend / gap-fill with a persistent store.

Inspired by [bitfinexcom/bfxfixgw](https://github.com/bitfinexcom/bfxfixgw) (design only, no code reused), and built on [QuickFIX](https://github.com/quickfix/quickfix) via [quickfix-rs](https://github.com/arthurlm/quickfix-rs) and [hyperliquid-rust-sdk](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk).

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

This product includes software developed by quickfixengine.org (http://www.quickfixengine.org/).
