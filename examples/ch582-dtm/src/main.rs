#![no_std]
#![no_main]

#[path = "../../ch58x-common/dtm.rs"]
mod demo;

#[qingke_rt::entry]
fn main() -> ! {
    demo::run()
}
