//! Two 256-byte pages reserved in the CH592 DataFlash.
use ch5xx_hal::flash::{self, Flash, DATA_ERASE_SIZE, DATA_FLASH_SIZE};
use wchble::storage::{DualCopyStore, FlashError, FlashRegion, LocalIdentity};
use wchble_trouble::bond_manager::{BondLoadStatus, BondManager};
use wchble_trouble::rng;

pub struct Pages(Flash<'static>);
pub type Store = BondManager<Pages>;

const PAGE: u32 = DATA_ERASE_SIZE as u32;
const BASE: u32 = 0x7c00;
const END: u32 = BASE + 2 * PAGE;
const _: () = assert!(END <= DATA_FLASH_SIZE);

fn map_error(err: flash::Error) -> FlashError {
    match err {
        flash::Error::NotAligned | flash::Error::OutOfBounds => FlashError::OutOfRange,
        flash::Error::Timeout => FlashError::Timeout,
        _ => FlashError::Busy,
    }
}

impl FlashRegion for Pages {
    fn page_size(&self) -> usize {
        DATA_ERASE_SIZE
    }
    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), FlashError> {
        if offset < BASE || offset.saturating_add(out.len() as u32) > END {
            return Err(FlashError::OutOfRange);
        }
        self.0
            .data_flash()
            .blocking_read(offset, out)
            .map_err(map_error)
    }
    fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
        if !(BASE..END).contains(&offset) {
            return Err(FlashError::OutOfRange);
        }
        let start = offset / PAGE * PAGE;
        self.0
            .data_flash()
            .blocking_erase(start, start + PAGE)
            .map_err(map_error)
    }
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        if offset < BASE || offset.saturating_add(data.len() as u32) > END {
            return Err(FlashError::OutOfRange);
        }
        self.0
            .data_flash()
            .blocking_write(offset, data)
            .map_err(map_error)
    }
}

#[inline(never)]
pub fn load(flash: Flash<'static>) -> Result<Store, u32> {
    let mut store = BondManager::new(
        LocalIdentity::random(crate::IDENTITY),
        DualCopyStore::new(Pages(flash), [BASE, BASE + PAGE]),
    );
    let boot = store.load_boot_strict();
    match boot.bond_status {
        BondLoadStatus::Empty => {
            let mut irk = [0; 16];
            rng::fill(&mut irk);
            if irk == [0; 16] {
                return Err(11);
            }
            store.set_local_irk(irk);
            store.persist_irk().map_err(|_| 12u32)?;
            crate::put(1, 1);
        }
        BondLoadStatus::Valid { count } if count <= 1 && boot.local_irk != [0; 16] => {
            crate::put(1, 2);
            crate::put(2, count as u32);
        }
        _ => return Err(13),
    }
    Ok(store)
}
