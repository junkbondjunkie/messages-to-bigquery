//! Reads the Messages database and writes one newline-delimited JSON file per
//! table. The database is opened read-only and read in a single transaction,
//! so all tables describe the same moment.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufWriter, ErrorKind, Write},
    path::Path,
};

use anyhow::{Context, Result, bail};
use imessage_database::{
    message_types::{
        edited::EditStatus,
        variants::{Announcement, CustomBalloon, TapbackAction, Variant},
    },
    rusqlite::Connection,
    tables::{capabilities::Capabilities, messages::Message, table::get_connection},
    util::{dates::to_utc, query_context::QueryContext},
};
use serde_json::{Value, json};

use crate::contacts::Contacts;

#[derive(Default, Debug)]
pub struct Summary {
    pub messages: u64,
    pub reactions: u64,
    pub conversations: u64,
    pub participants: u64,
    pub attachments: u64,
    /// Rows the parser could not read. These are never dropped silently.
    pub unreadable: u64,
    /// Rows in the source `message` table for the same period.
    pub source_rows: u64,
    pub earliest: Option<String>,
    pub latest: Option<String>,
}

impl Summary {
    pub fn rows(&self, table: &str) -> u64 {
        match table {
            "messages" => self.messages,
            "reactions" => self.reactions,
            "conversations" => self.conversations,
            "participants" => self.participants,
            "attachments" => self.attachments,
            other => unreachable!("unknown table {other}"),
        }
    }
}

struct Output(BufWriter<File>);

impl Output {
    fn create(folder: &Path, table: &str) -> Result<Self> {
        let path = folder.join(format!("{table}.ndjson"));
        let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self(BufWriter::new(file)))
    }

    fn row(&mut self, row: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.0, row)?;
        self.0.write_all(b"\n")?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        Ok(self.0.flush()?)
    }
}

pub fn run(
    db_path: &Path,
    home: &Path,
    folder: &Path,
    contacts: &Contacts,
    context: &QueryContext,
) -> Result<Summary> {
    let db = get_connection(db_path).with_context(|| {
        format!(
            "opening {}. If the file exists, this process probably needs Full Disk Access",
            db_path.display()
        )
    })?;
    db.execute_batch("BEGIN")?;

    let mut summary = Summary::default();
    let filtered = context.has_filters();
    let chats = conversations(&db, folder, &mut summary)?;
    participants(&db, folder, contacts, &mut summary)?;
    let kept = messages(&db, folder, contacts, context, &chats, &mut summary)?;
    attachments(&db, home, folder, filtered.then_some(&kept), &mut summary)?;

    if summary.source_rows != kept.len() as u64 + summary.unreadable {
        bail!(
            "read {} of {} messages, so nothing was uploaded",
            kept.len(),
            summary.source_rows
        );
    }
    Ok(summary)
}

fn conversations(
    db: &Connection,
    folder: &Path,
    summary: &mut Summary,
) -> Result<HashMap<i32, String>> {
    let mut out = Output::create(folder, "conversations")?;
    let mut ids = HashMap::new();
    let mut statement = db.prepare(
        "SELECT ROWID, guid, chat_identifier, display_name, style, service_name FROM chat",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let guid: String = row.get(1)?;
        let name: Option<String> = row.get(3)?;
        out.row(&json!({
            "conversation_id": guid,
            "identifier": row.get::<_, Option<String>>(2)?,
            "group_name": name.filter(|x| !x.is_empty()),
            // Messages stores 43 for a group and 45 for a one-to-one chat.
            "is_group": row.get::<_, Option<i64>>(4)? == Some(43),
            "service": row.get::<_, Option<String>>(5)?,
        }))?;
        ids.insert(row.get(0)?, guid);
        summary.conversations += 1;
    }
    out.finish()?;
    Ok(ids)
}

