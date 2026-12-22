"""Load Messages history from users of this Mac into BigQuery."""
import argparse, base64, json, os, pathlib, pwd, re, signal, sqlite3, subprocess, sys, time
import urllib.error, urllib.parse, urllib.request

API, TOKEN_URL = "https://bigquery.googleapis.com", "https://oauth2.googleapis.com/token"
# For each table: the columns that identify a row, then the rest. sql_type gets a column's type from its name.
TABLES = {
    "messages": ("message_id", """conversation_id is_from_me sender sender_name sent_at delivered_at read_at text
        subject service kind app_id reply_to_message_id attachment_count is_edited is_unsent in_recently_deleted
        edited_at edit_history"""),
    "reactions": ("reaction_id", """message_id message_part conversation_id is_from_me sender sender_name reaction
        is_removed reacted_at"""),
    "conversations": ("conversation_id", "identifier group_name is_group service"),
    "participants": ("conversation_id address", "name"),
    "attachments": ("attachment_id message_id", "filename mac_path mime_type size_bytes is_sticker is_downloaded")}
READ_LIMIT = 15 * 60  # Seconds to read one user's messages and contacts.


def check_owner(path, uid):
    """Root can read everything, so refuse a link to another user's file."""
    if os.stat(path).st_uid != uid:
        raise PermissionError(f"{path} belongs to another user")
    return path


def address_key(address):
    """Emails match in any case, and phone numbers on their last ten digits."""
    address, digits = (address or "").strip().strip("<>"), re.sub("[^0-9]", "", address or "")
    if not address.startswith("urn:"):
        return address.lower() if "@" in address else digits[-10:] if len(digits) >= 7 else None


def load_contacts(home, uid):
    """Map each address to a name, or to None when people with different names share it. Also return any problems."""
    names, folder = {}, pathlib.Path(home, "Library/Application Support/AddressBook")
    paths = [*folder.glob("AddressBook-v22.abcddb"), *folder.glob("Sources/*/AddressBook-v22.abcddb")]
    paths = [path for path in paths if os.path.isfile(path)]
    problems = [] if paths else ["no Contacts database could be found"]
    for path in paths:
        try:
            db = sqlite3.connect(check_owner(path, uid).as_uri() + "?mode=ro", uri=True)
            for table, column in ("ZABCDPHONENUMBER", "ZFULLNUMBER"), ("ZABCDEMAILADDRESS", "ZADDRESS"):
                for row in db.execute(f"""SELECT {column}, ZFIRSTNAME, ZLASTNAME, ZORGANIZATION FROM {table} a
                        JOIN ZABCDRECORD r ON r.Z_PK = a.ZOWNER WHERE {column} IS NOT NULL"""):
                    if not all(isinstance(value, (str, type(None))) for value in row):
                        raise TypeError("a contact has a value that isn't text")
                    address, first, last, company = ((value or "").strip() for value in row)
                    key, name = address_key(address), f"{first} {last}".strip() or company
                    # As bytes, lower() changes only A to Z.
                    if key and name and (names.setdefault(key, name) or "").encode().lower() != name.encode().lower():
                        names[key] = None
        except (OSError, sqlite3.Error, TypeError) as why:
            problems.append(f"{path}: {why}")
    return names, problems


