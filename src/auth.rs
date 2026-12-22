//! Access tokens from a Google credentials file: either a service account key
//! or the file `gcloud auth application-default login` writes.

use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Deserialize;
use serde_json::{Value, json};

const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Credentials {
    ServiceAccount {
        client_email: String,
        private_key: String,
    },
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
}

pub fn token(agent: &ureq::Agent, path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading Google credentials at {}", path.display()))?;
    let credentials: Credentials = serde_json::from_str(&raw)
        .context("the credentials file is not a service account key or a gcloud sign-in")?;

    let form = match credentials {
        Credentials::ServiceAccount {
            client_email,
            private_key,
        } => {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let claims = json!({
                "iss": client_email, "scope": SCOPE, "aud": TOKEN_URL,
                "iat": now, "exp": now + 3600,
            });
            let assertion = jsonwebtoken::encode(
                &Header::new(Algorithm::RS256),
                &claims,
                &EncodingKey::from_rsa_pem(private_key.as_bytes())?,
            )?;
            vec![
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:jwt-bearer".to_string(),
                ),
                ("assertion", assertion),
            ]
        }
        Credentials::AuthorizedUser {
            client_id,
            client_secret,
            refresh_token,
        } => vec![
            ("grant_type", "refresh_token".to_string()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("refresh_token", refresh_token),
        ],
    };

    let mut response = agent.post(TOKEN_URL).send_form(form)?;
    let status = response.status();
    let body: Value = response.body_mut().read_json()?;
    match body["access_token"].as_str() {
        Some(token) => Ok(token.to_string()),
        None => bail!(
            "Google sign-in failed ({status}): {}",
            body["error_description"]
        ),
    }
}
