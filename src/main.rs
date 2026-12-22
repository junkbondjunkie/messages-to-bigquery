//! Loads the Mac Messages database into BigQuery. This program decodes the
//! database. The Python script built into it does the rest, and runs this
//! program again as `decode` to get the rows.
//!
//! macOS gives file access to the program that launchd starts, and to what that
//! program runs. Starting here means the access goes to this app and not to
//! Python, and building the script in means it can't be changed separately.

mod extract;

use std::{
    env,
    error::Error,
    io::{Write, stdout},
    path::Path,
    process::{Command, Stdio, exit},
};

const SCRIPT: &str = include_str!("messages_to_bigquery.py");
/// The only settings passed on, so nothing else can redirect Python.
const KEPT: [&str; 5] = [
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
];

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, db, home] = &args[..]
        && command == "decode"
    {
        return extract::run(Path::new(db), Path::new(home), stdout().lock());
    }

    let mut python = Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-B", "-"]) // Python's own library only, and the script from stdin
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("MESSAGES_DECODER", env::current_exe()?)
        .envs(KEPT.iter().filter_map(|x| Some((x, env::var_os(x)?))))
        .stdin(Stdio::piped())
        .spawn()?;
    python
        .stdin
        .take()
        .ok_or("Python has no input")?
        .write_all(SCRIPT.as_bytes())?;
    exit(python.wait()?.code().unwrap_or(1));
}
