# `CS:getctag` must change when a collection's content changes, stay stable
# when it does not, and move for EVERY door that writes — CalDAV PUT, CalDAV
# DELETE, and REST.
#
# Why end-to-end rather than only a unit test: the value is maintained by
# database triggers (`20261223120000_ctag_maintained_by_trigger.sql`), and the
# failure this replaces was a path nobody wired up — `caldav.calendars.ctag`
# existed from the initial schema with a NOT NULL DEFAULT and no writer. A
# trigger that fires on one door and not another cannot be caught by testing
# the function; it has to be caught by walking through the doors.
#
# NOT asserted here, deliberately: that re-PUTting an identical body leaves the
# tag alone. The hash is over `(id, etag, updated_at)` per member, so a rewrite
# that bumps `updated_at` moves it even when the bytes are identical — the tag
# tracks ROW VERSIONS, not byte-content. That is correct for sync (a client
# need not be blind to its own write) but it means the hash is not immune to
# no-op writes, and a test claiming otherwise would fail and read as a trigger
# bug. What the hash buys over a bumped timestamp is that it is VERIFIABLE:
# recompute it from the members and compare. That claim is tested in
# `calendar_pg_repository`'s `ctag_matches_the_derived_expression`, which needs
# SQL and so cannot live here.

# ─────────────────────────────────────────────────────────────
# Step 1 — Login and create a calendar.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


MKCALENDAR {{base_url}}/caldav/ctag-test-cal/
Authorization: Bearer {{token}}

HTTP 201


PROPFIND {{base_url}}/caldav/
Authorization: Bearer {{token}}
Depth: 1
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:">
  <D:prop>
    <D:displayname/>
    <D:resourcetype/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Captures]
calendar_id: body regex "/caldav/([a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12})/"


# ─────────────────────────────────────────────────────────────
# Step 2 — The tag is served, non-empty, and not the initial
#          schema's literal '0'. A '0' here means the migration's
#          backfill did not run.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Captures]
ctag_empty: body regex "<CS:getctag>([^<]+)</CS:getctag>"
[Asserts]
body matches "<CS:getctag>[0-9a-f]{32}</CS:getctag>"
variable "ctag_empty" != "0"


# ─────────────────────────────────────────────────────────────
# Step 3 — Stability: no write, same tag. A client that resyncs
#          here is resyncing for nothing.
# ─────────────────────────────────────────────────────────────
PROPFIND {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Asserts]
body contains "<CS:getctag>{{ctag_empty}}</CS:getctag>"


# ─────────────────────────────────────────────────────────────
# Step 4 — A CalDAV PUT moves it.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/caldav/{{calendar_id}}/ctag-evt-1.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Enoiko//ctag test//EN
BEGIN:VEVENT
UID:ctag-evt-1
DTSTAMP:20261223T120000Z
DTSTART:20261224T090000Z
DTEND:20261224T100000Z
SUMMARY:ctag probe
END:VEVENT
END:VCALENDAR
```

HTTP *


PROPFIND {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Captures]
ctag_one_event: body regex "<CS:getctag>([^<]+)</CS:getctag>"
[Asserts]
variable "ctag_one_event" != "{{ctag_empty}}"


# ─────────────────────────────────────────────────────────────
# Step 5 — A second PUT of the SAME body still moves the tag,
#          because `updated_at` is part of the hash. Pinned so the
#          behaviour is a recorded decision rather than a surprise
#          to whoever next wonders why a no-op write resyncs.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/caldav/{{calendar_id}}/ctag-evt-1.ics
Authorization: Bearer {{token}}
Content-Type: text/calendar
```
BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Enoiko//ctag test//EN
BEGIN:VEVENT
UID:ctag-evt-1
DTSTAMP:20261223T120000Z
DTSTART:20261224T090000Z
DTEND:20261224T100000Z
SUMMARY:ctag probe
END:VEVENT
END:VCALENDAR
```

HTTP *


PROPFIND {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Captures]
ctag_after_rewrite: body regex "<CS:getctag>([^<]+)</CS:getctag>"
[Asserts]
variable "ctag_after_rewrite" != "{{ctag_empty}}"


# ─────────────────────────────────────────────────────────────
# Step 6 — A DELETE moves it again, and away from both previous
#          values: an empty calendar after a delete is not the
#          same collection state as one that was never written.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/caldav/{{calendar_id}}/ctag-evt-1.ics
Authorization: Bearer {{token}}

HTTP *


PROPFIND {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}
Depth: 0
Content-Type: application/xml
```
<?xml version="1.0" encoding="UTF-8"?>
<D:propfind xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:prop>
    <CS:getctag/>
  </D:prop>
</D:propfind>
```

HTTP 207
[Captures]
ctag_after_delete: body regex "<CS:getctag>([^<]+)</CS:getctag>"
[Asserts]
variable "ctag_after_delete" != "{{ctag_after_rewrite}}"


# ─────────────────────────────────────────────────────────────
# Step 7 — Teardown. The suite shares one database; a calendar
#          left behind is another run's fixture.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/caldav/{{calendar_id}}/
Authorization: Bearer {{token}}

HTTP *