fn participants(
    db: &Connection,
    folder: &Path,
    contacts: &Contacts,
    summary: &mut Summary,
) -> Result<()> {
    let mut out = Output::create(folder, "participants")?;
    let mut statement = db.prepare(
        "SELECT DISTINCT c.guid, h.id FROM chat_handle_join j
         JOIN chat c ON c.ROWID = j.chat_id
         JOIN handle h ON h.ROWID = j.handle_id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let address: String = row.get(1)?;
        out.row(&json!({
            "conversation_id": row.get::<_, String>(0)?,
            "address": address,
            "name": contacts.name(&address),
        }))?;
        summary.participants += 1;
    }
    out.finish()
}

fn messages(
    db: &Connection,
    folder: &Path,
    contacts: &Contacts,
    context: &QueryContext,
    chats: &HashMap<i32, String>,
    summary: &mut Summary,
) -> Result<HashSet<String>> {
    summary.source_rows = db.query_row(
        "SELECT COUNT(DISTINCT guid) FROM message WHERE date >= ?1 AND date <= ?2",
        [
            context.start.unwrap_or(i64::MIN),
            context.end.unwrap_or(i64::MAX),
        ],
        |row| row.get::<_, i64>(0),
    )? as u64;

    let mut handles: HashMap<i32, String> = HashMap::new();
    let mut statement = db.prepare("SELECT ROWID, id FROM handle")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        handles.insert(row.get(0)?, row.get(1)?);
    }

    let mut out = Output::create(folder, "messages")?;
    let mut reactions = Output::create(folder, "reactions")?;
    // The query repeats a message that belongs to more than one chat.
    let mut seen = HashSet::new();
    let (mut earliest, mut latest) = (i64::MAX, i64::MIN);

    let capabilities = Capabilities::determine(db)?;
    let mut statement = Message::stream_rows(db, &capabilities, context)?;
    for message in Message::rows(&mut statement, [])? {
        let message = match message {
            Ok(message) => message,
            Err(why) => {
                eprintln!("warning: a message could not be read: {why}");
                summary.unreadable += 1;
                continue;
            }
        };
        if !seen.insert(message.guid.clone()) {
            continue;
        }

        let sender = message
            .handle_id
            .filter(|_| !message.is_from_me)
            .and_then(|id| handles.get(&id));
        let sender_name = sender.and_then(|address| contacts.name(address));
        let conversation = message.chat_rowid().and_then(|id| chats.get(&id));

        if message.date > 0 {
            earliest = earliest.min(message.date);
            latest = latest.max(message.date);
        }

        if let Variant::Tapback(part, action, tapback) = message.variant() {
            reactions.row(&json!({
                "reaction_id": message.guid,
                "message_id": message.clean_associated_guid().map(|(_, guid)| guid),
                "message_part": part,
                "conversation_id": conversation,
                "is_from_me": message.is_from_me,
                "sender": sender,
                "sender_name": sender_name,
                "reaction": tapback.to_string(),
                "is_removed": action == TapbackAction::Removed,
                "reacted_at": time(message.date),
            }))?;
            summary.reactions += 1;
            continue;
        }

        let mut history = Vec::new();
        if let Some(edited) = &message.edited_parts {
            for (part, item) in edited.parts.iter().enumerate() {
                for event in &item.edit_history {
                    history.push(json!({
                        "part": part,
                        "edited_at": time(event.date),
                        "text": event.text,
                    }));
                }
            }
        }

        out.row(&json!({
            "message_id": message.guid,
            "conversation_id": conversation,
            "is_from_me": message.is_from_me,
            "sender": sender,
            "sender_name": sender_name,
            "sent_at": time(message.date),
            "delivered_at": time(message.date_delivered),
            "read_at": time(message.date_read),
            "text": text(&message),
            "subject": message.subject,
            "service": message.service().to_string(),
            "kind": kind(&message),
            "app_id": message.balloon_bundle_id,
            "reply_to_message_id": message.thread_originator_guid,
            "attachment_count": message.num_attachments,
            "is_edited": message.edited_parts.as_ref().is_some_and(|edited| {
                edited.parts.iter().any(|part| part.status == EditStatus::Edited)
            }),
            "is_unsent": message.is_fully_unsent(),
            "in_recently_deleted": message.is_deleted(),
            "edited_at": time(message.date_edited),
            "edit_history": history,
        }))?;
        summary.messages += 1;
    }
    out.finish()?;
    reactions.finish()?;

    summary.earliest = time(earliest).filter(|_| earliest != i64::MAX);
    summary.latest = time(latest).filter(|_| latest != i64::MIN);
    Ok(seen)
}

