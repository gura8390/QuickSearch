//! A dedicated, lazy, bounded pool. Small indexes never start worker threads;
//! failed thread creation keeps the existing serial implementation available.
use anyhow::{Result, bail};
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use std::{cmp::Ordering, sync::OnceLock};

pub(crate) const MIN_PARALLEL_ENTRIES: usize = 50_000;
pub(crate) const MAX_SCAN_TASKS: usize = 96;
const SCAN_PARTITION_GRAIN_ENTRIES: usize = 32_768;
// Interactive searches only need a small number of workers. Keeping the
// default pool at 8 bounds thread stacks, allocator arenas and private commit
// while still leaving ample parallelism for sub-millisecond queries.
const MAX_WORKERS: usize = 8;
static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
static WORKER_CONFIGURATION: OnceLock<WorkerConfiguration> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerConfiguration {
    Default,
    Benchmark { workers: usize, scan_cap: usize },
}

fn configure_parallel(
    configuration: &OnceLock<WorkerConfiguration>,
    workers: usize,
    scan_cap: usize,
) -> Result<()> {
    if !matches!(workers, 1 | 2 | 4 | 6 | 8 | 12 | 16 | 24 | 32) {
        bail!("查询线程诊断只支持 1、2、4、6、8、12、16、24 或 32 个线程。");
    }
    if !matches!(
        scan_cap,
        1 | 2 | 4 | 6 | 8 | 12 | 16 | 24 | 32 | 64 | 96 | 192
    ) {
        bail!(
            "扫描分块诊断支持 1、2、4、6、8、12、16、24、32，以及 64、96、192 块；超额分块不增加工作线程。"
        );
    }
    let requested = WorkerConfiguration::Benchmark { workers, scan_cap };
    match configuration.set(requested) {
        Ok(()) => Ok(()),
        Err(_) => match configuration.get() {
            Some(existing) if *existing == requested => Ok(()),
            Some(WorkerConfiguration::Benchmark {
                workers: existing,
                scan_cap: existing_cap,
            }) => {
                bail!(
                    "本进程查询诊断已固定为 {existing} 线程、{existing_cap} 扫描块，请启动新进程测试其他配置。"
                );
            }
            _ => bail!("查询线程池已按默认策略固定，不能再切换基准配置。"),
        },
    }
}

/// Only the explicit benchmark-server entry point calls this before loading.
/// The first pool request and diagnostic configuration race through the same
/// OnceLock: neither can replace a configuration chosen by the other. A repeat
/// of the identical diagnostic value is safe, even after the pool is created.
pub(crate) fn configure_benchmark_workers(workers: usize) -> Result<()> {
    configure_parallel(&WORKER_CONFIGURATION, workers, 6)
}

/// Diagnostic only. Neither configuration function creates the pool. Call this
/// instead of configure_benchmark_workers when selecting an explicit scan cap.
/// The old function is equivalent to this function with scan_cap=6.
pub(crate) fn configure_benchmark_parallel(workers: usize, scan_cap: usize) -> Result<()> {
    configure_parallel(&WORKER_CONFIGURATION, workers, scan_cap)
}

fn effective_scan_cap(workers: usize, requested: usize) -> usize {
    // Preserve every legacy diagnostic value's min(pool, cap) behavior.
    // New values deliberately oversubscribe tasks, never worker threads.
    if matches!(requested, 64 | 96 | 192) {
        requested
    } else {
        workers.min(requested).max(1)
    }
}

fn production_scan_cap(workers: usize) -> usize {
    workers.saturating_mul(4).clamp(1, MAX_SCAN_TASKS)
}

/// Called only inside an existing query pool.
pub(crate) fn scan_tasks() -> usize {
    let workers = rayon::current_num_threads();
    match WORKER_CONFIGURATION.get() {
        Some(WorkerConfiguration::Benchmark { scan_cap, .. }) => {
            effective_scan_cap(workers, *scan_cap)
        }
        _ => production_scan_cap(workers),
    }
}

