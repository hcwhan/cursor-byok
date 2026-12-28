//! Provides isolated stores and canonical message fixtures for tests.
#![allow(dead_code)]

use cursor_server::{
    model::{CanonicalMessage, Origin, Role},
    store::{testing::TempDbDir, Store},
};

pub async fn temp_store() -> (TempDbDir, Store) {
    let directory = TempDbDir::new();
    let url = format!("sqlite://{}", directory.path().join("test.db").display());
    let store = Store::connect(&url).await.unwrap();
    (directory, store)
}

pub fn user(id: &str, text: &str) -> CanonicalMessage {
    CanonicalMessage::text(id, Role::User, Origin::User, text)
}
