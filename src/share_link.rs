use chrono::{Duration, Utc};
use thiserror::Error;

use crate::db::{self, ShareLinkEntry};

pub struct ShareLinkService {
    default_ttl_hours: i64,
}

impl ShareLinkService {
    pub fn from_env() -> Self {
        let default_ttl_hours = std::env::var("CLIPTUBE_SHARE_LINK_TTL_HOURS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|hours| *hours > 0)
            .unwrap_or(72);
        Self { default_ttl_hours }
    }

    pub fn create_link(
        &self,
        conn: &rusqlite::Connection,
        video_id: &str,
        share_text: &str,
    ) -> Result<ShareLinkEntry, ShareLinkError> {
        if video_id.trim().is_empty() {
            return Err(ShareLinkError::Validation(
                "video_id no puede estar vacío".to_string(),
            ));
        }
        if share_text.trim().is_empty() {
            return Err(ShareLinkError::Validation(
                "share_text no puede estar vacío".to_string(),
            ));
        }

        let token = generate_token()?;
        let created_at = Utc::now();
        let expires_at = created_at + Duration::hours(self.default_ttl_hours);
        let entry = ShareLinkEntry {
            token,
            video_id: video_id.to_string(),
            share_text: share_text.to_string(),
            expires_at: Some(expires_at.to_rfc3339()),
            revoked: false,
            created_at: created_at.to_rfc3339(),
        };

        db::save_share_link(conn, &entry)?;
        Ok(entry)
    }

    pub fn resolve_link(
        &self,
        conn: &rusqlite::Connection,
        token: &str,
    ) -> Result<ShareLinkEntry, ShareLinkError> {
        let entry = db::load_share_link_by_token(conn, token)?
            .ok_or_else(|| ShareLinkError::NotFound(token.to_string()))?;
        if entry.revoked {
            return Err(ShareLinkError::Revoked(token.to_string()));
        }
        if let Some(expires_at) = &entry.expires_at
            && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(expires_at)
            && Utc::now() > dt.with_timezone(&Utc)
        {
            return Err(ShareLinkError::Expired(token.to_string()));
        }
        Ok(entry)
    }

    pub fn revoke_link(
        &self,
        conn: &rusqlite::Connection,
        token: &str,
    ) -> Result<bool, ShareLinkError> {
        Ok(db::revoke_share_link(conn, token)?)
    }
}

fn generate_token() -> Result<String, ShareLinkError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| ShareLinkError::Crypto(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Debug, Error)]
pub enum ShareLinkError {
    #[error("{0}")]
    Validation(String),
    #[error("Link no encontrado: {0}")]
    NotFound(String),
    #[error("Link expirado: {0}")]
    Expired(String),
    #[error("Link revocado: {0}")]
    Revoked(String),
    #[error("Error generando token criptográfico: {0}")]
    Crypto(String),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup_share_links_schema(conn: &Connection) {
        conn.execute(
            "CREATE TABLE share_links (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                token TEXT NOT NULL UNIQUE,
                video_id TEXT NOT NULL,
                share_text TEXT NOT NULL,
                expires_at TEXT,
                revoked INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            )",
            [],
        )
        .expect("schema");
    }

    #[test]
    fn generated_tokens_are_32_hex_and_pairwise_distinct() {
        let hex_re = regex::Regex::new(r"^[0-9a-f]{32}$").expect("regex");
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let token = generate_token().expect("token generation");
            assert!(
                hex_re.is_match(&token),
                "token must match ^[0-9a-f]{{32}}$: {token}"
            );
            assert!(seen.insert(token), "duplicate token generated");
        }
    }

    #[test]
    fn legacy_16_hex_token_still_resolves() {
        let conn = Connection::open_in_memory().expect("memory db");
        setup_share_links_schema(&conn);
        let legacy = ShareLinkEntry {
            token: "a1b2c3d4e5f60718".to_string(),
            video_id: "dQw4w9WgXcQ".to_string(),
            share_text: "texto legado".to_string(),
            expires_at: None,
            revoked: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };
        db::save_share_link(&conn, &legacy).expect("save");
        let service = ShareLinkService::from_env();
        let resolved = service.resolve_link(&conn, &legacy.token).expect("resolve");
        assert_eq!(resolved.token, legacy.token);
        assert_eq!(resolved.share_text, "texto legado");
    }
}
