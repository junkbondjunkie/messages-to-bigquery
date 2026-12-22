"""Run with: cargo build --release && python3 -m unittest discover tests"""
import base64, json, os, pathlib, pwd, signal, sqlite3, subprocess, sys, tempfile, time, unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "src"))
import messages_to_bigquery as app

DAY = 86_400 * 10**9


def guid(number):
    return f"{number:08}-0000-0000-0000-000000000000"


def fake_home(folder):
    """A home folder with made-up messages and contacts."""
    messages, contacts = folder / "Library/Messages", folder / "Library/Application Support/AddressBook"
    messages.mkdir(parents=True)
    contacts.mkdir(parents=True)
    db = sqlite3.connect(messages / "chat.db")
    db.executescript((ROOT / "tests/schema.sql").read_text())
    for number, values in enumerate([
            {"text": 'snow \u2603 \U0001f600 "quoted"\nline'}, {"text": "mine", "is_from_me": 1},
            {"text": "Loved", "associated_message_guid": f"p:0/{guid(2)}", "associated_message_type": 2000},
            {"text": "\ufffcphoto"}, {"text": "deleted"}, {"text": "a reply", "thread_originator_guid": guid(4)},
            {"text": "in no chat"}, {"attributedBody": b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12"
             b"NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+"
             b"\x05Apple\x86\x84\x02iI\x01\x05\x92\x84\x84\x84\x0cNSDictionary\x00\x94\x84\x01i\x00\x86\x86"}], 1):
        row = {"ROWID": number, "guid": guid(number), "service": "iMessage", "handle_id": 1,
               "date": (9000 + number) * DAY, **values}
        db.execute(f"INSERT INTO message ({','.join(row)}) VALUES ({','.join('?' * len(row))})", list(row.values()))
    db.executescript("""INSERT INTO chat_message_join VALUES (1,1),(1,2),(1,3),(1,4),(2,4),(2,6);
        INSERT INTO chat_recoverable_message_join VALUES (1,5);""")
    db.commit()
    db = sqlite3.connect(contacts / "AddressBook-v22.abcddb")
    db.executescript("""CREATE TABLE ZABCDRECORD (Z_PK, ZFIRSTNAME, ZLASTNAME, ZORGANIZATION);
        CREATE TABLE ZABCDPHONENUMBER (ZOWNER, ZFULLNUMBER); CREATE TABLE ZABCDEMAILADDRESS (ZOWNER, ZADDRESS);
        INSERT INTO ZABCDRECORD VALUES (1, 'Ada ', 'Example', NULL), (2, 'Bo', NULL, NULL), (3, NULL, NULL, 'Cy Inc');
        INSERT INTO ZABCDPHONENUMBER VALUES (1, '(555) 123-4567'), (1, '5550000000'), (2, '+1 555 000 0000');
        INSERT INTO ZABCDEMAILADDRESS VALUES (3, '<B@Example.com>');""")
    db.commit()
    return pwd.struct_passwd(("ada", "x", os.getuid(), 0, "", str(folder), ""))


class Google:
    """Stands in for BigQuery and records what it was asked to do."""
    calls, fail, sql = [], None, ""

    def __init__(self, *_):
        pass

    def query(self, sql):
        Google.calls.append(sql.split()[0])
        Google.sql += sql
        if Google.fail and Google.fail in sql:
            raise RuntimeError("no")

    def load(self, table, data):
        Google.calls.append("LOAD")


