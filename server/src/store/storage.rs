//! Row accounting and cleanup for call records and official summaries.

use serde::Serialize;

use crate::Result;

use super::Store;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct StatisticsStorage {
    pub call_count: i64,
}

impl Store {
    pub async fn statistics_storage(&self) -> Result<StatisticsStorage> {
        let call_count: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM llm_calls) + (SELECT COUNT(*) FROM cursor_official_calls)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(StatisticsStorage { call_count })
    }

    pub async fn clear_all_statistics_storage(&self) -> Result<StatisticsStorage> {
        let mut session = self.write_session().await?;
        let mut transaction = session.begin().await?;
        sqlx::query("DELETE FROM llm_calls")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM cursor_official_calls")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        session.committed();
        self.statistics_storage().await
    }
}
