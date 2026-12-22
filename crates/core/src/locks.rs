//! The locks of the store. There is one order: `state` first, then `private` or
//! `directory`, and nothing that takes `state` is called with either of those
//! held. A debug build panics where a thread breaks it, so a test that only
//! passes through such a place fails, without a second thread to deadlock with.

use parking_lot::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::ops::{Deref, DerefMut};

#[cfg(debug_assertions)]
thread_local! {
    static INNER_HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn check_outer() {
    #[cfg(debug_assertions)]
    INNER_HELD.with(|held| assert_eq!(held.get(), 0, "`state` is taken before `private` and `directory`, never after"));
}

/// The lock everything else is taken under.
pub struct Outer<T>(RwLock<T>);

impl<T> Outer<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }

    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        check_outer();
        self.0.read()
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        check_outer();
        self.0.write()
    }

    #[cfg(test)]
    pub fn try_write_for(&self, wait: std::time::Duration) -> Option<RwLockWriteGuard<'_, T>> {
        self.0.try_write_for(wait)
    }
}

pub struct InnerMutex<T>(Mutex<T>);

impl<T> InnerMutex<T> {
    pub fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub fn lock(&self) -> InnerGuard<MutexGuard<'_, T>> {
        InnerGuard::new(self.0.lock())
    }
}

pub struct InnerRwLock<T>(RwLock<T>);

impl<T> InnerRwLock<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }

    pub fn read(&self) -> InnerGuard<RwLockReadGuard<'_, T>> {
        InnerGuard::new(self.0.read())
    }

    pub fn write(&self) -> InnerGuard<RwLockWriteGuard<'_, T>> {
        InnerGuard::new(self.0.write())
    }
}

pub struct InnerGuard<G>(G);

impl<G> InnerGuard<G> {
    fn new(guard: G) -> Self {
        #[cfg(debug_assertions)]
        INNER_HELD.with(|held| held.set(held.get() + 1));
        Self(guard)
    }
}

impl<G> Drop for InnerGuard<G> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        INNER_HELD.with(|held| held.set(held.get() - 1));
    }
}

impl<G: Deref> Deref for InnerGuard<G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.0
    }
}

impl<G: DerefMut> DerefMut for InnerGuard<G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.0
    }
}