fn attachments(
    db: &Connection,
    home: &Path,
    folder: &Path,
    only: Option<&HashSet<String>>,
    summary: &mut Summary,
) -> Result<()> {
    let mut out = Output::create(folder, "attachments")?;
    let mut statement = db.prepare(
        "SELECT DISTINCT a.guid, m.guid, a.transfer_name, a.filename, a.mime_type,
                a.total_bytes, a.is_sticker
         FROM message_attachment_join j
         JOIN attachment a ON a.ROWID = j.attachment_id
         JOIN message m ON m.ROWID = j.message_id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let message: String = row.get(1)?;
        if only.is_some_and(|kept| !kept.contains(&message)) {
            continue;
        }
        let path: Option<String> = row.get(3)?;
        out.row(&json!({
            "attachment_id": row.get::<_, String>(0)?,
            "message_id": message,
            "filename": row.get::<_, Option<String>>(2)?,
            "is_downloaded": path.as_deref().and_then(|x| is_downloaded(home, x)),
            "mac_path": path,
            "mime_type": row.get::<_, Option<String>>(4)?,
            "size_bytes": row.get::<_, Option<i64>>(5)?,
            "is_sticker": row.get::<_, Option<bool>>(6)?.unwrap_or(false),
        }))?;
        summary.attachments += 1;
    }
    out.finish()
}

