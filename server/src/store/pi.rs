//! Persists the Pi channel catalog independently from manually editable models.
use super::{now_ms, Store};
use crate::{provider::pi::types::PiCatalog, Result};

impl Store {
    pub(crate) async fn pi_catalog(&self) -> Result<Option<PiCatalog>> {
        let json: Option<String> =
            sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key='pi'")
                .fetch_optional(&self.pool)
                .await?;
        Ok(json.map(|value| serde_json::from_str(&value)).transpose()?)
    }

    pub(crate) async fn save_pi_catalog(&self, catalog: Option<&PiCatalog>) -> Result<()> {
        let _guard = self.writes.lock().await;
        if let Some(catalog) = catalog {
            sqlx::query(
                "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES ('pi', ?, ?) ON CONFLICT(setting_key) DO UPDATE SET value_json=excluded.value_json, updated_at_ms=excluded.updated_at_ms",
            )
            .bind(serde_json::to_string(catalog)?)
            .bind(now_ms())
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query("DELETE FROM service_settings WHERE setting_key='pi'")
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::pi::types::default_ultra_models;

    #[tokio::test]
    async fn pi_catalog_survives_reopening_and_removal_leaves_other_settings_alone() {
        let (directory, store) = crate::store::testing::temp_store().await;
        assert!(store.pi_catalog().await.unwrap().is_none());
        let mut catalog = PiCatalog {
            binary_path: Some("/custom/pi".into()),
            models: default_ultra_models(),
            disabled: ["gemini-4-neon".into()].into(),
            aliases: [("gemini-4-hydrogen".into(), "Hydrogen".into())].into(),
            group_name: Some("Ultra".into()),
        };
        store.save_pi_catalog(Some(&catalog)).await.unwrap();
        catalog.binary_path = None;
        store.save_pi_catalog(Some(&catalog)).await.unwrap();

        let reopened = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        assert_eq!(reopened.pi_catalog().await.unwrap(), Some(catalog));
        reopened.save_pi_catalog(None).await.unwrap();
        assert_eq!(store.pi_catalog().await.unwrap(), None);
        let other: String = sqlx::query_scalar(
            "SELECT value_json FROM service_settings WHERE setting_key='llm_detailed_logging'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(other, "false");
    }
}
