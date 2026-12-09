//! Persists Cursor request traces and artifacts.
use sqlx::{Row, SqliteConnection};

use crate::{
    model::{CursorRunTraceArtifact, CursorRunTraceSummary},
    Result,
};

use super::{now_ms, BlobId, Store};

#[derive(Clone, Debug)]
pub(crate) struct BufferedCursorTraceChunk {
    pub(crate) source: String,
    pub(crate) data: Vec<u8>,
    received_at_ms: i64,
}

impl BufferedCursorTraceChunk {
    pub(crate) fn new(source: &str, data: &[u8]) -> Self {
        Self::new_at(source, data, now_ms())
    }

    pub(crate) fn new_at(source: &str, data: &[u8], received_at_ms: i64) -> Self {
        Self {
            source: source.into(),
            data: data.to_vec(),
            received_at_ms,
        }
    }
}

const TRACE_COLUMNS: &str = "request_id, conversation_id, route, model_id, status,
    request_bytes, response_bytes, response_event_count, http_status, received_at_ms,
    first_response_at_ms, finished_at_ms, error_message";

impl Store {
    pub async fn start_cursor_trace_if_detailed(
        &self,
        request_id: &str,
        conversation_id: Option<&str>,
        route: &str,
        model_id: Option<&str>,
    ) -> Result<bool> {
        if self.cursor_trace_exists(request_id).await? {
            return Ok(true);
        }
        if !self.detailed_logging().await? {
            return Ok(false);
        }
        let _write = self.writes.lock().await;
        sqlx::query(
            "INSERT OR IGNORE INTO cursor_run_traces(
                request_id, conversation_id, route, model_id, status, received_at_ms
             ) VALUES (?, ?, ?, ?, 'running', ?)",
        )
        .bind(request_id)
        .bind(conversation_id)
        .bind(route)
        .bind(model_id)
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    pub async fn cursor_trace_exists(&self, request_id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM cursor_run_traces WHERE request_id = ?)",
        )
        .bind(request_id)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn append_cursor_trace_request(
        &self,
        request_id: &str,
        artifact_type: &str,
        source: &str,
        data: &[u8],
        metadata: &serde_json::Value,
    ) -> Result<()> {
        let metadata_json = serde_json::to_string(metadata)?;
        let blob_id = BlobId::digest(data);
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        Self::put_blob_tx(&mut tx, &blob_id, data, &[]).await?;
        Self::link_cursor_trace_artifact_tx(
            &mut tx,
            request_id,
            artifact_type,
            source,
            &blob_id,
            &metadata_json,
            (None, now_ms()),
        )
        .await?;
        sqlx::query(
            "UPDATE cursor_run_traces
             SET request_bytes = request_bytes + ? WHERE request_id = ?",
        )
        .bind(as_i64(data.len()))
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        session.committed();
        Ok(())
    }

    pub async fn append_cursor_trace_artifact(
        &self,
        request_id: &str,
        artifact_type: &str,
        source: &str,
        data: &[u8],
        metadata: &serde_json::Value,
    ) -> Result<()> {
        let metadata_json = serde_json::to_string(metadata)?;
        let blob_id = BlobId::digest(data);
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        Self::put_blob_tx(&mut tx, &blob_id, data, &[]).await?;
        Self::link_cursor_trace_artifact_tx(
            &mut tx,
            request_id,
            artifact_type,
            source,
            &blob_id,
            &metadata_json,
            (None, now_ms()),
        )
        .await?;
        tx.commit().await?;
        session.committed();
        Ok(())
    }

    pub async fn link_cursor_trace_artifact(
        &self,
        request_id: &str,
        artifact_type: &str,
        source: &str,
        blob_id: &BlobId,
        metadata: &serde_json::Value,
    ) -> Result<()> {
        let metadata_json = serde_json::to_string(metadata)?;
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        Self::link_cursor_trace_artifact_tx(
            &mut tx,
            request_id,
            artifact_type,
            source,
            blob_id,
            &metadata_json,
            (None, now_ms()),
        )
        .await?;
        tx.commit().await?;
        session.committed();
        Ok(())
    }

    async fn link_cursor_trace_artifact_tx(
        tx: &mut SqliteConnection,
        request_id: &str,
        artifact_type: &str,
        source: &str,
        blob_id: &BlobId,
        metadata_json: &str,
        (sequence, received_at_ms): (Option<i64>, i64),
    ) -> Result<()> {
        // A single artifact resolves its sequence inside the insert. Batches
        // reserve the first sequence once, under the same write transaction.
        sqlx::query(
            "INSERT INTO cursor_run_trace_artifacts(
                request_id, seq, artifact_type, source, blob_id, metadata_json, created_at_ms
             ) VALUES (?1, COALESCE(?2, (SELECT MAX(seq) + 1
                  FROM cursor_run_trace_artifacts WHERE request_id = ?1), 0),
                  ?3, ?4, ?5,
                  CASE WHEN ?2 IS NULL AND json_type(?6) = 'object' THEN
                    json_set(?6, '$.received_offset_ms', max(0, ?7 -
                        (SELECT received_at_ms FROM cursor_run_traces WHERE request_id = ?1)))
                  ELSE ?6 END, ?7)",
        )
        .bind(request_id)
        .bind(sequence)
        .bind(artifact_type)
        .bind(source)
        .bind(blob_id.as_bytes().as_slice())
        .bind(metadata_json)
        .bind(received_at_ms)
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    pub async fn start_cursor_trace_response(&self, request_id: &str, status: u16) -> Result<()> {
        let now = now_ms();
        let _write = self.writes.lock().await;
        sqlx::query(
            "UPDATE cursor_run_traces
             SET status = 'running', http_status = ?,
                 first_response_at_ms = COALESCE(first_response_at_ms, ?),
                 finished_at_ms = NULL, error_message = NULL
             WHERE request_id = ?",
        )
        .bind(status as i64)
        .bind(now)
        .bind(request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn add_cursor_trace_response_chunk(
        &self,
        request_id: &str,
        source: &str,
        data: &[u8],
    ) -> Result<()> {
        self.add_cursor_trace_response_chunks(
            request_id,
            &[BufferedCursorTraceChunk::new(source, data)],
        )
        .await
    }

    pub(crate) async fn add_cursor_trace_response_chunks(
        &self,
        request_id: &str,
        chunks: &[BufferedCursorTraceChunk],
    ) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }
        let response_bytes = chunks.iter().map(|chunk| chunk.data.len()).sum::<usize>();
        let mut session = self.write_session().await?;
        let mut tx = session.begin().await?;
        let (received_at_ms, next): (i64, i64) = sqlx::query_as(
            "SELECT received_at_ms, COALESCE((SELECT MAX(seq) + 1
                    FROM cursor_run_trace_artifacts WHERE request_id = ?1), 0)
             FROM cursor_run_traces WHERE request_id = ?1",
        )
        .bind(request_id)
        .fetch_one(&mut *tx)
        .await?;
        for (index, chunk) in chunks.iter().enumerate() {
            let offset = chunk.received_at_ms.saturating_sub(received_at_ms).max(0);
            let metadata_json = serde_json::to_string(&serde_json::json!({
                "byte_count": chunk.data.len(), "received_offset_ms": offset
            }))?;
            let blob_id = BlobId::digest(&chunk.data);
            Self::put_blob_tx(&mut tx, &blob_id, &chunk.data, &[]).await?;
            Self::link_cursor_trace_artifact_tx(
                &mut tx,
                request_id,
                "run_sse_chunk",
                &chunk.source,
                &blob_id,
                &metadata_json,
                (Some(next + as_i64(index)), chunk.received_at_ms),
            )
            .await?;
        }
        sqlx::query(
            "UPDATE cursor_run_traces
             SET response_bytes = response_bytes + ?,
                 response_event_count = response_event_count + ?,
                 first_response_at_ms = COALESCE(first_response_at_ms, ?)
             WHERE request_id = ?",
        )
        .bind(as_i64(response_bytes))
        .bind(as_i64(chunks.len()))
        .bind(chunks[0].received_at_ms)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        session.committed();
        Ok(())
    }

    pub async fn finish_cursor_trace(&self, request_id: &str, error: Option<&str>) -> Result<()> {
        let _write = self.writes.lock().await;
        sqlx::query(
            "UPDATE cursor_run_traces
             SET status = ?, finished_at_ms = ?, error_message = ?
             WHERE request_id = ?",
        )
        .bind(if error.is_some() {
            "error"
        } else {
            "completed"
        })
        .bind(now_ms())
        .bind(error)
        .bind(request_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn cursor_trace(&self, request_id: &str) -> Result<Option<CursorRunTraceSummary>> {
        sqlx::query(&format!(
            "SELECT {TRACE_COLUMNS} FROM cursor_run_traces WHERE request_id = ?"
        ))
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await?
        .map(trace_from_row)
        .transpose()
    }

    pub async fn official_cursor_traces(&self, limit: i64) -> Result<Vec<CursorRunTraceSummary>> {
        let rows = sqlx::query(&format!(
            "SELECT {TRACE_COLUMNS} FROM cursor_run_traces
             WHERE route = 'cursor_official'
             ORDER BY received_at_ms DESC LIMIT ?"
        ))
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(trace_from_row).collect()
    }

    pub(crate) async fn cursor_trace_chunk_timing(
        &self,
        request_id: &str,
    ) -> Result<Vec<(i64, i64, i64)>> {
        // Keep old traces readable: prior artifacts had only their creation time.
        Ok(sqlx::query_as(
            "SELECT a.seq, COALESCE(json_extract(a.metadata_json, '$.received_offset_ms'),
                    max(a.created_at_ms - t.received_at_ms, 0)),
                    COALESCE(json_extract(a.metadata_json, '$.byte_count'), length(b.data))
             FROM cursor_run_trace_artifacts a
             JOIN cursor_run_traces t USING (request_id)
             JOIN blobs b ON b.blob_id = a.blob_id
             WHERE a.request_id = ? AND a.artifact_type = 'run_sse_chunk' ORDER BY a.seq",
        )
        .bind(request_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn conversation_cursor_traces(
        tx: &mut SqliteConnection,
        conversation_id: &str,
    ) -> Result<Vec<CursorRunTraceSummary>> {
        let rows = sqlx::query(&format!(
            "WITH ids AS (
                SELECT request_id FROM cursor_run_traces WHERE conversation_id = ?1
                UNION
                SELECT cursor_request_id FROM runs
                    WHERE conversation_id = ?1 AND cursor_request_id IS NOT NULL
                UNION
                SELECT request_id FROM cursor_run_traces
                    WHERE request_id = ?1 AND conversation_id IS NULL AND route = 'cursor_official'
             )
             SELECT {TRACE_COLUMNS} FROM ids JOIN cursor_run_traces USING (request_id)
             ORDER BY received_at_ms, request_id",
        ))
        .bind(conversation_id)
        .fetch_all(tx)
        .await?;
        rows.into_iter().map(trace_from_row).collect()
    }

    pub(crate) async fn cursor_trace_artifact_batch(
        tx: &mut SqliteConnection,
        request_ids_json: &str,
    ) -> Result<Vec<(String, CursorRunTraceArtifact)>> {
        let rows = sqlx::query(
            "SELECT a.request_id, a.seq, a.artifact_type, a.source, a.metadata_json,
                    a.created_at_ms, b.data
             FROM cursor_run_trace_artifacts a
             JOIN blobs b ON b.blob_id = a.blob_id
             WHERE a.request_id IN (SELECT value FROM json_each(?))
             ORDER BY a.request_id, a.seq",
        )
        .bind(request_ids_json)
        .fetch_all(tx)
        .await?;
        rows.into_iter()
            .map(|row| Ok((row.try_get("request_id")?, artifact_from_row(row)?)))
            .collect()
    }

    pub async fn cursor_trace_artifacts(
        &self,
        request_id: &str,
    ) -> Result<Vec<CursorRunTraceArtifact>> {
        let rows = sqlx::query(
            "SELECT a.seq, a.artifact_type, a.source, a.metadata_json,
                    a.created_at_ms, b.data
             FROM cursor_run_trace_artifacts a
             JOIN blobs b ON b.blob_id = a.blob_id
             WHERE a.request_id = ? ORDER BY a.seq",
        )
        .bind(request_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(artifact_from_row).collect()
    }
}

fn artifact_from_row(row: sqlx::sqlite::SqliteRow) -> Result<CursorRunTraceArtifact> {
    Ok(CursorRunTraceArtifact {
        seq: row.try_get("seq")?,
        artifact_type: row.try_get("artifact_type")?,
        source: row.try_get("source")?,
        metadata: serde_json::from_str(row.try_get("metadata_json")?)?,
        created_at_ms: row.try_get("created_at_ms")?,
        data: row.try_get("data")?,
    })
}

fn trace_from_row(row: sqlx::sqlite::SqliteRow) -> Result<CursorRunTraceSummary> {
    Ok(CursorRunTraceSummary {
        request_id: row.try_get("request_id")?,
        conversation_id: row.try_get("conversation_id")?,
        route: row.try_get("route")?,
        model_id: row.try_get("model_id")?,
        status: row.try_get("status")?,
        request_bytes: row.try_get("request_bytes")?,
        response_bytes: row.try_get("response_bytes")?,
        response_event_count: row.try_get("response_event_count")?,
        http_status: row.try_get("http_status")?,
        received_at_ms: row.try_get("received_at_ms")?,
        first_response_at_ms: row.try_get("first_response_at_ms")?,
        finished_at_ms: row.try_get("finished_at_ms")?,
        error_message: row.try_get("error_message")?,
    })
}

fn as_i64(value: usize) -> i64 {
    value.min(i64::MAX as usize) as i64
}
