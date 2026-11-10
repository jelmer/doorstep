# doorstep

A dashboard and carrier-tracking poller for parcels, built on top of
[mailsift](https://github.com/jelmer/mailsift).

mailsift watches your mail and files each parcel it recognises as
`<parcels_dir>/<tracking-number>.json`. That record is only ever as
fresh as the last email the carrier bothered to send. doorstep serves
an overview of those records over HTTP and keeps them current by
polling the carriers' own tracking APIs, merging what it learns back
into the same files.

Both programs are writers of the same directory. doorstep follows
mailsift's merge semantics: overlay the changed top-level fields,
append a `history` entry, and leave `receivedAt` alone. A history
entry carries a `source` so you can tell a status that came from an
email from one that came from a poll, and a `receivedAt` saying when
the news happened: the mail's date, or the time of the carrier event a
poll reported. The latest news wins: a poll whose carrier event is
older than the newest entry in the history is recorded there but
leaves the top-level fields alone.

## Running

    doorstep --config /etc/doorstep/config.toml

By default this serves the dashboard and polls in the same process.
`--no-poll` serves without polling; `--poll-once` runs a single polling
round and exits, which is what you want from a systemd timer or cron.

To add a parcel by hand, without going through the web UI:

    doorstep track --carrier dpd 01234567890123

`--carrier` takes a carrier id or name (`dpd`, `"Royal Mail"`), in any
case. `--description`, `--status` (defaults to `OnItsWay`) and
`--postcode` are optional. An existing record for the same tracking
number is never replaced. The parcel is picked up by the next poll
round.

## Configuration

    parcels_dir = "/home/jelmer/Documents/parcels"
    listen = "127.0.0.1:8080"
    poll_interval = 3600
    retain_days = 90
    stale_after_days = 30

    # Or listen on a unix socket, which is what you want behind a
    # reverse proxy on the same host:
    # listen = "unix:/run/user/1000/doorstep.sock"
    # socket_mode = "0660"

    # Optional: mount under a sub-path behind a reverse proxy.
    # base_path = "/doorstep"

    # Optional: mailsift's order receipts, to fill in what is in a
    # parcel whose record only names the order.
    # receipts_dir = "/home/jelmer/Documents/receipts"

    # Optional: the zone to show and record times in. Defaults to the
    # system's.
    # timezone = "Europe/London"

With `receipts_dir` set, a parcel that has an `orderNumber` (or, for
Amazon, an order number as its tracking number) but no `itemShipped`
of its own is shown with the items and merchant from the matching
receipt. The receipts are reread on each page load, like the parcels.

Times on the HTML pages are shown in `timezone`, an IANA zone name;
an unknown name is refused at startup. Without it doorstep uses the
`TZ` environment variable, then whatever `/etc/localtime` points at,
and falls back to UTC with a warning if neither names a zone. The same
zone decides which day is today when judging a parcel overdue. Expected
delivery dates and windows are the carrier's own and are shown as
given. Timestamps keep the offset their source gave them, both in the
records doorstep writes and in the JSON API. The times doorstep records
itself, such as when it last polled, use the offset of `timezone`.

Each carrier is configured in its own section and is only polled when
its credentials are present. Parcels from a carrier with no section
keep whatever status their emails gave them, and the dashboard still
links to the carrier's public tracking page.

Secrets live in files rather than in the config, matching mailsift's
convention. See `config.example.toml` for every section.

You can also wire up carriers through the web UI: `/settings` renders
a form for each credentialed carrier, with a Remove button per row.
A carrier is on iff its credentials are on file, so there is no
separate enable flag. Saving edits `config.toml` in place with
`toml_edit` (so any comments you maintain there survive), writes new
secrets to `secrets_dir` (`$XDG_STATE_HOME/doorstep/secrets` by
default), and rebuilds the carrier registry in place -- no restart.
DPD and PostNL are always on -- they need no credentials, so there is
nothing to save. The panel is unauthenticated; it inherits the trust
model of the dashboard itself, which assumes you're serving on
loopback or a unix socket behind a real reverse proxy. Don't expose
either directly to the internet.

## Map

With a `[map]` section that sets `enabled = true`, `/map` shows the
parcels in transit on an OpenStreetMap map, each at the place it was
last scanned, and the index links to it.

Carriers only report locations as free text ("Bonn", "Stafford DO"), so
these have to be geocoded. That sends the location strings, though not
your address or tracking numbers, to a
[Nominatim](https://nominatim.org/) instance: the public one at
nominatim.openstreetmap.org unless `nominatim_url` points elsewhere.
When the carrier says which country a scan was in (DHL, UPS, FedEx,
GLS and, for international events, USPS), the country code is sent too
and the search is limited to that country.
Following its usage policy, lookups happen after each polling round
rather than when the page is viewed, at most one a second, and every
answer is cached in `cache_file` (`$XDG_STATE_HOME/doorstep/geocode.json`
by default). A match is kept for good, so each distinct string is only
looked up once; a location Nominatim doesn't recognise is asked about
again after 30 days.

Many parcels carry no location at all (common for Royal Mail, Evri and
Amazon ones). With `delivery_areas = true`, a parcel that is out for
delivery but has no location Nominatim recognises is shown, as a
dashed circle marked approximate, in its delivery postcode's district:
"EC1A" for "EC1A 1BB", falling back to `[user] postcode` when the record
has none. Only the district is sent to Nominatim, but that is still
roughly where you live, which is why this is off by default. It only
works for UK postcodes. There is no fallback to a carrier's hub or
depot: a parcel can be anywhere in that carrier's network, so a pin on
a fixed hub would look precise and usually be wrong.

Parcels that can't be placed are listed under the map instead. The page
loads Leaflet from unpkg.com and tiles from tile.openstreetmap.org in
your browser.

## Carrier coverage

| Carrier | How | Access |
| --- | --- | --- |
| DHL | Unified Shipment Tracking API | Self-signup, 250 calls/day |
| DHL Paket | Unified Shipment Tracking API | Shares the DHL key |
| FedEx | Track API | Self-signup; production needs an account number |
| UPS | Tracking API | Self-signup; needs a linked account number |
| USPS | Tracking API v3 | Business Customer Gateway account |
| Royal Mail | Tracking API V2 | Contract, via an account manager |
| PostNord | Track and Trace API | Self-signup |
| La Poste (Colissimo, Chronopost) | Suivi v2 API | Self-signup |
| DPD UK | Consumer-site endpoint | None needed |
| PostNL | Consumer-site endpoint | None needed |

The `/carriers` page lists every carrier doorstep recognises,
including the ones it cannot poll and why, along with whether each is
active with the current settings.

DHL's API covers every DHL division. Parcels filed as `dhl` are looked
up across all of them and link to the DHL Express tracking page, unless
the number is a DHL Paket NVE (20 digits starting `00340434`). Parcels
filed as `dhl-paket` are looked up with the query restricted to DHL
Paket Deutschland and link to the dhl.de tracking page.

DPD is a special case worth understanding. DPD publish no tracking
API, but the backend behind their consumer tracking site answers
unauthenticated. doorstep uses it, and the field names were
recovered from their site's JavaScript rather than from any
specification. There is no contract, no versioning promise and no
SLA, so it may break or change shape without notice. It also needs a
postcode: DPD reuse parcel numbers, and the postcode is what picks
out your parcel rather than a later one with the same number. That is
the record's `deliveryPostalCode` if it has one, otherwise
`[user] postcode` from the config.

Because DPD's status vocabulary is unpublished, unrecognised event
wording maps to an unknown status, which leaves the record's
mail-derived status untouched. A stale status beats a confidently
wrong one.

PostNL is the same shape of trade-off. Their documented tracking API
sits behind a contract-gated developer portal, but the consumer
tracking backend answers unauthenticated. It also needs a
`deliveryPostalCode` -- PostNL keys the lookup on barcode plus
postcode -- and treats the country as NL, which covers the common
case of a Dutch mailbox.

Evri, Parcelforce and Yodel have no usable route: their tracking pages
render client-side behind bot protection, and their internal APIs
refuse unauthenticated requests. Parcels from those keep their
mail-derived status. Yodel has additionally migrated to InPost, so
even the consumer URL now redirects.

InPost UK, which Yodel is now part of, is no better. Its tracking page
fetches status from an endpoint that wants a Cloudflare Turnstile token,
and the manage-parcel page wants the delivery postcode too. InPost's
ShipX tracking API does answer unauthenticated, but only has Polish and
Italian instances; there is no UK one.

With `[track17]` configured, parcels from any of these carriers are
polled through 17track instead.

Amazon and bol.com are a different shape of dead end: both key a
parcel on an order number, and both resolve one only for a signed-in
session. Amazon's own tracker does answer unauthenticated, but only
for the `TBA...` numbers it assigns internally, and those appear in
neither the order confirmation nor the dispatch mail -- the order
number and the mail's `shipmentId` are both refused. So there is
nothing to poll with, and Amazon parcels stay as good as the mail that
filed them. That makes the extractor, not the poller, the place where
Amazon status accuracy is won.

Each parcel's detail page says which of these applies to its carrier:
how often it is polled and by what route, or why it is not polled at
all. A carrier with an API but no credentials configured is called out
as such, separately from one with no API to configure, and links to
where its credentials come from.

USPS v3 retires on 31 July 2027, replaced by an incompatible
batch-oriented v3r2. That will be a rewrite of `carriers/usps.rs`
rather than a tweak.

## Reading a status honestly

Two things stop the dashboard reporting a status it shouldn't.

A parcel whose history contains a delivery is shown as delivered even
if its top-level `deliveryStatus` says otherwise. Older mailsift
versions could overwrite the status with an older mail's, leaving a
delivered parcel claiming to be in transit; that is fixed upstream,
but records already on disk still carry the damage.

A parcel with no news for `stale_after_days` is shown as `Unknown`
rather than whatever its last email said, listed with the previous
parcels rather than as in transit, and no longer polled. Carriers stop
emailing once a parcel is done and not every delivery produces a final
notification, so a record stuck at "out for delivery" for a month
means the trail went cold, not that the parcel is still out. Its last known
status is still on the parcel's own page, along with a note saying why
it is being discounted. Delivered parcels are never stale -- an old
delivery is history, not uncertainty.

## Delivery performance

The statistics page reports two figures per carrier, counting only
delivered parcels and leaving out groups with fewer than five
measurable ones.

On-time delivery compares the delivery date with the last day of the
expected window. The expected date is whatever the record holds now,
and carrier polls overwrite it, so this measures the final promise
rather than the first. A parcel delivered before the window opened is
counted as early as well as on time.

Dispatch to delivery, also given per merchant, runs from the mail date
of the earliest history entry saying the parcel is on its way (shipped,
dispatched, in transit) to the delivery. Order confirmations and
label-created notices come before the parcel moves, and polled entries
only record when doorstep asked, so neither counts as dispatch.
Merchant names are grouped as recorded, so spelling variants show up
separately.

Both compare calendar days. Delivery times are UTC while expected dates
are local, so a delivery close to midnight may land on the neighbouring
day.

## Endpoints

| Method | Path | What |
| --- | --- | --- |
| GET | `/` | Overview: parcels in transit, then recent deliveries |
| GET | `/parcel/<tracking>` | One parcel with its full history |
| GET | `/add` | HTML form for entering a parcel by hand |
| POST | `/add` | Handle the form submission and redirect to the new parcel |
| GET | `/stats` | Aggregate figures over every record on disk |
| GET | `/carriers` | Every known carrier, how it is polled and whether that is active |
| GET | `/map` | Parcels in transit on a map, when `[map]` is enabled |
| GET | `/settings` | HTML form for wiring up carriers |
| POST | `/settings` | Persist carrier edits and hot-reload the registry |
| GET | `/api/parcels` | The same overview as JSON |
| GET | `/api/stats` | The same statistics as JSON |
| GET | `/api/carriers` | The same carrier list as JSON |
| GET | `/api/parcel/<tracking>` | The raw on-disk record |
| PUT | `/api/parcel/<tracking>` | Create or replace the record; body is the parcel JSON |
| DELETE | `/api/parcel/<tracking>` | Remove the record |
| POST | `/api/parcel/<tracking>/refresh` | Poll the carrier now instead of waiting for the next round |
| GET | `/api/parcel/<tracking>/summary` | One parcel as it appears in `/api/parcels` |
| POST | `/api/parcel/<tracking>/delivered` | Mark the parcel delivered by hand |
| PUT | `/api/parcel/<tracking>/postcode` | Set the delivery postcode; body is `{"postcode": "..."}` |
| GET | `/metrics` | Prometheus metrics |

`/metrics` uses the Prometheus text format. It reports the number of
parcels on disk by displayed status (`doorstep_parcels`), how many are
in flight, overdue or stale, carrier and aggregator API calls since
startup by source and outcome (`doorstep_api_calls_total`), and when the
last poll round finished and how long it took.

A parcel in `/api/parcels` that is waiting at a locker or parcel shop
has a `pickup` object with its `location`, collection `code`,
`available_from` and `available_through`, each of which may be null.
`pickup` itself is null for a parcel that is not waiting to be collected.

Each parcel also says how it is kept up to date: `polling` is an object
whose `state` is one of `api`, `consumer_endpoint`, `aggregator`,
`no_credentials`, `client_failed`, `not_polled` or `unknown_carrier`,
with the details the detail page shows for that case, or null when the
record names no carrier. `can_refresh`, `can_mark_delivered` and
`needs_postcode` say which of the actions on the detail page apply.
`stale` is set when `status` is `Unknown` only because the parcel went
quiet, with the record's own status in `recorded_status`.

`/api/carriers` returns one entry per known carrier with its `id`,
`label`, `method` (`direct_api`, `consumer_endpoint` or `not_polled`),
`credentials_url` for carriers with an API, a `polling` object as
above, and the number of `parcels` on disk for it.

Both `/` and `/api/parcels` accept `?q=<text>` for a case-insensitive
substring match against the tracking number, description, carrier and
merchant, and `?status=<value>` (any `DeliveryStatus` name) to restrict
to a single status. They combine, and either may be used alone.

A `PUT` replaces whatever record is there. Send `If-None-Match: *` to
only ever create one: if the tracking number already has a record the
request is refused with `412 Precondition Failed` and nothing is written.

The add-parcel form covers the common case: a tracking number, and
optionally a carrier from the dropdown, a description, and an initial
status. Anything more elaborate (a delivery postcode for a DPD parcel,
a seller, a custom tracking URL) is set via `PUT /api/parcel/<tracking>`.

## Licence

GPL-3.0-or-later.
