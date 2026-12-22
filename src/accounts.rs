//! The Mac users whose messages are loaded.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use nix::unistd::{Uid, User};

#[derive(Debug, PartialEq)]
pub struct Account {
    /// The Mac account name, stored in every row.
    pub name: String,
    pub home: PathBuf,
    pub uid: u32,
}

/// Look up each named user, or the current user when none is named.
pub fn resolve(names: &[String]) -> Result<Vec<Account>> {
    if names.is_empty() {
        let user = User::from_uid(Uid::effective())?.context("the current user is unknown")?;
        if user.uid.is_root() {
            bail!("running as root, so name the users to load with --user");
        }
        return Ok(vec![account(user)?]);
    }
    let mut accounts: Vec<Account> = Vec::new();
    for name in names {
        let user = User::from_name(name)?.with_context(|| format!("no Mac user named {name}"))?;
        let account = account(user)?;
        if !accounts.contains(&account) {
            accounts.push(account);
        }
    }
    Ok(accounts)
}

fn account(user: User) -> Result<Account> {
    // The name goes into SQL.
    let plain = |x: char| x.is_ascii_alphanumeric() || matches!(x, '.' | '_' | '-');
    if user.name.is_empty() || !user.name.chars().all(plain) {
        bail!("the user name {:?} has unsupported characters", user.name);
    }
    Ok(Account {
        name: user.name,
        home: user.dir,
        uid: user.uid.as_raw(),
    })
}

impl Account {
    pub fn messages_db(&self) -> PathBuf {
        self.home.join("Library/Messages/chat.db")
    }

    /// Refuse a file that belongs to someone else. Root can read everything, so
    /// a link in one user's folder could otherwise load another user's messages
    /// under the wrong name. A missing file is left for the caller to report.
    pub fn check_owns(&self, path: &Path) -> Result<()> {
        if let Ok(file) = fs::metadata(path)
            && file.uid() != self.uid
        {
            bail!("{} does not belong to {}", path.display(), self.name);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_users_are_loaded_once() {
        let names = ["root".to_string(), "root".to_string()];
        assert_eq!(resolve(&names).unwrap().len(), 1);
    }

    #[test]
    fn unknown_user_is_an_error() {
        assert!(resolve(&["no-such-user-here".to_string()]).is_err());
    }

    #[test]
    fn refuses_a_link_to_another_users_file() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("theirs");
        let link = folder.path().join("link");
        fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let owner = fs::metadata(&file).unwrap().uid();
        let account = |uid| Account {
            name: "ada".to_string(),
            home: folder.path().to_path_buf(),
            uid,
        };
        assert!(account(owner).check_owns(&link).is_ok());
        assert!(account(owner + 1).check_owns(&link).is_err());
    }
}
