//! How fast a scan is, on 1 MB of text with and without findings.

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use scanner::{Group, ScanConfig, Scanner};

const SIZE: usize = 1024 * 1024;

/// Source-like text that no rule matches.
const CLEAN_BLOCK: &str = "\
/// Applies one event and returns the actions to perform.
pub fn handle(&mut self, event: Event, now: Instant) -> Vec<Action> {
    match event {
        Event::FromClient(line) => self.on_client_message(Message::parse(line), now),
        Event::ServerClosed => self.server_closed(now),
        _ => Vec::new(),
    }
}
// The gateway forwards every message it does not own, in the order it arrived.
let limit = config.timeout_for(&tool).unwrap_or(Duration::from_secs(30));
";

fn clean() -> String {
    CLEAN_BLOCK.repeat(SIZE / CLEAN_BLOCK.len() + 1)[..SIZE].to_string()
}

/// The clean text with one token-shaped value about every 4 KB.
fn dirty() -> String {
    let token = format!("ghp_{}", "A".repeat(36));
    let mut text = String::with_capacity(SIZE + SIZE / 64);
    while text.len() < SIZE {
        text.push_str(&CLEAN_BLOCK.repeat(4096 / CLEAN_BLOCK.len()));
        text.push_str("let key = \"");
        text.push_str(&token);
        text.push_str("\";\n");
    }
    text
}

fn bench(criterion: &mut Criterion) {
    let all = Scanner::new(&ScanConfig::default(), &Group::ALL).unwrap();
    let secrets = Scanner::new(&ScanConfig::default(), &[Group::Secret]).unwrap();
    let clean = clean();
    let dirty = dirty();
    assert!(
        all.scan(&clean).is_empty(),
        "the clean text must have no findings"
    );
    assert!(
        secrets.scan(&dirty).len() > 200,
        "the dirty text must have findings"
    );

    let mut group = criterion.benchmark_group("scan_1mb");
    group.throughput(Throughput::Bytes(SIZE as u64));
    group.bench_function("clean_all_groups", |b| {
        b.iter(|| all.scan(black_box(&clean)))
    });
    group.bench_function("clean_secret_group", |b| {
        b.iter(|| secrets.scan(black_box(&clean)))
    });
    group.bench_function("dirty_all_groups", |b| {
        b.iter(|| all.scan(black_box(&dirty)))
    });
    group.bench_function("dirty_secret_group", |b| {
        b.iter(|| secrets.scan(black_box(&dirty)))
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(4));
    targets = bench
}
criterion_main!(benches);
