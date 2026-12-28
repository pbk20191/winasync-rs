//! Reference tracking: letting a garbage collector see through an event.
//!
//! A handler that captures its own event source is a cycle the collector
//! cannot break when the source is a COM object: the source holds the
//! handler with a COM reference, a COM reference is a root, and the handler
//! holds the source. `listener.ConnectionReceived += (s, e) => listener...`
//! in C# is all it takes.
//!
//! XAML solved this for itself with the *reference tracker* interfaces
//! (`windows.ui.xaml.hosting.referencetracker.h`), and .NET's `ComWrappers`
//! -- so CsWinRT, which asks for `TrackerObject` / `TrackerSupport` on
//! everything it wraps -- speaks them to any object that answers:
//!
//! * the source implements [`IReferenceTracker`]; during a collection the
//!   runtime asks it which managed objects it holds
//!   ([`IReferenceTracker_Impl::FindTrackerTargets`]) and treats each as
//!   reachable *from the source's managed wrapper*, not as a root;
//! * the handler's wrapper implements [`IReferenceTrackerTarget`]; the
//!   source holds it with a *tracker* reference in place of a COM one, so
//!   the wrapper stays but does not root its object;
//! * a source that native code can still raise from *pegs* its targets,
//!   which makes them roots again for as long as that lasts.
//!
//! [`TrackedEvent`] is an event that holds handlers that way when they
//! offer it and the ordinary way when they do not (C++, Python, Rust).
//! Nothing here is specific to .NET, and nothing is registered anywhere:
//! the runtime finds the interface by `QueryInterface`.

#![allow(non_snake_case)]

use core::ffi::c_void;
use std::sync::Mutex;

use windows_core::{HRESULT, IUnknown, IUnknown_Vtbl, Interface, Result, implement, interface};

use crate::comio::unload::ModuleRef;

const S_OK: HRESULT = HRESULT(0);
const E_POINTER: HRESULT = HRESULT(0x80004003u32 as i32);

/// A managed object's wrapper, as the object's native holder sees it.
#[interface("64bd43f8-bfee-4ec4-b7eb-2935158dae21")]
pub unsafe trait IReferenceTrackerTarget: IUnknown {
    unsafe fn AddRefFromReferenceTracker(&self) -> u32;
    unsafe fn ReleaseFromReferenceTracker(&self) -> u32;
    unsafe fn Peg(&self) -> HRESULT;
    unsafe fn Unpeg(&self) -> HRESULT;
}

/// What the runtime hands [`IReferenceTracker_Impl::FindTrackerTargets`].
#[interface("04b3486c-4687-4229-8d14-505ab584dd88")]
pub unsafe trait IFindReferenceTargetsCallback: IUnknown {
    unsafe fn FoundTrackerTarget(&self, target: *mut c_void) -> HRESULT;
}

/// A native object that holds managed ones and says which.
#[interface("11d3b13a-180e-4789-a8be-7712882893e6")]
pub unsafe trait IReferenceTracker: IUnknown {
    unsafe fn ConnectFromTrackerSource(&self) -> HRESULT;
    unsafe fn DisconnectFromTrackerSource(&self) -> HRESULT;
    unsafe fn FindTrackerTargets(&self, callback: *mut c_void) -> HRESULT;
    unsafe fn GetReferenceTrackerManager(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn AddRefFromTrackerSource(&self) -> HRESULT;
    unsafe fn ReleaseFromTrackerSource(&self) -> HRESULT;
    unsafe fn PegFromTrackerSource(&self) -> HRESULT;
}

/// The tracker side's per-process object, which the runtime tells about
/// each collection.
#[interface("3cf184b4-7ccb-4dda-8455-7e6ce99a3298")]
pub unsafe trait IReferenceTrackerManager: IUnknown {
    unsafe fn ReferenceTrackingStarted(&self) -> HRESULT;
    unsafe fn FindTrackerTargetsCompleted(&self, find_failed: u8) -> HRESULT;
    unsafe fn ReferenceTrackingCompleted(&self) -> HRESULT;
    unsafe fn SetReferenceTrackerHost(&self, host: *mut c_void) -> HRESULT;
}

/// The manager a runtime asks the first tracker object it meets for.
///
/// XAML's does a graph walk of its own at the start of each collection, to
/// peg what its live tree reaches. Here pegging is kept current as it
/// changes ([`TrackedEvent::set_pegged`]), so there is nothing to do when a
/// collection starts and nothing to remember between them: the manager has
/// no state, and each request for one may as well get a new one.
///
/// It pins the module, and the runtime never lets go of it: a process whose
/// collector has met a comio object keeps the DLL for good.
#[implement(IReferenceTrackerManager)]
struct Manager {
    _module: ModuleRef,
}

impl IReferenceTrackerManager_Impl for Manager_Impl {
    unsafe fn ReferenceTrackingStarted(&self) -> HRESULT {
        S_OK
    }
    unsafe fn FindTrackerTargetsCompleted(&self, _: u8) -> HRESULT {
        S_OK
    }
    unsafe fn ReferenceTrackingCompleted(&self) -> HRESULT {
        S_OK
    }
    unsafe fn SetReferenceTrackerHost(&self, _: *mut c_void) -> HRESULT {
        S_OK
    }
}

/// `IReferenceTracker::GetReferenceTrackerManager`, for every source.
///
/// # Safety
/// `value` is null or valid for a write.
pub(crate) unsafe fn manager(value: *mut *mut c_void) -> HRESULT {
    if value.is_null() {
        return E_POINTER;
    }
    let manager: IReferenceTrackerManager = Manager { _module: ModuleRef::new() }.into();
    unsafe { *value = manager.into_raw() };
    S_OK
}

/// A tracker reference on a managed object's wrapper.
///
/// The wrapper's memory lives while either of its counts is above zero, so
/// the pointer is good for as long as this is; the object behind it is
/// another matter, and [`resolve`](Self::resolve) is how to find out.
struct Target(*mut c_void);

// A wrapper that offers tracker support is free-threaded: the collector
// calls it from whichever thread it runs on.
unsafe impl Send for Target {}

impl Target {
    /// Trades the caller's interest in `handler` for a tracker reference,
    /// if its wrapper offers one.
    fn new(handler: &IUnknown) -> Option<Self> {
        let target = handler.cast::<IReferenceTrackerTarget>().ok()?;
        unsafe { target.AddRefFromReferenceTracker() };
        // `target`'s COM reference goes at the end of this function; the
        // tracker reference is what holds the wrapper from here on.
        Some(Self(target.as_raw()))
    }

