//! Single source for derived build-time cfgs (`hci_packet_128`, `.highcode`
//! placement policies, and `control_fifo_2`).

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    for name in [
        "hci_packet_128",
        "highcode_hot_ll",
        "ch573_poll_ram",
        "highcode_non_ch573",
        "highcode_tifs",
        "highcode_tifs_non_ch573",
        "highcode_tx_carveout",
        "highcode_adv",
        "small_ram_highcode",
        "control_fifo_2",
        "ll_extended_trace",
    ] {
        println!("cargo::rustc-check-cfg=cfg({name})");
    }

    let feature = |name: &str| std::env::var_os(name).is_some();
    let riscv32 = std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv32");
    let small_ram = feature("CARGO_FEATURE_SMALL_RAM");
    let ch32v208 = feature("CARGO_FEATURE_CH32V208");
    let ch573 = feature("CARGO_FEATURE_CH573");
    let ch583 = feature("CARGO_FEATURE_CH583");
    let ch592 = feature("CARGO_FEATURE_CH592");
    let small_ram_highcode = feature("CARGO_FEATURE_SMALL_RAM_HIGHCODE") && (ch583 || ch592);

    // CH573 `small-ram` on device, or an explicit opt-in.
    if (small_ram && ch573) || feature("CARGO_FEATURE_HCI_PACKET_128") {
        println!("cargo::rustc-cfg=hci_packet_128");
    }

    if riscv32
        && small_ram
        && ch573
        && !feature("CARGO_FEATURE_CH573_MISS_SNAPSHOT")
        && !feature("CARGO_FEATURE_CH573_WINDOW_DIAG")
    {
        println!("cargo::rustc-cfg=ch573_poll_ram");
    }

    if riscv32 && (!small_ram || ch32v208) {
        println!("cargo::rustc-cfg=highcode_hot_ll");
        if !ch573 {
            println!("cargo::rustc-cfg=highcode_non_ch573");
        }
    }

    if riscv32 && (!small_ram || ch32v208 || small_ram_highcode) {
        println!("cargo::rustc-cfg=highcode_tifs");
        if !ch573 {
            println!("cargo::rustc-cfg=highcode_tifs_non_ch573");
        }
    }

    if riscv32 && (!small_ram || ch32v208 || ch573 || small_ram_highcode) {
        println!("cargo::rustc-cfg=highcode_tx_carveout");
    }

    if riscv32
        && (!small_ram || ch32v208 || (ch583 && feature("CARGO_FEATURE_SMALL_RAM_HIGHCODE_ADV")))
    {
        println!("cargo::rustc-cfg=highcode_adv");
    }

    if riscv32 && small_ram_highcode {
        println!("cargo::rustc-cfg=small_ram_highcode");
    }

    if small_ram || (!ch573 && !ch592) {
        println!("cargo::rustc-cfg=control_fifo_2");
    }

    if feature("CARGO_FEATURE_CH583") {
        println!("cargo::rustc-cfg=ll_extended_trace");
    }
}
