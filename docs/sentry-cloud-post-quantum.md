# Sentry Cloud: post-quantum pairing and key rotation

Status: the Pi side is implemented (`crates/cloud_crypto/src/hybrid.rs`,
`crates/cloud_uploader/src/pq.rs`) and **off by default**
(`SENTRYCLOUD_PQ=off`). It is switched on per Pi with `SENTRYCLOUD_PQ=offer`
or `require` in `/root/sentryusb.conf`, once the browser side below exists.

## Why

Sentry Cloud data is sealed with AES-256-GCM under 256-bit keys: a quantum
computer doesn't break that. The keys reach the Pi through X25519 key
agreement at pairing (`pi_key`) and rotation (`newPiKey`). Someone who records
those exchanges today could recover the keys with a future quantum computer,
and with them every upload. The hybrid adds ML-KEM-768 (FIPS 203): the
wrapping key is derived from both secrets, so recovering it needs X25519 and
ML-KEM broken.

## Pairing

1. **Pi → `POST /api/pi/pair/handshake`.** The body gains two optional base64
   fields, present only when the Pi offers post-quantum:
   - `piMlKemEphPub`: ML-KEM-768 encapsulation key (1184 bytes) for this
     pairing;
   - `piMlKemPub`: the Pi's long-term ML-KEM-768 encapsulation key (1184
     bytes), kept by the cloud for later rotations, like `piPubKey` for
     X25519.

   A server that doesn't know them must ignore them.
2. **Browser,** when `piMlKemEphPub` is present:
   1. `(ct, ss_pq) = ML-KEM-768.Encaps(piMlKemEphPub)`
   2. `ss_x = X25519(browserEph, piEphPub)`, as today
   3. `kek = HKDF-SHA256(ikm = ss_pq ‖ ss_x, salt = HKDF_SALT_PAIR,
      info = pair_kek_info(userId, piId) ‖ "|x25519+mlkem768-v1")`
   4. `wrappedPiKeyForPi = AES-256-GCM(kek, aad::pair(userId, piId), pi_key)`,
      as today
3. **`GET /api/pi/pair/poll` 200** gains `browserMlKemCt` = base64(`ct`)
   (1088 bytes).

Without `browserMlKemCt` the classic derivation applies, unchanged:
`kek = HKDF-SHA256(ss_x, HKDF_SALT_PAIR, pair_kek_info)`. A Pi set to
`require` refuses to pair without it.

## Key rotation

`GET` on the rekey poll (200) gains `browserMlKemCt`: ML-KEM-768 ciphertext to
the Pi's long-term `piMlKemPub`. The derivation is as for pairing, with
`ss_x = X25519(browserEph, piPubKey)`, `HKDF_SALT_REKEY` and
`rekey_kek_info(userId, piId, newGeneration) ‖ "|x25519+mlkem768-v1"`. A Pi
paired without post-quantum has no long-term ML-KEM key: rotations stay
classic, or are refused under `require`.

## Exact derivation

`crates/cloud_crypto/src/hybrid.rs::derive_kek`:

```text
ikm  = ss_pq (32 bytes) ‖ ss_x (32 bytes)
info = <existing info bytes> ‖ "|x25519+mlkem768-v1"
kek  = HKDF-SHA256-Expand(HKDF-SHA256-Extract(salt, ikm), info, 32)
```

`hybrid::encapsulate` is the browser half, for reference and tests.

## Pi storage

The long-term ML-KEM seed (64 bytes, FIPS 203 `d ‖ z`) is kept in
`<credentials path>.mlkem` (mode 0600), sealed with the same device-bound
local wrap key as the X25519 key (AAD `sentrycloud-pi-local-mlkem768-v1` ‖
piId). It's written only after a pairing the browser did post-quantum, and
deleted with the credentials on unpair or remote revoke.
