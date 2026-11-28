//! Criterion micro- and macro-benchmarks for wt-radar hashing, 100k-file indexing,
//! critical asset policy matching, and 4-tier incremental collision detection.

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use wt_radar_bench::dataset::{write_synthetic_path, MonorepoIndex, WorktreeScenario};
use wt_radar_bench::detector::BenchCollisionDetector;
use wt_radar_proto::domain::SaltedHasher;
use wt_radar_proto::policy::PolicyConfig;
use wt_radar_proto::traits::CollisionDetector;

fn bench_salted_blake3_hashing(c: &mut Criterion) {
    let hasher = SaltedHasher::from_salt("criterion-salt");
    let mut group = c.benchmark_group("salted_blake3_hashing");

    for count in [1_000usize, 10_000usize] {
        let mut paths = Vec::with_capacity(count);
        for i in 0..count {
            let mut s = String::with_capacity(80);
            write_synthetic_path(i, &mut s);
            paths.push(s);
        }
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &paths, |b, paths| {
            b.iter(|| {
                let mut acc = 0usize;
                for p in paths {
                    let h = hasher.hash_path(black_box(p));
                    acc = acc.wrapping_add(h.as_bytes()[0] as usize);
                }
                black_box(acc)
            });
        });
    }
    group.finish();
}

fn bench_monorepo_index_100k(c: &mut Criterion) {
    let mut group = c.benchmark_group("monorepo_index");
    group.sample_size(10);
    group.throughput(Throughput::Elements(100_000));
    group.bench_function("build_100k_compact_index", |b| {
        b.iter(|| {
            let index = MonorepoIndex::generate(black_box(100_000), black_box("criterion-salt"));
            black_box(index.len())
        });
    });
    group.finish();
}

fn bench_incremental_collision_20_worktrees(c: &mut Criterion) {
    let scenario = WorktreeScenario::generate(20, 16, "criterion-salt");
    let policy = PolicyConfig::default();
    let detector = BenchCollisionDetector::with_policy(&policy);

    let mut group = c.benchmark_group("incremental_collision_detection");
    group.bench_function("20_concurrent_worktrees_4_tiers", |b| {
        b.iter(|| {
            let events = detector.detect(
                black_box(&scenario.local),
                black_box(&scenario.peers),
                black_box(&policy),
            );
            black_box(events)
        });
    });
    group.finish();
}

fn bench_policy_critical_asset_matching(c: &mut Criterion) {
    let policy = PolicyConfig::default();
    let sample_paths = [
        "services/api/Cargo.lock",
        "services/api/db/migrations/0012_users.sql",
        "infra/prod/main.tf",
        "proto/wt_radar.proto",
        "services/api/src/handlers/auth.rs",
    ];

    c.bench_function("policy_critical_asset_match_5_paths", |b| {
        b.iter(|| {
            let mut hits = 0usize;
            for p in &sample_paths {
                if policy.matches_critical_asset(black_box(p)).is_some() {
                    hits += 1;
                }
            }
            black_box(hits)
        });
    });
}

criterion_group!(
    benches,
    bench_salted_blake3_hashing,
    bench_monorepo_index_100k,
    bench_incremental_collision_20_worktrees,
    bench_policy_critical_asset_matching
);
criterion_main!(benches);
