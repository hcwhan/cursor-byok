//! Gives SQLite tests a migrated database whose directory lives as long as the fixture.

use super::Store;

pub(crate) async fn temp_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", directory.path().join("test.db").display());
    let store = Store::connect(&url).await.unwrap();
    (directory, store)
}
