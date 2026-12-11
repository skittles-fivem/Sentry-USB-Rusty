#!/usr/bin/env python3
"""Generate the Pi's provisional carlink vectors (SPEC-Q1).

An implementation of the B.1a / D.1 / D.8 rules that is independent of the Rust
crate: Python's hashlib, hmac, base64, unicodedata and the `cryptography`
package's Ed25519. The Rust test `tests/vectors.rs` checks the crate against
the files this writes. Run from anywhere:

    python3 -I crates/carlink/vectors/tools/generate.py

The output is deterministic (fixed seeds; Ed25519 is deterministic).
"""

import base64
import hashlib
import hmac
import json
import os
import unicodedata
from fractions import Fraction

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives import serialization

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
HEADER = {
    "source": "pi-provisional",
    "spec": "docs/spec/car-control.md v1 (Sentry Mate 15f9e1f)",
    "note": "Written by the Pi from the spec text; must be diffed against Sentry Mate's normative vectors once published (SPEC-Q1).",
}

SM_SEED = bytes([1] * 32)
PI_SEED = bytes([2] * 32)
OTHER_SEED = bytes([3] * 32)
L = 2**252 + 27742317777372353535851937790883648493


def b64u(b: bytes) -> str:
    return base64.urlsafe_b64encode(b).decode().rstrip("=")


def canon(obj) -> bytes:
    """The crate's canonical writer: insertion order, no whitespace, raw UTF-8."""
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode()


def pub_of(seed: bytes) -> bytes:
    return (
        Ed25519PrivateKey.from_private_bytes(seed)
        .public_key()
        .public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    )


def sign(seed: bytes, msg: bytes) -> bytes:
    return Ed25519PrivateKey.from_private_bytes(seed).sign(msg)


def kid(pub: bytes) -> str:
    return hashlib.sha256(pub).digest()[:8].hex()


def fingerprint(pub: bytes) -> str:
    h = hashlib.sha256(b"sentrymate-carlink-fp\x00" + pub).digest()[:20]
    b32 = base64.b32encode(h).decode().rstrip("=")
    return "-".join(b32[i : i + 4] for i in range(0, 32, 4))


def write(name: str, data: dict) -> None:
    with open(os.path.join(OUT, name), "w", encoding="utf-8") as f:
        json.dump({**HEADER, **data}, f, ensure_ascii=False, indent=1)
        f.write("\n")


# ------------------------------------------------------------------ fp.json

def gen_fp():
    cases = []
    for name, seed in [("sm", SM_SEED), ("pi", PI_SEED), ("other", OTHER_SEED)]:
        pub = pub_of(seed)
        cases.append(
            {
                "name": name,
                "seed_hex": seed.hex(),
                "pub_hex": pub.hex(),
                "smk1": "smk1:" + b64u(pub),
                "spk1": "spk1:" + b64u(pub),
                "kid": kid(pub),
                "fingerprint": fingerprint(pub),
            }
        )
    pi = pub_of(PI_SEED)
    identity = bytes([1] + [0] * 31)
    t = b64u(pi)
    last = t[-1]
    alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    noncanon = t[:-1] + alphabet[alphabet.index(last) ^ 1]
    refusals = [
        {"text": "smk1:" + t, "want": "spk1", "error": "is_sentry_mate_key"},
        {"text": "spk1:" + t, "want": "smk1", "error": "is_pi_key"},
        {"text": "xpk1:" + t, "want": "spk1", "error": "prefix"},
        {"text": "spk1:" + t + "=", "want": "spk1", "error": "encoding"},
        {"text": "spk1:" + noncanon, "want": "spk1", "error": "encoding"},
        {"text": "spk1:" + t[:-2], "want": "spk1", "error": "encoding"},
        {"text": "spk1:" + b64u(identity), "want": "spk1", "error": "bad_point"},
        # B.1a: decoders refuse whitespace, leading and trailing included (no trimming).
        {"text": "spk1:" + t + "\n", "want": "spk1", "error": "encoding"},
        {"text": "spk1:" + t + " ", "want": "spk1", "error": "encoding"},
        {"text": " spk1:" + t, "want": "spk1", "error": "prefix"},
        {"text": "\u00a0spk1:" + t, "want": "spk1", "error": "prefix"},
        {"text": "spk1:" + t + "\u3000", "want": "spk1", "error": "encoding"},
    ]
    write("fp.json", {"cases": cases, "refusals": refusals})


# ------------------------------------------------------------------ hash.json

def gen_hash():
    vins = []
    for raw in ["5YJ3E1EA7KF000001", " 5yj3e1ea7kf000001\n", "7SAYGDEE0PF000002"]:
        v = raw.strip().upper()
        vins.append({"vin": raw, "vin_h": hashlib.sha256(b"sentrymate-vin\x00" + v.encode()).digest()[:8].hex()})
    vin_refusals = ["5YJ3E1EA7KF00000", "5YJ3E1EA7KF0000011", "5YJ3E1EA7KF00000-", ""]
    actors = []
    for secret, acct in [(bytes([7] * 32), 1), (bytes(range(32)), 42), (bytes([0xFF] * 32), 18446744073709551615)]:
        mac = hmac.new(secret, b"sentrymate-actor\x00" + str(acct).encode(), hashlib.sha256).digest()
        actors.append({"secret_hex": secret.hex(), "account_id": str(acct), "actor": "u-" + mac[:6].hex()})
    idems = []
    for acct, car, key in [(1, "c1", "abcdefghijklmnop"), (42, "c1234567890", "A_b-" * 16), (7, "c9", "0123456789ABCDEF")]:
        h = hashlib.sha256(
            b"sentrymate-idem\x00" + str(acct).encode() + b"\x00" + car.encode() + b"\x00" + key.encode()
        ).digest()
        idems.append({"account_id": str(acct), "car": car, "key": key, "idem": h[:16].hex()})
    write("hash.json", {"vin_h": vins, "vin_refusals": vin_refusals, "actor": actors, "idem": idems})


# ------------------------------------------------------------------ encoding.json

CROCK = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"


def ulid_new(now_ms: int, rnd: bytes) -> str:
    v = ((now_ms & (2**48 - 1)) << 80) | int.from_bytes(rnd, "big")
    return "".join(CROCK[(v >> (5 * (25 - i))) & 31] for i in range(26))


def round_half_away(x: Fraction) -> int:
    n = abs(x)
    r = int(n + Fraction(1, 2))  # floor(n + 1/2): halves go up in magnitude
    return r if x >= 0 else -r


