"""Load the Mac Messages database into BigQuery, using only Python's standard library."""
# SPDX-License-Identifier: GPL-3.0-or-later
import argparse, base64, json, os, pathlib, plistlib, pwd, re, sqlite3, stat, subprocess, sys, time
import urllib.error, urllib.parse, urllib.request

API, TOKEN_URL = "https://bigquery.googleapis.com", "https://oauth2.googleapis.com/token"
REACTIONS = "Loved Liked Disliked Laughed Emphasized Questioned Emoji Sticker".split()
KINDS = {"com.apple.messages.URLBalloonProvider": "link", "com.apple.messages.Polls": "poll",
         "com.apple.PassbookUIService.PeerPaymentMessagesExtension": "apple_pay"}
# For each table: the columns that identify a row, its other columns, and the query that fills them in that
# order. Messages and reactions are filled by read_messages. sql_type works out each column's type from its name.
TABLES = {
    "messages": ("message_id", """conversation_id is_from_me sender sender_name sent_at delivered_at read_at text
        subject service kind app_id reply_to_message_id attachment_count is_edited is_unsent in_recently_deleted
        edited_at edit_history""", None),
    "reactions": ("reaction_id", """message_id message_part conversation_id is_from_me sender sender_name reaction
        is_removed reacted_at""", None),
    "conversations": ("conversation_id", "identifier group_name is_group service",  # Style 43 is a group.
        "SELECT guid, chat_identifier, NULLIF(display_name, ''), style IS 43, service_name FROM chat"),
    "participants": ("conversation_id address", "name", """SELECT DISTINCT c.guid, h.id, person(h.id)
        FROM chat_handle_join j JOIN chat c ON c.ROWID = j.chat_id JOIN handle h ON h.ROWID = j.handle_id"""),
    "attachments": ("message_id attachment_id", "filename mac_path mime_type size_bytes is_sticker is_downloaded",
        """SELECT DISTINCT m.guid, a.guid, a.transfer_name, a.filename, a.mime_type, a.total_bytes,
        COALESCE(a.is_sticker, 0), is_file(a.filename) FROM message_attachment_join j
        JOIN attachment a ON a.ROWID = j.attachment_id JOIN message m ON m.ROWID = j.message_id""")}
MESSAGES = """SELECT m.*, m.payload_data IS NOT NULL AS has_payload, d.chat_id IS NOT NULL AS deleted,
    (SELECT guid FROM chat WHERE ROWID = COALESCE(c.chat_id, d.chat_id)) AS chat,
    (SELECT id FROM handle WHERE ROWID = m.handle_id AND NOT m.is_from_me) AS sender,
    (SELECT COUNT(*) FROM message_attachment_join WHERE message_id = m.ROWID) AS files
    FROM message m LEFT JOIN chat_message_join c ON m.ROWID = c.message_id
    LEFT JOIN chat_recoverable_message_join d ON m.ROWID = d.message_id ORDER BY m.date"""
CONTACTS = " UNION ALL ".join(f"""SELECT {column}, ZFIRSTNAME, ZLASTNAME, ZORGANIZATION FROM {table} a
    JOIN ZABCDRECORD r ON r.Z_PK = a.ZOWNER WHERE {column} IS NOT NULL""" for table, column in
    [("ZABCDPHONENUMBER", "ZFULLNUMBER"), ("ZABCDEMAILADDRESS", "ZADDRESS")])


def open_db(path, uid):
    """Open read-only. Root can read everything, so refuse a link to another user's file."""
    if os.stat(path).st_uid != uid:
        raise PermissionError(f"{path} belongs to another user")
    db = sqlite3.connect(pathlib.Path(path).as_uri() + "?mode=ro", uri=True, isolation_level=None)
    db.text_factory = lambda raw: raw.decode("utf-8", "replace")
    return db


def utc(stamp):
    """Messages counts nanoseconds, or seconds in old rows, from 2001. Zero means no time."""
    if stamp and stamp > 0:
        seconds = stamp // 10**9 if stamp >= 10**12 else stamp
        return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(seconds + 978307200))


def address_key(address):
    """Emails match in any case, and phone numbers on their last ten digits."""
    address, digits = (address or "").strip().strip("<>").lower(), re.sub("[^0-9]", "", address or "")
    if not address.startswith("urn:"):
        return address if "@" in address else digits[-10:] if len(digits) >= 7 else None


def load_contacts(home, uid):
    """Map each address to a name, or to None when people with different names share it."""
    names, folder = {}, pathlib.Path(home, "Library/Application Support/AddressBook")
    paths = [*folder.glob("AddressBook-v22.abcddb"), *folder.glob("Sources/*/AddressBook-v22.abcddb")]
    if not paths:
        raise FileNotFoundError("no Contacts database could be found")
    for address, first, last, company in (row for path in paths for row in open_db(path, uid).execute(CONTACTS)):
        name = f"{(first or '').strip()} {(last or '').strip()}".strip() or (company or "").strip()
        key = address_key(address)
        if key and name and (names.setdefault(key, name) or "").lower() != name.lower():
            names[key] = None
    return names


