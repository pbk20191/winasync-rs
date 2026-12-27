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