    fn get(&self) -> &IReferenceTrackerTarget {
        // Never null: it came from a successful `QueryInterface`.
        unsafe { IReferenceTrackerTarget::from_raw_borrowed(&self.0).unwrap_unchecked() }
    }

    fn peg(&self, pegged: bool) {
        unsafe {
            let _ = if pegged { self.get().Peg() } else { self.get().Unpeg() };
        }
    }

    /// A COM reference to the handler, for the length of a call; `None`
    /// when its object has been collected.
    fn resolve<H: Interface>(&self) -> Option<H> {
        self.get().cast::<H>().ok()
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe { self.get().ReleaseFromReferenceTracker() };
    }
}

/// An event whose handlers a collector can see.
///
/// A handler that offers [`IReferenceTrackerTarget`] is held with a tracker
/// reference and reported by [`report`](Self::report); any other is held as
/// [`windows_core::Event`] holds it. Tokens are the handler's address
/// either way.
pub(crate) struct TrackedEvent<H: Interface> {
    plain: windows_core::Event<H>,
    tracked: Mutex<Tracked>,
}

struct Tracked {
    pegged: bool,
    targets: Vec<Target>,
}

impl<H: Interface> TrackedEvent<H> {
    pub(crate) fn new() -> Self {
        Self {
            plain: windows_core::Event::new(),
            tracked: Mutex::new(Tracked { pegged: false, targets: Vec::new() }),
        }
    }

    pub(crate) fn add(&self, handler: &H) -> Result<i64> {
        let unknown: IUnknown = handler.cast()?;
        let Some(target) = Target::new(&unknown) else {
            return self.plain.add(handler);
        };
        let token = target.0 as i64;
        let mut tracked = self.tracked.lock().unwrap();
        // Pegged before it is listed, so that a collection between the two
        // finds it either unlisted and still held by the caller, or pegged.
        target.peg(tracked.pegged);
        tracked.targets.push(target);
        Ok(token)
    }

    pub(crate) fn remove(&self, token: i64) {
        let removed = {
            let mut tracked = self.tracked.lock().unwrap();
            tracked
                .targets
                .iter()
                .position(|t| t.0 as i64 == token)
                .map(|i| tracked.targets.remove(i))
        };
        match removed {
            // Released outside the lock: the last reference frees a wrapper.
            Some(target) => drop(target),
            None => self.plain.remove(token),
        }
    }

    pub(crate) fn clear(&self) {
        let targets = core::mem::take(&mut self.tracked.lock().unwrap().targets);
        drop(targets);
        self.plain.clear();
    }

    /// Whether native code can raise this event without managed code's
    /// help. While it can, the handlers are roots; while it cannot, they
    /// live exactly as long as something managed reaches the source.
    pub(crate) fn set_pegged(&self, pegged: bool) {
        let mut tracked = self.tracked.lock().unwrap();
        tracked.pegged = pegged;
        for target in &tracked.targets {
            target.peg(pegged);
        }
    }

    /// Calls every handler. A tracked one is called through a COM reference
    /// taken for the call, and skipped if its object is gone.
    pub(crate) fn call(&self, mut f: impl FnMut(&H) -> Result<()>) {
        self.plain.call(&mut f);
        // Resolved under the lock, called outside it: a handler may add or
        // remove handlers, and a collection must never find this lock held
        // by a thread that is waiting to enter managed code.
        let handlers: Vec<H> = {
            let tracked = self.tracked.lock().unwrap();
            tracked.targets.iter().filter_map(Target::resolve).collect()
        };
        for handler in &handlers {
            let _ = f(handler);
        }
    }

    /// `IReferenceTracker::FindTrackerTargets`: tells the collector which
    /// managed objects this event holds.
    ///
    /// Called with every managed thread stopped. A thread inside native
    /// code is not stopped, so the lock is only ever briefly someone
    /// else's.
    ///
    /// # Safety
    /// `callback` is null or an `IFindReferenceTargetsCallback`.
    pub(crate) unsafe fn report(&self, callback: *mut c_void) -> HRESULT {
        let Some(callback) = (unsafe { IFindReferenceTargetsCallback::from_raw_borrowed(&callback) }) else {
            return E_POINTER;
        };
        let tracked = self.tracked.lock().unwrap();
        for target in &tracked.targets {
            let hr = unsafe { callback.FoundTrackerTarget(target.0) };
            if hr.is_err() {
                return hr;
            }
        }
        S_OK
    }
}