def gen_encoding():
    b64 = [
        {"hex": "", "text": ""},
        {"hex": "fb", "text": "-w"},
        {"hex": "fbff", "text": "-_8"},
        {"hex": "000102", "text": "AAEC"},
        {"hex": "ffffffffffffffffffffffff", "text": "________________"},
    ]
    b64_refusals = ["-w==", "-_8=", "-x", "-_9", "+/8", "-_ 8", " AAEC", "AAEC\n", "A", "AA*C"]
    hexc = [
        {"text": "00abff", "len": 3, "ok": True},
        {"text": "00ABff", "len": 3, "ok": False},
        {"text": "00abf", "len": 3, "ok": False},
        {"text": "00abfg", "len": 3, "ok": False},
    ]
    ulid = [
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2X", "ok": True},
        {"text": "7ZZZZZZZZZZZZZZZZZZZZZZZZZ", "ok": True},
        {"text": "01jf3q8v7y5k2m9n4p6r8t0w2x", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2I", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2L", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2O", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2U", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2", "ok": False},
        {"text": "01JF3Q8V7Y5K2M9N4P6R8T0W2XX", "ok": False},
    ]
    ulid_new_cases = [
        {"now_ms": 0, "rand_hex": "00" * 10, "text": ulid_new(0, bytes(10))},
        {"now_ms": 1765390000000, "rand_hex": bytes(range(10)).hex(), "text": ulid_new(1765390000000, bytes(range(10)))},
        {"now_ms": 2**48 - 1, "rand_hex": "ff" * 10, "text": ulid_new(2**48 - 1, b"\xff" * 10)},
    ]
    slug = [
        ("c1", True), ("c9", True), ("c1234567890", True), ("c12345678901", False), ("c0", False),
        ("c01", False), ("C1", False), ("c", False), ("c1/", False), ("c+", False), ("c#", False), ("d1", False),
    ]
    items = [
        ("ch-1765300000", True), ("pc-1765300500", True), ("ch-18446744073709551615", True),
        ("ch-18446744073709551616", False), ("ch-0", False), ("ch-01", False), ("ch-", False),
        ("lc", True), ("ld", True), ("wu", True), ("bh-1a2b3c4d", True), ("bh-1A2B3C4D", False),
        ("bh-1a2b3c4", False), ("bh-1a2b3c4d5", False), ("LC", False), ("xx-1", False), ("pc-9007199254740993", True),
    ]
    sched_ids = [
        ("0", "0"), ("1", "1"), ("9007199254740993", "9007199254740993"),
        ("18446744073709551615", "18446744073709551615"), ("18446744073709551616", None),
        ("01", None), ("-1", None), ("", None), ("1e3", None),
    ]
    actors = [
        ("u-3f9a0c1d2e4b", True), ("sched-1", True), ("sched-12345678901234567890", True), ("sys", True),
        ("u-3F9A0C1D2E4B", False), ("u-3f9a0c1d2e4", False), ("sched-0", False), ("sched-01", False),
        ("sched-123456789012345678901", False), ("system", False), ("", False),
    ]
    idems = [("5c0e" * 8, True), ("5C0E" * 8, False), ("5c0e" * 7, False), ("g" * 32, False)]
    # B.1a: dc = round_half_away((F − 32) × 50 / 9); F = round_half_away(dc × 9 / 50 + 32).
    f_to_dc = [{"f": f, "dc": round_half_away(Fraction((f - 32) * 50, 9))} for f in [-40, -22, 0, 14, 32, 50, 77, 212]]
    dc_to_f = [
        {"dc": dc, "f": round_half_away(Fraction(dc * 9, 50) + 32)}
        for dc in [-400, -300, -200, -178, -25, 0, 25, 100, 250, -475, 475]
    ]
    names = []
    for text, mx in [
        ("Home", 32), ("é", 1), ("   ", 32), ("", 32), ("a‮b", 32), ("a\nb", 32),
        ("a b", 32), ("a b", 32), ("x" * 32, 32), ("x" * 33, 32), ("Café \U0001F600", 32),
        ("­", 32), ("a​b", 32),
    ]:
        nfc = unicodedata.normalize("NFC", text)
        bad_cat = any(unicodedata.category(c) in ("Cc", "Cf", "Zl", "Zp") for c in nfc)
        n = len(nfc)
        ok = 1 <= n <= mx and not bad_cat and not all(c.isspace() for c in nfc)
        names.append({"text": text, "max": mx, "ok": ok, **({"nfc": nfc} if ok else {})})

    big = 2**53 - 1
    num = [
        {"json": '{"v":1,"x":80.0}', "error": "not_integer"},
        {"json": '{"v":1,"x":8e1}', "error": "not_integer"},
        {"json": '{"v":1,"x":8E1}', "error": "not_integer"},
        {"json": '{"v":1,"x":080}', "error": "leading_zero"},
        {"json": '{"v":1,"x":00}', "error": "leading_zero"},
        {"json": '{"v":1,"rssi":-0}', "error": "negative_zero"},
        {"json": '{"v":1,"x":+1}', "error": "unexpected"},
        {"json": '{"v":1,"x":%d}' % big, "ok": True},
        {"json": '{"v":1,"x":%d}' % (big + 1), "error": "out_of_range"},
        {"json": '{"v":1,"lat":-%d}' % big, "ok": True},
        {"json": '{"v":1,"lat":-%d}' % (big + 1), "error": "out_of_range"},
        {"json": '{"v":1,"x":0}', "ok": True},
    ]
    for k in ["rssi", "lat", "lon", "delta", "below_dc", "stop_dc", "pack_min_dc", "pack_max_dc"]:
        num.append({"json": '{"v":1,"%s":-1}' % k, "ok": True})
    num += [
        {"json": '{"v":1,"a":{"b":{"below_dc":-300}}}', "ok": True},
        {"json": '{"v":1,"seq":-1}', "error": "negative"},
        {"json": '{"v":1,"pct":-1}', "error": "negative"},
        {"json": '{"v":1,"unknown_key":-1}', "error": "negative"},
        {"json": '{"v":1,"lat":[-1]}', "error": "negative"},
        {"json": '{"v":1,"x":[{"lat":-1}]}', "ok": True},
    ]
    structure = [
        {"json": '{"v":1,"x":1,"x":1}', "error": "duplicate_key"},
        {"json": '{"v":1,"x":1,"\\u0078":2}', "error": "duplicate_key"},
        {"json": '{"v":1,"o":{"a":1,"a":2}}', "error": "duplicate_key"},
        {"json": '{"v":1,"o":[{"a":1,"a":2}]}', "error": "duplicate_key"},
        {"json_hex": (b"\xef\xbb\xbf" + b'{"v":1}').hex(), "error": "bom"},
        {"json_hex": b'{"v":1,"s":"\xff"}'.hex(), "error": "utf8"},
        {"json": '{"v":1,"s":"\\ud800"}', "error": "surrogate"},
        {"json": '{"v":1,"s":"\\udc00"}', "error": "surrogate"},
        {"json": '{"v":1,"s":"\\ud800\\u0041"}', "error": "surrogate"},
        {"json": '{"v":1,"s":"\\ud83d\\ude00"}', "ok": True},
        {"json": '{"v":1,"s":"\n"}', "error": "control_in_string"},
        {"json": '{"v":1} x', "error": "trailing"},
        {"json": '{"v":1,}', "error": "unexpected"},
        {"json": '{"v":1', "error": "eof"},
        {"json": " \t\r\n" + '{"v":1}' + " \n", "ok": True},
        # SPEC-Q21: nesting limit 16 (the outer object counts as 1).
        {"json": '{"v":1,"a":' + "[" * 15 + "]" * 15 + "}", "ok": True},
        {"json": '{"v":1,"a":' + "[" * 16 + "]" * 16 + "}", "error": "too_deep"},
    ]
    write(
        "encoding.json",
        {
            "base64url": b64,
            "base64url_refusals": b64_refusals,
            "hex": hexc,
            "ulid": ulid,
            "ulid_new": ulid_new_cases,
            "car_slug": [{"text": t, "ok": ok} for t, ok in slug],
            "item_id": [{"text": t, "ok": ok} for t, ok in items],
            "sched_id": [{"text": t, "value": v} for t, v in sched_ids],
            "actor": [{"text": t, "ok": ok} for t, ok in actors],
            "idem": [{"text": t, "ok": ok} for t, ok in idems],
            "f_to_dc": f_to_dc,
            "dc_to_f": dc_to_f,
            "name": names,
            "json_numbers": num,
            "json_structure": structure,
        },
    )


# ------------------------------------------------------------------ log.json

ZERO = "0" * 64


def gen_log():
    ids = ["01JF3Q8V7Y5K2M9N4P6R8T0W2X", "01JF3Q8V7Y5K2M9N4P6R8T0W2Y"]
    entries = [
        {"kind": "cmd", "id": ids[0], "verb": "lock", "actor": "u-3f9a0c1d2e4b", "seq": 1043, "status": "done", "code": "ok"},
        {"kind": "sched", "ver": 412, "origin": "pi", "items_changed": ["bh-1a2b3c4d"]},
        {"kind": "cmd", "id": ids[1], "verb": "unlock", "actor": "u-3f9a0c1d2e4b", "seq": 1044, "status": "refused",
         "code": "car_code_wrong", "cc_slot": "cc-1a2b3c4d"},
        {"kind": "boot", "version": "1.2.3"},
    ]
    lines, hashes = [], []
    prev = ZERO
    for i, body in enumerate(entries, start=1):
        line = canon({"n": i, "prev": prev, "at_ms": 1765390000000 + i * 1000, **body})
        lines.append(line.decode())
        prev = hashlib.sha256(line).hexdigest()
        hashes.append(prev)
    batch = canon({"v": 1, "car": "c1", "first_n": 1, "entries": [b64u(l.encode()) for l in lines]})
    broken = list(lines)
    broken[1] = json.dumps(json.loads(lines[1]), separators=(", ", ": "), ensure_ascii=False)
    write(
        "log.json",
        {
            "lines": lines,
            "hashes": hashes,
            "batch_payload": batch.decode(),
            "broken": {"lines": broken, "break_at": 3},
            "gap": {"lines": [lines[0], lines[2], lines[3]], "break_at": 3},
        },
    )
    return batch


# ------------------------------------------------------------------ envelope.json

def outer(t: str, k: str, payload: bytes, sig: bytes) -> bytes:
    return canon({"v": 1, "t": t, "kid": k, "p": b64u(payload), "sig": b64u(sig)})


def signed_message(t: str, payload: bytes) -> bytes:
    return b"sentrymate-cmd/v1/" + t.encode() + b"\x00" + payload


def gen_envelope(log_batch: bytes):
    sm_kid, pi_kid = kid(pub_of(SM_SEED)), kid(pub_of(PI_SEED))
    conn = b64u(bytes([1] * 12))
    payloads = {
        "req": canon({
            "v": 1, "car": "c1", "vin_h": "9be1c2d3a4f50617", "id": "01JF3Q8V7Y5K2M9N4P6R8T0W2X", "seq": 1043,
            "verb": "set-charge-limit", "args": {"pct": 80}, "tier": 0, "issued_ms": 1765390000000,
            "exec_deadline_ms": 1765390025000, "actor": "u-3f9a0c1d2e4b", "idem": "5c0e" * 8,
        }),
        "res": canon({
            "v": 1, "car": "c1", "id": "01JF3Q8V7Y5K2M9N4P6R8T0W2X", "seq": 1043, "status": "done", "code": "ok",
            "at_ms": 1765390003100, "took_ms": 3100, "woke": False, "attempts": 1,
            "before": {"locked": False}, "after": {"locked": True}, "log_n": 5512,
        }),
        "status": canon({
            "v": 1, "car": "c1", "vin_h": "9be1c2d3a4f50617", "pi_kid": pi_kid, "sm_kid": sm_kid,
            "conn": conn, "prev_conn": b64u(bytes([2] * 12)), "n": 88, "pi_ms": 1765390000000,
            "clock_synced": True, "control_on": True, "allow": ["charging", "comfort", "security"],
            "ble": "connected", "rssi": -58, "session": {"vcsec": True, "infotainment": False},
            "vehicle": {"asleep": True, "user_present": False, "gear": "P", "gear_age_ms": 42000,
                        "bcs": {"locked": True, "doors_open": 0, "frunk_open": False, "trunk_open": False,
                                "charge_port_open": False, "age_ms": 4000}},
            "last_seq": 1043, "access_used_hour": 0, "car_code_slots": 2, "car_code_required": False,
            "verbs": ["wake", "lock"],
            "warmup": {"state": "heating", "test": False, "how": "battery", "pack_min_dc": -82, "pack_max_dc": -40,
                       "in_window": True, "plugged_in": True, "since_ms": 1765389000000, "age_ms": 12000},
            "sched_ver": 412, "version": "x.y.z", "log_n": 5512,
        }),
        "log": log_batch,
        "sched": canon({
            "v": 1, "car": "c1", "vin_h": "9be1c2d3a4f50617", "pi_kid": pi_kid, "n": 231, "ver": 412,
            "pi_ms": 1765390000000, "origin": "car", "at_ms": 1765389990000, "shared": True, "tz": "Europe/Amsterdam",
            "car_read": {"state": "asleep", "ok_ms": 1765386400000},
            "items": [
                {"id": "ch-1765300000", "type": "charge", "ver": 410, "origin": "car", "at_ms": 1765300000000,
                 "name": "Home", "days": 62, "start": 120, "end": 360, "one_time": False, "enabled": True,
                 "lat": 52370216, "lon": 4895168},
                {"id": "pc-1765300500", "type": "precond", "ver": 398, "origin": "sm", "at_ms": 1765300500000,
                 "days": 62, "precondition_time": 450, "one_time": False, "enabled": True,
                 "lat": -33868820, "lon": 151209296},
                {"id": "ld", "type": "legacy_departure", "ver": 12, "origin": "car", "at_ms": 1765000000000,
                 "enabled": False, "minutes": 420, "precond": "off", "off_peak": "off", "off_peak_end": 360},
                {"id": "bh-1a2b3c4d", "type": "battery_heat", "ver": 405, "origin": "pi", "at_ms": 1765380000000,
                 "days": 127, "start": 300, "end": 360, "how": "battery", "enabled": True},
                {"id": "wu", "type": "warmup", "ver": 412, "origin": "pi", "at_ms": 1765389990000,
                 "on": True, "below_dc": -50, "stop_dc": 50, "how": "battery", "start": 240, "end": 420, "days": 127},
            ],
        }),
        "will": canon({"v": 1, "car": "c1", "conn": conn, "online": False}),
    }
    caps = {"req": 4096, "res": 3072, "status": 6144, "log": 24576, "sched": 65536, "will": 512}
    ok = []
    envs = {}
    for t, p in payloads.items():
        seed, k = (SM_SEED, sm_kid) if t == "req" else (PI_SEED, pi_kid)
        msg = signed_message(t, p)
        sig = sign(seed, msg)
        env = outer(t, k, p, sig)
        envs[t] = (env, seed, k, p, sig)
        ok.append({
            "t": t, "seed_hex": seed.hex(), "kid": k, "payload": p.decode(), "signed_message_hex": msg.hex(),
            "sig_b64": b64u(sig), "envelope": env.decode(), "cap": caps[t],
        })

    def signed(t, payload: bytes, seed=PI_SEED):
        k = sm_kid if seed == SM_SEED else pi_kid
        return outer(t, k, payload, sign(seed, signed_message(t, payload))).decode()

    req_env, _, _, req_p, req_sig = envs["req"]
    res_env, _, _, res_p, res_sig = envs["res"]
    alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"

    def flip_last(s):
        return s[:-1] + alphabet[alphabet.index(s[-1]) ^ 1]

    s_int = int.from_bytes(req_sig[32:], "little") + L
    high_s = req_sig[:32] + s_int.to_bytes(32, "little")
    # R = the identity (small order) with S = k·a mod L, so [S]B = R + [k]A holds:
    # the cofactorless equation accepts it and only a strict verifier (small-order
    # R refused) rejects it. S = 0 would fail every verifier and prove nothing.
    identity = bytes([1] + [0] * 31)
    sm_pub = pub_of(SM_SEED)
    h = hashlib.sha512(SM_SEED).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    k = int.from_bytes(hashlib.sha512(identity + sm_pub + signed_message("req", req_p)).digest(), "little") % L
    small_r = identity + ((k * a) % L).to_bytes(32, "little")
    odd_payload = req_p if len(req_p) % 3 else req_p + b" "
    refusals = [
        {"name": "res opened as status", "envelope": res_env.decode(), "expect_t": "status", "kid": pi_kid,
         "key": "pi", "error": "topic_mismatch"},
        {"name": "res payload relabelled as status", "envelope": res_env.decode().replace('"t":"res"', '"t":"status"'),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "bad_signature"},
        {"name": "status payload signed as res, opened as status",
         "envelope": outer("status", pi_kid, payloads["status"], sign(PI_SEED, signed_message("res", payloads["status"]))).decode(),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "bad_signature"},
        {"name": "extra outer key", "envelope": req_env.decode().replace('{"v":1,', '{"v":1,"x":0,', 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "outer_keys"},
        {"name": "missing outer key", "envelope": req_env.decode().replace('"v":1,', "", 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "outer_keys"},
        {"name": "duplicate outer key", "envelope": req_env.decode().replace('{"v":1,', '{"v":1,"v":1,', 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "outer_json"},
        {"name": "outer v 2", "envelope": req_env.decode().replace('"v":1', '"v":2', 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "version"},
        {"name": "outer v string", "envelope": req_env.decode().replace('"v":1', '"v":"1"', 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "outer_type"},
        {"name": "unknown t", "envelope": req_env.decode().replace('"t":"req"', '"t":"pair"', 1),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "unknown_topic"},
        {"name": "kid of another key", "envelope": req_env.decode(), "expect_t": "req", "kid": pi_kid, "key": "sm",
         "error": "kid_mismatch"},
        {"name": "signed by another key", "envelope": outer("req", sm_kid, req_p, sign(OTHER_SEED, signed_message("req", req_p))).decode(),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "bad_signature"},
        {"name": "sig with padding", "envelope": req_env.decode().replace(b64u(req_sig), b64u(req_sig) + "=="),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "sig_encoding"},
        {"name": "sig non-canonical last character", "envelope": req_env.decode().replace(b64u(req_sig), flip_last(b64u(req_sig))),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "sig_encoding"},
        {"name": "sig 63 bytes", "envelope": req_env.decode().replace(b64u(req_sig), b64u(req_sig[:63])),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "sig_encoding"},
        {"name": "p non-canonical last character",
         "envelope": outer("req", sm_kid, odd_payload, req_sig).decode().replace(b64u(odd_payload), flip_last(b64u(odd_payload))),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "payload_encoding"},
        {"name": "high S (S + L)", "envelope": outer("req", sm_kid, req_p, high_s).decode(),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "bad_signature"},
        {"name": "small-order R", "envelope": outer("req", sm_kid, req_p, small_r).decode(),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "bad_signature"},
        {"name": "duplicate inner key (signed)", "envelope": signed("status", b'{"v":1,"car":"c1","car":"c1"}'),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "payload_json"},
        {"name": "BOM in payload (signed)", "envelope": signed("status", b'\xef\xbb\xbf{"v":1}'),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "payload_json"},
        {"name": "unpaired surrogate (signed)", "envelope": signed("status", b'{"v":1,"s":"\\ud800"}'),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "payload_json"},
        {"name": "payload v 2 (signed)", "envelope": signed("status", b'{"v":2}'),
         "expect_t": "status", "kid": pi_kid, "key": "pi", "error": "payload_version"},
        {"name": "payload fraction (signed)", "envelope": signed("req", b'{"v":1,"args":{"pct":80.0}}', SM_SEED),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "payload_json"},
        {"name": "payload negative seq (signed)", "envelope": signed("req", b'{"v":1,"seq":-1}', SM_SEED),
         "expect_t": "req", "kid": sm_kid, "key": "sm", "error": "payload_json"},
    ]
    # Each cap: the ok envelope padded with leading spaces (outer whitespace is not
    # signed) to exactly the cap opens; one more byte is refused before parsing.
    size_caps = [{"t": t, "cap": caps[t], "base": envs[t][0].decode()} for t in payloads]
    write("envelope.json", {
        "keys": {"sm": SM_SEED.hex(), "pi": PI_SEED.hex()},
        "ok": ok, "refusals": refusals, "size_caps": size_caps,
    })
    return payloads["sched"]


# ------------------------------------------------------------------ registry.json
#
# A second transcription of the E.3 table and E.4 notes from the spec text (the
# Rust table is the first). `wake` uses the crate's names: "is_wake", "none",
# "none_refuse_asleep" (media: refused precondition if asleep), "if_asleep",
# and "no_car" (E.3 "—" for system verbs and "none (Pi-only)").

E3 = [
    # verb, group, tier, wake, window_s
    ("wake", "basic", 0, "is_wake", 40),
    ("lock", "security", 0, "none", 25),
    ("unlock", "access", 2, "none", 25),
    ("auto-secure", "security", 1, "none", 40),
    ("remote-start", "access", 2, "none", 25),
    ("frunk-open", "access", 2, "none", 25),
    ("trunk-open", "access", 2, "none", 25),
    ("trunk-close", "access", 1, "none", 40),
    ("trunk-stop", "access", 0, "none", 25),
    ("door-open", "access", 2, "none", 25),
    ("door-close", "access", 1, "none", 40),
    ("tonneau", "access", None, "none", 40),
    ("charge-port-open", "charging", 0, "if_asleep", 40),
    ("charge-port-close", "charging", 1, "if_asleep", 40),
    ("charge-cable-unlatch", "charging", 1, "if_asleep", 40),
    ("charge-start", "charging", 0, "if_asleep", 40),
    ("charge-stop", "charging", 0, "if_asleep", 40),
    ("set-charge-limit", "charging", 0, "if_asleep", 40),
    ("set-charging-amps", "charging", 0, "if_asleep", 40),
    ("nearby-chargers", "charging", 0, "if_asleep", 40),
    ("climate-on", "comfort", 0, "if_asleep", 40),
    ("climate-off", "comfort", 0, "if_asleep", 40),
    ("climate-set-temp", "comfort", 0, "if_asleep", 40),
    ("defrost-max", "comfort", 0, "if_asleep", 40),
    ("battery-precondition", "comfort", 0, "if_asleep", 75),
    ("seat-heater", "comfort", 0, "if_asleep", 40),
    ("seat-cooler", "comfort", 0, "if_asleep", 40),
    ("auto-seat-climate", "comfort", 0, "if_asleep", 40),
    ("steering-heater", "comfort", 0, "if_asleep", 40),
    ("climate-keeper", "comfort", None, "if_asleep", 40),
    ("bioweapon-mode", "comfort", 0, "if_asleep", 40),
    ("cabin-overheat", "comfort", 0, "if_asleep", 40),
    ("cop-temp", "comfort", 0, "if_asleep", 40),
    ("windows-vent", "access", 2, "if_asleep", 40),
    ("windows-close", "comfort", 0, "if_asleep", 40),
    ("sunroof", None, None, "if_asleep", 40),
    ("sentry-on", "security", 0, "if_asleep", 40),
    ("sentry-off", "security", 2, "if_asleep", 40),
    ("honk", "alerts", 1, "if_asleep", 25),
    ("flash", "alerts", 1, "if_asleep", 25),
    ("homelink", "access", 2, "if_asleep", 40),
    ("media-toggle", "media", 0, "none_refuse_asleep", 25),
    ("media-next", "media", 0, "none_refuse_asleep", 25),
    ("media-prev", "media", 0, "none_refuse_asleep", 25),
    ("media-fav-next", "media", 0, "none_refuse_asleep", 25),
    ("media-fav-prev", "media", 0, "none_refuse_asleep", 25),
    ("volume", "media", 0, "none_refuse_asleep", 25),
    ("guest-mode", "security", 1, "if_asleep", 40),
    ("keep-accessory", "admin", 1, "if_asleep", 40),
    ("low-power-mode", "admin", 1, "if_asleep", 40),
    ("speed-limit-set", "admin", 1, "if_asleep", 40),
    ("speed-limit-activate", "admin", 2, "if_asleep", 40),
    ("speed-limit-deactivate", "admin", 2, "if_asleep", 40),
    ("speed-limit-clear-pin", "admin", 2, "if_asleep", 40),
    ("valet-mode", "admin", 2, "if_asleep", 40),
    ("valet-reset-pin", "admin", 2, "if_asleep", 40),
    ("pin-to-drive", "security", 2, "if_asleep", 40),
    ("pin-to-drive-reset", "security", 2, "if_asleep", 40),
    ("sw-update-schedule", "software", 2, "if_asleep", 40),
    ("sw-update-cancel", "software", 1, "if_asleep", 40),
    ("set-vehicle-name", "admin", 1, "if_asleep", 40),
    ("key-add", "admin", 2, "none", 90),
    ("key-remove", "admin", 2, "none", 40),
    ("key-temporary", "admin", 2, "none", 40),
    ("sched-add", "schedules", 0, None, 75),
    ("sched-edit", "schedules", None, None, 75),
    ("sched-delete", "schedules", 1, None, 75),
    ("warmup-set", "schedules", None, "no_car", 25),
    ("warmup-test-start", "comfort", 0, "if_asleep", 75),
    ("warmup-test-stop", "comfort", 0, "if_asleep", 40),
    ("ping", "system", 0, "no_car", 25),
    ("cancel", "system", 0, "no_car", 25),
    ("log-sync", "system", 0, "no_car", 25),
    ("rotate-key", "system", 2, "no_car", 60),
]
INTERNAL = ["scheduled-charging", "scheduled-departure", "charge-schedule-add", "charge-schedule-remove",
            "charge-schedule-remove-batch", "precondition-schedule-add", "precondition-schedule-remove",
            "precondition-schedule-remove-batch"]
BLOCK = ["erase-user-data", "speed-limit-clear-pin-admin", "pin-to-drive-reset-admin", "key-remove-all",
         "summon", "smart-summon", "come-to-me"]
RESERVED = ["navigation-share", "boombox", "calendar-sync"]
OPENING = ["unlock", "frunk-open", "trunk-open", "door-open", "windows-vent", "homelink", "remote-start"]


def admin_only(verb, group):
    return verb in ("remote-start", "pin-to-drive", "pin-to-drive-reset") or group in ("software", "admin", "system")


def resolve(verb, args):
    """tier(), group(), wake(), Pi-only and opening for valid args."""
    row = {r[0]: r for r in E3}[verb]
    _, group, tier, wake, _ = row
    pi_only, opening = False, verb in OPENING
    if verb == "tonneau":
        tier = {"open": 2, "close": 1, "stop": 0}[args["action"]]
        opening = args["action"] == "open"
    elif verb == "sunroof":
        close = args["action"] == "close"
        tier, group, opening = (0, "comfort", False) if close else (2, "access", True)
    elif verb == "climate-keeper":
        tier = 1 if args["mode"] == "dog" else 0
    elif verb in ("sched-add", "sched-edit"):
        pi_only = args["type"] == "battery_heat"
        wake = "no_car" if pi_only else "if_asleep"
        if verb == "sched-edit":
            tier = 0 if args["enabled"] else 1
    elif verb == "sched-delete":
        pi_only = args["item"].startswith("bh-")
        wake = "no_car" if pi_only else "if_asleep"
    elif verb == "warmup-set":
        pi_only = True
        tier = 0 if args["on"] else 1
    return {"group": group, "tier": tier, "wake": wake, "pi_only": pi_only, "opening": opening}


def p256_pub_b64(d: int) -> str:
    from cryptography.hazmat.primitives.asymmetric import ec
    k = ec.derive_private_key(d, ec.SECP256R1())
    return b64u(k.public_key().public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint))


def smk1(seed):
    return "smk1:" + b64u(pub_of(seed))


def arg_cases():
    """(verb, args, ok). Args are dicts, or ("raw", text) for exact bytes."""
    ok, bad = True, False
    c = []
    noargs = ["wake", "lock", "unlock", "auto-secure", "remote-start", "frunk-open", "trunk-open", "trunk-close",
              "trunk-stop", "charge-port-open", "charge-port-close", "charge-cable-unlatch", "charge-start",
              "charge-stop", "climate-on", "climate-off", "windows-vent", "windows-close", "sentry-on", "sentry-off",
              "honk", "flash", "homelink", "media-toggle", "media-next", "media-prev", "media-fav-next",
              "media-fav-prev", "valet-reset-pin", "pin-to-drive-reset", "sw-update-cancel", "warmup-test-start",
              "warmup-test-stop", "ping"]
    for v in noargs:
        c += [(v, {}, ok), (v, {"x": 1}, bad)]
    for v in ("door-open", "door-close"):
        c += [(v, {"door": d}, ok) for d in ("fl", "fr", "rl", "rr")]
        c += [(v, {"door": "FL"}, bad), (v, {}, bad), (v, {"door": "fl", "x": True}, bad)]
    c += [("tonneau", {"action": a}, ok) for a in ("open", "close", "stop")] + [("tonneau", {"action": "move"}, bad)]
    c += [("sunroof", {"action": a}, ok) for a in ("vent", "open", "close")] + [("sunroof", {"action": "stop"}, bad)]
    c += [("set-charge-limit", {"pct": p}, p in (50, 100)) for p in (49, 50, 100, 101)]
    c += [("set-charge-limit", {"pct": "80"}, bad), ("set-charge-limit", {}, bad)]
    c += [("set-charging-amps", {"amps": a}, a in (1, 80)) for a in (0, 1, 80, 81)]
    c += [("nearby-chargers", {"count": n, "radius_km": 50}, n in (1, 10)) for n in (0, 1, 10, 11)]
    c += [("nearby-chargers", {"count": 5, "radius_km": r}, r in (1, 200)) for r in (0, 1, 200, 201)]
    c += [("climate-set-temp", {"driver_dc": t}, t in (150, 280)) for t in (149, 150, 280, 281)]
    c += [("climate-set-temp", {"driver_dc": 200, "passenger_dc": t}, t in (150, 280)) for t in (149, 150, 280, 281)]
    c += [("climate-set-temp", {"passenger_dc": 200}, bad)]
    for v in ("defrost-max", "battery-precondition", "steering-heater", "bioweapon-mode", "guest-mode",
              "keep-accessory", "low-power-mode"):
        c += [(v, {"on": True}, ok), (v, {"on": False}, ok), (v, {"on": 1}, bad), (v, {"on": "true"}, bad), (v, {}, bad)]
    c += [("seat-heater", {"seat": s, "level": 0}, ok) for s in ("fl", "fr", "rl", "rc", "rr", "3l", "3r")]
    c += [("seat-heater", {"seat": "fl", "level": l}, l <= 3) for l in (3, 4)] + [("seat-heater", {"seat": "x", "level": 1}, bad)]
    c += [("seat-cooler", {"seat": s, "level": 2}, s in ("fl", "fr")) for s in ("fl", "fr", "rl")]
    c += [("seat-cooler", {"seat": "fl", "level": l}, l <= 3) for l in (3, 4)]
    c += [("auto-seat-climate", {"seat": s, "on": True}, s in ("fl", "fr")) for s in ("fl", "fr", "rl")]
    c += [("auto-seat-climate", {"seat": "fl"}, bad)]
    c += [("climate-keeper", {"mode": m}, ok) for m in ("off", "keep", "dog", "camp")] + [("climate-keeper", {"mode": "pet"}, bad)]
    c += [("cabin-overheat", {"on": True, "fan_only": False}, ok), ("cabin-overheat", {"on": True}, bad)]
    c += [("cop-temp", {"level": l}, l != "max") for l in ("low", "medium", "high", "max")]
    c += [("volume", {"abs_x10": v}, v in (0, 110)) for v in (0, 110, 111)]
    c += [("volume", {"delta": d}, d in (-1, 1)) for d in (-1, 1, 0, 2)]
    c += [("volume", {"abs_x10": 5, "delta": 1}, bad), ("volume", {}, bad)]
    c += [("speed-limit-set", {"mph": m}, m in (50, 120)) for m in (49, 50, 120, 121)]
    for v in ("speed-limit-activate", "speed-limit-deactivate", "speed-limit-clear-pin"):
        c += [(v, {"pin": "0123"}, ok), (v, {"pin": "123"}, bad), (v, {"pin": 1234}, bad), (v, {"pin": "12a4"}, bad), (v, {}, bad)]
    c += [("valet-mode", {"on": True, "pin": "1234"}, ok), ("valet-mode", {"on": True}, bad),
          ("valet-mode", {"on": False}, ok), ("valet-mode", {"on": False, "pin": "1234"}, ok),
          ("valet-mode", {"on": False, "pin": "12"}, bad)]
    c += [("pin-to-drive", {"on": True, "pin": "1234"}, ok), ("pin-to-drive", {"on": True}, bad)]
    c += [("sw-update-schedule", {"offset_s": o}, o in (0, 86400)) for o in (0, 86400, 86401)]
    e_acute = "é"
    c += [("set-vehicle-name", {"name": n}, good) for n, good in [
        ("a" * 20, True), ("a" * 21, False), ("", False), ("   ", False), ("Car‮", False),
        (e_acute * 20, True), ("é" * 20, True), ("tab\tcar", False), ("line x", False), ("Mÿ Tesla 🚗", True)]]
    pk = p256_pub_b64(0x1234567)
    raw = base64.urlsafe_b64decode(pk + "=" * (-len(pk) % 4))
    off_curve = b64u(raw[:-1] + bytes([raw[-1] ^ 1]))
    c += [("key-add", {"pub": pk, "role": r}, r in ("driver", "charging_manager", "vehicle_monitor"))
          for r in ("driver", "charging_manager", "vehicle_monitor", "owner", "fm")]
    c += [("key-add", {"pub": off_curve, "role": "driver"}, bad), ("key-add", {"pub": b64u(raw[1:]), "role": "driver"}, bad),
          ("key-add", {"pub": pk + "=", "role": "driver"}, bad)]
    c += [("key-remove", {"pub": pk}, ok), ("key-remove", {"pub": off_curve}, bad)]
    c += [("key-temporary", {"pub": pk, "seconds": s}, s in (60, 604800)) for s in (59, 60, 604800, 604801)]
    u = "01JF3Q8V7Y5K2M9N4P6R8T0W2X"
    c += [("cancel", {"ids": [u]}, ok), ("cancel", {"ids": [u] * 32}, ok), ("cancel", {"ids": [u] * 33}, bad),
          ("cancel", {"ids": []}, bad), ("cancel", {"all": True}, ok), ("cancel", {"all": False}, bad),
          ("cancel", {"ids": [u], "all": True}, bad), ("cancel", {"ids": [u.lower()]}, bad), ("cancel", {}, bad)]
    c += [("log-sync", {"from_n": n}, n == 1) for n in (0, 1)]
    other = pub_of(bytes([4] * 32))
    c += [("rotate-key", {"new_pub": smk1(bytes([4] * 32)), "new_kid": kid(other)}, ok),
          ("rotate-key", {"new_pub": smk1(bytes([4] * 32)), "new_kid": kid(pub_of(SM_SEED))}, bad),
          ("rotate-key", {"new_pub": "spk1:" + b64u(other), "new_kid": kid(other)}, bad),
          ("rotate-key", {"new_pub": " " + smk1(bytes([4] * 32)), "new_kid": kid(other)}, bad),
          ("rotate-key", {"new_pub": smk1(bytes([4] * 32)) + "\n", "new_kid": kid(other)}, bad)]
    # S verbs (S.3).
    ch = {"name": "Home", "days": 62, "start": 120, "end": 360, "one_time": False, "enabled": True,
          "lat": 52370216, "lon": -4895168}
    bh = {"days": 127, "start": 300, "end": 360, "how": "battery", "enabled": True}
    c += [("sched-add", {"base_version": 0, "type": "charge", **ch}, ok),
          ("sched-add", {"base_version": 0, "type": "battery_heat", **bh}, ok),
          ("sched-add", {"base_version": 0, "type": "precond", "days": 1, "precondition_time": 1439, "one_time": True,
                         "enabled": True, "lat": -90000000, "lon": 180000000}, ok),
          ("sched-add", {"base_version": 0, "type": "legacy_charge", "enabled": True, "minutes": 1}, bad),
          ("sched-add", {"base_version": 0, "type": "charge", **{k: v for k, v in ch.items() if k not in ("start", "end")}}, bad),
          ("sched-add", {"base_version": 0, "type": "charge", **{**ch, "end": 120}}, bad),
          ("sched-add", {"base_version": 0, "type": "charge", **{k: v for k, v in ch.items() if k != "end"}}, ok),
          ("sched-add", {"base_version": 0, "type": "charge", **{**ch, "lat": 90000001}}, bad),
          ("sched-add", {"base_version": 0, "type": "charge", **{**ch, "name": "n" * 32}}, ok),
          ("sched-add", {"base_version": 0, "type": "charge", **{**ch, "name": "n" * 33}}, bad),
          ("sched-add", {"base_version": 0, "type": "battery_heat", **{**bh, "x": 1}}, bad),
          ("sched-add", {"base_version": 0, "type": "battery_heat", **{**bh, "end": 300}}, bad),
          ("sched-add", {"base_version": 0, "type": "battery_heat", **{**bh, "how": "seat"}}, bad)]
    c += [("sched-add", {"base_version": 0, "type": "battery_heat", **{**bh, "days": d}}, d in (1, 127)) for d in (0, 1, 127, 128)]
    c += [("sched-edit", {"base_version": 3, "item": "ch-1765300000", "type": "charge", **ch}, ok),
          ("sched-edit", {"base_version": 3, "item": "ch-1765300000", "type": "charge", **{**ch, "enabled": False}}, ok),
          ("sched-edit", {"base_version": 3, "item": "bh-1a2b3c4d", "type": "battery_heat", **bh}, ok),
          ("sched-edit", {"base_version": 3, "item": "bh-1a2b3c4d", "type": "battery_heat", **{**bh, "enabled": False}}, ok),
          ("sched-edit", {"base_version": 3, "item": "lc", "type": "legacy_charge", "enabled": True, "minutes": 1439}, ok),
          ("sched-edit", {"base_version": 3, "item": "lc", "type": "legacy_charge", "enabled": True, "minutes": 1440}, bad),
          ("sched-edit", {"base_version": 3, "item": "ld", "type": "legacy_departure", "enabled": False, "minutes": 420,
                          "precond": "weekdays", "off_peak": "all", "off_peak_end": 0}, ok),
          ("sched-edit", {"base_version": 3, "item": "wu", "type": "battery_heat", **bh}, bad),
          ("sched-edit", {"base_version": 3, "item": "ch-5", "type": "battery_heat", **bh}, bad),
          ("sched-edit", {"base_version": 3, "item": "ch-0", "type": "charge", **ch}, bad),
          ("sched-edit", {"base_version": 3, "item": "ch-01", "type": "charge", **ch}, bad),
          ("sched-edit", {"base_version": 3, "item": "bh-1A2B3C4D", "type": "battery_heat", **bh}, bad),
          ("sched-edit", {"base_version": 3, "item": "ch-18446744073709551615", "type": "charge", **ch}, ok),
          ("sched-edit", {"base_version": 3, "item": "ch-18446744073709551616", "type": "charge", **ch}, bad)]
    c += [("sched-delete", {"base_version": 0, "item": i}, i[:3] in ("ch-", "pc-", "bh-"))
          for i in ("ch-1765300000", "pc-7", "bh-00000000", "lc", "ld", "wu")]
    wu = {"base_version": 0, "on": True, "below_dc": -50, "stop_dc": 50, "how": "battery", "start": 240, "end": 420, "days": 127}
    c += [("warmup-set", wu, ok), ("warmup-set", {**wu, "on": False}, ok)]
    c += [("warmup-set", {**wu, "below_dc": b, "stop_dc": 0}, b >= -300) for b in (-301, -300)]
    c += [("warmup-set", {**wu, "below_dc": -300, "stop_dc": s}, s in (-200, 250)) for s in (-201, -200, 250, 251)]
    c += [("warmup-set", {**wu, "below_dc": 100, "stop_dc": 110}, True), ("warmup-set", {**wu, "below_dc": 90, "stop_dc": 100}, True),
          ("warmup-set", {**wu, "below_dc": 101, "stop_dc": 250}, False),
          ("warmup-set", {**wu, "below_dc": 0, "stop_dc": 9}, False), ("warmup-set", {**wu, "below_dc": 0, "stop_dc": 10}, True),
          ("warmup-set", {**wu, "start": 240, "end": 240}, False), ("warmup-set", {**wu, "start": 1320, "end": 120}, True),
          ("warmup-set", {k: v for k, v in wu.items() if k != "days"}, False)]
    return c


def gen_registry():
    verbs = [{"verb": v, "window_s": w, "admin_only": admin_only(v, g or "access"), "internal": False} for v, g, _, _, w in E3]
    cases = []
    for verb, args, good in arg_cases():
        case = {"verb": verb, "args": canon(args).decode(), "ok": good}
        if good:
            case.update(resolve(verb, args))
        cases.append(case)
    write("registry.json", {
        "wake_names": {"is_wake": "E.3 (is wake)", "none": "none", "none_refuse_asleep": "none (refused precondition if asleep)",
                       "if_asleep": "if-asleep", "no_car": "E.3 — (system) and none (Pi-only)"},
        "verbs": verbs,
        "cases": cases,
        "blocked": [{"verb": v, "code": "blocked_verb"} for v in BLOCK],
        "unknown": [{"verb": v, "code": "unknown_verb"} for v in RESERVED + INTERNAL + ["frobnicate", "Lock", "lock "]],
    })


# ------------------------------------------------------------------ park.json (E.2)

def park_gate(exempt, wake, accepted_ms, send_ms, bcs, drive):
    if exempt:
        return "exempt"
    if bcs is None:
        return "need_bcs"
    if bcs == "failed":
        return "gear_unknown"
    if not (bcs["finished_ms"] <= send_ms and send_ms - bcs["finished_ms"] <= 2000):
        return "need_bcs"
    if bcs["asleep"] and wake == "none":
        return "pass_asleep"
    if drive is None:
        return "need_drive"
    if drive == "failed":
        return "gear_unknown"
    if drive["started_ms"] <= accepted_ms or not (drive["finished_ms"] <= send_ms and send_ms - drive["finished_ms"] <= 2000):
        return "need_drive"
    shift = drive.get("shift")
    if shift == "P":
        return "pass"
    if shift in ("R", "N", "D"):
        return "not_in_park"
    speed = drive.get("speed")
    if (speed is None or speed == 0) and bcs.get("user_present") is False:
        return "pass"
    return "gear_unknown"


def gen_park():
    acc, send = 1765390000000, 1765390003000
    bcs = lambda asleep, up=None, fin=send - 500: {"finished_ms": fin, "asleep": asleep, **({} if up is None else {"user_present": up})}
    drv = lambda shift=None, speed=None, st=acc + 100, fin=send - 300: {"started_ms": st, "finished_ms": fin,
                                                                         **({} if shift is None else {"shift": shift}),
                                                                         **({} if speed is None else {"speed": speed})}
    verbs = [("lock", {}), ("climate-on", {}), ("media-next", {}), ("wake", {}), ("ping", {}),
             ("warmup-set", {"base_version": 0, "on": False, "below_dc": -50, "stop_dc": 50, "how": "battery",
                             "start": 240, "end": 420, "days": 127}),
             ("sched-delete", {"base_version": 0, "item": "bh-00000001"}),
             ("sched-delete", {"base_version": 0, "item": "ch-5"}), ("warmup-test-start", {})]
    inputs = [
        ("asleep", bcs(True), None), ("asleep, user unknown", bcs(True, None), drv("P")),
        ("P", bcs(False, True), drv("P", 12)), ("R", bcs(False, False), drv("R", 0)),
        ("N", bcs(False, False), drv("N")), ("D", bcs(False, False), drv("D", 0)),
        ("SNA still empty", bcs(False, False), drv("SNA", 0)), ("SNA moving", bcs(False, False), drv("SNA", 5)),
        ("SNA occupied", bcs(False, True), drv("SNA")), ("Invalid no speed empty", bcs(False, False), drv("Invalid")),
        ("absent shift empty", bcs(False, False), drv()), ("absent shift, user unknown", bcs(False), drv()),
        ("BCS read failed", "failed", drv("P")), ("GVD read failed", bcs(False, False), "failed"),
        ("no BCS read", None, None), ("no GVD read", bcs(False, False), None),
        ("BCS too old", bcs(False, False, send - 2001), drv("P")), ("BCS exactly 2 s", bcs(False, False, send - 2000), drv("P")),
        ("GVD started before accepted", bcs(False, False), drv("P", st=acc)),
        ("GVD too old", bcs(False, False), drv("P", fin=send - 2001)),
    ]
    cases = []
    for verb, args in verbs:
        r = resolve(verb, args)
        exempt = verb == "wake" or r["group"] == "system" or r["pi_only"]
        for name, b, d in inputs:
            cases.append({"verb": verb, "args": canon(args).decode(), "name": name, "accepted_ms": acc, "send_ms": send,
                          "bcs": b, "drive": d, "outcome": park_gate(exempt, r["wake"], acc, send, b, d)})
    rs = [{"locked": l, "user_present": u, "ok": l is True and u is False}
          for l in (True, False, None) for u in (False, True, None)]
    write("park.json", {"outcomes": ["exempt", "pass_asleep", "pass", "not_in_park", "gear_unknown", "need_bcs", "need_drive"],
                        "cases": cases, "remote_start": rs})


# ------------------------------------------------------------------ cc.json (B.5)

def totp(secret: bytes, step: int) -> str:
    mac = hmac.new(secret, step.to_bytes(8, "big"), hashlib.sha1).digest()
    off = mac[19] & 15
    v = int.from_bytes(mac[off:off + 4], "big") & 0x7FFFFFFF
    return "%06d" % (v % 1000000)


def gen_cc():
    rfc = b"12345678901234567890"
    totps = [{"secret": rfc.hex(), "now_ms": t * 1000, "step": t // 30, "code": totp(rfc, t // 30)}
             for t in (59, 1111111109, 1111111111, 1234567890, 2000000000, 20000000000)]
    secret = bytes(range(1, 21))
    t0 = 1765390000000
    s0 = t0 // 30000

    def at(dt_steps, off_ms=0):
        return t0 + dt_steps * 30000 + off_ms

    # Scenarios: a slot state evolves through the steps; expect = ok/car_code_wrong/car_code_locked.
    def run(steps, slot_known=True):
        last, fails, locked = None, [], None
        out = []
        for now, code in steps:
            if not slot_known:
                out.append({"now_ms": now, "code": code, "expect": "car_code_wrong"})
                continue
            fails = [f for f in fails if f > now or now - f < 900000]
            if locked is not None and locked <= now:
                locked = None
            if locked is not None:
                out.append({"now_ms": now, "code": code, "expect": "car_code_locked"})
                continue
            s = now // 30000
            hit = None
            if len(code) == 6 and code.isdigit():
                for st in (s - 1, s, s + 1):
                    if totp(secret, st) == code and (last is None or st > last) and hit is None:
                        hit = st
            if hit is not None:
                last = hit
                out.append({"now_ms": now, "code": code, "expect": "ok", "step": hit})
            else:
                fails.append(now)
                newly = len(fails) >= 5
                if newly:
                    locked, fails = now + 900000, []
                out.append({"now_ms": now, "code": code, "expect": "car_code_wrong", "newly_locked": newly})
        return out

    c = lambda st: totp(secret, st)
    scenarios = [
        {"name": "current, previous and next step", "steps": run([(at(0), c(s0 - 1)), (at(1), c(s0 + 2))])},
        {"name": "reused step", "steps": run([(at(0), c(s0)), (at(0, 5000), c(s0))])},
        {"name": "older step after a newer one", "steps": run([(at(0), c(s0 + 1)), (at(0, 1000), c(s0))])},
        {"name": "two steps away", "steps": run([(at(0), c(s0 + 2)), (at(0), c(s0 - 2))])},
        {"name": "lockout and release", "steps": run(
            [(at(0, i * 1000), "000000" if c(s0) != "000000" else "111111") for i in range(5)]
            + [(at(2), c(s0 + 2)), (at(0, 4000 + 900000), c(s0 + 30))])},
        {"name": "failures slide out of 15 min", "steps": run(
            [(at(0, i), "999999" if c(s0) != "999999" else "888888") for i in range(4)]
            + [(at(0, 900000), "999999" if c(s0 + 30) != "999999" else "888888"), (at(30, 1000), c(s0 + 30))])},
        {"name": "malformed code counts", "steps": run([(at(0), "12345"), (at(0), "12345a")])},
        {"name": "unknown slot", "slot_known": False, "steps": run([(at(0), c(s0))], slot_known=False)},
    ]
    presence = []
    for tier in (0, 1, 2):
        for cc in ("absent", "good", "wrong", "unknown_slot"):
            for switch in (False, True):
                if tier < 2:
                    out = "bad_args" if cc != "absent" else "accept"
                elif cc == "absent":
                    out = "car_code_needed" if switch else "accept"
                elif cc == "good":
                    out = "accept"
                else:
                    out = "car_code_wrong"
                presence.append({"tier": tier, "cc": cc, "switch": switch, "outcome": out})
    write("cc.json", {"totp": totps, "slot": {"id": "cc-0a0b0c0d", "secret": secret.hex()},
                      "scenarios": scenarios, "presence": presence,
                      "presence_verbs": {"0": "lock", "1": "honk", "2": "unlock"}})


# ------------------------------------------------------------------ sched.json (S)

def gen_sched(sched_payload: bytes):
    import struct

    def f32(x):
        return struct.unpack("<f", struct.pack("<f", x))[0]

    def micro(x):
        return round_half_away(Fraction(f32(x) * 1e6))

    days = [{"days": d, "protocol": d} for d in (1, 2, 62, 64, 65, 127)] + [{"days": d, "protocol": None} for d in (0, 128)]

    def in_window(start, end, d, wd, m):
        bit = lambda x: d & (1 << (x % 7)) != 0
        if start <= end:
            return bit(wd) and start <= m < end
        return (bit(wd) and m >= start) or (bit((wd + 6) % 7) and m < end)

    win = []
    for (start, end, d) in ((1320, 120, 2), (1320, 120, 64), (240, 420, 127), (240, 420, 1)):
        for wd in range(7):
            for m in (0, 119, 120, 239, 240, 419, 420, 1319, 1320, 1439):
                win.append({"start": start, "end": end, "days": d, "weekday": wd, "minute": m,
                            "in": in_window(start, end, d, wd, m)})
    temps = [{"dc": dc, "f": round_half_away(Fraction(dc * 9, 50) + 32)} for dc in (-400, -300, -225, -200, -50, 0, 50, 100, 250)]
    from_f = [{"f": f, "dc": round_half_away(Fraction((f - 32) * 50, 9))} for f in (-40, -22, -9, -8, 0, 14, 32, 50, 77)]
    lat = [{"f32_bits": struct.pack(">f", x).hex(), "deg": f32(x), "micro": micro(x)}
           for x in (52.370216, 4.895168, -33.86882, 151.209296, 0.0, -0.0000005, 89.999999, -179.999999, 37.7749295)]
    tol = [{"a": a, "b": b, "equal": abs(a - b) <= 20} for a, b in ((52370216, 52370236), (52370216, 52370237),
                                                                    (52370216, 52370196), (52370216, 52370195), (-5, 15))]
    mirror = []
    for stored in (True, False):
        for n in (4, 5, 6):
            for ver in (9, 10, 11):
                for same in (True, False):
                    if stored:
                        d = "drop" if n <= 5 else ("accept" if ver > 10 or (ver == 10 and same) else "conflict")
                    else:
                        d = "drop" if n < 5 else ("conflict" if ver < 10 else "accept")
                    mirror.append({"stored": stored, "last_n": 5, "last_ver": 10, "n": n, "ver": ver,
                                   "same_content": same, "decision": d})
    write("sched.json", {"message": sched_payload.decode(), "days": days, "windows": win,
                         "dc_to_f": temps, "f_to_dc": from_f, "latlon": lat, "latlon_tolerance": tol, "mirror": mirror})

def main():
    gen_fp()
    gen_hash()
    gen_encoding()
    batch = gen_log()
    sched_payload = gen_envelope(batch)
    gen_registry()
    gen_park()
    gen_cc()
    gen_sched(sched_payload)


if __name__ == "__main__":
    main()
