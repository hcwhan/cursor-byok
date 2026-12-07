//! Persists the synced Antigravity catalog separately from manually editable models.
use super::{now_ms, Store};
use crate::{provider::acp::Catalog, Result};

impl Store {
    pub(crate) async fn acp_catalog(&self) -> Result<Option<Catalog>> {
        let json: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key='acp'")
                .fetch_optional(&self.pool)
                .await?;
        Ok(json.map(|s| serde_json::from_str(&s)).transpose()?)
    }

    pub(crate) async fn save_acp_catalog(&self, catalog: Option<&Catalog>) -> Result<()> {
        let _guard = self.writes.lock().await;
        if let Some(catalog) = catalog {
            sqlx::query("INSERT INTO service_settings(setting_key,value_json,updated_at_ms) VALUES ('acp',?,?) ON CONFLICT(setting_key) DO UPDATE SET value_json=excluded.value_json,updated_at_ms=excluded.updated_at_ms").bind(serde_json::to_string(catalog)?).bind(now_ms()).execute(&self.pool).await?;
        } else {
            sqlx::query("DELETE FROM service_settings WHERE setting_key='acp'")
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    /// The conversation→agy-session bindings the managed agent mode resumes
    /// from, keyed by Cursor conversation id.
    pub(crate) async fn acp_agent_sessions(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::provider::acp::StoredAgentSession>> {
        let json: Option<String> = sqlx::query_scalar(
            "SELECT value_json FROM service_settings WHERE setting_key='acp_agent_sessions'",
        )
        .fetch_optional(&self.pool)
        .await?;
        json.map(|json| {
            serde_json::from_str::<Vec<crate::provider::acp::StoredAgentSession>>(&json)
                .map(|sessions| {
                    sessions
                        .into_iter()
                        .map(|session| (session.conversation_id.clone(), session))
                        .collect()
                })
                .map_err(Into::into)
        })
        .unwrap_or_else(|| Ok(std::collections::HashMap::new()))
    }

    pub(crate) async fn save_acp_agent_sessions(
        &self,
        sessions: &std::collections::HashMap<String, crate::provider::acp::StoredAgentSession>,
    ) -> Result<()> {
        let mut sessions = sessions.values().cloned().collect::<Vec<_>>();
        sessions.sort_by(|a, b| a.conversation_id.cmp(&b.conversation_id));
        let _guard = self.writes.lock().await;
        sqlx::query("INSERT INTO service_settings(setting_key,value_json,updated_at_ms) VALUES ('acp_agent_sessions',?,?) ON CONFLICT(setting_key) DO UPDATE SET value_json=excluded.value_json,updated_at_ms=excluded.updated_at_ms").bind(serde_json::to_string(&sessions)?).bind(now_ms()).execute(&self.pool).await?;
        Ok(())
    }
}