/// Avoid waking many workers for a small index. Explicit diagnostics retain
/// their exact requested partition count so historical matrices stay usable.
pub(crate) fn scan_tasks_for(entries: usize) -> usize {
    let maximum = scan_tasks();
    if matches!(
        WORKER_CONFIGURATION.get(),
        Some(WorkerConfiguration::Benchmark { .. })
    ) {
        maximum
    } else {
        maximum.min(entries.div_ceil(SCAN_PARTITION_GRAIN_ENTRIES).max(1))
    }
}

fn parallel_state(
    configuration: &OnceLock<WorkerConfiguration>,
    pool: &OnceLock<Option<ThreadPool>>,
) -> (Option<usize>, Option<usize>, Option<usize>, usize) {
    // Pool publication happens after configuration is fixed. Observe the pool
    // first, then read the immutable configuration once, so a racing creator
    // cannot make us combine a published diagnostic pool with default caps.
    let actual = pool
        .get()
        .and_then(Option::as_ref)
        .map(ThreadPool::current_num_threads);
    let (requested_workers, requested_scan_cap) = match configuration.get().copied() {
        Some(WorkerConfiguration::Benchmark { workers, scan_cap }) => {
            (Some(workers), Some(scan_cap))
        }
        _ => (None, None),
    };
    (
        requested_workers,
        requested_scan_cap,
        actual,
        actual.map_or(0, |workers| {
            requested_scan_cap.map_or_else(
                || production_scan_cap(workers),
                |cap| effective_scan_cap(workers, cap),
            )
        }),
    )
}

/// Pure observation: neither OnceLock is initialized by this call. A zero
/// scan cap means there is no actual pool yet (or creation has failed).
pub(crate) fn benchmark_parallel_state() -> (Option<usize>, Option<usize>, Option<usize>, usize) {
    parallel_state(&WORKER_CONFIGURATION, &POOL)
}

fn build_pool(configuration: WorkerConfiguration) -> Option<ThreadPool> {
    let workers = match configuration {
        WorkerConfiguration::Default => std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS),
        WorkerConfiguration::Benchmark { workers, .. } => workers,
    };
    // Explicit one-worker diagnostics must exercise the same parallel query
    // algorithms. Default operation on a one-core machine keeps its fallback.
    if workers < 2 && configuration == WorkerConfiguration::Default {
        return None;
    }
    ThreadPoolBuilder::new()
        .num_threads(workers)
        // Keep Rust's usual worker stack allowance; this reserves address
        // space rather than committing two MiB of resident RAM per worker.
        .stack_size(2 * 1024 * 1024)
        .thread_name(|id| format!("极搜-查询-{id}"))
        .build()
        .ok()
}

pub(crate) fn pool(entries: usize) -> Option<&'static ThreadPool> {
    if entries < MIN_PARALLEL_ENTRIES {
        return None;
    }
    POOL.get_or_init(|| {
        let configuration = *WORKER_CONFIGURATION.get_or_init(|| WorkerConfiguration::Default);
        build_pool(configuration)
    })
    .as_ref()
}