/// `None` when macOS will not let this app look at the file.
fn is_downloaded(home: &Path, path: &str) -> Option<bool> {
    let file = match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => path.into(),
    };
    match std::fs::metadata(file) {
        Ok(file) => Some(file.is_file()),
        Err(why) if why.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// UTC time, or `None` when Messages recorded no time.
fn time(stamp: i64) -> Option<String> {
    if stamp <= 0 {
        return None;
    }
    to_utc(stamp)
        .ok()
        .map(|x| x.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// Body text without the placeholder characters that mark attachments. For an
/// edited message with no stored text, use the latest version of each part.
fn text(message: &Message) -> Option<String> {
    let body = message.text.clone().filter(|x| !x.is_empty()).or_else(|| {
        let edited = message.edited_parts.as_ref()?;
        let parts: Vec<&str> = edited
            .parts
            .iter()
            .filter(|part| part.status != EditStatus::Unsent)
            .filter_map(|part| Some(part.edit_history.last()?.text.as_str()))
            .collect();
        Some(parts.join("\n"))
    })?;
    let clean = body.replace(['\u{FFFC}', '\u{FFFD}'], "");
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

fn kind(message: &Message) -> &'static str {
    match message.get_announcement() {
        Some(Announcement::GroupAction(_)) => return "group_change",
        Some(Announcement::FullyUnsent) => return "unsent",
        Some(Announcement::AudioMessageKept) => return "audio_kept",
        None => {}
    }
    match message.variant() {
        Variant::Normal | Variant::Edited => "message",
        Variant::App(CustomBalloon::URL) => "link",
        Variant::App(CustomBalloon::ApplePay) => "apple_pay",
        Variant::App(CustomBalloon::Polls) => "poll",
        Variant::App(_) => "app",
        Variant::Vote => "poll_vote",
        Variant::PollUpdate => "poll_update",
        Variant::SharePlay => "shareplay",
        Variant::Tapback(..) => "reaction",
        Variant::Unknown(_) => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400 * 1_000_000_000;

    fn guid(n: i64) -> String {
        format!("{n:08}-0000-0000-0000-000000000000")
    }

    fn database(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(include_str!("../tests/schema.sql"))
            .unwrap();
        let insert = |n: i64,
                      text: Option<&str>,
                      extra: &str,
                      value: &dyn imessage_database::rusqlite::ToSql| {
            db.execute(
                &format!(
                    "INSERT INTO message (ROWID, guid, text, service, handle_id, date, {extra})
                     VALUES (?1, ?2, ?3, 'iMessage', 1, ?4, ?5)"
                ),
                (n, guid(n), text, 9_000 * DAY + n * DAY, value),
            )
            .unwrap();
        };
        insert(1, Some("snow \u{2603} \"quoted\"\nline"), "is_from_me", &0);
        insert(2, Some("mine"), "is_from_me", &1);
        insert(
            3,
            Some("Loved \u{201c}mine\u{201d}"),
            "associated_message_guid",
            &format!("p:0/{}", guid(2)),
        );
        db.execute(
            "UPDATE message SET associated_message_type = 2000 WHERE ROWID = 3",
            [],
        )
        .unwrap();
        insert(4, Some("\u{FFFC}photo"), "is_from_me", &0);
        insert(5, Some("deleted"), "is_from_me", &0);
        insert(6, Some("a reply"), "thread_originator_guid", &guid(4));
        insert(7, Some("in no chat"), "is_from_me", &0);
        db.execute_batch(
            "INSERT INTO chat_message_join VALUES (1,1),(1,2),(1,3),(1,4),(2,4),(2,6);
             INSERT INTO chat_recoverable_message_join VALUES (1,5);",
        )
        .unwrap();
    }

    fn extract(context: &QueryContext) -> (Summary, HashMap<String, Value>, String) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("chat.db");
        database(&path);
        let summary = run(
            &path,
            folder.path(),
            folder.path(),
            &Contacts::default(),
            context,
        )
        .unwrap();
        let read = |table: &str| {
            std::fs::read_to_string(folder.path().join(format!("{table}.ndjson"))).unwrap()
        };
        let messages = read("messages")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|row| (row["message_id"].as_str().unwrap().to_string(), row))
            .collect();
        (summary, messages, read("reactions"))
    }

    #[test]
    fn reads_messages_reactions_and_attachments() {
        let (summary, messages, reactions) = extract(&QueryContext::default());
        assert_eq!((summary.messages, summary.reactions), (6, 1));
        assert_eq!(
            (
                summary.conversations,
                summary.participants,
                summary.attachments
            ),
            (2, 3, 1)
        );

        let first = &messages[&guid(1)];
        assert_eq!(first["text"], "snow \u{2603} \"quoted\"\nline");
        assert_eq!(first["sender"], "+15551234567");
        assert_eq!(first["conversation_id"], "any;-;+15551234567");
        assert_eq!(first["read_at"], Value::Null);
        assert_eq!(messages[&guid(2)]["sender"], Value::Null);
        assert_eq!(messages[&guid(4)]["text"], "photo");
        assert_eq!(messages[&guid(4)]["attachment_count"], 1);
        assert_eq!(messages[&guid(5)]["in_recently_deleted"], true);
        assert_eq!(messages[&guid(6)]["reply_to_message_id"], guid(4));
        assert_eq!(messages[&guid(7)]["conversation_id"], Value::Null);

        let reaction: Value = serde_json::from_str(&reactions).unwrap();
        assert_eq!(reaction["reaction"], "Loved");
        assert_eq!(reaction["message_id"], guid(2));
    }

    #[test]
    fn attachment_paths_use_the_owners_home() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("x.heic"), "x").unwrap();
        assert_eq!(is_downloaded(home.path(), "~/x.heic"), Some(true));
        assert_eq!(is_downloaded(home.path(), "~/y.heic"), Some(false));
    }

    #[test]
    fn date_range_limits_messages_and_attachments() {
        let context = QueryContext {
            end: Some(9_003 * DAY),
            ..Default::default()
        };
        let (summary, messages, _) = extract(&context);
        assert_eq!(messages.len(), 2);
        assert_eq!(summary.attachments, 0);
    }
}
