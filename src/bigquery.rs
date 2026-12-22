//! The few BigQuery REST calls the loader needs.

use std::{fs::File, path::Path, thread::sleep, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use ureq::{Body, http::Response};

const API: &str = "https://bigquery.googleapis.com";

pub struct BigQuery {
    pub agent: ureq::Agent,
    pub token: String,
    pub project: String,
    pub dataset: String,
    pub location: String,
}

impl BigQuery {
    pub fn connect(
        agent: ureq::Agent,
        token: String,
        project: String,
        dataset: String,
    ) -> Result<Self> {
        let mut client = Self {
            agent,
            token,
            project,
            dataset,
            location: String::new(),
        };
        let info = client.get(&format!("datasets/{}", client.dataset))?;
        client.location = info["location"]
            .as_str()
            .context("BigQuery did not report the dataset's location")?
            .to_string();
        Ok(client)
    }

    fn url(&self, path: &str) -> String {
        format!("{API}/bigquery/v2/projects/{}/{path}", self.project)
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    fn get(&self, path: &str) -> Result<Value> {
        read(
            self.agent
                .get(self.url(path))
                .header("Authorization", self.bearer())
                .call()?,
        )
    }

    /// Replace `table` with the rows in a newline-delimited JSON file.
    pub fn load(&self, table: &str, schema: Value, file: &Path) -> Result<()> {
        let config = json!({
            "jobReference": {"projectId": self.project, "location": self.location},
            "configuration": {"load": {
                "destinationTable": {
                    "projectId": self.project, "datasetId": self.dataset, "tableId": table,
                },
                "schema": schema,
                "sourceFormat": "NEWLINE_DELIMITED_JSON",
                "writeDisposition": "WRITE_TRUNCATE",
                "createDisposition": "CREATE_IF_NEEDED",
            }},
        });
        let start = self
            .agent
            .post(format!(
                "{API}/upload/bigquery/v2/projects/{}/jobs?uploadType=resumable",
                self.project
            ))
            .header("Authorization", self.bearer())
            .header("X-Upload-Content-Type", "application/octet-stream")
            .send_json(config)?;
        let session = start
            .headers()
            .get("location")
            .and_then(|x| x.to_str().ok())
            .map(str::to_string);
        let Some(session) = session else {
            read(start)?;
            bail!("BigQuery did not open an upload for {table}");
        };
        let job = read(
            self.agent
                .put(&session)
                .header("Authorization", self.bearer())
                .send(File::open(file)?)?,
        )?;
        self.wait(job).with_context(|| format!("loading {table}"))?;
        Ok(())
    }

    /// Run a statement and return its first row.
    pub fn query(&self, sql: &str) -> Result<Vec<Option<String>>> {
        let job = read(
            self.agent
                .post(self.url("jobs"))
                .header("Authorization", self.bearer())
                .send_json(json!({
                    "jobReference": {"projectId": self.project, "location": self.location},
                    "configuration": {"query": {"query": sql, "useLegacySql": false}},
                }))?,
        )?;
        let id = self.wait(job)?;
        let result = self.get(&format!(
            "queries/{id}?location={}&maxResults=1",
            self.location
        ))?;
        let cells = result["rows"][0]["f"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(cells
            .iter()
            .map(|cell| cell["v"].as_str().map(str::to_string))
            .collect())
    }

    pub fn delete_table(&self, table: &str) -> Result<()> {
        let response = self
            .agent
            .delete(self.url(&format!("datasets/{}/tables/{table}", self.dataset)))
            .header("Authorization", self.bearer())
            .call()?;
        if response.status() != 404 {
            read(response)?;
        }
        Ok(())
    }

    fn wait(&self, mut job: Value) -> Result<String> {
        let id = job["jobReference"]["jobId"]
            .as_str()
            .ok_or_else(|| anyhow!("BigQuery did not return a job"))?
            .to_string();
        let mut pause = 1;
        while job["status"]["state"] != "DONE" {
            sleep(Duration::from_secs(pause));
            pause = (pause * 2).min(15);
            job = self.get(&format!("jobs/{id}?location={}", self.location))?;
        }
        // Report reasons and row numbers only: BigQuery's messages can quote data.
        if !job["status"]["errorResult"].is_null() {
            bail!(
                "BigQuery job {id} failed: {}",
                job["status"]["errorResult"]["reason"]
            );
        }
        Ok(id)
    }
}

fn read(mut response: Response<Body>) -> Result<Value> {
    let status = response.status();
    let text = response.body_mut().read_to_string()?;
    let body: Value = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text)?
    };
    if !status.is_success() {
        bail!("BigQuery answered {status}: {}", body["error"]["message"]);
    }
    Ok(body)
}
