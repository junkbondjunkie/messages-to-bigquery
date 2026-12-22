//! Reads the Messages database and writes one line of JSON per row, as
//! `["table", {row}]`. The database is opened read-only and read in a single
//! transaction, so all tables describe the same moment. The last line is
//! `["done", {counts}]`, and is only written if every message was read.

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    io::{BufWriter, ErrorKind, Write},
    path::Path,
};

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

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Output<W: Write>(BufWriter<W>);

impl<W: Write> Output<W> {
    fn row(&mut self, table: &str, row: Value) -> Result<()> {
        serde_json::to_writer(&mut self.0, &(table, row))?;
        self.0.write_all(b"\n")?;
        Ok(())
    }
}

pub fn run(db_path: &Path, home: &Path, out: impl Write) -> Result<()> {
    let db = get_connection(db_path)?;
    db.execute_batch("BEGIN")?;

    let mut out = Output(BufWriter::new(out));
    let chats = conversations(&db, &mut out)?;
    participants(&db, &mut out)?;
    let unreadable = messages(&db, &chats, &mut out)?;
    attachments(&db, home, &mut out)?;
    out.row("done", json!({"unreadable": unreadable}))?;
    out.0.flush()?;
    Ok(())
}

fn conversations(db: &Connection, out: &mut Output<impl Write>) -> Result<HashMap<i32, String>> {
    let mut ids = HashMap::new();
    let mut statement = db.prepare(
        "SELECT ROWID, guid, chat_identifier, display_name, style, service_name FROM chat",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let guid: String = row.get(1)?;
        let name: Option<String> = row.get(3)?;
        out.row(
            "conversations",
            json!({
                "conversation_id": guid,
                "identifier": row.get::<_, Option<String>>(2)?,
                "group_name": name.filter(|x| !x.is_empty()),
                // Messages stores 43 for a group and 45 for a one-to-one chat.
                "is_group": row.get::<_, Option<i64>>(4)? == Some(43),
                "service": row.get::<_, Option<String>>(5)?,
            }),
        )?;
        ids.insert(row.get(0)?, guid);
    }
    Ok(ids)
}

fn participants(db: &Connection, out: &mut Output<impl Write>) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT DISTINCT c.guid, h.id FROM chat_handle_join j
         JOIN chat c ON c.ROWID = j.chat_id
         JOIN handle h ON h.ROWID = j.handle_id",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        out.row(
            "participants",
            json!({
                "conversation_id": row.get::<_, String>(0)?,
                "address": row.get::<_, String>(1)?,
            }),
        )?;
    }
    Ok(())
}

fn messages(
    db: &Connection,
    chats: &HashMap<i32, String>,
    out: &mut Output<impl Write>,
) -> Result<i64> {
    let mut handles: HashMap<i32, String> = HashMap::new();
    let mut statement = db.prepare("SELECT ROWID, id FROM handle")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        handles.insert(row.get(0)?, row.get(1)?);
    }

    // The query repeats a message that belongs to more than one chat.
    let mut seen = HashSet::new();
    let mut unreadable = 0;

    let context = QueryContext::default();
    let capabilities = Capabilities::determine(db)?;
    let mut statement = Message::stream_rows(db, &capabilities, &context)?;
    for message in Message::rows(&mut statement, [])? {
        let message = match message {
            Ok(message) => message,
            Err(why) => {
                eprintln!("warning: a message could not be read: {why}");
                unreadable += 1;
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
        let conversation = message.chat_rowid().and_then(|id| chats.get(&id));

        if let Variant::Tapback(part, action, tapback) = message.variant() {
            out.row(
                "reactions",
                json!({
                    "reaction_id": message.guid,
                    "message_id": message.clean_associated_guid().map(|(_, guid)| guid),
                    "message_part": part,
                    "conversation_id": conversation,
                    "is_from_me": message.is_from_me,
                    "sender": sender,
                    "reaction": tapback.to_string(),
                    "is_removed": action == TapbackAction::Removed,
                    "reacted_at": time(message.date),
                }),
            )?;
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

        out.row(
            "messages",
            json!({
                "message_id": message.guid,
                "conversation_id": conversation,
                "is_from_me": message.is_from_me,
                "sender": sender,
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
            }),
        )?;
    }

    // Leaves out a message with no usable date, so that one stops the load.
    let source: i64 = db.query_row(
        "SELECT COUNT(DISTINCT guid) FROM message WHERE date >= ?1 AND date <= ?2",
        [i64::MIN, i64::MAX],
        |row| row.get(0),
    )?;
    if source != seen.len() as i64 + unreadable {
        return Err(format!("read {} of {source} messages", seen.len()).into());
    }
    Ok(unreadable)
}

fn attachments(db: &Connection, home: &Path, out: &mut Output<impl Write>) -> Result<()> {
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
        let path: Option<String> = row.get(3)?;
        out.row(
            "attachments",
            json!({
                "attachment_id": row.get::<_, String>(0)?,
                "message_id": message,
                "filename": row.get::<_, Option<String>>(2)?,
                "is_downloaded": path.as_deref().and_then(|x| is_downloaded(home, x)),
                "mac_path": path,
                "mime_type": row.get::<_, Option<String>>(4)?,
                "size_bytes": row.get::<_, Option<i64>>(5)?,
                "is_sticker": row.get::<_, Option<bool>>(6)?.unwrap_or(false),
            }),
        )?;
    }
    Ok(())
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