pub(crate) fn sort_unstable_by<T, F>(items: &mut [T], compare: F)
where
    T: Send,
    F: Fn(&T, &T) -> Ordering + Send + Sync,
{
    if let Some(pool) = pool(items.len()) {
        pool.install(|| items.par_sort_unstable_by(compare));
    } else {
        items.sort_unstable_by(compare);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_configuration_validates_both_parameters_and_is_atomic() {
        for workers in [1, 2, 4, 6, 8, 12, 16, 24, 32] {
            for scan_cap in [1, 2, 4, 6, 8, 12, 16, 24, 32, 64, 96, 192] {
                let configuration = OnceLock::new();
                configure_parallel(&configuration, workers, scan_cap).unwrap();
                configure_parallel(&configuration, workers, scan_cap).unwrap();
                assert_eq!(
                    configuration.get(),
                    Some(&WorkerConfiguration::Benchmark { workers, scan_cap })
                );
                assert!(
                    configure_parallel(&configuration, if workers == 1 { 2 } else { 1 }, scan_cap)
                        .is_err()
                );
                assert!(
                    configure_parallel(&configuration, workers, if scan_cap == 1 { 2 } else { 1 })
                        .is_err()
                );
            }
        }
        for invalid in [
            0,
            3,
            5,
            7,
            9,
            10,
            11,
            13,
            15,
            17,
            23,
            25,
            31,
            33,
            usize::MAX,
        ] {
            let configuration = OnceLock::new();
            assert!(configure_parallel(&configuration, invalid, 6).is_err());
            assert!(configure_parallel(&configuration, 8, invalid).is_err());
            assert!(configuration.get().is_none());
        }
        let defaults = OnceLock::from(WorkerConfiguration::Default);
        assert!(configure_parallel(&defaults, 8, 6).is_err());
    }

    #[test]
    fn observation_does_not_warm_and_effective_cap_cannot_exceed_actual_pool() {
        let configuration = OnceLock::new();
        let pool = OnceLock::new();
        assert_eq!(parallel_state(&configuration, &pool), (None, None, None, 0));
        assert!(configuration.get().is_none() && pool.get().is_none());
        configure_parallel(&configuration, 1, 32).unwrap();
        assert_eq!(
            parallel_state(&configuration, &pool),
            (Some(1), Some(32), None, 0)
        );
        pool.set(build_pool(*configuration.get().unwrap())).unwrap();
        assert_eq!(
            parallel_state(&configuration, &pool),
            (Some(1), Some(32), Some(1), 1)
        );
        assert_eq!(
            pool.get()
                .unwrap()
                .as_ref()
                .unwrap()
                .install(rayon::current_num_threads),
            1
        );
    }

    #[test]
    fn production_policy_bounds_workers_and_small_work() {
        assert!(pool(MIN_PARALLEL_ENTRIES - 1).is_none());
        if let Some(pool) = pool(MIN_PARALLEL_ENTRIES) {
            assert!((2..=MAX_WORKERS).contains(&pool.current_num_threads()));
            assert_eq!(
                pool.install(scan_tasks),
                production_scan_cap(pool.current_num_threads())
            );
            assert_eq!(pool.install(|| scan_tasks_for(50_000)), 2);
            assert_eq!(pool.install(|| scan_tasks_for(100_001)), 4);
            assert_eq!(
                pool.install(|| scan_tasks_for(3_365_105)),
                production_scan_cap(pool.current_num_threads())
            );
            let mut input: Vec<_> = (0..60_000).rev().collect();
            sort_unstable_by(&mut input, Ord::cmp);
            assert!(input.windows(2).all(|pair| pair[0] <= pair[1]));
        }
    }

    #[test]
    fn diagnostic_overpartitioning_reuses_the_same_pool() {
        for cap in [64, 96, 192] {
            let configuration = OnceLock::new();
            let pool = OnceLock::new();
            configure_parallel(&configuration, 1, cap).unwrap();
            assert_eq!(
                parallel_state(&configuration, &pool),
                (Some(1), Some(cap), None, 0)
            );
            pool.set(build_pool(*configuration.get().unwrap())).unwrap();
            assert_eq!(
                parallel_state(&configuration, &pool),
                (Some(1), Some(cap), Some(1), cap)
            );
            assert_eq!(
                pool.get().unwrap().as_ref().unwrap().current_num_threads(),
                1
            );
        }
    }

    #[test]
    fn benchmark_and_default_selection_race_keeps_a_single_configuration() {
        use std::{sync::Barrier, thread};

        for _ in 0..16 {
            let configuration = OnceLock::new();
            let start = Barrier::new(3);
            thread::scope(|scope| {
                let configure = scope.spawn(|| {
                    start.wait();
                    configure_parallel(&configuration, 32, 24)
                });
                let create = scope.spawn(|| {
                    start.wait();
                    *configuration.get_or_init(|| WorkerConfiguration::Default)
                });
                start.wait();
                let result = configure.join().unwrap();
                let selected = create.join().unwrap();
                assert_eq!(configuration.get(), Some(&selected));
                match selected {
                    WorkerConfiguration::Default => assert!(result.is_err()),
                    WorkerConfiguration::Benchmark { workers, scan_cap } => {
                        assert!(result.is_ok());
                        assert_eq!((workers, scan_cap), (32, 24));
                    }
                }
            });
        }
    }
}