class Tests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = pathlib.Path(folder.name)
        self.user = fake_home(self.folder)
        os.environ["MESSAGES_DECODER"] = str(ROOT / "target/release/messages-to-bigquery")

    def test_rows(self):
        names, problems = app.load_contacts(self.user.pw_dir, self.user.pw_uid)
        self.assertEqual(problems, [])
        rows, unreadable = app.decode(self.user, names)
        self.assertTrue(any("\U0001f600" in row for row in rows["messages"]))  # Sent as it is, not as escape codes.
        rows = {table: [json.loads(row) for row in found] for table, found in rows.items()}
        self.assertEqual(unreadable, 0)
        self.assertEqual([len(found) for found in rows.values()], [7, 1, 2, 3, 1])
        for table, found in rows.items():
            for row in found:
                self.assertEqual(set(row), set(app.columns(table)))
        messages = {int(row["message_id"][:8]): row for row in rows["messages"]}
        self.assertEqual(messages[1]["text"], 'snow \u2603 \U0001f600 "quoted"\nline')
        self.assertEqual((messages[1]["sender"], messages[1]["sender_name"]), ("+15551234567", "Ada Example"))
        self.assertEqual((messages[2]["sender"], messages[2]["sender_name"]), (None, None))
        self.assertEqual((messages[4]["text"], messages[4]["attachment_count"]), ("photo", 1))
        self.assertTrue(messages[5]["in_recently_deleted"])
        self.assertEqual(messages[6]["reply_to_message_id"], guid(4))
        self.assertIsNone(messages[7]["conversation_id"])
        self.assertEqual(messages[8]["text"], "Apple")
        self.assertEqual((rows["reactions"][0]["reaction"], rows["reactions"][0]["message_id"]), ("Loved", guid(2)))
        self.assertIn("Cy Inc", [row["name"] for row in rows["participants"]])
        self.assertIsNone(names["5550000000"])  # Two people share this number.

    def test_a_failed_decoder_loads_nothing(self):
        (self.folder / "Library/Messages/chat.db").write_text("not a database")
        with self.assertRaises(RuntimeError):
            app.decode(self.user, {})

    def test_refuses_another_users_file(self):
        with self.assertRaises(PermissionError):
            app.check_owner(self.folder, os.getuid() + 1)

    def test_staging_is_dropped_even_when_the_merge_fails(self):
        args = mock.Mock(check=False, table_prefix="try_", dataset="d", allow_missing_names=False)
        for fail in (None, "MERGE"):
            Google.calls, Google.fail = [], fail
            with mock.patch.multiple(app, BigQuery=Google, sign_in=lambda _: "token"):
                if fail:
                    self.assertRaises(RuntimeError, app.sync, args, self.user)
                else:
                    app.sync(args, self.user)
            self.assertEqual(Google.calls, ["CREATE", *["LOAD"] * 5, "BEGIN", "DROP"])

    def test_a_failed_drop_does_not_change_the_result(self):
        Google.calls, Google.fail = [], "DROP"
        with mock.patch.multiple(app, BigQuery=Google, sign_in=lambda _: "token"):
            app.sync(mock.Mock(check=False, table_prefix="try_", dataset="d", allow_missing_names=False), self.user)

    def test_a_message_without_a_date_stops_a_load(self):
        db = sqlite3.connect(self.folder / "Library/Messages/chat.db")
        db.execute("UPDATE message SET date = NULL WHERE ROWID = 7")
        db.commit()
        with self.assertRaises(RuntimeError):
            app.decode(self.user, {})

    def test_a_bad_contacts_database_keeps_the_other_names(self):
        contacts = self.folder / "Library/Application Support/AddressBook"
        for name in ("bad", "pipe"):
            (contacts / "Sources" / name).mkdir(parents=True)
        (contacts / "Sources/bad/AddressBook-v22.abcddb").write_text("not a database, only text")
        os.mkfifo(contacts / "Sources/pipe/AddressBook-v22.abcddb")
        signal.alarm(20)  # Opening the pipe would wait forever.
        self.addCleanup(signal.alarm, 0)
        names, problems = app.load_contacts(self.user.pw_dir, self.user.pw_uid)
        self.assertEqual((names["5551234567"], len(problems)), ("Ada Example", 1))
        app.sync(mock.Mock(check=True, allow_missing_names=False), self.user)
        with self.assertRaises(RuntimeError):
            app.sync(mock.Mock(check=False, table_prefix="try_", allow_missing_names=False), self.user)
        Google.calls, Google.fail = [], None
        with mock.patch.multiple(app, BigQuery=Google, sign_in=lambda _: "token"):
            app.sync(mock.Mock(check=False, table_prefix="try_", dataset="d", allow_missing_names=True), self.user)
        self.assertIn("BEGIN", Google.calls)
        self.assertIn("MERGE `d.try_messages`", Google.sql)
        self.assertNotIn("`d.messages`", Google.sql)

    def test_no_contacts_database_is_a_problem(self):
        self.assertEqual(len(app.load_contacts(str(self.folder / "nobody"), self.user.pw_uid)[1]), 1)

    def test_a_contact_that_is_not_text_is_a_problem(self):
        db = sqlite3.connect(self.folder / "Library/Application Support/AddressBook/AddressBook-v22.abcddb")
        db.execute("INSERT INTO ZABCDEMAILADDRESS VALUES (1, x'41')")
        db.commit()
        names, problems = app.load_contacts(self.user.pw_dir, self.user.pw_uid)
        self.assertEqual((names["5551234567"], len(problems)), ("Ada Example", 1))

    def test_a_read_that_hangs_is_stopped(self):
        for database in ("Messages/chat.db", "Application Support/AddressBook/AddressBook-v22.abcddb"):
            pipe = self.folder / "Library" / f"{database}-journal"
            os.mkfifo(pipe)
            start = time.monotonic()
            with mock.patch.object(app, "READ_LIMIT", 2), self.assertRaises(RuntimeError):
                app.read(self.user)
            self.assertGreater(time.monotonic() - start, 1.9)  # Stopped by the limit, not by a crash.
            pipe.unlink()

    @unittest.skipUnless(os.geteuid() == 0, "needs root")
    def test_root_reads_as_the_user(self):
        subprocess.run(["chown", "-R", "12345:12345", self.folder], check=True)
        user = pwd.struct_passwd(("ada", "x", 12345, 12345, "", str(self.folder), ""))
        self.assertEqual(len(app.read(user)[1]["messages"]), 7)
        os.chown(self.folder, 0, 0)  # Closed to the user now, but not to root.
        with self.assertRaises(RuntimeError):
            app.read(user)

    def test_address_keys(self):
        self.assertEqual(app.address_key(" <Ada@Example.com>"), "ada@example.com")
        self.assertEqual(app.address_key("+1 (555) 123-4567"), app.address_key("5551234567"))
        self.assertIsNone(app.address_key("urn:biz:12345678901"))
        self.assertIsNone(app.address_key("22395"))

    def test_table_layout(self):
        self.assertEqual(app.columns("attachments"), """account attachment_id message_id filename mac_path mime_type
            size_bytes is_sticker is_downloaded on_mac loaded_at""".split())

    def test_shortened_options_are_refused(self):
        with mock.patch.object(sys, "argv", ["app", "--check", "--allow"]), self.assertRaises(SystemExit):
            app.main()

    def test_signs_in_with_a_valid_signature(self):
        key = self.folder / "key.pem"
        subprocess.run(["openssl", "genrsa", "-out", key, "2048"], check=True, stderr=subprocess.DEVNULL)
        (self.folder / "key.json").write_text(json.dumps({"client_email": "a@b", "private_key": key.read_text()}))
        with mock.patch.object(app, "request", return_value=(None, {"access_token": "token"})) as request:
            self.assertEqual(app.sign_in(self.folder / "key.json"), "token")
        form = app.urllib.parse.parse_qs(request.call_args.kwargs["body"].decode())
        unsigned, signature = form["assertion"][0].rsplit(".", 1)
        (self.folder / "signature").write_bytes(base64.urlsafe_b64decode(signature + "=="))
        subprocess.run(["openssl", "dgst", "-sha256", "-prverify", key, "-signature", self.folder / "signature"],
                       input=unsigned.encode(), check=True, stdout=subprocess.DEVNULL)


if __name__ == "__main__":
    unittest.main()
