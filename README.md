# doorstep

A dashboard and carrier-tracking poller for parcels, built on top of
[mailsift](https://github.com/jelmer/mailsift).

mailsift watches your mail and files each parcel it recognises as
`<parcels_dir>/<tracking-number>.json`. doorstep serves an overview of
those records over HTTP and keeps them current by polling the carriers'
tracking APIs, merging what it learns back into the same files.

Both programs write the same directory and follow the same merge rules:
overlay the changed top-level fields and append a `history` entry, whose
`source` says whether it came from a mail or a poll. The latest news
wins: a poll reporting a carrier event older than the newest entry in
the history is recorded there but changes nothing else.

## Running

    doorstep --config /etc/doorstep/config.toml

This serves the dashboard and polls in the same process. `--no-poll`
only serves; `--poll-once` runs a single polling round and exits, for
use from a systemd timer or cron.

To add a parcel by hand:

    doorstep track --carrier dpd 01234567890123

## Container

Images are published to `ghcr.io/jelmer/doorstep`. `latest` and `release`
both point at the most recent release; there are also tags for each
release (e.g. `v0.2.0`) and for the full id of each pushed commit.

    podman run --rm -p 127.0.0.1:8080:8080 \
        -v ./config:/etc/doorstep \
        -v ./parcels:/parcels \
        -v doorstep-state:/var/lib/doorstep \
        ghcr.io/jelmer/doorstep

It reads `/etc/doorstep/config.toml`, where `parcels_dir` should be the
path inside the container (`/parcels` here). The container runs as uid
1000, which needs write access to the parcels and, for `/settings` to
work, to the config directory. Times are in UTC unless `timezone` or
`TZ` is set.

## Configuration

    parcels_dir = "/home/jelmer/Documents/parcels"
    listen = "127.0.0.1:8080"  # or "unix:/run/user/1000/doorstep.sock"
    poll_interval = 3600
    retain_days = 90
    stale_after_days = 30

    # Optional
    # base_path = "/doorstep"
    # receipts_dir = "/home/jelmer/Documents/receipts"
    # timezone = "Europe/London"

`receipts_dir` points at mailsift's order receipts, which fill in the
contents and merchant of parcels whose record only names the order.
`timezone` is used for the times on the pages and defaults to the
system's.

Each carrier with credentials has its own section, with secrets kept in
separate files; see `config.example.toml`. Carriers can also be set up
from `/settings`, which edits the config in place and takes effect
without a restart.

The dashboard and settings page are unauthenticated: serve them on
loopback or a unix socket behind a reverse proxy, not directly on the
internet.

## Notifications

An optional `[ntfy]` section publishes a push notification through
[ntfy](https://ntfy.sh) each time a poll detects a status change. The
message title is the parcel's description (or its tracking number),
subtitled with the new status, and the notification opens the parcel's
carrier tracking page on tap. Notifications also fire when the manual
Refresh button turns up a change, so the two paths behave identically.

    [ntfy]
    topic_url = "https://ntfy.sh/doorstep-a7f3c9e1b2"
    # token_file = "/etc/doorstep/ntfy.token"  # only for protected topics
    # priority = 3                             # 1 (min) .. 5 (max)

A broken or slow ntfy server is logged and skipped rather than
allowed to stall a poll round.

## Carrier coverage

| Carrier | How | Access |
| --- | --- | --- |
| DHL, DHL Paket | Unified Shipment Tracking API | Self-signup |
| FedEx | Track API | Self-signup; production needs an account number |
| UPS | Tracking API | Self-signup; needs a linked account number |
| USPS | Tracking API v3 | Business Customer Gateway account |
| Royal Mail | Tracking API V2 | Contract, via an account manager |
| PostNord | Track and Trace API | Self-signup |
| La Poste (Colissimo, Chronopost) | Suivi v2 API | Self-signup |
| DPD UK, GLS, PostNL | Consumer-site endpoints | None needed |

The consumer-site endpoints have no contract and may break without
notice. DPD and PostNL also need the delivery postcode, taken from the
record or from `[user] postcode`.

Evri, Parcelforce, Yodel and InPost have no usable route, and Amazon and
bol.com parcels are keyed on order numbers that only a signed-in session
can resolve. With `[track17]` configured, 17track covers the carriers
doorstep cannot poll itself; otherwise their parcels keep the status
their emails gave them.

`/carriers` lists every carrier doorstep knows, how it is polled and
whether that is active, and each parcel's page says the same for its
carrier.

## Map

With `[map] enabled = true`, `/map` shows parcels in transit at the
place they were last scanned. Carriers report locations as free text, so
these are geocoded through [Nominatim](https://nominatim.org/), which
sends the location strings (not your address or tracking numbers) to
nominatim.openstreetmap.org unless `nominatim_url` says otherwise.
Results are cached. With `delivery_areas = true`, parcels out for
delivery without a known location are shown approximately in their
postcode district, which means sending that district to Nominatim.

## Statuses

A parcel whose history contains a delivery is shown as delivered, even
if its top-level status says otherwise. A parcel with no news for
`stale_after_days` is shown as `Unknown`, listed with the previous
parcels and no longer polled; its last known status stays on its own
page.

## Endpoints

| Method | Path | What |
| --- | --- | --- |
| GET | `/` | Overview: parcels in transit, then recent deliveries |
| GET | `/parcel/<tracking>` | One parcel with its full history |
| GET, POST | `/add` | Form for entering a parcel by hand |
| GET | `/stats` | Statistics over every record on disk |
| GET | `/carriers` | Every known carrier and how it is polled |
| GET | `/map` | Parcels in transit on a map |
| GET, POST | `/settings` | Form for setting up carriers |
| GET | `/metrics` | Prometheus metrics |
| GET | `/api/parcels` | The overview as JSON |
| GET | `/api/stats` | The statistics as JSON |
| GET | `/api/carriers` | The carrier list as JSON |
| GET, PUT, DELETE | `/api/parcel/<tracking>` | The raw record |
| GET | `/api/parcel/<tracking>/summary` | One parcel as in `/api/parcels` |
| POST | `/api/parcel/<tracking>/refresh` | Poll the carrier now |
| POST | `/api/parcel/<tracking>/delivered` | Mark the parcel delivered |
| PUT | `/api/parcel/<tracking>/postcode` | Set the delivery postcode |
| GET | `/api/openapi.json` | OpenAPI description of the JSON API |

`/` and `/api/parcels` accept `?q=<text>` to search and
`?status=<value>` to filter. A `PUT` with `If-None-Match: *` only
creates a record, never replaces one.

`doorstep_parcels_pickup_due_soon` counts parcels at a pickup point
whose collection deadline is less than a day away, and
`doorstep_parcels_pickup_expired` those whose deadline has passed
without the parcel being reported collected or returned. An alert rule
such as `doorstep_parcels_pickup_due_soon > 0` is enough to get a
reminder before a parcel is sent back. The dashboard lists the same
parcels in a banner above the tables.

## Licence

GPL-3.0-or-later.
