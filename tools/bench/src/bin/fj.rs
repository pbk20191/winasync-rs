//! `winasync::fj` against rayon on the same fork-join workloads.
//!
//! `cargo run --release --bin fj`
//!
//! - `fib`: no cutoff, so nearly all the time is scheduling overhead;
//! - `sum`: a slice halved down to 4096-element leaves, so the work is real
//!   and the question is speedup;
//! - `burst`: a small parallel sum from an idle pool, over and over, so the
//!   cost of getting thieves started is on every round.

use std::time::{Duration, Instant};
use winasync::fj::{Ctx, Pool};

fn fib_seq(n: u32) -> u64 {
    if n < 2 { n as u64 } else { fib_seq(std::hint::black_box(n - 1)) + fib_seq(n - 2) }
}
fn fib_fj(c: &Ctx, n: u32) -> u64 {
    if n < 2 {
        return n as u64;
    }
    let (a, b) = c.join(|c| fib_fj(c, n - 1), |c| fib_fj(c, n - 2));
    a + b
}
fn fib_rayon(n: u32) -> u64 {
    if n < 2 {
        return n as u64;
    }
    let (a, b) = rayon::join(|| fib_rayon(n - 1), || fib_rayon(n - 2));
    a + b
}

const LEAF: usize = 4096;
fn leaf(xs: &[u64]) -> u64 {
    // splitmix64 per element: enough arithmetic that the sum is bound by
    // processors and not by memory bandwidth.
    xs.iter().fold(0u64, |a, &x| {
        let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        a.wrapping_add(z ^ (z >> 31))
    })
}
fn sum_fj(c: &Ctx, xs: &[u64]) -> u64 {
    if xs.len() <= LEAF {
        return leaf(xs);
    }
    let (l, r) = xs.split_at(xs.len() / 2);
    let (a, b) = c.join(|c| sum_fj(c, l), |c| sum_fj(c, r));
    a.wrapping_add(b)
}
fn sum_rayon(xs: &[u64]) -> u64 {
    if xs.len() <= LEAF {
        return leaf(xs);
    }
    let (l, r) = xs.split_at(xs.len() / 2);
    let (a, b) = rayon::join(|| sum_rayon(l), || sum_rayon(r));
    a.wrapping_add(b)
}

/// Best and median of `rounds` runs.
fn time<R: PartialEq + std::fmt::Debug>(rounds: usize, expect: &R, mut f: impl FnMut() -> R) -> (Duration, Duration) {
    let mut times: Vec<Duration> = (0..rounds)
        .map(|_| {
            let start = Instant::now();
            let got = f();
            let took = start.elapsed();
            assert_eq!(&got, expect);
            took
        })
        .collect();
    times.sort();
    (times[0], times[times.len() / 2])
}

fn row(name: &str, who: &str, (best, median): (Duration, Duration), base: Duration) {
    println!(
        "{name:<8} {who:<8} best {:>9.3} ms  median {:>9.3} ms  x{:.2} of seq",
        best.as_secs_f64() * 1e3,
        median.as_secs_f64() * 1e3,
        base.as_secs_f64() / best.as_secs_f64()
    );
}

fn main() {
    println!("processors: {}", std::thread::available_parallelism().unwrap());
    // Both pools warm before anything is timed.
    let pool = Pool::new();
    rayon::join(|| (), || ());
    pool.scope(|c| c.join(|_| (), |_| ()));

    let n = 38;
    let want = fib_seq(n);
    let seq = time(5, &want, || fib_seq(n));
    row("fib", "seq", seq, seq.0);
    row("fib", "rayon", time(7, &want, || fib_rayon(n)), seq.0);
    row("fib", "fj", time(7, &want, || pool.scope(|c| fib_fj(c, n))), seq.0);

    let xs: Vec<u64> = (0..16_000_000u64).collect();
    let want = leaf_chunks(&xs);
    let seq = time(5, &want, || leaf_chunks(&xs));
    row("sum", "seq", seq, seq.0);
    row("sum", "rayon", time(9, &want, || sum_rayon(&xs)), seq.0);
    row("sum", "fj", time(9, &want, || pool.scope(|c| sum_fj(c, &xs))), seq.0);

    // 2000 rounds of a 256 KiB-element sum, 200us apart: every round finds
    // the thieves gone (fj) or asleep (rayon).
    let small = &xs[..262_144];
    let want = leaf_chunks(small);
    let gap = Duration::from_micros(200);
    let burst = |f: &mut dyn FnMut() -> u64| {
        let mut total = Duration::ZERO;
        for _ in 0..2000 {
            let start = Instant::now();
            assert_eq!(f(), want);
            total += start.elapsed();
            let until = Instant::now() + gap;
            while Instant::now() < until {
                std::hint::spin_loop();
            }
        }
        total / 2000
    };
    let seq = burst(&mut || leaf_chunks(small));
    println!("burst    seq      mean {:>9.1} us", seq.as_secs_f64() * 1e6);
    let r = burst(&mut || sum_rayon(small));
    println!("burst    rayon    mean {:>9.1} us  x{:.2} of seq", r.as_secs_f64() * 1e6, seq.as_secs_f64() / r.as_secs_f64());
    let f = burst(&mut || pool.scope(|c| sum_fj(c, small)));
    println!("burst    fj       mean {:>9.1} us  x{:.2} of seq", f.as_secs_f64() * 1e6, seq.as_secs_f64() / f.as_secs_f64());
}

/// The sequential sum, in the same leaves the parallel ones use.
fn leaf_chunks(xs: &[u64]) -> u64 {
    xs.chunks(LEAF).fold(0u64, |a, c| a.wrapping_add(leaf(c)))
}
