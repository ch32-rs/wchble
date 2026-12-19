//! Code-flash adapter for the two dual-copy stores.
//!
//! The HAL flash engine is a single peripheral shared by the bond and client
//! ATT stores. One static handle is installed at boot; each store owns its
//! page cache and slot pair.

use core::cell::UnsafeCell;

use ch32_hal::flash::{Blocking, Error, Flash};
use ch32_hal::peripherals::FLASH;
use ch32_hal::Peri;
use wchble::storage::{FlashError, FlashRegion};

pub const BOND_SLOTS: [u32; 2] = [0x7_0000, 0x7_0100];
pub const CLIENT_ATT_SLOTS: [u32; 2] = [0x7_0200, 0x7_0300];
const PAGE_SIZE: usize = 256;

struct FlashCell(UnsafeCell<Option<Flash<'static, Blocking>>>);
// SAFETY: single-threaded firmware; only one store operation runs at a time.
unsafe impl Sync for FlashCell {}
static FLASH: FlashCell = FlashCell(UnsafeCell::new(None));

pub fn install(peri: Peri<'static, FLASH>) {
    // SAFETY: called once at boot before any store is used.
    unsafe { *FLASH.0.get() = Some(Flash::new_blocking(peri)) };
}

fn with_flash<R>(f: impl FnOnce(&mut Flash<'static, Blocking>) -> R) -> R {
    // SAFETY: single-threaded firmware; callers do not re-enter.
    unsafe {
        let slot = &mut *FLASH.0.get();
        f(slot.as_mut().expect("flash installed"))
    }
}

fn map_error(error: Error) -> FlashError {
    match error {
        Error::Size | Error::Unaligned => FlashError::OutOfRange,
        Error::Protected => FlashError::Timeout,
        _ => FlashError::Busy,
    }
}

/// One code-flash page pair shared through the static HAL handle.
pub struct V208Flash {
    page: [u8; PAGE_SIZE],
    base: u32,
    erased: bool,
}

impl V208Flash {
    pub fn new() -> Self {
        Self {
            page: [0xFF; PAGE_SIZE],
            base: 0,
            erased: false,
        }
    }
}

impl FlashRegion for V208Flash {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), FlashError> {
        with_flash(|flash| flash.blocking_read(offset, out).map_err(map_error))
    }

    // Erase stalls instruction fetch; flash above 128K runs slowly, so keep
    // both flash operations in the low-flash `.highcode` section.
    #[inline(never)]
    #[link_section = ".highcode"]
    fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
        let base = offset & !(PAGE_SIZE as u32 - 1);
        critical_section::with(|_| {
            with_flash(|flash| {
                flash
                    .blocking_erase(base, base + PAGE_SIZE as u32)
                    .map_err(map_error)
            })
        })?;
        self.page = [0xFF; PAGE_SIZE];
        self.base = base;
        self.erased = true;
        Ok(())
    }

    #[inline(never)]
    #[link_section = ".highcode"]
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        let base = offset & !(PAGE_SIZE as u32 - 1);
        if !self.erased || base != self.base {
            return Err(FlashError::OutOfRange);
        }
        let start = (offset - base) as usize;
        let end = start
            .checked_add(data.len())
            .ok_or(FlashError::OutOfRange)?;
        if end > PAGE_SIZE {
            return Err(FlashError::OutOfRange);
        }
        self.page[start..end].copy_from_slice(data);
        critical_section::with(|_| {
            with_flash(|flash| flash.blocking_write(base, &self.page).map_err(map_error))
        })
    }
}
