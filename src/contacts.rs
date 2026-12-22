//! Names from the Mac's Contacts databases, keyed by phone number or email.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use imessage_database::{rusqlite::Connection, tables::table::get_connection};

use crate::accounts::Account;

#[derive(Default)]
pub struct Contacts {
    /// `None` marks a key that belongs to people with different names.
    names: HashMap<String, Option<String>>,
}

impl Contacts {
    /// Read every Contacts database in the user's home folder. Returns the index and any
    /// problems, because missing contacts should not stop a load.
    pub fn load(account: &Account) -> (Self, Vec<String>) {
        let mut contacts = Self::default();
        let mut problems = Vec::new();
        let paths = database_paths(&account.home);
        if paths.is_empty() {
            problems.push("no Contacts database could be found".to_string());
        }
        for path in paths {
            let result = account
                .check_owns(&path)
                .and_then(|()| Ok(get_connection(&path)?))
                .and_then(|db| contacts.add(&db).map_err(anyhow::Error::from));
            if let Err(why) = result {
                problems.push(format!("{}: {why}", path.display()));
            }
        }
        (contacts, problems)
    }

    pub fn len(&self) -> usize {
        self.names.values().flatten().count()
    }

    pub fn name(&self, address: &str) -> Option<&str> {
        self.names.get(&key(address)?)?.as_deref()
    }

    fn add(&mut self, db: &Connection) -> imessage_database::rusqlite::Result<()> {
        for (table, column) in [
            ("ZABCDPHONENUMBER", "ZFULLNUMBER"),
            ("ZABCDEMAILADDRESS", "ZADDRESS"),
        ] {
            let mut statement = db.prepare(&format!(
                "SELECT a.{column}, r.ZFIRSTNAME, r.ZLASTNAME, r.ZORGANIZATION
                 FROM {table} a JOIN ZABCDRECORD r ON r.Z_PK = a.ZOWNER
                 WHERE a.{column} IS NOT NULL"
            ))?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let address: String = row.get(0)?;
                let parts: [Option<String>; 2] = [row.get(1)?, row.get(2)?];
                let person = parts
                    .iter()
                    .flatten()
                    .map(|part| part.trim())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let name = if person.is_empty() {
                    row.get::<_, Option<String>>(3)?.unwrap_or_default()
                } else {
                    person
                };
                self.insert(&address, name.trim());
            }
        }
        Ok(())
    }

    fn insert(&mut self, address: &str, name: &str) {
        let Some(key) = key(address).filter(|_| !name.is_empty()) else {
            return;
        };
        self.names
            .entry(key)
            .and_modify(|current| {
                if current
                    .as_deref()
                    .is_some_and(|x| !x.eq_ignore_ascii_case(name))
                {
                    *current = None;
                }
            })
            .or_insert_with(|| Some(name.to_string()));
    }
}

/// Emails match case-insensitively. Phone numbers match on their last ten
/// digits, so "+1 (555) 123-4567" and "5551234567" are the same person.
fn key(address: &str) -> Option<String> {
    let address = address.trim().trim_matches(['<', '>']);
    if address.starts_with("urn:") {
        return None;
    }
    if address.contains('@') {
        return Some(address.to_lowercase());
    }
    let digits: String = address.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return None;
    }
    Some(digits[digits.len().saturating_sub(10)..].to_string())
}

fn database_paths(home: &Path) -> Vec<PathBuf> {
    let root = home.join("Library/Application Support/AddressBook");
    let mut folders = vec![root.clone()];
    if let Ok(sources) = std::fs::read_dir(root.join("Sources")) {
        folders.extend(sources.flatten().map(|entry| entry.path()));
    }
    folders
        .into_iter()
        .map(|folder| folder.join("AddressBook-v22.abcddb"))
        .filter(|path| path.is_file())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_phone_formats_and_email_case() {
        let mut contacts = Contacts::default();
        contacts.insert("(555) 123-4567", "Ada Example");
        contacts.insert("<Ada@Example.com>", "Ada Example");
        assert_eq!(contacts.name("+15551234567"), Some("Ada Example"));
        assert_eq!(contacts.name("ada@example.com"), Some("Ada Example"));
        assert_eq!(contacts.name("22395"), None);
    }

    #[test]
    fn shared_address_with_different_names_has_no_name() {
        let mut contacts = Contacts::default();
        contacts.insert("5551234567", "Ada Example");
        contacts.insert("5551234567", "Bo Example");
        contacts.insert("5551234567", "Ada Example");
        assert_eq!(contacts.name("5551234567"), None);
    }
}