def body_text(blob):
    """Read the text from Apple's typedstream format: a marker, a length, then UTF-8."""
    start = blob.index(b"\x84\x01+") + 4
    size, width = blob[start - 1], {0x81: 2, 0x82: 4}.get(blob[start - 1], 0)
    if width:
        size = int.from_bytes(blob[start:start + width], "little")
    text = blob[start + width:start + width + size]
    if len(text) != size:
        raise ValueError("the text is cut short")
    return text.decode()


def edit_parts(blob):
    """Return [status, [(time, text), ...]] for each part of an edited or unsent message."""
    info = plistlib.loads(blob)
    parts = [["original", []] for _ in info["otr"]]
    for index, events in info.get("ec", {}).items():
        if events and int(index) < len(parts):
            parts[int(index)] = ["edited", [(utc(int(event["d"])), body_text(event["t"])) for event in events]]
    for index in info.get("rp", []):
        if index < len(parts):
            parts[index][0] = "unsent"
    return parts


def attempt(decode, blob, failures):
    try:
        return decode(blob) if blob else None
    except (ValueError, LookupError, TypeError, plistlib.InvalidFileException) as why:
        failures.append(why)


def message_kind(m, app, unsent):
    item, action, kind = m["item_type"], m["group_action_type"], m["associated_message_type"]
    if (item == 1 and action in (0, 1) and m["other_handle"] is not None
            or item == 2 and m["group_title"] is not None or item == 3 and action in (0, 1, 2, 4, 6)):
        return "group_change"
    if unsent or item == 5:
        return "unsent" if unsent else "audio_kept"
    if m["date_edited"] or kind is None:
        return "message" if m["date_edited"] or item != 6 else "shareplay"
    if kind not in (0, 2, 3):
        return "poll_vote" if kind == 4000 else "other"
    app = re.sub("^[^:]*:[^:]*:?([^:]*).*", r"\1", app or "")  # The third part, when there are several.
    if KINDS.get(app) == "poll" and m["associated_message_guid"] not in (None, m["guid"]):
        return "poll_update"
    return KINDS.get(app, "app") if app else "message"


def read_messages(db, names, rows):
    """Add every message and reaction to rows. Return the failures to decode text."""
    seen, failures = set(), []
    for m in db.execute(MESSAGES):
        if m["guid"] in seen:  # The query repeats a message that is in more than one chat.
            continue
        seen.add(m["guid"])
        who = m["chat"], m["is_from_me"], m["sender"], names.get(address_key(m["sender"]))
        kind = m["associated_message_type"] or 0
        if not m["date_edited"] and (kind == 1000 or 2000 <= kind <= 2007 or 3000 <= kind <= 3007):
            target = re.match("(?:p:([0-9]+)/|bp:)?([^:/]{36})", m["associated_message_guid"] or "")
            name = "Sticker" if kind == 1000 else REACTIONS[kind % 1000]
            name = m["associated_message_emoji"] or "Unknown emoji!" if name == "Emoji" else name
            rows["reactions"].append((m["guid"], target and target[2], int(target and target[1] or 0), *who,
                                      name, kind >= 3000, m["date"]))
            continue
        app, parts, text = m["balloon_bundle_id"], None, attempt(body_text, m["attributedBody"], failures)
        text = m["text"] if text is None else text
        if m["date_edited"]:  # Edited messages can keep their text only in their history.
            parts = attempt(edit_parts, m["message_summary_info"], failures)
            text = text or "\n".join(old[-1][1] for status, old in parts or [] if status != "unsent" and old)
        if not app and m["has_payload"] and re.fullmatch(r"https?://\S+", text or ""):
            app = "com.apple.messages.URLBalloonProvider"  # Some link previews do not name their app.
        unsent = parts is not None and all(status == "unsent" for status, _ in parts)
        service = (m["service"] or "Unknown").strip()
        rows["messages"].append((
            m["guid"], *who, m["date"], m["date_delivered"], m["date_read"],
            re.sub("[\ufffc\ufffd]", "", text or "").strip() or None, m["subject"],
            {"iMessageLite": "Satellite", "rcs": "RCS"}.get(service, service), message_kind(m, app, unsent), app,
            m["thread_originator_guid"], m["files"], any(status == "edited" for status, _ in parts or []), unsent,
            m["deleted"], m["date_edited"], [{"part": part, "edited_at": when, "text": old}
                for part, (_, history) in enumerate(parts or []) for when, old in history]))
    if len(seen) != db.execute("SELECT COUNT(DISTINCT guid) FROM message").fetchone()[0]:
        raise RuntimeError("some messages were not read")
    return failures


