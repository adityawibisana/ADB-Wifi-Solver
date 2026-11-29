# adbqr-relay

WebSocket relay that both adbqr PCs connect out to, so a phone on another network can be debugged without port
forwarding. See issue #2 for the plan.

The phone's owner keeps a control connection open with their shared phones registered (an id and a 6-digit code
each). A developer asks for a phone by code (first time) or id (after that); the relay tells the owner, the owner opens
a second connection, and the relay joins the two. From then on it forwards binary frames it can't read: the two adbqr
PCs encrypt end to end (SPAKE2 from the code, then Noise). Nothing is stored; everything lives in memory.

## Run

```sh
cargo run --release -- gen-key              # prints ak_…
cp relay.example.toml relay.toml            # paste the key into `keys`
cargo run --release -- --config relay.toml
```

Or with environment variables only: `ADBQR_RELAY_KEYS=ak_… ADBQR_RELAY_LISTEN=0.0.0.0:8080 adbqr-relay`.

Docker, from [Docker Hub](https://hub.docker.com/r/adityawibisana/adbqr-relay):

```sh
docker run --rm adityawibisana/adbqr-relay gen-key   # prints ak_…
docker run -d --name adbqr-relay --restart unless-stopped   -p 8080:8080 -p 8080:8080/udp -e ADBQR_RELAY_KEYS=ak_…   adityawibisana/adbqr-relay
```

To rotate keys without a restart, mount a config instead of passing the key:
`-v $PWD/relay.toml:/etc/adbqr-relay/relay.toml:ro`. To build the image yourself, from the repo root:
`docker build -f relay/Dockerfile -t adbqr-relay .`

Put TLS in front, for example with Caddy:

```
relay.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Clients then use `wss://relay.example.com`. Health check: `GET /healthz`.

## Direct connections

The relay also answers a small UDP request on the same port (`udp` in `relay.toml`, or `ADBQR_RELAY_UDP`; `off`
turns it off): it tells each adbqr its public address. With that, two adbqr PCs try to connect to each other
directly over QUIC and the session's data skips the relay. The reverse proxy doesn't carry UDP, so open the port on
the relay's host (and map it in Docker, as above). Without it, direct connections still work between PCs on the same
network; everything else goes through the relay as before.

## Access keys

- The key never goes over the wire. The relay sends a random 32-byte challenge, the client answers with
  `HMAC-SHA256(key, challenge ‖ "adbqr-relay-v1")`, and the relay checks it against every active key.
- Nothing but that answer is accepted until it's checked. Wrong key: close code 4001. No answer within 5 s: 4002.
  Anything else first: 4003.
- Keys are never logged.
- Rotate by editing `keys` in `relay.toml`. The file is checked every 5 seconds; an invalid edit is logged and the
  old keys stay active.
