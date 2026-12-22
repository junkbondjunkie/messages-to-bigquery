mod auth;
mod bigquery;
mod contacts;
mod extract;
mod schema;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Parser;
use imessage_database::util::{dirs::default_db_path, query_context::QueryContext};

/// Load this Mac's Messages history into BigQuery.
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
    /// Messages database. Defaults to ~/Library/Messages/chat.db
    #[arg(long)]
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
    let home = std::env::home_dir().context("no home folder")?;
    let db = match args.db {
        Some(path) => path,
        None => default_db_path().context("no home folder")?,
    };

    let mut context = QueryContext::default();
    let utc = imessage_database::util::dates::to_utc(0)?.timezone();
    if let Some(since) = &args.since {
        context.set_start(since, &utc)?;
    }
    if let Some(until) = &args.until {
        context.set_end(until, &utc)?;
    }

    let (contacts, problems) = contacts::Contacts::load(&home);
    for problem in &problems {
        eprintln!("warning: contact names may be missing: {problem}");
    }
    // Loading now would replace the names already in BigQuery with blanks.
    if !problems.is_empty() && !args.check && !args.allow_missing_names {
        bail!("Contacts could not be read. Use --allow-missing-names to load without names");
    }

    // Private to this user, and deleted when the program ends.
    let folder = tempfile::tempdir()?;
    let summary = extract::run(&db, folder.path(), &contacts, &context)?;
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

    let project = args.project.context("--project is required")?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let token = match &args.credentials {
        Some(path) => auth::token(&agent, path)?,
        None => std::env::var("BIGQUERY_ACCESS_TOKEN")
            .context("pass --credentials, or set BIGQUERY_ACCESS_TOKEN")?,
    };
    let bq = bigquery::BigQuery::connect(agent, token, project, args.dataset)?;

    // Stage every table before changing any final table.
    for table in &schema::TABLES {
        let file = folder.path().join(format!("{}.ndjson", table.name));
        bq.load(&staging(table.name), table.load_schema(), &file)?;
    }
    let full_load = !context.has_filters();
    for table in &schema::TABLES {
        bq.query(&table.create_sql(&bq.dataset))
            .with_context(|| format!("creating {}", table.name))?;
        bq.query(&table.merge_sql(&bq.dataset, &staging(table.name), full_load))
            .with_context(|| format!("merging {}", table.name))?;
        bq.delete_table(&staging(table.name))?;
    }

    if full_load {
        let mut mismatched = false;
        for table in &schema::TABLES {
            let row = bq.query(&format!(
                "SELECT COUNT(*) FROM `{}.{}` WHERE on_mac",
                bq.dataset, table.name
            ))?;
            let stored: u64 = row
                .first()
                .and_then(Option::as_deref)
                .context("BigQuery returned no count")?
                .parse()?;
            println!("{}: {stored} in BigQuery", table.name);
            mismatched |= stored != summary.rows(table.name);
        }
        if mismatched {
            bail!("BigQuery's counts do not match the Mac's");
        }
    }
    println!("done");
    Ok(())
}

fn staging(table: &str) -> String {
    format!("_staging_{table}")
}