def is_file(path):
    try:
        return stat.S_ISREG(os.stat(path).st_mode)
    except FileNotFoundError:
        return False
    except OSError:  # macOS will not let this program look.
        return None


def extract(path, home, uid, names):
    """Read every table in one transaction, so they all describe the same moment."""
    db = open_db(path, uid)
    db.row_factory = sqlite3.Row
    db.create_function("person", 1, lambda address: names.get(address_key(address)))
    db.create_function("is_file", 1, lambda file: file and is_file(re.sub("^~(?=/)", lambda _: home, file)))
    db.execute("BEGIN")
    rows = {table: db.execute(query).fetchall() if query else [] for table, (_, _, query) in TABLES.items()}
    return rows, read_messages(db, names, rows)


def sql_type(column):
    if column == "edit_history":
        return "ARRAY<STRUCT<part INT64, edited_at TIMESTAMP, text STRING>>"
    return ("BOOL" if re.match("(is|in|on)_", column) else "TIMESTAMP" if column.endswith("_at") else
            "INT64" if column in ("message_part", "attachment_count", "size_bytes") else "STRING")


def columns(table):
    """Every table also has three columns that are the same for each row in a load."""
    return ["account", "on_mac", "loaded_at", *" ".join(TABLES[table][:2]).split()]


def to_json(table, rows, account):
    """One line of JSON per row, with SQLite's numbers turned into true, false and times."""
    convert = {"BOOL": lambda x: None if x is None else bool(x), "TIMESTAMP": utc}
    fields = [(name, convert.get(sql_type(name), lambda x: x)) for name in columns(table)]
    same = account, True, int(time.time()) - 978307200
    return "".join(json.dumps({name: change(value) for (name, change), value in zip(fields, (*same, *row))}) + "\n"
                   for row in rows).encode()


def request(method, url, token=None, body=None):
    """Call Google and return the answer's headers and JSON."""
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    if isinstance(body, dict):
        headers["Content-Type"], body = "application/json", json.dumps(body).encode()
    try:
        call = urllib.request.Request(url, body, headers, method=method)
        with urllib.request.urlopen(call, timeout=600) as answer:
            return answer.headers, json.loads(answer.read() or b"null")
    except urllib.error.HTTPError as why:
        raise RuntimeError(f"Google answered {why.code}: {why.read(2000).decode(errors='replace')}") from None


def sign_in(key_file):
    """Trade the service account key for a one-hour token. The Mac's own openssl does the signing."""
    key, now = json.loads(pathlib.Path(key_file).read_text()), int(time.time())
    claims = {"iss": key["client_email"], "scope": "https://www.googleapis.com/auth/bigquery",
              "aud": TOKEN_URL, "iat": now, "exp": now + 3600}
    encode = lambda data: base64.urlsafe_b64encode(data).rstrip(b"=")
    unsigned = encode(b'{"alg":"RS256","typ":"JWT"}') + b"." + encode(json.dumps(claims).encode())
    reader, writer = os.pipe()  # A pipe keeps the private key off the disk and the command line.
    with os.fdopen(writer, "w") as pipe:
        pipe.write(key["private_key"])
    with os.fdopen(reader):
        signature = subprocess.run(["/usr/bin/openssl", "dgst", "-sha256", "-sign", f"/dev/fd/{reader}"],
                                   input=unsigned, stdout=subprocess.PIPE, pass_fds=[reader], check=True).stdout
    form = {"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer",
            "assertion": unsigned + b"." + encode(signature)}
    return request("POST", TOKEN_URL, body=urllib.parse.urlencode(form).encode())[1]["access_token"]


class BigQuery:
    def __init__(self, token, project, dataset):
        self.token, self.project, self.dataset = token, project, dataset
        self.jobs = f"/bigquery/v2/projects/{project}/jobs"
        info = request("GET", f"{API}/bigquery/v2/projects/{project}/datasets/{dataset}", token)[1]
        self.location = info["location"]

    def run(self, config, data=None):
        """Start a query, or a load when there is data, and wait for it."""
        body = {"jobReference": {"location": self.location}, "configuration": config}
        if data is None:
            job = request("POST", API + self.jobs, self.token, body)[1]
        else:
            start = request("POST", f"{API}/upload{self.jobs}?uploadType=resumable", self.token, body)[0]
            job = request("PUT", start["Location"], self.token, data)[1]
        url = f"{API}{self.jobs}/{job['jobReference']['jobId']}?location={self.location}"
        while job["status"]["state"] != "DONE":
            time.sleep(2)
            job = request("GET", url, self.token)[1]
        if "errorResult" in job["status"]:  # A load's message can quote someone's texts, so leave it out.
            raise RuntimeError(job["status"]["errorResult"]["message" if data is None else "reason"])

    def query(self, sql):
        self.run({"query": {"query": sql, "useLegacySql": False}})

    def load(self, table, data):
        table = {"projectId": self.project, "datasetId": self.dataset, "tableId": table}
        self.run({"load": {"destinationTable": table, "sourceFormat": "NEWLINE_DELIMITED_JSON"}}, data)


