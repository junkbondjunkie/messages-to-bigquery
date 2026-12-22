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

`account` is the Mac user the row came from. Two users in the same chat each get
their own copy of its rows, with the same IDs, so join tables on `account` as
well as the ID.

Each run loads everything and merges it by account and ID, so running it again
does not create duplicates. Rows that are gone from the Mac stay in BigQuery with
`on_mac = FALSE`. With `--since` or `--until`, nothing is marked that way.

A message that belongs to several conversations is stored once, under one of
them.

## Several users on one Mac

One job can load every user with one Google key:

```sh
sudo messages-to-bigquery --project PROJECT_ID --credentials KEY.json \
    --user ada --user bo
```

It has to run as root, because each user's Library folder is closed to other
users, admins included. Users are loaded one after another. If one fails, the
others still load, that user's rows are left as they were or partly updated, and
the run ends with an error that names the user. The next run repairs it.

`mac/install-daemon.sh PROJECT_ID USER [USER...]` builds the app and writes a
launchd job that runs as root at startup and every day at 3 AM.

- Give the app Full Disk Access in Privacy & Security. It needs that again after
  a rebuild that changes it.
- The app, its key and the list of users are in
  `/Library/Application Support/messages-to-bigquery` and
  `/Library/LaunchDaemons`. Only root can change them or read the key.
- The log is `/Library/Logs/messages-to-bigquery.log`, readable only by root.
- New texts reach a user's database only while that user is logged in.
- A user with no Contacts database fails unless you add `--allow-missing-names`.
- Account names are the Mac's short names, so do not load two Macs that share a
  user name into one dataset.
- Removing a user from the list stops their sync and leaves their rows alone.

### Move from the single-user job

1. Turn off the old job. The old app does not know about accounts, and would
   mark other users' rows as gone from the Mac.
2. Run `sql/add_account.sql` to label the rows already in BigQuery.
3. Run `mac/install-daemon.sh`.

`queries/` has the reply-rate queries, for all users together and for each user.
Replace `PROJECT_ID`, and `TIME_ZONE` where it appears.

## Schedule it for one user

`mac/install.sh PROJECT_ID` builds the app, copies it to `~/Applications`, and
writes a launchd job that runs at login and every day at 3 AM local time while you are logged in. The
app itself needs that folder access, and needs it again after a rebuild that
changes it. The job reads its key from `~/.config/messages-to-bigquery/key.json`
and logs counts and errors to `~/Library/Logs/messages-to-bigquery.log`.