def decode(user, names):
    """Run the decoder on one user's messages. Return each table's rows, ready to load, and the unreadable count."""
    path = check_owner(f"{user.pw_dir}/Library/Messages/chat.db", user.pw_uid)
    same = {"account": user.pw_name, "on_mac": True, "loaded_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    rows, unreadable = {table: [] for table in TABLES}, None
    with subprocess.Popen([os.environ["MESSAGES_DECODER"], "decode", path, user.pw_dir],
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          preexec_fn=lambda: signal.alarm(READ_LIMIT)) as decoder:
        for table, row in map(json.loads, decoder.stdout):
            if table == "done":
                unreadable = row["unreadable"]
                continue
            if "sender" in row:
                row["sender_name"] = names.get(address_key(row["sender"]))
            if table == "participants":
                row["name"] = names.get(address_key(row["address"]))
            # BigQuery would turn an emoji's two escape codes into two broken characters, so send it as it is.
            rows[table].append(json.dumps({**same, **row}, ensure_ascii=False))
    if decoder.returncode or unreadable is None:
        raise RuntimeError("the messages could not be read, so nothing was uploaded")
    return rows, unreadable


def read(user):
    """Return a user's contact problems, rows and unreadable count. This app, started again as that user, reads them,
    so that nothing in their folder can lead to another user's files, or hold up the other users."""
    decoder = os.environ["MESSAGES_DECODER"]
    switch = {"user": user.pw_uid, "group": user.pw_gid, "extra_groups": []} if os.geteuid() == 0 else {}
    # A new program, not a fork: macOS libraries that this one has used can crash in a fork.
    result = subprocess.run([decoder, "read", user.pw_name, user.pw_dir, str(READ_LIMIT)], stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, env={"MESSAGES_DECODER": decoder}, **switch)
    if result.returncode:
        raise RuntimeError("reading failed or took too long, so nothing was uploaded")
    return json.loads(result.stdout)


def read_here(name, home, limit):
    """Print what read() returns. This is what the started app runs."""
    global READ_LIMIT
    READ_LIMIT = int(limit)  # The decoder gets the same limit.
    signal.alarm(READ_LIMIT)
    user = pwd.struct_passwd((name, "", os.getuid(), os.getgid(), "", home, ""))
    try:
        names, problems = load_contacts(home, user.pw_uid)
        json.dump([problems, *decode(user, names)], sys.stdout)
    except Exception as why:
        sys.exit(f"error: {name}: {why}")


def sql_type(column):
    if column == "edit_history":
        return "ARRAY<STRUCT<part INT64, edited_at TIMESTAMP, text STRING>>"
    return ("BOOL" if re.match("(is|in|on)_", column) else "TIMESTAMP" if column.endswith("_at") else
            "INT64" if column in ("message_part", "attachment_count", "size_bytes") else "STRING")


def columns(table):
    """Every table also has three columns that are the same for every row in a load."""
    return ["account", *" ".join(TABLES[table]).split(), "on_mac", "loaded_at"]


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
        for table, (keys, _) in TABLES.items()) + "COMMIT TRANSACTION;"


def sync(args, user):
    """Read one user's messages and load them."""
    problems, rows, unreadable = read(user)
    for problem in problems:
        print(f"warning: contact names may be missing: {problem}", file=sys.stderr)
    print(user.pw_name, {table: len(found) for table, found in rows.items()}, "unreadable:", unreadable)
    if problems and not (args.check or args.allow_missing_names):  # Blanks would replace names in BigQuery.
        raise RuntimeError("Contacts could not be read. Use --allow-missing-names to load anyway")
    if args.check:
        return
    google, run = BigQuery(sign_in(args.credentials), args.project, args.dataset), time.time_ns()
    live = lambda table: f"`{args.dataset}.{args.table_prefix}{table}`"
    staging = lambda table: f"`{args.dataset}._staging_{table}_{run}`"
    google.query(setup_sql(live, staging))
    try:
        for table in TABLES:
            google.load(f"_staging_{table}_{run}", "\n".join(rows[table]).encode())
        google.query(merge_sql(live, staging, user.pw_name, rows))
    finally:
        try:
            google.query("".join(f"DROP TABLE IF EXISTS {staging(table)};" for table in TABLES))
        except Exception as why:
            print(f"warning: staging tables will delete themselves in a day: {why}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser("messages-to-bigquery", description=__doc__, allow_abbrev=False)
    parser.add_argument("--project", help="Google Cloud project ID")
    parser.add_argument("--dataset", default="message_tables", help="BigQuery dataset, which must exist")
    parser.add_argument("--table-prefix", default="", help="put this before each table's name, to try a load safely")
    parser.add_argument("--credentials", help="service account key file")
    parser.add_argument("--user", action="append", help="Mac user to load, repeated for each. Others need root")
    parser.add_argument("--check", action="store_true", help="read everything, print counts, upload nothing")
    parser.add_argument("--allow-missing-names", action="store_true", help="load even without Contacts")
    args, failed = parser.parse_args(), []
    if not args.check and not (args.project and args.credentials):
        parser.error("--project and --credentials are needed, unless you use --check")
    if not re.fullmatch("[A-Za-z0-9_]*", args.table_prefix):
        parser.error("--table-prefix can have only letters, digits and _")
    if not args.user and os.geteuid() == 0:
        parser.error("running as root, so name the users to load with --user")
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
    if sys.argv[1:2] == ["read"]:
        read_here(*sys.argv[2:])
    else:
        main()
