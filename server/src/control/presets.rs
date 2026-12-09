//! Saves provider presets and applies the editable model order atomically.
use std::collections::HashSet;

use axum::{
    extract::{Path, State},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::{store::now_ms, Error, Result};

use super::ControlService;

const PRESETS_KEY: &str = "provider_presets";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Preset {
    id: String,
    name: String,
    note: String,
    model_hashes: Vec<String>,
    updated_at_ms: i64,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Presets {
    pub(super) active_preset_id: Option<String>,
    pub(super) presets: Vec<Preset>,
}

#[derive(Deserialize)]
pub(super) struct PresetInput {
    name: String,
    note: Option<String>,
    model_hashes: Vec<String>,
}

impl PresetInput {
    fn into_preset(self, id: String) -> Result<Preset> {
        let name = self.name.trim();
        let note = self.note.as_deref().unwrap_or_default().trim();
        if name.is_empty() || name.len() > 256 || note.len() > 4096 {
            return Err(Error::Config(
                "a preset needs a name of 1–256 bytes and a note of at most 4096 bytes".into(),
            ));
        }
        let mut seen = HashSet::new();
        if self.model_hashes.is_empty()
            || self.model_hashes.len() > 512
            || self.model_hashes.iter().any(|hash| {
                hash.is_empty() || hash.len() > 512 || hash.trim() != hash || !seen.insert(hash)
            })
        {
            return Err(Error::Config(
                "a preset needs 1–512 distinct model hashes".into(),
            ));
        }
        Ok(Preset {
            id,
            name: name.to_owned(),
            note: note.to_owned(),
            model_hashes: self.model_hashes,
            updated_at_ms: now_ms(),
        })
    }
}

#[derive(Serialize)]
pub(super) struct SavedPreset {
    preset: Preset,
    #[serde(flatten)]
    state: Presets,
}

#[derive(Serialize)]
pub(super) struct ActivatedPreset {
    applied_model_hashes: Vec<String>,
    #[serde(flatten)]
    state: Presets,
}

pub(super) async fn list(State(service): State<ControlService>) -> Result<Json<Presets>> {
    Ok(Json(service.provider_presets().await?))
}

pub(super) async fn create(
    State(service): State<ControlService>,
    Json(input): Json<PresetInput>,
) -> Result<Json<SavedPreset>> {
    Ok(Json(service.save_preset(None, input).await?))
}

pub(super) async fn update(
    State(service): State<ControlService>,
    Path(id): Path<String>,
    Json(input): Json<PresetInput>,
) -> Result<Json<SavedPreset>> {
    Ok(Json(service.save_preset(Some(id), input).await?))
}

pub(super) async fn remove(
    State(service): State<ControlService>,
    Path(id): Path<String>,
) -> Result<Json<Presets>> {
    Ok(Json(service.remove_preset(&id).await?))
}

pub(super) async fn activate(
    State(service): State<ControlService>,
    Path(id): Path<String>,
) -> Result<Json<ActivatedPreset>> {
    Ok(Json(service.activate_preset(&id).await?))
}

impl ControlService {
    pub(super) async fn provider_presets(&self) -> Result<Presets> {
        read_state(&mut *self.store.pool().acquire().await?).await
    }

    async fn save_preset(&self, id: Option<String>, input: PresetInput) -> Result<SavedPreset> {
        let updating = id.is_some();
        let preset = input.into_preset(id.unwrap_or_else(|| Uuid::new_v4().to_string()))?;
        let mut session = self.store.write_session().await?;
        let mut tx = session.begin().await?;
        let mut state = read_state(&mut tx).await?;
        if updating {
            let position = state.position(&preset.id)?;
            // A saved edit does not apply a new order to the models.
            if state.active_preset_id.as_deref() == Some(&preset.id)
                && state.presets[position].model_hashes != preset.model_hashes
            {
                state.active_preset_id = None;
            }
            state.presets[position] = preset.clone();
        } else {
            state.presets.push(preset.clone());
        }
        write_state(&mut tx, &state).await?;
        tx.commit().await?;
        session.committed();
        Ok(SavedPreset { preset, state })
    }

    async fn remove_preset(&self, id: &str) -> Result<Presets> {
        let mut session = self.store.write_session().await?;
        let mut tx = session.begin().await?;
        let mut state = read_state(&mut tx).await?;
        let position = state.position(id)?;
        state.presets.remove(position);
        if state.active_preset_id.as_deref() == Some(id) {
            state.active_preset_id = None;
        }
        write_state(&mut tx, &state).await?;
        tx.commit().await?;
        session.committed();
        Ok(state)
    }

    async fn activate_preset(&self, id: &str) -> Result<ActivatedPreset> {
        let mut session = self.store.write_session().await?;
        let mut tx = session.begin().await?;
        let mut state = read_state(&mut tx).await?;
        let preset = &state.presets[state.position(id)?];

        // Only model_configs is user-sortable. Managed gateway catalogs retain
        // their provider-controlled order, as in the existing model sort API.
        let current: Vec<String> = sqlx::query_scalar(
            "SELECT model_hash FROM model_configs ORDER BY sort_order, display_name, model_hash",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut applied_model_hashes = preset.model_hashes.clone();
        let available: HashSet<_> = current.iter().collect();
        if applied_model_hashes
            .iter()
            .any(|hash| !available.contains(hash))
        {
            return Err(Error::Config(
                "preset contains a model that is no longer in the editable model list".into(),
            ));
        }
        let selected: HashSet<_> = preset.model_hashes.iter().collect();
        applied_model_hashes.extend(
            current
                .iter()
                .filter(|hash| !selected.contains(hash))
                .cloned(),
        );

        let now = now_ms();
        for (index, hash) in applied_model_hashes.iter().enumerate() {
            sqlx::query(
                "UPDATE model_configs SET sort_order = ?, updated_at_ms = ? WHERE model_hash = ?",
            )
            .bind((index + 1) as i64)
            .bind(now)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        }
        state.active_preset_id = Some(id.to_owned());
        write_state(&mut tx, &state).await?;
        tx.commit().await?;
        session.committed();
        Ok(ActivatedPreset {
            applied_model_hashes,
            state,
        })
    }
}

impl Presets {
    fn position(&self, id: &str) -> Result<usize> {
        self.presets
            .iter()
            .position(|preset| preset.id == id)
            .ok_or_else(|| Error::RunNotFound("provider preset".into()))
    }
}

async fn read_state(conn: &mut SqliteConnection) -> Result<Presets> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value_json FROM service_settings WHERE setting_key = ?")
            .bind(PRESETS_KEY)
            .fetch_optional(conn)
            .await?;
    Ok(value
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default())
}

async fn write_state(conn: &mut SqliteConnection, state: &Presets) -> Result<()> {
    sqlx::query(
        "INSERT INTO service_settings(setting_key, value_json, updated_at_ms) VALUES (?, ?, ?)
         ON CONFLICT(setting_key) DO UPDATE SET value_json = excluded.value_json,
            updated_at_ms = excluded.updated_at_ms",
    )
    .bind(PRESETS_KEY)
    .bind(serde_json::to_string(state)?)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(())
}
