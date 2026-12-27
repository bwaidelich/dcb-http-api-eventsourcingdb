# DCB HTTP API for EventSourcingDB

A gateway that offers the [DCB HTTP API](https://github.com/dcb-events/dcb-http-api) for events in [EventSourcingDB](https://www.eventfoundation.io/products/eventsourcingdb).

> **Draft.** It implements version 0.1 of the specification, which may still change.

## Quick start

Building needs a Rust toolchain and a C compiler.

```bash
docker run --rm -d -p 127.0.0.1:3000:3000 thenativeweb/eventsourcingdb:1.3.0 run \
  --api-token secret --data-directory-temporary --http-enabled --https-enabled=false
export DCB_HTTP_EVENTSOURCINGDB_TOKEN=secret
cargo run --release -- --allow-append
```

It listens on `http://127.0.0.1:8080`:

```bash
curl http://127.0.0.1:8080/append --json '{"events": [{"type": "CourseDefined", "tags": ["course:c1"], "data": "{}"}]}'
curl http://127.0.0.1:8080/read --json '{"backwards": true, "limit": 10}'
```

Without `--allow-append` the gateway only reads.

It is tested with EventSourcingDB 1.2.0 and 1.3.0. Without a licence, EventSourcingDB takes up to 25,000 events.

## Options

| Option | Environment variable | Default | |
| --- | --- | --- | --- |
| `--eventsourcingdb` | `DCB_HTTP_EVENTSOURCINGDB_URL` | `http://127.0.0.1:3000` | Where EventSourcingDB listens |
| `--eventsourcingdb-token` | `DCB_HTTP_EVENTSOURCINGDB_TOKEN` | | Its API token, required. Prefer the variable. |
| `--eventsourcingdb-subject` | `DCB_HTTP_EVENTSOURCINGDB_SUBJECT` | `/` | Subject of the events, without those below it |
| `--eventsourcingdb-type-prefix` | `DCB_HTTP_EVENTSOURCINGDB_TYPE_PREFIX` | `dcb.runtime` | What the event types start with |
| `--eventsourcingdb-timeout` | `DCB_HTTP_EVENTSOURCINGDB_TIMEOUT` | `10` | Seconds to wait for an answer of EventSourcingDB |

The [options of every gateway](https://github.com/dcb-events/dcb-http-api/tree/main/gateway#options-of-every-gateway) apply, too, such as `--listen` and `--token`.

With an `https` URL, the certificate is checked against the authorities the system trusts. For one of your own, set `SSL_CERT_FILE` to its PEM file.

## Security

The API exposes every event of the subject and type prefix. Before you listen on anything but the loopback interface, set a token and put a reverse proxy with TLS in front, because the gateway itself speaks plain HTTP only.

## How events are stored

EventSourcingDB has no tags, wants event types in reverse-domain notation, and rewrites the JSON it stores. So the event

```json
{"type": "CourseDefined", "tags": ["course:c1"], "data": "{\"title\":\"DCB\",\"seats\":10}"}
```

becomes one with the subject `/`, the type `dcb.runtime.CourseDefined` and this data:

```json
{"payload": {"seats": 10, "title": "DCB"}, "tags": ["course:c1"], "text": "{\"title\":\"DCB\",\"seats\":10}"}
```

- **`payload`** is the data if it is JSON, so that EventQL can look into it, and `null` otherwise.
- **`text`** is the exact data. It is left out if `payload` alone gives the data back: no spaces, members sorted by name, and no decimals. Data that is not text is in `base64` instead.
- **`id`, `contentType` and `metadata`** are there if the event has them.
- **Types** keep letters, digits, `-`, `_` and `.`. Other characters become `_x0020_`, for example, which is a space.
- **Positions** are the ids of EventSourcingDB plus one.

`payload`, `tags`, the subject and the prefix are those that [dcb-runtime](https://github.com/bwaidelich/dcb-runtime) uses for EventSourcingDB, so both can work with the same events.

The gateway shows only events of its subject and type prefix. If something else wrote them, they have no tags, and their whole data is shown.

## Limits

- **Size:** EventSourcingDB takes up to 64 KiB per event. JSON data that needs `text` counts twice, so there the limit is roughly 30 kB. Larger events are rejected with `413`, and so are queries that become longer than 100 KiB. EventSourcingDB 1.2.0 does not say that an event is too large, so the answer is `503` there.
- **Speed:** EventSourcingDB has no index for tags. A read or a condition that has only tags looks at every event after `after`, and other writes wait while a condition is checked. After five seconds EventSourcingDB gives up, and nothing is appended. Always send `after` with a condition if you can.
- **Schemas:** if an event type has a schema in EventSourcingDB, it applies to the data as shown above. Events that violate it are rejected with `400`.
- **Pages:** 100 events by default and at most 1000, fewer if they are large.

## Docker

Every [release](https://github.com/bwaidelich/dcb-http-api-eventsourcingdb/releases) is published as an image for x86-64 and ARM:

```bash
docker run --rm -p 127.0.0.1:8080:8080 -e DCB_HTTP_EVENTSOURCINGDB_TOKEN \
  -e DCB_HTTP_EVENTSOURCINGDB_URL=http://host.docker.internal:3000 ghcr.io/bwaidelich/dcb-http-api-eventsourcingdb
```

On Linux, add `--add-host host.docker.internal:host-gateway` and let EventSourcingDB listen on an address the container can reach.

To build it yourself, run `docker build -t dcb-http-api-eventsourcingdb .`. The licences of everything in the image are in `/usr/share/doc/dcb-http-api-eventsourcingdb`.

## Development

The conformance tests of the specification cover the gateway. Run them against an EventSourcingDB whose events do not matter:

```bash
cargo run -- --allow-append &
node ../dcb-http-api/conformance/src/cli.js http://127.0.0.1:8080
```

The CI runs them against the Docker image, at the commit of the specification that `.github/workflows/ci.yml` names.

To release a version, set it in `Cargo.toml` and `Cargo.lock`, and publish a GitHub release with the tag `v` and that version, such as `v0.1.0`. A workflow then builds the image.

## Licence

[MIT](LICENSE)
