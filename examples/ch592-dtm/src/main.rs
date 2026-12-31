#![no_std]
#![no_main]

#[cfg(any(
    all(feature = "role-rx", feature = "role-tx"),
    not(any(feature = "role-rx", feature = "role-tx"))
))]
compile_error!("select one DTM role");
#[cfg(any(
    all(feature = "phy-1m", feature = "phy-2m"),
    not(any(feature = "phy-1m", feature = "phy-2m"))
))]
compile_error!("select one DTM PHY");

#[path = "../../ch58x-common/dtm.rs"]
mod demo;
#[path = "../../ch592-common/startup.rs"]
mod startup;

#[qingke_rt::entry]
fn main() -> ! {
    unsafe { startup::startup() };
    demo::run()
}
