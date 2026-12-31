#![no_std]
#![no_main]

#[path = "../../ch58x-common/ext_adv.rs"]
mod demo;
#[path = "../../ch592-common/startup.rs"]
mod startup;
const RANDOM_ADDRESS: [u8; 6] = [0x92, 0x00, 0x00, 0xee, 0xff, 0xc1];

#[qingke_rt::entry]
fn main() -> ! {
    unsafe { startup::startup() };
    demo::run()
}
