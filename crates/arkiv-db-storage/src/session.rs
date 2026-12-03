//! Read sessions: the object reads one request makes on one thread share
//! store state.
//!
//! A host begins a session on the thread that serves a read ([`begin`]) and
//! ends it when the read ends, by dropping the [`Session`]. While it is
//! open, a store may keep state for the object reads made on this thread in
//! the session ([`with_state`]): the redb store keeps one read transaction
//! and the tables it opened, instead of beginning a transaction for every
//! object read. Ending the session drops that state, so nothing a store
//! keeps outlives the request. Reads on a thread without a session are
//! unaffected.
//!
//! A store keeps only state under which every read answers exactly what the
//! same read would answer without the session; `arkiv-db-redb` documents
//! its argument. Without a session, the check is one read of a thread-local
//! counter ([`active`]).
//!
//! Sessions nest: a session begun while one is open on the thread joins it,
//! and the state is dropped when the outermost one ends. A guard stays on
//! its thread (it is neither `Send` nor `Sync`).

use std::{
    any::Any,
    cell::{Cell, RefCell},
    marker::PhantomData,
};

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static STATE: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// An open read session on this thread, from [`begin`]. Dropping it ends
/// the session (the outermost one, if sessions nest) and drops the state
/// stores kept in it.
#[must_use = "dropping the guard ends the session"]
#[derive(Debug)]
pub struct Session {
    /// Keeps the guard on its thread.
    _thread: PhantomData<*const ()>,
}

/// Begins a read session on this thread, or joins the one already open.
pub fn begin() -> Session {
    DEPTH.set(DEPTH.get() + 1);
    Session {
        _thread: PhantomData,
    }
}

/// Whether a read session is open on this thread.
#[inline]
pub fn active() -> bool {
    DEPTH.get() > 0
}

impl Drop for Session {
    fn drop(&mut self) {
        let depth = DEPTH.get().saturating_sub(1);
        DEPTH.set(depth);
        if depth == 0 {
            // Taken out first, so the states drop with the slot free.
            let states = STATE.with(|slot| {
                slot.try_borrow_mut()
                    .map(|mut states| std::mem::take(&mut *states))
                    .unwrap_or_default()
            });
            drop(states);
        }
    }
}

/// Runs `f` on this thread's session state of type `T` that `owned` picks
/// (a store tells its own state from another store's), first creating it
/// with `create` if the session has none yet.
///
/// `None`, calling nothing, if no session is open on this thread or if a
/// call to `with_state` on this thread is already running `f` (the state is
/// borrowed): the caller then reads as it would without a session.
pub fn with_state<T: 'static, R>(
    owned: impl Fn(&T) -> bool,
    create: impl FnOnce() -> T,
    f: impl FnOnce(&mut T) -> R,
) -> Option<R> {
    if !active() {
        return None;
    }
    STATE.with(|slot| {
        let mut states = slot.try_borrow_mut().ok()?;
        let index = match states
            .iter()
            .position(|state| state.downcast_ref::<T>().is_some_and(&owned))
        {
            Some(index) => index,
            None => {
                states.push(Box::new(create()));
                states.len() - 1
            }
        };
        Some(f(states[index].downcast_mut::<T>()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    /// A state that counts its drops.
    struct Counted(u32, Rc<Cell<u32>>);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.1.set(self.1.get() + 1);
        }
    }

    #[test]
    fn state_lives_exactly_as_long_as_the_session() {
        let drops = Rc::new(Cell::new(0));
        assert!(!active());
        assert_eq!(
            with_state(|_: &Counted| true, || unreachable!(), |_| ()),
            None
        );
        let session = begin();
        assert!(active());
        let created = Cell::new(0);
        for expected in 1..=3 {
            let seen = with_state(
                |state: &Counted| state.0 == 7,
                || {
                    created.set(created.get() + 1);
                    Counted(7, drops.clone())
                },
                |_| expected,
            );
            assert_eq!(seen, Some(expected));
        }
        // One state per owner, created once.
        assert_eq!(created.get(), 1);
        let other = with_state(
            |state: &Counted| state.0 == 8,
            || Counted(8, drops.clone()),
            |s| s.0,
        );
        assert_eq!(other, Some(8));
        assert_eq!(drops.get(), 0);
        drop(session);
        assert!(!active());
        assert_eq!(drops.get(), 2);
        // A new session starts empty.
        let _session = begin();
        let fresh = Cell::new(false);
        with_state(
            |state: &Counted| state.0 == 7,
            || {
                fresh.set(true);
                Counted(7, drops.clone())
            },
            |_| (),
        );
        assert!(fresh.get());
    }

    #[test]
    fn nested_sessions_join_and_reentry_falls_back() {
        let drops = Rc::new(Cell::new(0));
        let outer = begin();
        with_state(|_: &Counted| true, || Counted(1, drops.clone()), |_| ());
        let inner = begin();
        // Re-entering while the state is borrowed answers `None`.
        let nested = with_state(
            |_: &Counted| true,
            || unreachable!(),
            |_| with_state(|_: &Counted| true, || unreachable!(), |_| ()),
        );
        assert_eq!(nested, Some(None));
        drop(inner);
        assert!(active());
        assert_eq!(drops.get(), 0);
        drop(outer);
        assert!(!active());
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_panic_inside_ends_the_session_on_unwind() {
        let drops = Rc::new(Cell::new(0));
        let inside = drops.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _session = begin();
            with_state(|_: &Counted| true, || Counted(1, inside.clone()), |_| ());
            panic!("job failed");
        }));
        assert!(result.is_err());
        assert!(!active());
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn sessions_are_per_thread() {
        let _session = begin();
        std::thread::spawn(|| assert!(!active())).join().unwrap();
        assert!(active());
    }
}
