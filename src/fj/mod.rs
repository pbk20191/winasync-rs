//! Fork-join on the Win32 thread pool: work-stealing deques whose thieves
//! are thread-pool callbacks. **A prototype**: the scheduling is here to be
//! measured, and the API is one function.
//!
//! [`Ctx::join`] runs two closures, possibly in parallel, and returns both
//! results; [`Ctx::scope`] spawns any number of jobs and waits for them
//! all; [`Ctx::map_reduce`] and the `for_each` family split a range over
//! `join`. The shape is the usual one (Cilk, TBB, rayon):
//!
//! - whoever is running fork-join code holds a [`Ctx`], and with it a
//!   deque: [`Pool::scope`] gives one to an outside thread for the length
//!   of a call, and a thief has one for the length of its callback.
//!   Nothing is thread-local and nothing is global: the deques belong to
//!   a [`Pool`] value, and the context is passed. `ctx.join(a, b)` pushes `b`,
//!   runs `a`, then pops: if `b` is still there nobody wanted it, and it
//!   runs inline, at the cost of a push and a pop;
//! - if `b` is gone a thief has it, and the caller steals other work until
//!   `b`'s latch is set, then sleeps on the latch.
//!
//! What is different is who the thieves are. There are no worker threads
//! of this module's own. A push that finds fewer thieves than processors
//! submits the [`Pool`]'s one `TP_WORK` again -- a *ticket* -- and the callback
//! the pool runs for it steals until it finds nothing, then returns its
//! thread to the pool. So the pool decides how many threads exist, parks
//! and retires them, and sees a blocked joiner as a blocked callback; an
//! idle fork-join costs no threads at all.
//!
//! Where the machine has more than one NUMA node, a thief looks at the
//! deques of contexts on its own node first: a job stolen there was made
//! next to the memory it is likely to touch.
//!
//! The deques are fixed-size (Chase-Lev without the growth): a `join` that
//! finds its deque full runs both closures inline, which is what a
//! recursion that deep wants anyway.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicU32, AtomicUsize, Ordering::*};
use crate::common::pool::PoolRef;
use crate::common::tpctx::CtxHeader;
use core::marker::PhantomData;
use core::ops::Range;
use std::sync::Mutex;
use windows::Win32::System::Threading::{
    CallbackMayRunLong, CloseThreadpoolWork, CreateThreadpoolWork, GetActiveProcessorCount,
    GetCurrentProcessorNumberEx, GetNumaHighestNodeNumber, GetNumaProcessorNodeEx, SubmitThreadpoolWork,
    WaitForThreadpoolWorkCallbacks, WaitOnAddress, WakeByAddressAll, ALL_PROCESSOR_GROUPS,
    PTP_CALLBACK_INSTANCE, PTP_WORK,
};

/// On a cache line of its own: what one party writes all the time must not
/// share a line with what another reads all the time.
#[repr(align(64))]
struct Padded<T>(T);

impl<T> core::ops::Deref for Padded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

#[cfg(test)]
mod tests;

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// A job on a deque: a pointer to a [`StackJob`] and the function that
/// runs it. Two words, stored as two atomics so a thief's racing read is
/// defined (a torn pair is discarded by the failed CAS that follows it).
#[derive(Clone, Copy)]
struct JobRef {
    data: *const (),
    run: unsafe fn(*const (), &Ctx<'_>),
}

/// 0 while the job is pending, 1 once its result is stored, 2 while pending
/// with the owner asleep on it.
struct Latch(AtomicU32);

const PENDING: u32 = 0;
const SET: u32 = 1;
const SLEEPING: u32 = 2;

impl Latch {
    fn is_set(&self) -> bool {
        self.0.load(Acquire) == SET
    }

    /// The setter's last touch of the job: after the swap the owner may
    /// return and its frame be gone, and the wake takes only the address.
    fn set(&self) {
        let addr = &self.0 as *const AtomicU32 as *const c_void;
        if self.0.swap(SET, AcqRel) == SLEEPING {
            unsafe { WakeByAddressAll(addr) };
        }
    }

