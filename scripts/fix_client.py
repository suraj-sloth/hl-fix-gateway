#!/usr/bin/env python3
"""Minimal FIX 4.4 test client for hl-fix-gateway (stdlib only).

Sends Logon, waits for the Logon reply, sends one NewOrderSingle (35=D),
prints every message that comes back for --wait seconds, then logs out.

    python3 scripts/fix_client.py                      # BTC buy 0.001, 10% under testnet mid
    python3 scripts/fix_client.py --price 1000         # explicit limit price
    python3 scripts/fix_client.py --qty 0.00001        # too small: expect 35=8 Rejected
    python3 scripts/fix_client.py --fill               # IOC 3% through mid: expect New, then Filled
"""

import argparse
import json
import socket
import sys
import time
import urllib.request
from datetime import datetime, timezone

SOH = "\x01"
TESTNET_INFO = "https://api.hyperliquid-testnet.xyz/info"

NAMES = {"35": "MsgType", "150": "ExecType", "39": "OrdStatus", "58": "Text",
         "37": "OrderID", "11": "ClOrdID"}


class FixClient:
    def __init__(self, host, port, sender, target):
        self.sock = socket.create_connection((host, port))
        self.sender, self.target = sender, target
        self.seq = 1
        self.buf = b""

    def send(self, msg_type, fields):
        now = datetime.now(timezone.utc).strftime("%Y%m%d-%H:%M:%S.%f")[:-3]
        header = [("35", msg_type), ("49", self.sender), ("56", self.target),
                  ("34", self.seq), ("52", now)]
        body = "".join(f"{t}={v}{SOH}" for t, v in header + list(fields))
        head = f"8=FIX.4.4{SOH}9={len(body.encode())}{SOH}"
        cs = sum((head + body).encode()) % 256
        raw = f"{head}{body}10={cs:03}{SOH}"
        self.seq += 1
        print(">>", raw.replace(SOH, "|"))
        self.sock.sendall(raw.encode())

    def recv(self, timeout):
        """Return the next message as a list of (tag, value), or None on timeout."""
        deadline = time.time() + timeout
        while True:
            end = self.buf.find(b"\x0110=")
            if end != -1 and len(self.buf) >= end + 8:
                raw, self.buf = self.buf[: end + 8], self.buf[end + 8:]
                text = raw.decode()
                print("<<", text.replace(SOH, "|"))
                return [tuple(f.split("=", 1)) for f in text.split(SOH) if f]
            left = deadline - time.time()
            if left <= 0:
                return None
            self.sock.settimeout(left)
            try:
                chunk = self.sock.recv(4096)
            except socket.timeout:
                return None
            if not chunk:
                print("-- connection closed by gateway")
                return None
            self.buf += chunk


def testnet_mid(symbol):
    req = urllib.request.Request(TESTNET_INFO, data=json.dumps({"type": "allMids"}).encode(),
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        return float(json.load(r)[symbol])


def hl_price(px):
    """HL wants <= 5 significant figures (integers always OK)."""
    if px >= 10_000:
        return str(int(round(px)))
    return f"{float(f'{px:.5g}'):f}".rstrip("0").rstrip(".")


def describe(msg):
    d = dict(msg)
    if d.get("35") == "8":
        exec_type = {"0": "New", "4": "Canceled", "8": "Rejected", "F": "Trade"}.get(d.get("150"), d.get("150"))
        status = {"0": "New", "1": "PartiallyFilled", "2": "Filled", "4": "Canceled",
                  "8": "Rejected"}.get(d.get("39"), d.get("39"))
        line = f"   ExecutionReport: ExecType={exec_type} OrdStatus={status} " \
               f"ClOrdID={d.get('11')} OrderID={d.get('37')}"
        if d.get("150") == "F":
            line += f" LastQty={d.get('32')} LastPx={d.get('31')} CumQty={d.get('14')} " \
                    f"LeavesQty={d.get('151')} AvgPx={d.get('6')}"
        if "58" in d:
            line += f" Text={d['58']!r}"
        print(line)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=9878)
    ap.add_argument("--sender", default="CLIENT")
    ap.add_argument("--target", default="HLGW")
    ap.add_argument("--symbol", default="BTC")
    ap.add_argument("--side", choices=["buy", "sell"], default="buy")
    ap.add_argument("--qty", default="0.001")
    ap.add_argument("--price", help="limit price; default 10%% away from testnet mid")
    ap.add_argument("--tif", choices=["1", "3"], default="1", help="1=GTC, 3=IOC")
    ap.add_argument("--fill", action="store_true",
                    help="marketable IOC: price 3%% through mid so it fills now")
    ap.add_argument("--wait", type=float, default=10, help="seconds to wait for replies")
    a = ap.parse_args()
    if a.fill:
        a.tif = "3"

    price = a.price
    if price is None:
        try:
            mid = testnet_mid(a.symbol)
            away = 1.03 if a.fill else 0.9  # --fill crosses the spread, default stays passive
            price = hl_price(mid * (away if a.side == "buy" else 2 - away))
            print(f"-- testnet {a.symbol} mid {mid}, using limit {price}")
        except Exception as e:
            sys.exit(f"could not fetch testnet mid ({e}); pass --price")

    c = FixClient(a.host, a.port, a.sender, a.target)
    c.send("A", [("98", 0), ("108", 30)])
    reply = c.recv(5)
    if not reply or dict(reply).get("35") != "A":
        sys.exit("no Logon reply")

    clordid = f"demo-{int(time.time() * 1000)}"
    now = datetime.now(timezone.utc).strftime("%Y%m%d-%H:%M:%S.%f")[:-3]
    c.send("D", [("11", clordid), ("55", a.symbol), ("54", "1" if a.side == "buy" else "2"),
                 ("60", now), ("38", a.qty), ("40", "2"), ("44", price), ("59", a.tif)])

    deadline = time.time() + a.wait
    while (left := deadline - time.time()) > 0:
        msg = c.recv(left)
        if msg is None:
            break
        describe(msg)

    c.send("5", [])
    c.recv(2)


if __name__ == "__main__":
    main()
