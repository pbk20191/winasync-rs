use super::*;
use std::sync::atomic::AtomicUsize;

fn fib(ctx: &Ctx, n: u32) -> u64 {
    if n < 2 {
        return n as u64;
    }
    let (a, b) = ctx.join(|c| fib(c, n - 1), |c| fib(c, n - 2));
    a + b
}

fn sum(ctx: &Ctx, xs: &[u64]) -> u64 {
    if xs.len() <= 1024 {
        return xs.iter().sum();
    }
    let (l, r) = xs.split_at(xs.len() / 2);
    let (a, b) = ctx.join(|c| sum(c, l), |c| sum(c, r));
    a + b
}

#[test]
fn fib_is_right() {
    assert_eq!(Pool::new().scope(|c| fib(c, 27)), 196_418);
}

#[test]
fn borrows_the_callers_stack() {
    let xs: Vec<u64> = (0..1_000_000).collect();
    assert_eq!(Pool::new().scope(|c| sum(c, &xs)), 499_999_500_000);
}

/// More than one thread actually runs jobs: the point of the exercise.
#[test]
fn work_reaches_pool_threads() {
    use std::collections::HashSet;
    use std::sync::Mutex;
    let seen = Mutex::new(HashSet::new());
    fn spread(ctx: &Ctx, depth: u32, seen: &Mutex<HashSet<std::thread::ThreadId>>) {
        if depth == 0 {
            // Long enough that an idle processor has time to steal.
            let mut x = 0u64;
            for i in 0..200_000u64 {
                x = x.wrapping_mul(31).wrapping_add(std::hint::black_box(i));
            }
            std::hint::black_box(x);
            seen.lock().unwrap().insert(std::thread::current().id());
            return;
        }
        ctx.join(|c| spread(c, depth - 1, seen), |c| spread(c, depth - 1, seen));
    }
    Pool::new().scope(|c| spread(c, 8, &seen));
    let threads = seen.lock().unwrap().len();
    if std::thread::available_parallelism().map_or(1, |n| n.get()) > 1 {
        assert!(threads > 1, "every leaf ran on the caller");
    }
}

#[test]
fn a_panic_in_b_waits_for_a() {
    let a_ran = AtomicUsize::new(0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Pool::new().scope(|c| {
            c.join(
                |_| {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    a_ran.store(1, SeqCst);
                },
                |_| panic!("b"),
            )
        })
    }));
    assert!(caught.is_err());
    assert_eq!(a_ran.load(SeqCst), 1);
}

#[test]
fn a_panic_in_a_waits_for_b() {
    let b_ran = AtomicUsize::new(0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Pool::new().scope(|c| c.join(|_| panic!("a"), |_| b_ran.store(1, SeqCst)))
    }));
    assert!(caught.is_err());
    assert_eq!(b_ran.load(SeqCst), 1);
}

/// Deeper than the deque: the overflow runs inline and the answer holds.
#[test]
fn a_full_deque_runs_inline() {
    fn chain(ctx: &Ctx, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let (a, b) = ctx.join(|c| chain(c, n - 1), |_| 1);
        a + b
    }
    assert_eq!(Pool::new().scope(|c| chain(c, CAPACITY as u32 * 2)), CAPACITY as u32 * 2);
}

/// Many outside scopes at once: deques are adopted, handed back and
/// adopted again.
#[test]
fn many_callers() {
    let pool = std::sync::Arc::new(Pool::new());
    for _ in 0..4 {
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let pool = pool.clone();
                std::thread::spawn(move || pool.scope(|c| fib(c, 20)))
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), 6765);
        }
    }
}

/// Pools are values: made and dropped over and over, two at once, and a
/// drop right after the work, while thieves are still leaving.
#[test]
fn pools_come_and_go() {
    for _ in 0..200 {
        let (a, b) = (Pool::new(), Pool::new());
        assert_eq!(a.scope(|c| fib(c, 12)), 144);
        assert_eq!(b.scope(|c| fib(c, 12)), 144);
    }
}

/// On a `tp` runtime's pool, whose environment finalizes the context.
#[cfg(feature = "tp")]
#[test]
fn on_a_runtime_pool() {
    let rt = crate::tp::Runtime::new();
    for _ in 0..50 {
        let pool = Pool::on(crate::common::pool::PoolRef::Runtime(rt.clone()));
        assert_eq!(pool.scope(|c| fib(c, 16)), 987);
    }
}

#[test]
fn scope_waits_for_every_spawn() {
    let count = AtomicUsize::new(0);
    Pool::new().scope(|c| {
        c.scope(|s| {
            for _ in 0..1000 {
                s.spawn(|_| {
                    count.fetch_add(1, SeqCst);
                });
            }
        })
    });
    assert_eq!(count.load(SeqCst), 1000);
}

/// A job spawns into the scope it runs in, and joins with its own context.
#[test]
fn spawned_jobs_spawn_and_join() {
    fn tree<'s>(s: &Scope<'s, '_>, depth: u32, count: &'s AtomicUsize) {
        count.fetch_add(fib(s.ctx(), 5) as usize, SeqCst);
        if depth > 0 {
            s.spawn(move |s| tree(s, depth - 1, count));
            s.spawn(move |s| tree(s, depth - 1, count));
        }
    }
    let count = AtomicUsize::new(0);
    Pool::new().scope(|c| c.scope(|s| tree(s, 10, &count)));
    // 2^11 - 1 nodes, fib(5) = 5 each.
    assert_eq!(count.load(SeqCst), 2047 * 5);
}

#[test]
fn a_panic_in_a_spawn_waits_for_the_rest() {
    let count = AtomicUsize::new(0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Pool::new().scope(|c| {
            c.scope(|s| {
                s.spawn(|_| panic!("spawned"));
                for _ in 0..100 {
                    s.spawn(|_| {
                        count.fetch_add(1, SeqCst);
                    });
                }
            })
        })
    }));
    assert!(caught.is_err());
    assert_eq!(count.load(SeqCst), 100);
}

#[test]
fn map_reduce_keeps_order() {
    // Concatenation is not commutative: left before right, or this fails.
    let got = Pool::new().scope(|c| {
        c.map_reduce(
            0..10_000,
            |piece| piece.collect::<Vec<usize>>(),
            |mut a, b| {
                a.extend(b);
                a
            },
        )
    });
    assert_eq!(got, (0..10_000).collect::<Vec<_>>());
    let empty = Pool::new().scope(|c| c.map_reduce(0..0, |piece| piece.len(), |a, b| a + b));
    assert_eq!(empty, 0);
}

#[test]
fn for_each_reaches_every_item_once() {
    let pool = Pool::new();
    let mut xs: Vec<u64> = (0..100_000).collect();
    pool.scope(|c| c.for_each_mut(&mut xs, |x| *x *= 2));
    assert!(xs.iter().enumerate().all(|(i, &x)| x == i as u64 * 2));
    let total = AtomicUsize::new(0);
    pool.scope(|c| {
        c.for_each(&xs, |&x| {
            total.fetch_add(x as usize, Relaxed);
        })
    });
    assert_eq!(total.load(SeqCst), 99_999 * 100_000);
    let hits: Vec<AtomicUsize> = (0..5000).map(|_| AtomicUsize::new(0)).collect();
    pool.scope(|c| {
        c.for_each_index(0..hits.len(), |i| {
            hits[i].fetch_add(1, Relaxed);
        })
    });
    assert!(hits.iter().all(|h| h.load(SeqCst) == 1));
}