    fn sleep(&self) {
        let addr = &self.0 as *const AtomicU32 as *const c_void;
        let sleeping = SLEEPING;
        loop {
            match self.0.compare_exchange(PENDING, SLEEPING, AcqRel, Acquire) {
                Ok(_) | Err(SLEEPING) => unsafe {
                    // `None` would be a zero timeout, not an infinite one.
                    let _ = WaitOnAddress(addr, &sleeping as *const u32 as *const c_void, 4, Some(u32::MAX));
                },
                Err(_) => return,
            }
        }
    }
}

/// `b` of a `join`, living in the joiner's frame until its latch is set.
struct StackJob<F, R> {
    func: UnsafeCell<Option<F>>,
    result: UnsafeCell<Option<std::thread::Result<R>>>,
    latch: Latch,
}

impl<F: FnOnce(&Ctx<'_>) -> R + Send, R: Send> StackJob<F, R> {
    fn as_job_ref(&self) -> JobRef {
        JobRef {
            data: self as *const Self as *const (),
            run: Self::run,
        }
    }

    /// # Safety
    /// `this` is a live `StackJob<F, R>` that has not run, and the caller
    /// is the one party that took it off a deque.
    unsafe fn run(this: *const (), ctx: &Ctx<'_>) {
        let this = unsafe { &*(this as *const Self) };
        let func = unsafe { (*this.func.get()).take() }.expect("a job runs once");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(ctx)));
        unsafe { *this.result.get() = Some(result) };
        this.latch.set();
    }
}

// ---------------------------------------------------------------------------
// The deque
// ---------------------------------------------------------------------------

const CAPACITY: usize = 256;
const MASK: isize = CAPACITY as isize - 1;

/// A fixed-size Chase-Lev deque. The owner pushes and takes at the bottom,
/// thieves steal at the top; orderings after Lê, Pop, Cohen and Zappa
/// Nardelli (2013), with the fences written as `SeqCst` stores.
struct Deque {
    /// Written by thieves; apart from `bottom`, which the owner writes on
    /// every push and take.
    top: Padded<AtomicIsize>,
    bottom: Padded<AtomicIsize>,
    /// Whether a context has this deque as its own; a finished context's
    /// deque is handed to the next one.
    owned: AtomicBool,
    /// The NUMA node its context started on.
    node: AtomicU32,
    cells: [[AtomicUsize; 2]; CAPACITY],
}

impl Deque {
    fn new() -> Deque {
        Deque {
            top: Padded(AtomicIsize::new(0)),
            bottom: Padded(AtomicIsize::new(0)),
            owned: AtomicBool::new(true),
            node: AtomicU32::new(0),
            cells: [const { [AtomicUsize::new(0), AtomicUsize::new(0)] }; CAPACITY],
        }
    }

    /// Owner only. `false` when full.
    fn push(&self, job: JobRef) -> bool {
        let b = self.bottom.load(Relaxed);
        let t = self.top.load(Acquire);
        if b - t >= CAPACITY as isize {
            return false;
        }
        let cell = &self.cells[(b & MASK) as usize];
        cell[0].store(job.data as usize, Relaxed);
        cell[1].store(job.run as usize, Relaxed);
        // SeqCst: the ticket check that follows a push must not be ordered
        // before this store by the store buffer (see `offer_ticket`).
        self.bottom.store(b + 1, SeqCst);
        true
    }

    /// Owner only.
    fn take(&self) -> Option<JobRef> {
        let b = self.bottom.load(Relaxed) - 1;
        self.bottom.store(b, SeqCst);
        let t = self.top.load(SeqCst);
        if t > b {
            self.bottom.store(b + 1, Relaxed);
            return None;
        }
        let job = self.read(b);
        if t == b {
            // The last one: race the thieves for it.
            let won = self.top.compare_exchange(t, t + 1, SeqCst, Relaxed).is_ok();
            self.bottom.store(b + 1, Relaxed);
            return won.then_some(job);
        }
        Some(job)
    }

    /// Any thread. `Err(())` when it lost a race and there may be more.
    fn steal(&self) -> Result<Option<JobRef>, ()> {
        let t = self.top.load(SeqCst);
        let b = self.bottom.load(SeqCst);
        if t >= b {
            return Ok(None);
        }
        let job = self.read(t);
        match self.top.compare_exchange(t, t + 1, SeqCst, Relaxed) {
            Ok(_) => Ok(Some(job)),
            Err(_) => Err(()),
        }
    }

