//! COM, and the shell's virtual desktops, which are reached through it.

use std::{
    marker::PhantomData,
    sync::{Mutex, OnceLock, PoisonError},
};

use windows::{
    Win32::{
        Foundation::{HWND, RPC_E_CHANGED_MODE},
        System::Com::{
            CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance,
            CoIncrementMTAUsage, CoInitializeEx, CoUninitialize,
        },
        UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager},
    },
    core::{BOOL, Error, GUID},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Apartment {
    Multithreaded,
    SingleThreaded,
}

/// COM on the current thread, for as long as this lives. It cannot leave its thread, because it is
/// this thread's initialization that it takes back.
pub(crate) struct ComApartment {
    /// The one this thread is in, which is not always the one that was asked for.
    apartment: Apartment,
    thread: PhantomData<*const ()>,
}

impl ComApartment {
    /// Joins the multithreaded apartment.
    pub(crate) fn multithreaded() -> Result<Self, Error> {
        Self::initialize(Apartment::Multithreaded)
    }

    /// Joins a single-threaded apartment, as a thread that owns windows needs.
    pub(crate) fn single_threaded() -> Result<Self, Error> {
        Self::initialize(Apartment::SingleThreaded)
    }

    fn initialize(wanted: Apartment) -> Result<Self, Error> {
        match Self::join(wanted) {
            // The thread is in the other kind of apartment already and stays there, where COM works
            // too. Joining that one counts this use of it, so COM does not end with the other.
            Err(error) if error.code() == RPC_E_CHANGED_MODE => Self::join(match wanted {
                Apartment::Multithreaded => Apartment::SingleThreaded,
                Apartment::SingleThreaded => Apartment::Multithreaded,
            }),
            joined => joined,
        }
    }

    fn join(apartment: Apartment) -> Result<Self, Error> {
        let model = match apartment {
            Apartment::Multithreaded => COINIT_MULTITHREADED,
            Apartment::SingleThreaded => COINIT_APARTMENTTHREADED,
        };
        // SAFETY: Initializes COM for this thread and takes no pointers.
        unsafe { CoInitializeEx(None, model) }.ok()?;
        Ok(Self {
            apartment,
            thread: PhantomData,
        })
    }

    fn is_multithreaded(&self) -> bool {
        self.apartment == Apartment::Multithreaded
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: This instance joined the apartment on this thread, which it never left, so this
        // balances exactly that. What was made in the apartment borrows it and is gone.
        unsafe { CoUninitialize() };
    }
}

/// Keeps the multithreaded apartment alive between worker threads, for the life of the process. Its
/// objects are then not torn down whenever a short-lived worker leaves it.
pub(crate) fn keep_multithreaded_apartment() -> Result<(), Error> {
    static USAGE: OnceLock<Result<(), Error>> = OnceLock::new();
    USAGE
        .get_or_init(|| {
            // SAFETY: Takes no arguments. The cookie is dropped on purpose: nothing gives this
            // use of the apartment back.
            unsafe { CoIncrementMTAUsage() }.map(drop)
        })
        .clone()
}

/// The shell's virtual desktops. It lives no longer than the apartment it is used in.
pub(crate) struct VirtualDesktops<'com> {
    manager: IVirtualDesktopManager,
    apartment: PhantomData<&'com ComApartment>,
}

/// A manager made in the multithreaded apartment.
struct SharedManager(IVirtualDesktopManager);

// SAFETY: `VirtualDesktops::shared` makes it in the multithreaded apartment, which it keeps alive
// for good, and hands it only to threads in that apartment. COM lets all of them call it, and it is
// counted atomically.
unsafe impl Send for SharedManager {}

static SHARED_MANAGER: Mutex<Option<SharedManager>> = Mutex::new(None);

impl<'com> VirtualDesktops<'com> {
    fn from_manager(manager: IVirtualDesktopManager) -> Self {
        Self {
            manager,
            apartment: PhantomData,
        }
    }

    pub(crate) fn new(_: &'com ComApartment) -> Result<Self, Error> {
        // SAFETY: COM is initialized on this thread, and the class and the interface go together.
        unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL) }
            .map(Self::from_manager)
    }

    /// One manager for the whole process: making one is a cross-process activation in the shell
    /// that costs milliseconds. `fresh` replaces it, for example after the shell restarted. A
    /// thread in a single-threaded apartment cannot use it and gets its own.
    pub(crate) fn shared(apartment: &'com ComApartment, fresh: bool) -> Result<Self, Error> {
        if !apartment.is_multithreaded() {
            return Self::new(apartment);
        }
        keep_multithreaded_apartment()?;
        let mut slot = SHARED_MANAGER
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if fresh {
            *slot = None;
        }
        if let Some(shared) = slot.as_ref() {
            return Ok(Self::from_manager(shared.0.clone()));
        }
        let made = Self::new(apartment)?;
        *slot = Some(SharedManager(made.manager.clone()));
        Ok(made)
    }

    /// The desktop the window is on. The shell gives an all-zero ID for a window it does not track.
    pub(crate) fn desktop_of(&self, hwnd: HWND) -> Result<GUID, Error> {
        // SAFETY: The manager is live and looks a handle up.
        unsafe { self.manager.GetWindowDesktopId(hwnd) }
    }

    pub(crate) fn is_on_current(&self, hwnd: HWND) -> Result<bool, Error> {
        // SAFETY: The manager is live and looks a handle up.
        unsafe { self.manager.IsWindowOnCurrentVirtualDesktop(hwnd) }.map(BOOL::as_bool)
    }

    /// Moves a window of this process to another desktop. The shell refuses any other window.
    pub(crate) fn move_window(&self, hwnd: HWND, desktop: &GUID) -> Result<(), Error> {
        // SAFETY: The manager is live, looks a handle up and reads `desktop` during the call.
        unsafe { self.manager.MoveWindowToDesktop(hwnd, desktop) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{
        APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, APTTYPEQUALIFIER_IMPLICIT_MTA, CoGetApartmentType,
    };

    /// The apartment this thread joined itself. `None` when it joined none, even while other
    /// threads keep a multithreaded apartment that it could use.
    fn joined() -> Option<APTTYPE> {
        let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
        // SAFETY: Both outputs are writable locals for this call.
        unsafe { CoGetApartmentType(&raw mut kind, &raw mut qualifier) }.ok()?;
        (qualifier != APTTYPEQUALIFIER_IMPLICIT_MTA).then_some(kind)
    }

    /// Runs on a thread of its own, which starts without COM.
    fn on_a_new_thread(test: fn()) {
        std::thread::spawn(test).join().unwrap();
    }

    #[test]
    fn com_stays_for_as_long_as_any_guard_whichever_goes_first() {
        on_a_new_thread(|| {
            let first = ComApartment::multithreaded().unwrap();
            let second = ComApartment::single_threaded().unwrap();
            drop(first);
            assert_eq!(joined(), Some(APTTYPE_MTA), "the second still needs it");
            assert!(second.is_multithreaded(), "the thread already was");
            drop(second);
            assert_eq!(joined(), None);
        });
        on_a_new_thread(|| {
            let first = ComApartment::single_threaded().unwrap();
            let kind = joined();
            let second = ComApartment::multithreaded().unwrap();
            assert!(!second.is_multithreaded(), "a thread keeps its apartment");
            drop(first);
            assert!(kind.is_some() && joined() == kind);
            drop(second);
            assert_eq!(joined(), None);
        });
    }
}