def setup_sql(live, staging):
    """Create missing tables, and staging tables that delete themselves if a run is cut off."""
    return "".join(f"""
        CREATE TABLE IF NOT EXISTS {live(table)} ({fields});
        ASSERT NOT EXISTS (SELECT 1 FROM {live(table)} WHERE account IS NULL)
            AS '{table} has rows with no account. Run sql/add_account.sql first';
        CREATE TABLE {staging(table)} ({fields}) OPTIONS
            (expiration_timestamp = TIMESTAMP_ADD(CURRENT_TIMESTAMP(), INTERVAL 1 DAY));"""
        for table in TABLES for fields in [", ".join(f"{name} {sql_type(name)}" for name in columns(table))])


def merge_sql(live, staging, account, rows):
    """Update every table, or none if a count is wrong. Rows gone from the Mac stay, marked on_mac = FALSE."""
    return "BEGIN TRANSACTION;" + "".join(f"""
        MERGE {live(table)} t USING {staging(table)} s
            ON t.account = '{account}' AND {" AND ".join(f"t.{key} = s.{key}" for key in keys.split())}
            WHEN MATCHED THEN UPDATE SET {", ".join(f"{name} = s.{name}" for name in columns(table))}
            WHEN NOT MATCHED THEN INSERT ({", ".join(columns(table))}) VALUES ({", ".join(columns(table))})
            WHEN NOT MATCHED BY SOURCE AND t.account = '{account}' AND t.on_mac THEN UPDATE SET on_mac = FALSE;
        ASSERT {len(rows[table])} = (SELECT COUNT(*) FROM {live(table)} WHERE on_mac AND account = '{account}')
            AS 'the number of {table} does not match the Mac';"""
        for table, (keys, _, _) in TABLES.items()) + "COMMIT TRANSACTION;"


def sync(args, user):
    """Read one user's messages and load them."""
    names = {}
    try:
        names = load_contacts(user.pw_dir, user.pw_uid)
    except (OSError, sqlite3.Error) as why:  # Loading now would blank the names already in BigQuery.
        if not args.allow_missing_names:
            raise RuntimeError(f"Contacts could not be read ({why}). Use --allow-missing-names to load anyway")
    rows, failures = extract(f"{user.pw_dir}/Library/Messages/chat.db", user.pw_dir, user.pw_uid, names)
    print(user.pw_name, {table: len(found) for table, found in rows.items()}, "undecoded:", len(failures))
    if args.check:
        return
    google, run = BigQuery(sign_in(args.credentials), args.project, args.dataset), time.time_ns()
    live, staging = (lambda table: f"`{args.dataset}.{table}`"), (lambda table: f"`{args.dataset}._staging_{table}_{run}`")
    google.query(setup_sql(live, staging))
    try:
        for table in TABLES:
            google.load(f"_staging_{table}_{run}", to_json(table, rows[table], user.pw_name))
        google.query(merge_sql(live, staging, user.pw_name, rows))
    finally:
        google.query("".join(f"DROP TABLE IF EXISTS {staging(table)};" for table in TABLES))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--project", required=True, help="Google Cloud project ID")
    parser.add_argument("--dataset", default="message_tables", help="BigQuery dataset, which must exist")
    parser.add_argument("--credentials", required=True, help="service account key file")
    parser.add_argument("--user", action="append", help="Mac user to load, repeated for each. Others need root")
    parser.add_argument("--check", action="store_true", help="read everything, print counts, upload nothing")
    parser.add_argument("--allow-missing-names", action="store_true", help="load even without Contacts")
    args, failed = parser.parse_args(), []
    for name in dict.fromkeys(args.user or [pwd.getpwuid(os.geteuid()).pw_name]):
        try:  # One user's problem must not stop the others.
            if not re.fullmatch("[A-Za-z0-9._-]+", name):  # The name goes into SQL.
                raise ValueError("the user name has unsupported characters")
            sync(args, pwd.getpwnam(name))
        except Exception as why:
            print(f"error: {name}: {why}", file=sys.stderr)
            failed.append(name)
    sys.exit(f"failed: {', '.join(failed)}" if failed else 0)


if __name__ == "__main__":
    main()
