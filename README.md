# messages-to-bigquery

A command-line app for a Mac. It reads the Messages database, decodes it with
ReagentX's [`imessage-database`](https://crates.io/crates/imessage-database)
library, and loads it into BigQuery. The database is only ever opened read-only.

## Run it

```sh
cargo build --release
# Read and parse everything, print counts, upload nothing
target/release/messages-to-bigquery --check
# Load
target/release/messages-to-bigquery --project PROJECT_ID --credentials KEY.json
```

For a one-off load without a key file, set `BIGQUERY_ACCESS_TOKEN` instead of
passing `--credentials`.

The process that runs it needs access to `~/Library/Messages` and
`~/Library/Application Support/AddressBook`. On macOS 27.3 or later, choose just
those folders when adding the app in Privacy & Security. The BigQuery dataset
(`message_tables` by default) must exist, and the project needs billing because
the load uses `MERGE`.

## Tables

`messages`, `reactions`, `conversations`, `participants` and `attachments`.
Times are UTC. Attachment files are not uploaded, only their details.

In `attachments`, `is_downloaded` is true when the file is on the Mac. It is
blank when Messages recorded no path for the file, or macOS blocked the check.

Each run loads everything and merges it by ID, so running it again does not
create duplicates. Rows that are gone from the Mac stay in BigQuery with
`on_mac = FALSE`. With `--since` or `--until`, nothing is marked that way.

A message that belongs to several conversations is stored once, under one of
them.

## Schedule it

`mac/install.sh PROJECT_ID` builds the app, copies it to `~/Applications`, and
writes a launchd job that runs at login and every day at 3 AM local time while you are logged in. The
app itself needs that folder access, and needs it again after a rebuild that
changes it. The job reads its key from `~/.config/messages-to-bigquery/key.json`
and logs counts and errors to `~/Library/Logs/messages-to-bigquery.log`.
