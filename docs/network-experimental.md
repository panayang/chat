# Experimental direct HTTPS and HTTP/3 service

This endpoint is a development milestone, not an audited production service. Do not use real accounts, provider keys, sensitive conversations or money with it. It has not been validated on the public internet, against a real certificate authority, or with a comprehensive security review. There is no automatic certificate issuance or renewal, backup/recovery system, operational monitoring, comprehensive rate-limit system, PIV, or production-ready provider billing. The server holds conversation encryption keys.

`serve-h3-network` serves the trusted Trunk build and the API over TCP TLS 1.3, and HTTP/3 over QUIC on the same numeric UDP port. It requires the public origin `https://chat.apich.org`, direct port 443, and an operator-provided certificate whose leaf matches that DNS name. TLS 1.3 is required, the only configured key-exchange group is `X25519MLKEM768`, and early data is disabled. Clients that cannot negotiate that hybrid group cannot connect. The certificate check only checks the subject name; it does not validate trust, expiry, revocation or the chain. Clients must still perform normal certificate validation. HTTP/3 requires client support and UDP reachability; the TLS TCP bootstrap advertises `Alt-Svc` and serves HTTP/1.1.

Before testing, initialize a **disposable** database using the documented development migration flow and build the current `crates/chat-web/dist` with Trunk. Set the same `CHAT_DATABASE_URL`, `CHAT_TOTP_KEY_BASE64`, and `CHAT_DATA_KEY_BASE64` used during migration. Then configure:

```sh
export CHAT_NETWORK_MODE=1
export CHAT_LISTEN_ADDR=0.0.0.0:443
export CHAT_PORT=443
export CHAT_DEV_PASSKEYS=1
export CHAT_PASSWORD_BLOCKLIST_PATH=/absolute/path/to/offline-password-blocklist
export CHAT_H3_CERT_PEM=/absolute/path/to/certificate-chain.pem
export CHAT_H3_KEY_PEM=/absolute/path/to/private-key.pem
export CHAT_WEB_ROOT=/absolute/path/to/trusted/chat-web/dist
cargo run -p chat-server -- serve-h3-network
```

The intentionally named `CHAT_DEV_PASSKEYS` switch enables the existing experimental Passkey routes, not a network administrator. Invite issuance, revocation, user disabling, budget administration and migrations remain local CLI operations. No forwarding header is trusted. The Web root must contain only trusted, operator-controlled build output and must not be writable by untrusted users. The server reads its `index.html` at startup to construct an inline-script CSP hash; replacing the build requires restarting the service. Put TLS keys and database credentials in suitably restricted local files/environment with protection appropriate to the host. Binding port 443 may need a narrowly scoped service-manager privilege; avoid running the application as root.

A quick local verification, requiring the built Web dist and `/usr/bin/google-chrome`, is:

```sh
cargo test -p chat-server --test transport chrome_loads_leptos_app -- --ignored
cargo test -p chat-server --test transport --test boundary
```

The browser test uses a self-signed certificate, temporary Chrome profile and loopback mapping; it proves only local bootstrap and is not public-certificate or deployment validation. The adapter limits simultaneous connections and requests and applies in-process per-source limits. These reset on restart, do not coordinate across instances and do not provide DDoS protection. WebAuthn origin, direct peer IP, HTTPS origin and Host are fixed; reverse-proxy forwarding and arbitrary hostnames are not supported.
