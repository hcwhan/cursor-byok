//! Incremental index builder that reuses unchanged chunks and embeddings.

use std::{
    collections::HashMap,
    num::NonZeroUsize,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use lru::LruCache;
use parking_lot::Mutex;
use rayon::prelude::*;

use crate::{
    cache::{load_runtime, load_snapshot, save_runtime, save_snapshot, CacheLayout},
    chunk::chunk_parsed_source,
    config::{SembleConfig, INDEX_FORMAT_VERSION},
    embedding::Embedder,
    index::extract_definitions,
    language::{detect_language, parser_for},
    source::{discover_files, SourceFile, SourceReader},
    ContentType, Error, Result,
};

use super::{function_anchors, typed_definitions, IndexSnapshot, IndexedFile, LoadedIndex};

pub struct IndexRepository {
    config: SembleConfig,
    embedder: Arc<dyn Embedder>,
    build_lock: Mutex<()>,
    loaded: Mutex<LruCache<std::path::PathBuf, CachedIndex>>,
}

const SEARCH_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

struct CachedIndex {
    index: Arc<LoadedIndex>,
    checked_at: Instant,
    refreshing: bool,
}

impl IndexRepository {
    pub fn new(config: SembleConfig, embedder: Arc<dyn Embedder>) -> Self {
        Self {
            config,
            embedder,
            build_lock: Mutex::new(()),
            loaded: Mutex::new(LruCache::new(
                NonZeroUsize::new(10).expect("non-zero cache size"),
            )),
        }
    }

    pub fn load_or_build(
        &self,
        root: &Path,
        identity: &str,
        content: &[ContentType],
    ) -> Result<Arc<LoadedIndex>> {
        let layout = CacheLayout::new(
            &self.config.cache_dir,
            identity,
            self.embedder.id(),
            content,
            self.config.desired_chunk_bytes,
        );
        let _guard = self.build_lock.lock();
        let canonical = crate::source::canonical_source_root(root)?;
        let root = canonical.as_path();
        let files = discover_files(root, content, self.config.max_file_bytes)?;
        if files.is_empty() {
            return Err(Error::EmptyIndex(root.to_path_buf()));
        }
        if let Some(index) = self.checked_if_unchanged(&layout.snapshot, &files) {
            return Ok(index);
        }
        let resident = self.loaded.lock().contains(&layout.snapshot);
        let runtime = if resident {
            None
        } else {
            load_runtime(&layout.runtime).ok().flatten()
        };
        let runtime = runtime.filter(|runtime| {
            runtime.metadata.source_identity == identity
                && runtime.metadata.model_id == self.embedder.id()
                && runtime.metadata.desired_chunk_bytes == self.config.desired_chunk_bytes
                && runtime.metadata.content == content
                && unchanged_loaded(&files, &runtime.metadata.files)
        });
        if let Some(runtime) = runtime {
            let loaded = Arc::new(runtime);
            self.store_loaded(layout.snapshot, loaded.clone());
            return Ok(loaded);
        }
        let previous = load_snapshot(&layout.snapshot)
            .ok()
            .flatten()
            .filter(|snapshot| {
                snapshot.source_identity == identity
                    && snapshot.model_id == self.embedder.id()
                    && snapshot.desired_chunk_bytes == self.config.desired_chunk_bytes
                    && snapshot.content == content
            });
        let snapshot_is_current = previous.as_ref().is_some_and(|snapshot| {
            files.len() == snapshot.files.len()
                && files
                    .iter()
                    .zip(&snapshot.files)
                    .all(|(a, b)| a.relative_path == b.path && a.stamp == b.stamp)
        });
        if snapshot_is_current {
            let snapshot = previous.expect("current snapshot exists");
            let loaded = Arc::new(LoadedIndex::from_validated_snapshot(snapshot));
            save_runtime(&layout.runtime, &loaded)?;
            self.store_loaded(layout.snapshot, loaded.clone());
            return Ok(loaded);
        }
        let mut old = previous
            .map(|snapshot| {
                snapshot
                    .files
                    .into_iter()
                    .map(|file| (file.path.clone(), file))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        let jobs = files
            .into_iter()
            .map(|file| {
                let cached = old
                    .remove(&file.relative_path)
                    .filter(|cached| cached.stamp == file.stamp);
                (file, cached)
            })
            .collect::<Vec<_>>();
        // Indexed parallel collection preserves source order for ranking ties and snapshots.
        let indexed = jobs
            .into_par_iter()
            .chunks(8)
            .map(|batch| {
                let mut texts = Vec::new();
                let mut files = Vec::new();
                for (source, cached) in batch {
                    if let Some(file) = cached {
                        files.push((file, 0));
                    } else {
                        let start = texts.len();
                        if let Some(file) = self.index_file(root, source, &mut texts)? {
                            files.push((file, texts.len() - start));
                        }
                    }
                }
                if !texts.is_empty() {
                    let vectors = self.embedder.encode(&texts)?;
                    if vectors.len() != texts.len() {
                        return Err(Error::CorruptIndex(
                            "embedder returned the wrong vector count".into(),
                        ));
                    }
                    let mut vectors = vectors.into_iter();
                    for (file, n) in &mut files {
                        if *n != 0 {
                            file.vectors = quantize_vectors(
                                vectors.by_ref().take(*n).collect(),
                                self.embedder.dimensions(),
                            )?;
                        }
                    }
                }
                Ok(files.into_iter().map(|(file, _)| file).collect::<Vec<_>>())
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if indexed.is_empty() {
            return Err(Error::EmptyIndex(root.to_path_buf()));
        }
        let snapshot = IndexSnapshot {
            format_version: INDEX_FORMAT_VERSION,
            source_identity: identity.to_owned(),
            model_id: self.embedder.id().to_owned(),
            dimensions: self.embedder.dimensions(),
            desired_chunk_bytes: self.config.desired_chunk_bytes,
            content: content.to_vec(),
            files: indexed,
        };
        save_snapshot(&layout.snapshot, &snapshot)?;
        let loaded = Arc::new(LoadedIndex::from_validated_snapshot(snapshot));
        save_runtime(&layout.runtime, &loaded)?;
        self.store_loaded(layout.snapshot, loaded.clone());
        Ok(loaded)
    }

    fn index_file(
        &self,
        root: &Path,
        file: SourceFile,
        texts: &mut Vec<String>,
    ) -> Result<Option<IndexedFile>> {
        let bytes = SourceReader {
            root,
            max_bytes: self.config.max_file_bytes,
        }
        .read(
            file.absolute_path
                .strip_prefix(root)
                .map_err(|_| Error::UnsafePath(file.absolute_path.clone()))?,
        )?;
        if bytes.iter().take(8192).any(|byte| *byte == 0) {
            return Ok(None);
        }
        let source = String::from_utf8_lossy(&bytes);
        let language = detect_language(&file.absolute_path);
        let tree = language
            .and_then(parser_for)
            .and_then(|mut parser| parser.parse(source.as_ref(), None));
        let parsed = chunk_parsed_source(
            &source,
            &file.relative_path,
            language,
            self.config.desired_chunk_bytes,
            tree.as_ref(),
        );
        if parsed.is_empty() {
            return Ok(None);
        }
        // Only the index sees retrieval context; snippets and definition offsets must
        // still refer to the original source, including after reopening a snapshot.
        texts.extend(parsed.iter().map(|part| {
            if part.heading.is_empty() {
                format!("path: {}\n{}", file.relative_path, part.chunk.content)
            } else {
                format!(
                    "path: {}\nsection: {}\n{}",
                    file.relative_path, part.heading, part.chunk.content
                )
            }
        }));
        // Embeddings retain full path context; lexical terms exclude synthetic field labels.
        let path_terms = super::tokenize(&file.relative_path);
        let lexical_documents = parsed
            .iter()
            .map(|part| {
                super::bm25::document_terms(
                    path_terms
                        .iter()
                        .cloned()
                        .chain(super::tokenize(&part.heading))
                        .chain(super::tokenize(&part.chunk.content)),
                )
            })
            .collect();
        let (chunks, boundaries): (Vec<_>, Vec<_>) = parsed
            .into_iter()
            .map(|part| (part.chunk, part.boundary))
            .unzip();

        let mut definitions = if file.content_type == ContentType::Code {
            extract_definitions(&chunks)
        } else {
            // Examples in prose are lexical evidence, not authoritative declarations.
            Vec::new()
        };
        let declarations = match (language, tree.as_ref()) {
            (Some(language), Some(tree)) => {
                typed_definitions::extend(language, tree, &source, &chunks, &mut definitions)
            }
            _ => Vec::new(),
        };
        let function_anchors = tree.as_ref().map_or_else(
            || vec![None; chunks.len()],
            |tree| function_anchors::collect(tree, &boundaries),
        );
        Ok(Some(IndexedFile {
            path: file.relative_path,
            stamp: file.stamp,
            content_type: file.content_type,
            definitions,
            declarations,
            function_anchors,
            lexical_documents,
            chunks,
            vectors: Vec::new(),
        }))
    }

    /// Returns a recently checked in-memory index, refreshing stale entries first.
    pub fn load_for_search(
        &self,
        root: &Path,
        identity: &str,
        content: &[ContentType],
    ) -> Result<Arc<LoadedIndex>> {
        let layout = CacheLayout::new(
            &self.config.cache_dir,
            identity,
            self.embedder.id(),
            content,
            self.config.desired_chunk_bytes,
        );
        if let Some(index) = self
            .loaded
            .lock()
            .get(&layout.snapshot)
            .filter(|cached| cached.checked_at.elapsed() < SEARCH_REFRESH_INTERVAL)
            .map(|cached| cached.index.clone())
        {
            return Ok(index);
        }
        self.load_or_build(root, identity, content)
    }

    /// Serve the current snapshot while one worker checks stamps. On failure or a
    /// long-running refresh, the next caller uses the strict synchronous path.
    pub(crate) fn resident_snapshot(
        self: &Arc<Self>,
        root: &Path,
        identity: &str,
        content: &[ContentType],
    ) -> Result<Arc<LoadedIndex>> {
        let layout = CacheLayout::new(
            &self.config.cache_dir,
            identity,
            self.embedder.id(),
            content,
            self.config.desired_chunk_bytes,
        );
        let mut loaded = self.loaded.lock();
        if let Some(entry) = loaded.get_mut(&layout.snapshot) {
            let age = entry.checked_at.elapsed();
            if age < SEARCH_REFRESH_INTERVAL {
                return Ok(entry.index.clone());
            }
            if !entry.refreshing || age < SEARCH_REFRESH_INTERVAL * 2 {
                let index = entry.index.clone();
                if !entry.refreshing {
                    entry.refreshing = true;
                    entry.checked_at = Instant::now();
                    drop(loaded);
                    let repo = self.clone();
                    let (root, id, content) =
                        (root.to_owned(), identity.to_owned(), content.to_vec());
                    let key = layout.snapshot;
                    std::thread::Builder::new()
                        .name("semble-refresh".into())
                        .spawn(move || {
                            if repo.load_or_build(&root, &id, &content).is_err() {
                                repo.loaded.lock().pop(&key);
                            }
                        })
                        .map_err(|err| Error::io("semble-refresh", err))?;
                }
                return Ok(index);
            }
        }
        drop(loaded);
        self.load_or_build(root, identity, content)
    }

    fn store_loaded(&self, snapshot: std::path::PathBuf, index: Arc<LoadedIndex>) {
        self.loaded.lock().put(
            snapshot,
            CachedIndex {
                index,
                checked_at: Instant::now(),
                refreshing: false,
            },
        );
    }

    fn checked_if_unchanged(
        &self,
        snapshot: &Path,
        files: &[crate::source::SourceFile],
    ) -> Option<Arc<LoadedIndex>> {
        let mut loaded = self.loaded.lock();
        let cached = loaded.get_mut(snapshot)?;
        if unchanged_loaded(files, &cached.index.metadata.files) {
            cached.checked_at = Instant::now();
            cached.refreshing = false;
            Some(cached.index.clone())
        } else {
            None
        }
    }

    pub(crate) fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embedder.encode(texts)
    }
}

fn quantize_vectors(vectors: Vec<Vec<f32>>, dimensions: usize) -> Result<Vec<i8>> {
    if vectors.iter().any(|vector| vector.len() != dimensions) {
        return Err(Error::CorruptIndex(
            "embedder returned an invalid vector shape".into(),
        ));
    }
    Ok(vectors
        .into_iter()
        .flatten()
        .map(|value| (value.clamp(-1.0, 1.0) * 127.0).round() as i8)
        .collect())
}

fn unchanged_loaded(files: &[crate::source::SourceFile], indexed: &[super::LoadedFile]) -> bool {
    if files.len() != indexed.len() {
        return false;
    }
    // Both lists preserve discovery's relative-path ordering.
    files
        .iter()
        .zip(indexed)
        .all(|(a, b)| a.relative_path == b.path && a.stamp == b.stamp)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct CountingEmbedder(AtomicUsize);

    impl Embedder for CountingEmbedder {
        fn id(&self) -> &str {
            "counting-v1"
        }
        fn dimensions(&self) -> usize {
            2
        }
        fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            self.0.fetch_add(texts.len(), Ordering::SeqCst);
            Ok(texts
                .iter()
                .map(|text| vec![text.len() as f32, 1.0])
                .collect())
        }
    }

    #[test]
    fn unchanged_files_reuse_persisted_chunks_and_vectors() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("lib.rs"),
            "pub fn one() { println!(\"one\"); }\n",
        )
        .unwrap();
        let embedder = Arc::new(CountingEmbedder(AtomicUsize::new(0)));
        let repository = IndexRepository::new(SembleConfig::new(cache.path()), embedder.clone());

        let first = repository
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        let encoded = embedder.0.load(Ordering::SeqCst);
        assert!(encoded > 0);
        let second = repository
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert_eq!(embedder.0.load(Ordering::SeqCst), encoded);
        assert_eq!(first.chunks.len(), second.chunks.len());

        fs::write(
            source.path().join("lib.rs"),
            "pub fn two() { println!(\"changed and longer\"); }\n",
        )
        .unwrap();
        let changed = repository
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert!(embedder.0.load(Ordering::SeqCst) > encoded);
        assert!(changed
            .chunks
            .iter()
            .any(|chunk| chunk.content.contains("two")));
    }

    #[test]
    fn a_new_repository_instance_loads_the_same_disk_snapshot() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(source.path().join("lib.rs"), "pub fn persisted() {}\n").unwrap();
        let first_embedder = Arc::new(CountingEmbedder(AtomicUsize::new(0)));
        IndexRepository::new(SembleConfig::new(cache.path()), first_embedder)
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        let second_embedder = Arc::new(CountingEmbedder(AtomicUsize::new(0)));
        let loaded = IndexRepository::new(SembleConfig::new(cache.path()), second_embedder.clone())
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert_eq!(second_embedder.0.load(Ordering::SeqCst), 0);
        assert_eq!(loaded.chunks[0].file_path, "lib.rs");
    }

    #[test]
    fn a_new_repository_refreshes_changed_source_instead_of_using_stale_runtime_cache() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(source.path().join("lib.rs"), "pub fn before() {}\n").unwrap();
        IndexRepository::new(
            SembleConfig::new(cache.path()),
            Arc::new(CountingEmbedder(AtomicUsize::new(0))),
        )
        .load_or_build(source.path(), "fixture", &[ContentType::Code])
        .unwrap();

        fs::write(
            source.path().join("lib.rs"),
            "pub fn after() { println!(\"changed and longer\"); }\n",
        )
        .unwrap();
        let embedder = Arc::new(CountingEmbedder(AtomicUsize::new(0)));
        let loaded = IndexRepository::new(SembleConfig::new(cache.path()), embedder.clone())
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();

        assert!(embedder.0.load(Ordering::SeqCst) > 0);
        assert!(loaded.chunks[0].content.contains("after"));
    }

    #[test]
    fn resident_query_returns_before_a_pending_refresh_and_observes_the_edit() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = source.path().join("lib.rs");
        fs::write(&path, "pub fn before() {}").unwrap();
        let repo = Arc::new(IndexRepository::new(
            SembleConfig::new(cache.path()),
            Arc::new(CountingEmbedder(AtomicUsize::new(0))),
        ));
        repo.load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        fs::write(path, "pub fn after_the_edit() {}").unwrap();
        for (_, entry) in repo.loaded.lock().iter_mut() {
            entry.checked_at = Instant::now() - SEARCH_REFRESH_INTERVAL * 60;
        }
        let first = repo
            .resident_snapshot(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert!(first.chunks[0].content.contains("before"));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if repo
                .resident_snapshot(source.path(), "fixture", &[ContentType::Code])
                .unwrap()
                .chunks[0]
                .content
                .contains("after_the_edit")
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn search_cache_refreshes_after_the_fixed_interval() {
        let source = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(source.path().join("lib.rs"), "pub fn before() {}\n").unwrap();
        let repository = IndexRepository::new(
            SembleConfig::new(cache.path()),
            Arc::new(CountingEmbedder(AtomicUsize::new(0))),
        );
        repository
            .load_or_build(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        fs::write(source.path().join("lib.rs"), "pub fn after() {}\n").unwrap();

        let cached = repository
            .load_for_search(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert!(cached.chunks[0].content.contains("before"));

        for (_, cached) in repository.loaded.lock().iter_mut() {
            cached.checked_at = Instant::now() - SEARCH_REFRESH_INTERVAL;
        }
        let refreshed = repository
            .load_for_search(source.path(), "fixture", &[ContentType::Code])
            .unwrap();
        assert!(refreshed.chunks[0].content.contains("after"));
    }
}
