//! Measures resident retrieval separately from model downloads and network latency.
use semble_core::{Embedder, SearchEngine, SearchRequest, SembleConfig};
use std::{fs, path::PathBuf, sync::Arc, time::Instant};
struct Fixture;
impl Embedder for Fixture {
    fn id(&self) -> &str {
        "benchmark-v1"
    }
    fn dimensions(&self) -> usize {
        128
    }
    fn encode(&self, texts: &[String]) -> semble_core::Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|text| {
                let mut v = vec![0.; 128];
                for b in text.bytes() {
                    v[b as usize % 128] += 1.;
                }
                let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1.);
                for x in &mut v {
                    *x /= n;
                }
                v
            })
            .collect())
    }
}
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    let root = PathBuf::from(args.next().unwrap());
    let source = root.join("source");
    let engine =
        SearchEngine::with_embedder(SembleConfig::new(root.join("cache")), Arc::new(Fixture));
    let start = Instant::now();
    engine.prepare(&source, &[]).unwrap();
    if mode == "index" {
        println!("full_ms={:.3}", start.elapsed().as_secs_f64() * 1e3);
        fs::write(source.join("pkg0/item0.rs"), "pub fn changed_cache() {}").unwrap();
        let start = Instant::now();
        engine.refresh(&source, &[]).unwrap();
        println!("incremental_ms={:.3}", start.elapsed().as_secs_f64() * 1e3);
    } else {
        std::thread::sleep(std::time::Duration::from_millis(1050));
        let start = Instant::now();
        engine
            .search(SearchRequest::new("refresh_cache_0", &source))
            .unwrap();
        println!(
            "expired_exact_ms={:.3}",
            start.elapsed().as_secs_f64() * 1e3
        );
        let mut samples = Vec::new();
        for i in 0..100 {
            let q = [
                "release unused pages",
                "缓存回收",
                "refresh_cache_0",
                "缓存维护",
            ][i % 4];
            let start = Instant::now();
            assert!(!engine
                .search(SearchRequest::new(q, &source))
                .unwrap()
                .results
                .is_empty());
            samples.push(start.elapsed());
        }
        samples.sort();
        println!(
            "p50_ms={:.3} p99_ms={:.3}",
            samples[49].as_secs_f64() * 1e3,
            samples[98].as_secs_f64() * 1e3
        );
    }
}