    fn looks_nonempty(&self) -> bool {
        self.top.load(SeqCst) < self.bottom.load(SeqCst)
    }

    fn read(&self, index: isize) -> JobRef {
        let cell = &self.cells[(index & MASK) as usize];
        let data = cell[0].load(Relaxed) as *const ();
        let run = cell[1].load(Relaxed);
        // SAFETY: a value a push stored -- or a torn pair the caller's
        // failed CAS will throw away without calling it. A fn pointer is
        // never null here: cells are read only below `bottom`.
        JobRef {
            data,
            run: unsafe { core::mem::transmute::<usize, unsafe fn(*const (), &Ctx<'_>)>(run) },
        }
    }
}

// ---------------------------------------------------------------------------
// The registry: every deque there is
// ---------------------------------------------------------------------------

/// More contexts than this at once join without a deque, which is to say
/// inline.
const MAX_DEQUES: usize = 256;

/// `repr(C)` with the header first: the work object's context is this
/// struct, and a pool whose environment finalizes releases it through the
/// header (`common::tpctx`).
#[repr(C)]
struct Registry {
    header: CtxHeader,
    /// Append-only while the pool lives; a deque is freed only with the
    /// registry, so a thief needs no protocol to read one.
    deques: [AtomicPtr<Deque>; MAX_DEQUES],
    count: AtomicUsize,
    /// Tickets outstanding: callbacks submitted and not yet returned.
    /// Every push reads it and every thief writes it, so it has its line.
    tickets: Padded<AtomicUsize>,
    /// Processors in every group: `available_parallelism` stops at one.
    max_tickets: usize,
    /// More than one NUMA node, so stealing prefers the thief's own.
    numa: bool,
    /// Written once, before the first submission.
    work: PTP_WORK,
    /// Keeps the callback environment the work object was made in.
    _pool: PoolRef,
}

// The work object is the pool's; submitting it is thread-safe.
unsafe impl Send for Registry {}
unsafe impl Sync for Registry {}

impl Drop for Registry {
    fn drop(&mut self) {
        for slot in &mut self.deques[..*self.count.get_mut()] {
            drop(unsafe { Box::from_raw(*slot.get_mut()) });
        }
    }
}

/// A fork-join scheduler on one thread pool: the deques, and the work
/// object whose callbacks steal from them. Any number may exist; each is
/// its own set of deques and its own ticket count.
///
/// Dropping it waits for thieves still on their way out. Nothing can be
/// running in it by then: [`scope`](Self::scope) borrows the pool.
pub struct Pool {
    registry: *mut Registry,
}

unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl Pool {
    /// On the process default thread pool.
    pub fn new() -> Pool {
        Self::on(PoolRef::ProcessDefault)
    }

    /// On `pool`: a `tp` runtime's (`PoolRef::Runtime`), or any callback
    /// environment a [`PoolRef`] can stand for.
    pub fn on(pool: PoolRef) -> Pool {
        unsafe fn release(ctx: *mut c_void) {
            drop(unsafe { Box::from_raw(ctx as *mut Registry) });
        }
        let env = pool.env();
        let registry = Box::into_raw(Box::new(Registry {
            // SAFETY: `release` frees what the context pointer is.
            header: unsafe { CtxHeader::new(release) },
            deques: [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_DEQUES],
            count: AtomicUsize::new(0),
            tickets: Padded(AtomicUsize::new(0)),
            max_tickets: (unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize).max(1),
            numa: {
                let mut highest = 0;
                unsafe { GetNumaHighestNodeNumber(&mut highest) }.is_ok() && highest > 0
            },
            work: PTP_WORK::default(),
            _pool: pool,
        }));
        unsafe {
            (*registry).work =
                CreateThreadpoolWork(Some(thief), Some(registry as *mut c_void), env).expect("CreateThreadpoolWork");
        }
        Pool { registry }
    }

    /// Runs `f` with a context on the calling thread. The pool's threads
    /// join in as `f` forks; the call returns when `f` does.
    pub fn scope<R>(&self, f: impl FnOnce(&Ctx<'_>) -> R) -> R {
        f(&Ctx::new(unsafe { &*self.registry }, None))
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe {
            let registry = &*self.registry;
            let finalizes = registry._pool.finalizes();
            // No scope is open, so no deque holds a job; what may remain
            // is a thief between its last empty scan and its return.
            WaitForThreadpoolWorkCallbacks(registry.work, false);
            CloseThreadpoolWork(registry.work);
            // Otherwise the environment's finalization callback frees it,
            // through the header.
            if !finalizes {
                drop(Box::from_raw(self.registry));
            }
        }
    }
}

impl Registry {
    /// A deque for a new context: a finished one's, or a new one.
    fn adopt(&self) -> Option<&Deque> {
        let n = self.count.load(Acquire);
        for slot in &self.deques[..n] {
            let deque = unsafe { &*slot.load(Acquire) };
            if deque.owned.compare_exchange(false, true, AcqRel, Relaxed).is_ok() {
                return Some(deque);
            }
        }
        let deque = Box::into_raw(Box::new(Deque::new()));
        loop {
            let n = self.count.load(Acquire);
            if n == MAX_DEQUES {
                drop(unsafe { Box::from_raw(deque) });
                return None;
            }
            // Publish the pointer before the count that makes it visible.
            if self.deques[n].compare_exchange(core::ptr::null_mut(), deque, AcqRel, Relaxed).is_ok() {
                self.count.store(n + 1, Release);
                return Some(unsafe { &*deque });
            }
            core::hint::spin_loop();
        }
    }

    /// One job from anyone's deque, scanning from `start`; on a machine
    /// with several NUMA nodes, from the deques on `node` before the rest.
    fn steal(&self, start: usize, node: u32) -> Option<JobRef> {
        let n = self.count.load(Acquire);
        if n == 0 {
            return None;
        }
        let start = start % n;
        if self.numa
            && let Some(job) = self.steal_from(start, n, Some(node))
        {
            return Some(job);
        }
        self.steal_from(start, n, None)
    }

    fn steal_from(&self, start: usize, n: usize, node: Option<u32>) -> Option<JobRef> {
        loop {
            let mut contended = false;
            for i in 0..n {
                let deque = unsafe { &*self.deques[(start + i) % n].load(Acquire) };
                if node.is_some_and(|node| deque.node.load(Relaxed) != node) {
                    continue;
                }
                match deque.steal() {
                    Ok(Some(job)) => return Some(job),
                    Ok(None) => {}
                    Err(()) => contended = true,
                }
            }
            if !contended {
                return None;
            }
        }
    }

    fn any_work(&self) -> bool {
        let n = self.count.load(Acquire);
        self.deques[..n].iter().any(|slot| unsafe { &*slot.load(Acquire) }.looks_nonempty())
    }

    /// After a push: one more thief, if there is room for one.
    ///
    /// The push stored `bottom` and this loads `tickets`; a retiring thief
    /// stores `tickets` and then loads every `bottom` (`thief`). All four
    /// are `SeqCst`, so one of the two sees the other: either this submits,
    /// or that thief finds the job and stays.
    fn offer_ticket(&self) {
        let mut tickets = self.tickets.load(SeqCst);
        while tickets < self.max_tickets {
            match self.tickets.compare_exchange_weak(tickets, tickets + 1, SeqCst, SeqCst) {
                Ok(_) => {
                    unsafe { SubmitThreadpoolWork(self.work) };
                    return;
                }
                Err(now) => tickets = now,
            }
        }
    }
}

/// How many empty scans a thief makes before it gives its thread back.
const THIEF_SPINS: u32 = 64;

/// A ticket's callback: steal until there is nothing, then return.
unsafe extern "system" fn thief(instance: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WORK) {
    // SAFETY: the work object's context, alive until the object is closed
    // and (where the pool finalizes) finalized.
    let registry = unsafe { &*(ctx as *const Registry) };
    // The context every job this callback runs is handed.
    let ctx = Ctx::new(registry, Some(instance));
    loop {
        let mut idle = 0;
        while idle < THIEF_SPINS {
            match registry.steal(ctx.next_random(), ctx.node) {
                Some(job) => {
                    unsafe { (job.run)(job.data, &ctx) };
                    idle = 0;
                }
                None => {
                    idle += 1;
                    core::hint::spin_loop();
                }
            }
        }
        registry.tickets.fetch_sub(1, SeqCst);
        if !registry.any_work() {
            return;
        }
        // Something arrived while this ticket was being handed in: take
        // one again, unless the pushers already filled the room.
        let mut tickets = registry.tickets.load(SeqCst);
        loop {
            if tickets >= registry.max_tickets {
                return;
            }
            match registry.tickets.compare_exchange_weak(tickets, tickets + 1, SeqCst, SeqCst) {
                Ok(_) => break,
                Err(now) => tickets = now,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The context
// ---------------------------------------------------------------------------

/// What fork-join code runs with: a deque to push to, and the registry to
/// steal from. [`Pool::scope`] makes one for an outside caller, and every closure
/// given to [`join`](Ctx::join) receives the one of whoever runs it -- for
/// `a` the caller's own, for `b` the caller's or a thief's.
///
/// Not `Send`: a context is one thread's for as long as it exists, which
/// is what makes its deque single-owner.
pub struct Ctx<'p> {
    registry: &'p Registry,
    /// `None` when every deque was taken: joins on this context run inline.
    deque: Option<&'p Deque>,
    rng: core::cell::Cell<usize>,
    /// The NUMA node this context started on; 0 on a one-node machine.
    node: u32,
    /// A thief's callback instance, until the pool has been told that the
    /// callback is going to block (`CallbackMayRunLong`, once).
    instance: core::cell::Cell<Option<PTP_CALLBACK_INSTANCE>>,
    _not_send: PhantomData<*const ()>,
}

impl Drop for Ctx<'_> {
    fn drop(&mut self) {
        // Empty by now: every `join` on this context took its job back or
        // waited for it. The next context gets this deque.
        if let Some(deque) = self.deque {
            deque.owned.store(false, Release);
        }
    }
}

impl<'p> Ctx<'p> {
    fn new(registry: &'p Registry, instance: Option<PTP_CALLBACK_INSTANCE>) -> Ctx<'p> {
        let deque = registry.adopt();
        let node = if registry.numa { current_node() } else { 0 };
        if let Some(deque) = deque {
            deque.node.store(node, Relaxed);
        }
        Ctx {
            registry,
            deque,
            // Seeded from the deque's address: distinct per context.
            rng: core::cell::Cell::new(deque.map_or(1, |d| d as *const Deque as usize | 1)),
            node,
            instance: core::cell::Cell::new(instance),
            _not_send: PhantomData,
        }
    }

    fn next_random(&self) -> usize {
        let mut x = self.rng.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng.set(x);
        x
    }

    /// Runs `a` and `b`, possibly in parallel, and returns both results.
    ///
    /// `a` runs here, with this context. `b` runs here too unless a pool
    /// thread takes it first, in which case it gets that thread's context.
    /// A panic in either is resumed on the caller once both have finished;
    /// if both panic, `a`'s wins.
    pub fn join<A, B, RA, RB>(&self, a: A, b: B) -> (RA, RB)
    where
        A: FnOnce(&Ctx<'_>) -> RA,
        B: FnOnce(&Ctx<'_>) -> RB + Send,
        RB: Send,
    {
        let Some(deque) = self.deque else {
            return (a(self), b(self));
        };
        let job = StackJob {
            func: UnsafeCell::new(Some(b)),
            result: UnsafeCell::new(None),
            latch: Latch(AtomicU32::new(PENDING)),
        };
        if !deque.push(job.as_job_ref()) {
            let b = job.func.into_inner().expect("never pushed");
            return (a(self), b(self));
        }
        self.registry.offer_ticket();

        // `job` is on the deque: from here to its latch this frame must
        // not unwind, so `a`'s panic is caught and carried.
        let ra = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a(self)));

        // Whatever `a` pushed it also took back, so the bottom of the
        // deque is `job` -- or `job` was stolen, and so was everything
        // older than it.
        self.help_until(&job.latch);

        let rb = job.result.into_inner().expect("the latch is set after the result");
        match (ra, rb) {
            (Ok(ra), Ok(rb)) => (ra, rb),
            (Err(panic), _) | (_, Err(panic)) => std::panic::resume_unwind(panic),
        }
    }

    /// Works until `latch` is set: this context's own deque first, then
    /// anyone's.
    fn help_until(&self, latch: &Latch) {
        while !latch.is_set() {
            match self.deque.and_then(Deque::take) {
                Some(found) => unsafe { (found.run)(found.data, self) },
                None => self.wait_for(latch),
            }
        }
    }

    /// Nothing of this context's own is left: do other work until the
    /// latch is set, then sleep.
    fn wait_for(&self, latch: &Latch) {
        let mut idle = 0;
        while !latch.is_set() {
            match self.registry.steal(self.next_random(), self.node) {
                Some(job) => {
                    unsafe { (job.run)(job.data, self) };
                    idle = 0;
                }
                None if idle < JOINER_SPINS => {
                    idle += 1;
                    core::hint::spin_loop();
                }
                None => {
                    // About to block a pool thread: say so, once per
                    // callback, so the pool can put another thread on
                    // the work this one is leaving undone.
                    if let Some(instance) = self.instance.take() {
                        let _ = unsafe { CallbackMayRunLong(instance) };
                    }
                    latch.sleep();
                    return;
                }
            }
        }
    }
}

/// The NUMA node of the processor the caller is on right now.
fn current_node() -> u32 {
    let mut node = 0u16;
    unsafe {
        let processor = GetCurrentProcessorNumberEx();
        let _ = GetNumaProcessorNodeEx(&processor, &mut node);
    }
    node as u32
}

/// How many empty scans a joiner makes before it sleeps on its latch.
const JOINER_SPINS: u32 = 64;

// ---------------------------------------------------------------------------
// scope: any number of jobs
// ---------------------------------------------------------------------------

struct ScopeState {
    /// Jobs not finished, plus one for the body.
    pending: AtomicUsize,
    /// Set by whoever takes `pending` to zero.
    latch: Latch,
    /// The first panic of a spawned job.
    panic: Mutex<Option<Box<dyn core::any::Any + Send>>>,
}

impl ScopeState {
    /// The caller's last touch of the state unless it is the one to set
    /// the latch, which the scope's owner is still waiting for.
    fn done_one(&self) {
        if self.pending.fetch_sub(1, AcqRel) == 1 {
            self.latch.set();
        }
    }
}

/// Where jobs are spawned: see [`Ctx::scope`]. `'s` is what spawned
/// closures may borrow; the scope does not return before every one of
/// them has finished.
pub struct Scope<'s, 'c> {
    state: &'c ScopeState,
    ctx: &'c Ctx<'c>,
    _invariant: PhantomData<&'s mut &'s ()>,
}

struct HeapJob<F> {
    func: F,
    state: *const ScopeState,
}

/// # Safety
/// `this` is a `Box<HeapJob<F>>` leaked by `spawn`, taken off a deque
/// once; its scope is still waiting.
unsafe fn run_heap<'s, F>(this: *const (), ctx: &Ctx<'_>)
where
    F: for<'c> FnOnce(&Scope<'s, 'c>),
{
    let job = unsafe { Box::from_raw(this as *mut HeapJob<F>) };
    let state = unsafe { &*job.state };
    let scope = Scope {
        state,
        ctx,
        _invariant: PhantomData,
    };
    let func = job.func;
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(&scope))) {
        state.panic.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(panic);
    }
    state.done_one();
}

impl<'s, 'c> Scope<'s, 'c> {
    /// The context of whoever is running this closure, for `join` and
    /// the rest inside a spawned job.
    pub fn ctx(&self) -> &Ctx<'c> {
        self.ctx
    }

    /// Queues `f` to run before the scope ends, here or on a pool thread.
    /// `f` gets the scope again, so it can spawn more.
    ///
    /// The job is one allocation. When this context's deque is full, `f`
    /// runs at once, inline.
    pub fn spawn<F>(&self, f: F)
    where
        F: for<'x> FnOnce(&Scope<'s, 'x>) + Send + 's,
    {
        self.state.pending.fetch_add(1, Relaxed);
        let job = Box::into_raw(Box::new(HeapJob {
            func: f,
            state: self.state as *const ScopeState,
        }));
        let job = JobRef {
            data: job as *const (),
            run: run_heap::<F>,
        };
        match self.ctx.deque {
            Some(deque) if deque.push(job) => self.ctx.registry.offer_ticket(),
            _ => unsafe { (job.run)(job.data, self.ctx) },
        }
    }
}

impl Ctx<'_> {
    /// Runs `body` with a [`Scope`] to spawn jobs on, and returns once
    /// `body` and every job spawned in it -- by `body` or by another job
    /// -- have finished. Jobs may borrow anything that outlives the call.
    ///
    /// A panic in `body` or in a job is resumed here after all of them
    /// are done; a job's wins over `body`'s.
    pub fn scope<'s, R>(&self, body: impl for<'c> FnOnce(&Scope<'s, 'c>) -> R) -> R {
        let state = ScopeState {
            pending: AtomicUsize::new(1),
            latch: Latch(AtomicU32::new(PENDING)),
            panic: Mutex::new(None),
        };
        let result = {
            let scope = Scope {
                state: &state,
                ctx: self,
                _invariant: PhantomData,
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&scope)))
        };
        state.done_one();
        self.help_until(&state.latch);
        if let Some(panic) = state.panic.into_inner().unwrap_or_else(|e| e.into_inner()) {
            std::panic::resume_unwind(panic);
        }
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

