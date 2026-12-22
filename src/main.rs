mod accounts;
mod auth;
mod bigquery;
mod contacts;
mod extract;
mod schema;

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use imessage_database::util::query_context::QueryContext;

use accounts::Account;

/// Load Messages history from one or more users of this Mac into BigQuery.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Google Cloud project ID
    #[arg(long, required_unless_present = "check")]
    project: Option<String>,
    /// BigQuery dataset, which must already exist
    #[arg(long, default_value = "message_tables")]
    dataset: String,
    /// Service account key, or a gcloud application-default credentials file.
    /// Without it, the BIGQUERY_ACCESS_TOKEN environment variable is used
    #[arg(long)]
    credentials: Option<PathBuf>,
    /// Mac user to load, by account name. Repeat it for each user. Reading other
    /// users' messages needs root. Defaults to the current user
    #[arg(long = "user", value_name = "NAME")]
    users: Vec<String>,
    /// Messages database, instead of ~/Library/Messages/chat.db
    #[arg(long, conflicts_with = "users")]
    db: Option<PathBuf>,
    /// Only messages sent on or after this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    since: Option<String>,
    /// Only messages sent before this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    until: Option<String>,
    /// Read and parse everything, print counts, and upload nothing
    #[arg(long)]
    check: bool,
    /// Load even if Contacts cannot be read, leaving names blank
    #[arg(long)]
    allow_missing_names: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let accounts = accounts::resolve(&args.users)?;

    let mut context = QueryContext::default();
    let utc = imessage_database::util::dates::to_utc(0)?.timezone();
    if let Some(since) = &args.since {
        context.set_start(since, &utc)?;
    }
    if let Some(until) = &args.until {
        context.set_end(until, &utc)?;
    }

    // One user's problem must not stop the others.
    let mut failed = Vec::new();
    for account in &accounts {
        println!("== {} ==", account.name);
        if let Err(why) = sync(&args, account, &context) {
            eprintln!("error: {}: {why:#}", account.name);
            failed.push(account.name.as_str());
        }
    }
    if !failed.is_empty() {
        bail!(
            "{} of {} users failed: {}",
            failed.len(),
            accounts.len(),
            failed.join(", ")
        );
    }
    println!("done");
    Ok(())
}

/// Read one user's messages and load them.
fn sync(args: &Args, account: &Account, context: &QueryContext) -> Result<()> {
    let db = match &args.db {
        Some(path) => path.clone(),
        None => {
            let path = account.messages_db();
            account.check_owns(&path)?;
            path
        }
    };
    let (contacts, problems) = contacts::Contacts::load(account);
    for problem in &problems {
        eprintln!("warning: contact names may be missing: {problem}");
    }
    // Loading now would replace the names already in BigQuery with blanks.
    if !problems.is_empty() && !args.check && !args.allow_missing_names {
        bail!("Contacts could not be read. Use --allow-missing-names to load without names");
    }

    // Private to the user running this, and deleted when this user is done.
    let folder = tempfile::tempdir()?;
    let summary = extract::run(&db, &account.home, folder.path(), &contacts, context)?;
    println!("contact addresses with a name: {}", contacts.len());
    for table in &schema::TABLES {
        println!("{}: {} read", table.name, summary.rows(table.name));
    }
    println!(
        "messages sent from {} to {}; {} unreadable",
        summary.earliest.as_deref().unwrap_or("-"),
        summary.latest.as_deref().unwrap_or("-"),
        summary.unreadable
    );
    if args.check {
        return Ok(());
    }

    let project = args.project.clone().context("--project is required")?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    // A token lasts an hour, so each user gets a new one.
    let token = match &args.credentials {
        Some(path) => auth::token(&agent, path)?,
        None => std::env::var("BIGQUERY_ACCESS_TOKEN")
            .context("pass --credentials, or set BIGQUERY_ACCESS_TOKEN")?,
    };
    let bq = bigquery::BigQuery::connect(agent, token, project, args.dataset.clone())?;

    // Rows without an account would be loaded a second time under this one.
    for table in &schema::TABLES {
        bq.query(&table.create_sql(&bq.dataset))
            .with_context(|| format!("creating {}", table.name))?;
        let unassigned = count(&bq, table.name, "account IS NULL").with_context(|| {
            format!(
                "checking {}. Tables from before the account column need sql/add_account.sql",
                table.name
            )
        })?;
        if unassigned > 0 {
            bail!(
                "{} has {unassigned} rows with no account. Run sql/add_account.sql first",
                table.name
            );
        }
    }

    let run = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staging = |table: &str| format!("_staging_{table}_{run}");
    let full_load = !context.has_filters();
    let loaded = load(&bq, folder.path(), account, full_load, &staging);
    for table in &schema::TABLES {
        if let Err(why) = bq.delete_table(&staging(table.name)) {
            eprintln!("warning: {} was not deleted: {why:#}", staging(table.name));
        }
    }
    loaded?;

    if full_load {
        let mut mismatched = false;
        for table in &schema::TABLES {
            let filter = format!("on_mac AND account = '{}'", account.name);
            let stored = count(&bq, table.name, &filter)?;
            println!("{}: {stored} in BigQuery", table.name);
            mismatched |= stored != summary.rows(table.name);
        }
        if mismatched {
            bail!("BigQuery's counts do not match the Mac's");
        }
    }
    Ok(())
}

/// Stage every table, then merge them all into the final tables.
fn load(
    bq: &bigquery::BigQuery,
    folder: &Path,
    account: &Account,
    full_load: bool,
    staging: &dyn Fn(&str) -> String,
) -> Result<()> {
    for table in &schema::TABLES {
        let name = staging(table.name);
        bq.query(&table.create_staging_sql(&bq.dataset, &name))
            .with_context(|| format!("creating {name}"))?;
        let file = folder.join(format!("{}.ndjson", table.name));
        bq.load(&name, table.load_schema(), &file)?;
    }
    for table in &schema::TABLES {
        let sql = table.merge_sql(&bq.dataset, &staging(table.name), &account.name, full_load);
        bq.query(&sql)
            .with_context(|| format!("merging {}", table.name))?;
    }
    Ok(())
}

fn count(bq: &bigquery::BigQuery, table: &str, filter: &str) -> Result<u64> {
    let row = bq.query(&format!(
        "SELECT COUNT(*) FROM `{}.{table}` WHERE {filter}",
        bq.dataset
    ))?;
    Ok(row
        .first()
        .and_then(Option::as_deref)
        .context("BigQuery returned no count")?
        .parse()?)
}
