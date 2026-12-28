//! `IClassFactory` for the fixed source CLSID.

use core::ffi::c_void;
use core::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_POINTER};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows_core::{BOOL, GUID, IUnknown, Interface, Ref, implement};

use crate::activate::SourceActivate;
use crate::{LIVE, ModuleRef, guard};

#[implement(IClassFactory)]
pub(crate) struct ClassFactory {
    locks: AtomicIsize,
    _module: ModuleRef,
}

impl ClassFactory {
    pub(crate) fn new() -> Self {
        Self {
            locks: AtomicIsize::new(0),
            _module: ModuleRef::new(),
        }
    }
}

impl Drop for ClassFactory {
    fn drop(&mut self) {
        // Release server locks a client leaked on this factory.
        let leaked = self.locks.swap(0, Ordering::SeqCst);
        if leaked > 0 {
            LIVE.fetch_sub(leaked as usize, Ordering::SeqCst);
        }
    }
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(&self, punkouter: Ref<IUnknown>, riid: *const GUID, ppvobject: *mut *mut c_void) -> windows_core::Result<()> {
        guard(|| {
            if ppvobject.is_null() || riid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: Non-null caller out pointer.
            unsafe { *ppvobject = core::ptr::null_mut() };
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let activate = SourceActivate::create()?;
            // SAFETY: Standard QueryInterface into the caller's out pointer.
            unsafe { activate.query(riid, ppvobject) }.ok()
        })
    }

    fn LockServer(&self, flock: BOOL) -> windows_core::Result<()> {
        if flock.as_bool() {
            self.locks.fetch_add(1, Ordering::SeqCst);
            LIVE.fetch_add(1, Ordering::SeqCst);
        } else if self.locks.fetch_sub(1, Ordering::SeqCst) > 0 {
            LIVE.fetch_sub(1, Ordering::SeqCst);
        } else {
            self.locks.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_server_ignores_underflow_and_releases_leaked_locks_on_drop() {
        let before = LIVE.load(Ordering::SeqCst);
        {
            let factory: IClassFactory = ClassFactory::new().into();
            assert_eq!(LIVE.load(Ordering::SeqCst), before + 1);
            // SAFETY: Valid COM factory interface.
            unsafe {
                factory.LockServer(false).expect("unmatched unlock is ignored");
                assert_eq!(LIVE.load(Ordering::SeqCst), before + 1);
                factory.LockServer(true).expect("lock");
                factory.LockServer(true).expect("second lock");
                assert_eq!(LIVE.load(Ordering::SeqCst), before + 3);
                factory.LockServer(false).expect("unlock");
                assert_eq!(LIVE.load(Ordering::SeqCst), before + 2);
            }
            // Drop with one leaked lock still held.
        }
        assert_eq!(LIVE.load(Ordering::SeqCst), before);
    }
}