// ---------------------------------------------------------------------------
// Ranges and slices, split over `join`
// ---------------------------------------------------------------------------

impl Ctx<'_> {
    /// A piece small enough to stop splitting: an eighth of an even share,
    /// so that a processor that finishes early finds something to steal.
    fn grain(&self, len: usize) -> usize {
        (len / (self.registry.max_tickets * 8)).max(1)
    }

    /// Halves `range` down to pieces, runs `map` on each piece -- in
    /// parallel where processors are free -- and folds the results with
    /// `reduce`, left before right. `map` gets a whole sub-range, so its
    /// inner loop is the caller's to write; an empty `range` is one call
    /// with it.
    pub fn map_reduce<R, M, D>(&self, range: Range<usize>, map: M, reduce: D) -> R
    where
        R: Send,
        M: Fn(Range<usize>) -> R + Sync,
        D: Fn(R, R) -> R + Sync,
    {
        self.map_reduce_by(range.clone(), self.grain(range.len()), &map, &reduce)
    }

    /// [`map_reduce`](Self::map_reduce) with the piece size given: no
    /// piece longer than `grain`.
    pub fn map_reduce_by<R, M, D>(&self, range: Range<usize>, grain: usize, map: &M, reduce: &D) -> R
    where
        R: Send,
        M: Fn(Range<usize>) -> R + Sync,
        D: Fn(R, R) -> R + Sync,
    {
        if range.len() <= grain.max(1) {
            return map(range);
        }
        let mid = range.start + range.len() / 2;
        let (left, right) = self.join(
            |c| c.map_reduce_by(range.start..mid, grain, map, reduce),
            |c| c.map_reduce_by(mid..range.end, grain, map, reduce),
        );
        reduce(left, right)
    }

    /// Calls `f` with every index in `range`.
    pub fn for_each_index(&self, range: Range<usize>, f: impl Fn(usize) + Sync) {
        self.map_reduce(range, |piece| piece.for_each(&f), |(), ()| ());
    }

    /// Calls `f` with every item.
    pub fn for_each<T: Sync>(&self, items: &[T], f: impl Fn(&T) + Sync) {
        self.map_reduce(0..items.len(), |piece| items[piece].iter().for_each(&f), |(), ()| ());
    }

    /// Calls `f` with every item, mutably.
    pub fn for_each_mut<T: Send>(&self, items: &mut [T], f: impl Fn(&mut T) + Sync) {
        fn halve<T: Send, F: Fn(&mut T) + Sync>(ctx: &Ctx<'_>, items: &mut [T], grain: usize, f: &F) {
            if items.len() <= grain {
                return items.iter_mut().for_each(f);
            }
            let (left, right) = items.split_at_mut(items.len() / 2);
            ctx.join(|c| halve(c, left, grain, f), |c| halve(c, right, grain, f));
        }
        halve(self, items, self.grain(items.len()), &f);
    }
}
